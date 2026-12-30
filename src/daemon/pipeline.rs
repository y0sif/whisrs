//! [`run_streaming_pipeline`] transcribes while the user talks, typing live
//! or pasting at stop. [`transcribe_batch_audio`]
//! sends one recorded buffer: batch dictation, command mode, `[[llm_commands]]`,
//! agent voice turns and recovery retries, told apart by [`BatchOrigin`] and
//! [`BatchOptions`]. A dictation feature belongs on both paths.
//!
//! Every speech decision goes through `audio-silence-gate` with `[audio] vad`:
//!
//! - The close profile (one user near the mic) for dictation, command mode,
//!   `[[llm_commands]]` and agent turns: auto-stop while recording (here, and
//!   `collect_instruction_audio` for the instruction flows), the speech gate
//!   that skips the backend on a batch buffer with no speech (not on a
//!   recovery retry), and local whisper's streaming phrase splits.
//!   `silence_timeout_ms = 0` turns auto-stop off on every path.
//! - The open profile (any voice counts) for recording tracks and their chunk
//!   cuts (`TrackKind::vad_config`, `TranscriptionConfig::open_vad`). The
//!   system track goes without the soft threshold, since it carries music.
//!
//! A skipped turn's toast names its reason with a level
//! (`quality::skip_label`). Each turn logs one line of levels ending in
//! [`heard_label`], a diagnostic that decides nothing.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use audio_silence_gate::{
    speech_gate, AutoStopDetector, GateReason, HeardFrame, Levels, VadConfig,
};
use filler_remove::FillerFilter;
use prompt_echo::is_prompt_echo;
use whisrs::audio::capture::{AudioCaptureHandle, SAMPLE_RATE};
use whisrs::audio::feedback;
use whisrs::audio::quality;
use whisrs::history::HistoryEntry;
use whisrs::llm;
use whisrs::replacements::Replacer;
use whisrs::state::Action;
use whisrs::transcription::retry::{
    is_transport_error, retry_rate_limits_only, DICTATION_RATE_LIMIT_BUDGET,
};
use whisrs::transcription::{
    http_status, needs_space_between, transcription_prompt, StreamEvent, StreamText,
    TranscriptionBackend, TranscriptionConfig,
};
use whisrs::window::WindowTracker;
use whisrs::{Config, State};
use xkb_type::ClipboardBackend;

use crate::context::{DaemonContext, DaemonState, StateBus};
use crate::factory::get_model_for_backend;
use crate::injection::{
    deliver_streaming_delta, fold_line_breaks_at_terminal, inject_text, is_terminal_window,
    notify_copied_for_held_modifier, sanitize_for_injection, Injection, KeystrokeSettings,
    StreamingDelivery, StreamingPaste, TypingProgress,
};
use crate::notify::{send_notification, truncate_preview};
use crate::ratspace::Target;

const RATSPACE_DELIVERY_ERROR: &str =
    "Dictation delivery stopped. Check the original Ratspace pane or app.";

/// Minimum recording duration accepted by the gate. Anything shorter is almost
/// certainly an accidental hotkey tap.
const AUDIO_GATE_MIN_MS: u64 = 300;

/// Wall-clock budget for the toggle-path LLM post-processing call
/// (`[general] llm_post_process`). `llm::rewrite_text` waits two minutes, far
/// too long for a dictation to sit in `Transcribing` before it lands. On
/// expiry the raw transcript is injected instead.
const LLM_POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(30);

/// Everything [`run_streaming_pipeline`] needs, bundled so the single call
/// site (`handle_toggle`'s Idle branch in `dictation.rs`) builds one value
/// instead of threading ~19 positional arguments.
pub(crate) struct StreamingPipelineParams {
    // Channels and shared handles.
    pub(crate) audio_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>,
    pub(crate) backend: Arc<dyn TranscriptionBackend>,
    pub(crate) daemon_state: Arc<Mutex<DaemonState>>,
    pub(crate) window_tracker: Arc<dyn WindowTracker>,
    pub(crate) state_tx: StateBus,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    pub(crate) drafts: Option<crate::drafts::Session>,

    // Per-session values captured when recording started.
    pub(crate) config: TranscriptionConfig,
    pub(crate) window_id: Option<String>,
    pub(crate) ratspace_target: Option<Target>,
    pub(crate) language: String,

    // Config snapshot taken at spawn time.
    pub(crate) notify: bool,
    pub(crate) overlay_enabled: bool,
    pub(crate) silence_timeout_ms: u64,
    pub(crate) filler_enabled: bool,
    pub(crate) filler_words: Vec<String>,
    /// `[replacements]`, applied to each batch after filler removal.
    pub(crate) replacements: std::collections::BTreeMap<String, String>,
    pub(crate) audio_feedback: bool,
    pub(crate) audio_feedback_volume: f32,
    pub(crate) backend_name: String,
    /// `[input]` key delay, backend and modifier wait.
    pub(crate) keys: KeystrokeSettings<'static>,
    /// `[input] paste`: deliver one transcript at stop.
    pub(crate) paste: bool,
    /// `[input] clipboard_fallback`: leave the final transcript in the
    /// clipboard as a manual-fix fallback for silent injection failures.
    pub(crate) clipboard_fallback: bool,
    /// `[input] clipboard_only`: copy-only dictation — the transcript is
    /// written to the clipboard and never typed at the cursor.
    pub(crate) clipboard_only: bool,
    /// `[input] terminal_classes`, for folding line breaks in deltas typed
    /// into a terminal ([`fold_line_breaks_at_terminal`]).
    pub(crate) terminal_classes: Vec<String>,
    /// `[general] history`: save the transcript for `whisrs log`.
    pub(crate) history: bool,
}

/// Both the live loop and its drain must deliver the buffered tail, even
/// when the user stops before the first full sweep.
async fn next_dictation_chunk(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>,
    cue: &mut Option<feedback::StartCueFilter>,
) -> Option<Vec<i16>> {
    while let Some(filter) = cue {
        if filter.is_finished() {
            *cue = None;
            break;
        }
        let chunk = match rx.recv().await {
            Some(samples) => filter.push(&samples),
            None => filter.finish(),
        };
        if !chunk.is_empty() {
            return Some(chunk);
        }
    }
    rx.recv().await
}

fn streaming_backend_error(result: Result<Result<()>, tokio::task::JoinError>) -> Option<String> {
    match result {
        Ok(Ok(())) => None,
        Ok(Err(e)) => {
            error!("streaming transcription error: {e:#}");
            Some(format_api_error(&e))
        }
        Err(e) => {
            error!("streaming backend task panicked: {e}");
            Some(format!("transcription task panicked: {e}"))
        }
    }
}

/// Stream audio, monitor for auto-stop and deliver the transcript.
pub(crate) async fn run_streaming_pipeline(params: StreamingPipelineParams) -> Result<String> {
    let StreamingPipelineParams {
        mut audio_rx,
        backend,
        daemon_state,
        window_tracker,
        state_tx,
        cancel_flag,
        drafts,
        config,
        window_id,
        ratspace_target,
        language,
        notify,
        overlay_enabled,
        silence_timeout_ms,
        filler_enabled,
        filler_words,
        replacements,
        audio_feedback,
        audio_feedback_volume,
        backend_name,
        keys,
        paste,
        clipboard_fallback,
        clipboard_only,
        terminal_classes,
        history,
    } = params;
    // State-progress toasts are noise when the overlay is on.
    let notify_state = notify && !overlay_enabled;
    let notify_error = notify;
    let pipeline_start = std::time::Instant::now();
    let (audio_tx, backend_rx) = tokio::sync::mpsc::channel::<Vec<i16>>(256);
    let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);

    // Build the filler filter once for the lifetime of this pipeline so the
    // batch loop below isn't recompiling regexes on every typed delta.
    let filler_filter = if filler_enabled {
        Some(
            FillerFilter::for_language(&filler_words, &language)
                .context("invalid custom filler word in configuration")?,
        )
    } else {
        None
    };
    let replacer =
        Replacer::new(&replacements).context("invalid [replacements] key in configuration")?;

    // Asked before the backend moves into its task: the batcher joins what
    // it sends by this.
    let stream_text = backend.stream_text();

    // A backend can close its sender before capture stops. In paste mode
    // the last sender closing triggers delivery, so keep one until stop.
    let paste = paste && !clipboard_only;
    let until_stop = paste.then(|| text_tx.clone());
    let composing = drafts.is_some();
    let (events, composition) = drafts
        .map(|session| {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            (tx, (session, rx))
        })
        .unzip();

    // Spawn the transcription backend.
    let config_clone = config.clone();
    let mut backend_task = tokio::spawn(async move {
        if let Some(events) = events {
            return backend
                .draft_stream()
                .context("backend cannot revise dictation")?
                .transcribe_drafts(backend_rx, events, &config_clone)
                .await;
        }
        backend
            .transcribe_stream(backend_rx, text_tx, &config_clone)
            .await
    });

    // Collect short batches for live typing or a single paste at stop.
    let wid = window_id.clone();
    let typing_cancel = Arc::clone(&cancel_flag);
    // Second handle on the same flag: `typing_cancel` is moved into the
    // batcher, and the clipboard write below still has to know whether the
    // run ended in a cancel.
    let clipboard_cancel = Arc::clone(&cancel_flag);
    // Third handle: a delta waiting on a held modifier polls it, so
    // `whisrs cancel` ends that wait and discards the delta.
    let sink_cancel = Arc::clone(&cancel_flag);
    let paste_state = paste.then(|| Arc::clone(&daemon_state));
    // The drain timeout measures inactivity, excluding modifier waits.
    let progress = Arc::new(TypingProgress::default());
    let sink_progress = Arc::clone(&progress);
    let delivery_failed = Arc::new(AtomicBool::new(false));
    let sink_failed = Arc::clone(&delivery_failed);
    let on_ratspace = ratspace_target.is_some();
    let typing_task = tokio::spawn(async move {
        if let Some((session, events)) = composition {
            let mut text = String::new();
            let result = compose_drafts(
                session,
                events,
                &typing_cancel,
                filler_filter.as_ref(),
                replacer.as_ref(),
                || {
                    is_terminal_window(
                        window_tracker.get_focused_window_class().as_deref(),
                        &terminal_classes,
                    )
                },
                &mut text,
            )
            .await;
            if let Err(e) = result {
                if !typing_cancel.load(Ordering::SeqCst) {
                    sink_failed.store(true, Ordering::SeqCst);
                    warn!("Dictation interrupted: {e:#}");
                    if notify_error {
                        send_notification(
                            "whisrs",
                            "Dictation interrupted. Check the focused field.",
                        );
                    }
                }
            }
            return text;
        }

        // Focus the original window before the first batch (only once).
        // Sequenced by the batcher awaiting each sink call, so a plain
        // atomic is enough to carry the flag into the 'static sink futures.
        let focused = Arc::new(AtomicBool::new(false));
        // Whether the target is a terminal, for the fold and for the typing's
        // paste keys (see `StreamingTerminal`).
        let at_terminal = Arc::new(StreamingTerminal::default());
        let ratspace_target = ratspace_target.map(Arc::new);
        let terminal_classes = Arc::new(terminal_classes);
        let full_text = run_typing_batcher(
            text_rx,
            stream_text,
            typing_cancel,
            filler_filter,
            replacer,
            paste,
            move |text_to_type| {
                let wid = wid.clone();
                let target = ratspace_target.clone();
                let tracker = Arc::clone(&window_tracker);
                let focused = Arc::clone(&focused);
                let at_terminal = Arc::clone(&at_terminal);
                let terminal_classes = Arc::clone(&terminal_classes);
                let cancel = Arc::clone(&sink_cancel);
                let paste_state = paste_state.clone();
                let progress = Arc::clone(&sink_progress);
                let failed = Arc::clone(&sink_failed);
                async move {
                    // Under `clipboard_only` nothing is typed, so nothing is
                    // folded, as on the batch path.
                    let mut text_to_type = text_to_type;
                    if !clipboard_only {
                        let first = !focused.swap(true, Ordering::SeqCst);
                        if first {
                            if let Some(wid) = &wid {
                                if let Err(e) = tracker.focus_window(wid) {
                                    warn!("failed to refocus window {wid} before typing: {e}");
                                } else {
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                }
                            }
                        }

                        // Asked by the fold for a delta with a line break, and
                        // by the typing at its first paste of a character the
                        // layout lacks, so a delta with neither reads nothing.
                        let terminal = prepare_ratspace_text(
                            &mut text_to_type,
                            target.as_deref(),
                            &terminal_classes,
                        );
                        let read_class = move || {
                            terminal.unwrap_or_else(|| {
                                is_terminal_window(
                                    tracker.get_focused_window_class().as_deref(),
                                    &terminal_classes,
                                )
                            })
                        };
                        let fold_read = read_class.clone();
                        let fold_terminal = Arc::clone(&at_terminal);
                        if let Some(folded) =
                            owned(fold_line_breaks_at_terminal(&text_to_type, move || {
                                fold_terminal.for_fold(fold_read)
                            }))
                        {
                            warn!(
                                "folded line breaks in dictation: the focused window is a terminal"
                            );
                            text_to_type = folded;
                        }

                        // Keep collecting the transcript for history after a lost
                        // target. Even if focus comes back, never resume typing.
                        if failed.load(Ordering::SeqCst) {
                            return text_to_type;
                        }
                        let delta = text_to_type.clone();
                        let notification_cancel = Arc::clone(&cancel);
                        match tokio::task::spawn_blocking(move || {
                            if let Some(target) = &target {
                                // Direct input and fallback copies commit a
                                // paste without using the keyboard lock.
                                let commit = || {
                                    if let Some(state) = &paste_state {
                                        state.blocking_lock().release_streaming_cancel(&cancel);
                                    }
                                    !cancel.load(Ordering::SeqCst)
                                };
                                if target.is_pane() {
                                    let verified = target.verify_pane();
                                    if !commit() {
                                        return Ok((
                                            StreamingDelivery::Cancelled { typed: 0 },
                                            delta,
                                        ));
                                    }
                                    let sent = verified.and_then(|()| target.send(&delta, paste));
                                    if paste && clipboard_fallback {
                                        ratspace_fallback(&delta, paste);
                                    }
                                    sent?;
                                    return Ok((StreamingDelivery::Typed, delta));
                                }
                                if first && !cancel.load(Ordering::SeqCst) {
                                    target.focus_app().inspect_err(|_| {
                                        if paste && clipboard_fallback && commit() {
                                            ratspace_fallback(&delta, paste);
                                        }
                                    })?;
                                }
                            }
                            // Never block on daemon state while holding the keyboard.
                            // Once the combo starts, a cancel cannot retract it.
                            let try_release_cancel = || {
                                let Some(state) = &paste_state else {
                                    return false;
                                };
                                let Ok(mut ds) = state.try_lock() else {
                                    return false;
                                };
                                ds.release_streaming_cancel(&cancel);
                                true
                            };
                            deliver_streaming_delta(
                                &delta,
                                move || at_terminal.for_paste(read_class),
                                keys.with_target(target.as_deref()),
                                &cancel,
                                &progress,
                                paste.then(|| StreamingPaste {
                                    clipboard: Arc::from(xkb_type::default_clipboard()),
                                    clipboard_fallback,
                                    try_release_cancel: &try_release_cancel,
                                }),
                            )
                            .map(|delivery| (delivery, delta))
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.into()))
                        {
                            Ok((StreamingDelivery::Typed, text)) => {
                                debug!("typed: {text:?}");
                            }
                            Ok((StreamingDelivery::Cancelled { typed }, _)) => {
                                info!("cancelled delivery after {typed} bytes, discarded the rest");
                            }
                            Err(e) => {
                                if paste || on_ratspace {
                                    failed.store(true, Ordering::SeqCst);
                                }
                                warn!("failed to deliver text: {e:#}");
                                if on_ratspace
                                    && notify_error
                                    && !notification_cancel.load(Ordering::SeqCst)
                                {
                                    send_notification("whisrs", RATSPACE_DELIVERY_ERROR);
                                }
                            }
                        }
                    }
                    text_to_type
                }
            },
        )
        .await;

        // Paste already handled fallback and the non-text clipboard guard.
        write_streaming_clipboard(
            &full_text,
            clipboard_fallback && !paste,
            clipboard_only,
            clipboard_cancel.load(Ordering::SeqCst),
            Arc::from(xkb_type::default_clipboard()),
        )
        .await;

        full_text
    });

    // Forward audio from capture to backend, with auto-stop detection
    // (`[audio] vad`, the close profile: one user near the mic). A timeout of
    // 0 never fires.
    let mut auto_stop = AutoStopDetector::with_vad(
        VadConfig::close(config.vad),
        silence_timeout_ms,
        SAMPLE_RATE,
    );

    let mut cue =
        (audio_feedback && audio_feedback_volume > 0.0).then(feedback::StartCueFilter::new);
    // In paste and draft mode, report a failed backend even if no more
    // audio arrives, and keep listening for auto-stop.
    let wait_for_stop = paste || composing;
    let mut finished_early = false;
    let mut stream_error = None;
    loop {
        let chunk = tokio::select! {
            biased;
            result = &mut backend_task, if wait_for_stop && !finished_early => {
                finished_early = true;
                stream_error = streaming_backend_error(result);
                if let Some(msg) = &stream_error {
                    if notify_error && !cancel_flag.load(Ordering::SeqCst) {
                        send_notification("whisrs", &format!("Transcription error: {msg}"));
                    }
                }
                continue;
            }
            chunk = next_dictation_chunk(&mut audio_rx, &mut cue) => match chunk {
                Some(chunk) => chunk,
                None => break,
            },
        };
        // Check for auto-stop.
        if auto_stop.feed(&chunk) {
            info!("silence auto-stop triggered after {silence_timeout_ms}ms");
            if notify_state {
                send_notification("whisrs", "Auto-stopped (silence detected)");
            }

            // Trigger stop: signal the daemon state machine.
            // We stop the audio capture by closing the forwarding channel.
            // The daemon state will be updated when the streaming task finishes.
            let mut ds = daemon_state.lock().await;
            if ds.state_machine.state() == State::Recording {
                // Stop the audio capture.
                if let Some(mut capture) = ds.audio_capture.take() {
                    capture.stop();
                    tokio::task::spawn_blocking(move || drop(capture));
                }
                // Transition to transcribing (pipeline is draining).
                if let Err(e) = ds.state_machine.transition(Action::Toggle) {
                    warn!("auto-stop state transition failed: {e}");
                } else {
                    state_tx.publish(&ds);
                }
            }
            // A short timeout can fire inside the filter's final buffer,
            // which can still contain the end of the first word.
            if cue.is_some() && !finished_early {
                drop(ds);
                let _ = audio_tx.send(chunk).await;
            }
            break;
        }

        if !finished_early && audio_tx.send(chunk).await.is_err() && !wait_for_stop {
            break;
        }
    }
    // Everything up to the stop: the drain below is the capture's last few
    // chunks.
    let stream_levels = auto_stop.levels();
    let heard_speech = auto_stop.has_speech();
    // A voice the level floors rejected: named as the batch gate names it.
    let too_quiet = auto_stop.too_quiet();
    info!(
        "dictation audio: {}, {}",
        describe_levels(&stream_levels),
        heard_label(auto_stop.first_heard(), auto_stop.last_heard())
    );

    // Drain remaining audio from the capture channel into the backend.
    while let Some(chunk) = next_dictation_chunk(&mut audio_rx, &mut cue).await {
        if finished_early || audio_tx.send(chunk).await.is_err() {
            break;
        }
    }

    // Close the audio channel to signal end-of-stream to the backend.
    drop(audio_tx);

    if !finished_early {
        stream_error = streaming_backend_error(backend_task.await);
    }
    drop(until_stop);

    // Wait for the typing side to observe the closed text channel and drain
    // any final batch. Each step renews the timeout, and a held modifier
    // suspends it until release or `whisrs cancel`.
    debug!("waiting for typing task to finish");
    let mut typing_task = typing_task;
    let drain_start = std::time::Instant::now();
    let timeout = keys.drain_timeout();
    let full_text = loop {
        // While a delta waits on a modifier there is no deadline yet: look
        // again one budget later.
        let wake = progress
            .drain_deadline(drain_start, timeout)
            .unwrap_or_else(|| std::time::Instant::now() + timeout);
        tokio::select! {
            result = &mut typing_task => {
                break match result {
                    Ok(text) => text,
                    Err(e) => {
                        warn!("typing task join failed during pipeline shutdown: {e}");
                        String::new()
                    }
                };
            }
            _ = tokio::time::sleep_until(wake.into()) => {
                let expired = progress
                    .drain_deadline(drain_start, timeout)
                    .is_some_and(|deadline| deadline <= std::time::Instant::now());
                if !expired {
                    debug!("typing advanced or is waiting on a modifier; still draining");
                    continue;
                }
                warn!(
                    "typing task made no progress for {timeout:?}; aborting to \
                     unblock daemon state"
                );
                // Aborting the async task cannot stop a blocking injection.
                // Its next key check must also see the cancellation.
                cancel_flag.store(true, Ordering::SeqCst);
                typing_task.abort();
                break match typing_task.await {
                    Ok(text) => text,
                    Err(e) if e.is_cancelled() => String::new(),
                    Err(e) => {
                        warn!("typing task reported an unexpected shutdown error after abort: {e}");
                        String::new()
                    }
                };
            }
        }
    };

    // `whisrs cancel` after stop: the session is discarded, like a
    // cancel during recording. End any remaining cancel window here.
    // Paste already ended it before the first key of the shortcut.
    let cancelled = {
        daemon_state
            .lock()
            .await
            .release_streaming_cancel(&cancel_flag);
        cancel_flag.load(Ordering::SeqCst)
    };
    let full_text = if cancelled {
        info!("streaming session cancelled after stop; discarding its transcript");
        String::new()
    } else {
        full_text
    };

    // The field can disappear before capture stops. Only copy committed
    // text, after the cancellation window has closed.
    if composing && clipboard_fallback && !cancelled {
        write_streaming_clipboard(
            &full_text,
            clipboard_fallback,
            clipboard_only,
            cancelled,
            Arc::from(xkb_type::default_clipboard()),
        )
        .await;
    }

    // Report late errors after delivery so we can mention partial text.
    if let Some(err_msg) = &stream_error {
        if notify_error && !cancelled && !finished_early {
            if full_text.is_empty() {
                send_notification("whisrs", &format!("Transcription error: {err_msg}"));
            } else {
                send_notification(
                    "whisrs",
                    &format!("Transcription failed — partial text may have been typed.\n{err_msg}"),
                );
            }
        }
    }

    // Nothing typed, and no error or cancel to say why: name what the audio
    // was, as a batch skip does (a voice the level floors rejected is "too
    // quiet", with its level). Audio the detector accepted speech in is not
    // why, so that stays a log line.
    let failed = delivery_failed.load(Ordering::SeqCst);
    if full_text.is_empty() && stream_error.is_none() && !cancelled && !failed {
        let skip = match too_quiet {
            Some(levels) => Some((GateReason::TooQuiet, levels)),
            None => quality::stream_skip_reason(config.vad, &stream_levels, heard_speech)
                .map(|reason| (reason, stream_levels)),
        };
        match skip {
            Some((reason, levels)) => {
                let message = nothing_typed_message(reason, &levels);
                info!("{message}");
                if notify_state {
                    send_notification("whisrs", &message);
                }
            }
            None => info!("nothing typed: the backend returned no text"),
        }
    }

    // Save to history if we got any text.
    if !full_text.is_empty() {
        let duration_secs = pipeline_start.elapsed().as_secs_f64();
        save_history_entry(history, &full_text, &backend_name, &language, duration_secs);
    }

    // If auto-stop happened, we need to transition to Idle.
    // This tail pairs with `handle_toggle`'s "pipeline already finalized" arm
    // in `dictation.rs`: when this TranscriptionDone runs first, the stop-
    // toggle's own TranscriptionDone becomes an expected invalid transition.
    let mut ds = daemon_state.lock().await;
    if ds.state_machine.state() == State::Transcribing {
        debug!("streaming pipeline transitioning daemon state back to idle");
        ds.state_machine.transition(Action::TranscriptionDone).ok();
        // Auto-stop ends the session without a stop-toggle — clear the
        // session language so it can't leak into the next recording.
        ds.session_language = None;
        state_tx.publish(&ds);
        let failed_early = finished_early && stream_error.is_some();
        if audio_feedback && !cancelled && !failed && !failed_early {
            feedback::play_done(audio_feedback_volume);
        }
        if paste && !on_ratspace && failed && notify_error && !cancelled {
            send_notification("whisrs", "Could not paste dictation");
        } else if notify_state && !cancelled && !failed_early && !failed {
            let preview = truncate_preview(&full_text, 77);
            if !preview.is_empty() {
                send_notification("whisrs", &format!("Done: {preview}"));
            }
        }
    }

    Ok(full_text)
}

/// Drafts update the input method popup. Only final phrases enter the transcript.
/// Keep finals in order with their drafts instead of delaying them in the
/// typing batcher. A failed commit must not be retried as keystrokes.
async fn compose_drafts(
    mut session: crate::drafts::Session,
    mut events: tokio::sync::mpsc::Receiver<StreamEvent>,
    cancel: &AtomicBool,
    filler_filter: Option<&FillerFilter>,
    replacer: Option<&Replacer>,
    is_terminal: impl Fn() -> bool,
    full_text: &mut String,
) -> Result<()> {
    let terminal = StreamingTerminal::default();
    while let Some(event) = events.recv().await {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        anyhow::ensure!(session.is_valid(), "input context changed");
        let is_final = matches!(event, StreamEvent::Final(_));
        let mut text = match event {
            StreamEvent::Draft(text) => clean_streaming_text(text, None, None),
            StreamEvent::Final(text) => clean_streaming_text(text, filler_filter, replacer),
        };
        if text.is_empty() {
            session.clear().await?;
            continue;
        }
        if needs_space_between(full_text, &text) {
            text.insert(0, ' ');
        }
        let text = fold_line_breaks_at_terminal(&text, || terminal.for_fold(&is_terminal));
        if is_final {
            session.commit(&text).await?;
            full_text.push_str(&text);
        } else {
            session.draft(&text).await?;
        }
    }
    Ok(())
}

/// Only finals get filler removal and replacements. Keep controls out of
/// the clipboard and history as well as the focused field.
fn clean_streaming_text(
    mut text: String,
    filler_filter: Option<&FillerFilter>,
    replacer: Option<&Replacer>,
) -> String {
    if let Some(filter) = filler_filter {
        text = filter.apply(&text);
    }
    if let Some(replacer) = replacer {
        text = replacer.apply(&text);
    }
    owned(sanitize_for_injection(&text)).unwrap_or(text)
}

/// Batches streaming text deltas and hands them to `sink` (the key injector
/// in production). In paste mode only the final transcript goes
/// to the sink, once the sender closes, unless the session was cancelled.
///
/// Deltas arriving within 150ms of each other are coalesced into one batch so
/// we don't create a new virtual keyboard per word delta. `stream_text` says
/// how pieces join, inside a batch and from a batch to the text before it.
/// `Phrases` by [`needs_space_between`] at both: phrases queue up whenever the
/// sink is busy (a held modifier, slow typing), so they often share a batch.
/// `Fragments` verbatim, with a space before a batch only where the raw text
/// had whitespace at that boundary, so a word split across two batches stays
/// whole.
///
/// [`sanitize_for_injection`] cleans every batch. The sink returns the text
/// it delivered, with line breaks folded at a terminal, so that clipboard
/// copies and history hold exactly what was typed or pasted.
///
/// The cancel flag is checked when a delta arrives and again right before a
/// batch reaches the sink, so a cancelled recording never types the text the
/// backend flushes on shutdown (a batch already inside the sink still
/// finishes). Exiting drops `text_rx`, which makes subsequent backend sends
/// fail fast and winds the detached backend task down.
///
/// The daemon text channel is intentionally append-only. For OpenAI realtime
/// this still feels token-by-token because the backend emits stable append
/// deltas (`Fragments`, with a space the engine puts where one utterance
/// follows another). `openai-compatible-realtime` follows its profile's
/// `stream_text()`: `lemonade` forwards only completed utterances (`Phrases`),
/// and `llamacpp` forwards append deltas (`Fragments`).
pub(crate) async fn run_typing_batcher<F, Fut>(
    mut text_rx: tokio::sync::mpsc::Receiver<String>,
    stream_text: StreamText,
    cancel: Arc<AtomicBool>,
    filler_filter: Option<FillerFilter>,
    replacer: Option<Replacer>,
    paste: bool,
    mut sink: F,
) -> String
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = String>,
{
    let mut full_text = String::new();
    // Whether the last raw batch, before any filter, ended in whitespace.
    let mut raw_ended_in_space = false;
    let batch_delay = std::time::Duration::from_millis(150);

    loop {
        // Wait for the first delta (blocking).
        let first = text_rx.recv().await;
        let Some(first) = first else { break };

        // Cancelled while we were waiting: discard everything from here on.
        if cancel.load(Ordering::SeqCst) {
            break;
        }

        // Collect this delta and any others that arrive within the batch window.
        let mut batch = first;
        while let Ok(Some(more)) = tokio::time::timeout(batch_delay, text_rx.recv()).await {
            if stream_text == StreamText::Phrases && needs_space_between(&batch, &more) {
                batch.push(' ');
            }
            batch.push_str(&more);
        }

        if batch.is_empty() {
            continue;
        }

        // Whether this batch may get a space before it. Phrases always may.
        // Fragments carry their own spacing, so only where the raw text had a
        // gap at the boundary, read before filler removal trims it away.
        let gap_allowed = stream_text == StreamText::Phrases
            || raw_ended_in_space
            || batch.starts_with(char::is_whitespace);
        raw_ended_in_space = batch.ends_with(char::is_whitespace);

        batch = clean_streaming_text(batch, filler_filter.as_ref(), replacer.as_ref());
        if batch.is_empty() {
            continue;
        }

        // Space the batch from the text already typed, unless either side has
        // one at the boundary or the batch opens with closing punctuation.
        let text_to_type = if gap_allowed && needs_space_between(&full_text, &batch) {
            format!(" {batch}")
        } else {
            batch
        };

        // Last gate before the sink: cancel may have arrived while this
        // batch was being collected.
        if cancel.load(Ordering::SeqCst) {
            break;
        }

        if paste {
            full_text.push_str(&text_to_type);
        } else {
            full_text.push_str(&sink(text_to_type).await);
        }
    }

    if paste && !full_text.is_empty() {
        if cancel.load(Ordering::SeqCst) {
            return String::new();
        }
        return sink(full_text).await;
    }
    full_text
}

/// Leave the streaming run's final transcript in the clipboard — or
/// deliberately leave the clipboard alone.
///
/// `[input] clipboard_fallback` / `[input] clipboard_only`: the full
/// accumulated transcript is written to the clipboard once the recording
/// stops — as a manual-fix fallback for silent injection failures, or as the
/// only output in copy-only mode (see
/// [`whisrs::InputConfig::clipboard_fallback`] /
/// [`whisrs::InputConfig::clipboard_only`]). Skipped when nothing was typed
/// — copying an empty string would clobber the user's clipboard for nothing.
/// "Nothing" is an empty transcript, not an empty typing run: under
/// `clipboard_only` nothing is ever typed and the copy is still the point.
///
/// `whisrs cancel` discards: it produces no clipboard output either, which is
/// what `cancelled` carries in. The batch path already behaves that way for
/// free (cancel throws the audio away and `process_recording_batch` never
/// runs), so without that check the same keypress would leave text in the
/// clipboard on a streaming backend and nothing on a batch one.
///
/// Returns `()`: a copy failure is only warned about, never propagated. The
/// caller is the typing task, whose value is the transcript itself.
///
/// `clipboard` is an `Arc` because the write happens inside `spawn_blocking`,
/// whose closure must be `'static + Send` — a `&dyn ClipboardBackend` cannot
/// cross that boundary. The production call site wraps
/// `xkb_type::default_clipboard()`; tests pass a double.
async fn write_streaming_clipboard(
    text: &str,
    clipboard_fallback: bool,
    clipboard_only: bool,
    cancelled: bool,
    clipboard: Arc<dyn ClipboardBackend>,
) {
    if (!clipboard_fallback && !clipboard_only) || text.is_empty() || cancelled {
        return;
    }

    let text = text.to_string();
    match tokio::task::spawn_blocking(move || clipboard.set_text(&text)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("failed to set clipboard fallback: {e:#}"),
        Err(e) => warn!("failed to join clipboard fallback task: {e}"),
    }
}

/// Where a batch transcription request originated. Selects the per-path
/// notification/log wording inside [`transcribe_batch_audio`]; the behavior
/// toggles live in [`BatchOptions`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BatchOrigin<'a> {
    /// Plain dictation (`whisrs toggle` with a batch backend).
    Dictation,
    /// Command mode (`whisrs command`): selection + voice instruction.
    CommandMode,
    /// A named `[[llm_commands]]` hotkey. Carries the command name for
    /// toasts/logs — runtime config data, hence not a `&'static str` label.
    LlmCommand { name: &'a str },
    /// An agent's voice turn (`[[agents]]`). Carries the agent name.
    Agent { name: &'a str },
}

/// `message` with the advice for `reason` after it ([`quality::skip_hint`]).
fn with_skip_hint(message: String, reason: GateReason, levels: &Levels) -> String {
    match quality::skip_hint(reason, levels) {
        Some(hint) => format!("{message}. {hint}"),
        None => message,
    }
}

/// The toast for a streaming dictation that typed nothing because of its
/// audio: the batch skip toast's label and advice.
fn nothing_typed_message(reason: GateReason, levels: &Levels) -> String {
    with_skip_hint(
        format!(
            "Nothing typed: the audio was {}",
            quality::skip_label(reason, levels)
        ),
        reason,
        levels,
    )
}

impl BatchOrigin<'_> {
    /// Toast text when the audio gate rejects the audio (`label` is the
    /// gate's reason, e.g. "too short" or "silent", with its level). It
    /// never says "recording": that is the recording feature's word.
    fn gate_skip_message(&self, label: &str) -> String {
        match self {
            BatchOrigin::Dictation | BatchOrigin::LlmCommand { .. } => {
                format!("Skipped: the audio was {label}")
            }
            BatchOrigin::CommandMode => format!("Command mode: the audio was {label}"),
            BatchOrigin::Agent { name } => {
                format!("Agent '{name}': the audio was {label}, nothing was sent")
            }
        }
    }

    /// The skip toast for `reason`: [`Self::gate_skip_message`] with the level
    /// that explains it ([`quality::skip_label`]), and for silent audio the
    /// advice after it.
    fn gate_skip_toast(&self, reason: GateReason, levels: &Levels) -> String {
        with_skip_hint(
            self.gate_skip_message(&quality::skip_label(reason, levels)),
            reason,
            levels,
        )
    }

    /// Progress toast shown once the gate passes. `None` for dictation, which
    /// stays quiet until text lands.
    fn processing_message(&self) -> Option<String> {
        match self {
            BatchOrigin::Dictation => None,
            BatchOrigin::CommandMode => Some("Processing command...".to_string()),
            BatchOrigin::LlmCommand { name } => Some(format!("Processing '{name}'...")),
            BatchOrigin::Agent { name } => Some(format!("Sending to '{name}'...")),
        }
    }

    /// Error toast when the backend returns an empty transcript. `None` for
    /// dictation, which only logs.
    fn empty_result_message(&self) -> Option<&'static str> {
        match self {
            BatchOrigin::Dictation => None,
            BatchOrigin::CommandMode => Some("Could not understand instruction — try again"),
            BatchOrigin::LlmCommand { .. } => Some("Could not understand speech — try again"),
            BatchOrigin::Agent { .. } => {
                Some("Could not understand the instruction, nothing was sent. Try again.")
            }
        }
    }
}

/// Toast text when a transcript is dropped as a prompt echo. Origin-independent:
/// the same wording is used by every batch path.
const PROMPT_ECHO_SKIP_TOAST: &str =
    "Skipped: response looked like a prompt echo (no speech detected)";

/// Per-path switches for [`transcribe_batch_audio`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BatchOptions<'a> {
    /// Send the configured prompt/vocabulary hint via
    /// `build_transcription_config` instead of a bare config.
    pub(crate) use_prompt: bool,
    /// Save the recording for `whisrs transcribe-recovery` when the backend
    /// errors. Dictation only: command-path audio is an instruction, not
    /// content worth replaying later.
    pub(crate) save_recovery: bool,
    /// Drop transcripts that look like the model echoing the prompt back.
    /// Should be `true` whenever `use_prompt` is `true` — an echoed prompt is
    /// garbage whether it would be typed or fed to the LLM.
    pub(crate) check_prompt_echo: bool,
    /// Apply the configured filler-word filter. Dictation only for now.
    pub(crate) apply_filler: bool,
    /// Apply `[replacements]`. Dictation only, like `apply_filler`.
    pub(crate) apply_replacements: bool,
    /// Skip the backend when the audio holds no speech. Off only for a
    /// recovery retry: that audio passed the gate when it was saved, and
    /// the file is removed only once the backend answered.
    pub(crate) speech_gate: bool,
    /// Wait out a rate limit (429, 503) for up to
    /// [`DICTATION_RATE_LIMIT_BUDGET`] before failing, and send the audio
    /// once more after a broken connection. Dictation only: its audio is
    /// saved for recovery anyway, and the user is waiting for it.
    pub(crate) wait_out_rate_limits: bool,
    /// Which flow is asking; picks the notification/log wording.
    pub(crate) origin: BatchOrigin<'a>,
}

impl<'a> BatchOptions<'a> {
    /// Plain dictation: everything on — prompt, recovery save, echo check,
    /// filler removal.
    pub(crate) fn dictation() -> BatchOptions<'static> {
        BatchOptions {
            use_prompt: true,
            save_recovery: true,
            check_prompt_echo: true,
            apply_filler: true,
            apply_replacements: true,
            speech_gate: true,
            wait_out_rate_limits: true,
            origin: BatchOrigin::Dictation,
        }
    }

    /// `whisrs transcribe-recovery`: a failed dictation's saved audio,
    /// transcribed as dictation, but never saved again (the file it came
    /// from stays where it is when the backend fails) and never gated: it
    /// passed the speech gate before it was saved.
    pub(crate) fn recovery_retry() -> BatchOptions<'static> {
        BatchOptions {
            save_recovery: false,
            speech_gate: false,
            ..Self::dictation()
        }
    }

    /// Command mode (`whisrs command`): the recording is a spoken instruction,
    /// not content — no prompt (so no echo check), no recovery save, no filler
    /// removal.
    pub(crate) fn command_mode() -> BatchOptions<'static> {
        BatchOptions {
            use_prompt: false,
            save_recovery: false,
            check_prompt_echo: false,
            apply_filler: false,
            apply_replacements: false,
            speech_gate: true,
            wait_out_rate_limits: false,
            origin: BatchOrigin::CommandMode,
        }
    }

    /// A named `[[llm_commands]]` hotkey. Prompted like dictation — and the
    /// transcript is LLM input here: an echoed prompt would be silently
    /// rewritten into plausible garbage, so the echo check matters just as
    /// much as on the dictation path. Still no recovery save or filler
    /// removal: the audio is an instruction, not content.
    pub(crate) fn llm_command(name: &'a str) -> BatchOptions<'a> {
        BatchOptions {
            use_prompt: true,
            save_recovery: false,
            check_prompt_echo: true,
            apply_filler: false,
            apply_replacements: false,
            speech_gate: true,
            wait_out_rate_limits: false,
            origin: BatchOrigin::LlmCommand { name },
        }
    }

    /// An agent's voice turn: the transcript is the agent's instruction.
    /// Prompted (project vocabulary helps) and echo-checked like an
    /// llm-command, with `[replacements]` applied, since a word fix-up the
    /// user configured matters as much to the agent as on screen. No
    /// recovery save or filler removal.
    pub(crate) fn agent(name: &'a str) -> BatchOptions<'a> {
        BatchOptions {
            use_prompt: true,
            save_recovery: false,
            check_prompt_echo: true,
            apply_filler: false,
            apply_replacements: true,
            speech_gate: true,
            wait_out_rate_limits: false,
            origin: BatchOrigin::Agent { name },
        }
    }

    /// `config.prompt` is set for every backend, including ones that never
    /// transmit it — hence the separate `backend_sends_prompt` gate. The
    /// caller reads that flag off `TranscriptionBackend::sends_prompt` per
    /// request, since the realtime backends answer it from the model.
    fn should_drop_as_echo(
        &self,
        backend_sends_prompt: bool,
        prompt: Option<&str>,
        text: &str,
    ) -> bool {
        self.check_prompt_echo
            && backend_sends_prompt
            && prompt.is_some_and(|prompt| is_prompt_echo(text, prompt))
    }
}

/// Shared batch transcription flow: audio gate (unless `opts.speech_gate`
/// is off) → WAV encode → backend transcribe → prompt-echo check → filler
/// removal.
///
/// `Ok(String::new())` means "nothing to act on" — the recording was gated,
/// the transcript was dropped as a prompt echo, or it came back empty — and
/// the relevant user-facing toast has already been sent with the calling
/// path's own wording (selected via `opts.origin`). `Err` is a real failure
/// (encode or backend); the caller formats and reports it, then unwinds.
pub(crate) async fn transcribe_batch_audio(
    samples: &[i16],
    context: &DaemonContext,
    language: &str,
    opts: &BatchOptions<'_>,
) -> Result<String> {
    use whisrs::audio::wav::encode_wav;

    // Skip the API call entirely when the recording is empty, too short, or
    // holds no speech. Cloud Whisper variants (whisper-1, gpt-4o-*-transcribe)
    // hallucinate verbatim chunks of the supplied prompt when handed audio
    // with no speech, which whisrs would then type at the cursor — for a
    // multi-hundred-character prompt that means tens of seconds of garbage
    // typing on every accidental hotkey tap. Filtering here also saves the
    // round-trip cost. The detector is `[audio] vad` with the close profile
    // (one user near the mic), run off the async worker: a long buffer is
    // a few hundred ms of model time. A recovery retry skips the gate: its
    // audio passed it before it was saved (`BatchOptions::speech_gate`).
    if opts.speech_gate {
        let vad = VadConfig::close(context.config.audio.vad());
        let gate = whisrs::audio::block_off_runtime(|| {
            speech_gate(samples, SAMPLE_RATE, AUDIO_GATE_MIN_MS, &vad)
        });
        // The turn's one info line with its levels: command mode,
        // `[[llm_commands]]` and agent turns logged theirs while recording
        // (`collect_instruction_audio`), batch dictation has only this one.
        if opts.origin == BatchOrigin::Dictation {
            info!(
                "dictation audio: {}, {}",
                describe_levels(&gate.levels),
                heard_label(gate.first_heard, gate.last_heard)
            );
        } else {
            debug!(
                "audio gate: {}, {}",
                describe_levels(&gate.levels),
                heard_label(gate.first_heard, gate.last_heard)
            );
        }
        if let Some(reason) = gate.reason {
            let label = quality::skip_label(reason, &gate.levels);
            let toast = opts.origin.gate_skip_toast(reason, &gate.levels);
            match &opts.origin {
                BatchOrigin::Dictation => {
                    info!(
                        "skipping transcription: recording was {label} ({} samples)",
                        samples.len()
                    );
                    if context.notify_state() {
                        send_notification("whisrs", &toast);
                    }
                }
                BatchOrigin::CommandMode => {
                    info!(
                        "command mode: skipping (recording was {label}, {} samples)",
                        samples.len()
                    );
                    if context.notify_error() {
                        send_notification("whisrs", &toast);
                    }
                }
                BatchOrigin::LlmCommand { name } => {
                    info!(
                        "llm-command '{name}': skipping (recording was {label}, {} samples)",
                        samples.len()
                    );
                    if context.notify_state() {
                        send_notification("whisrs", &toast);
                    }
                }
                BatchOrigin::Agent { name } => {
                    info!(
                        "agent '{name}': skipping (recording was {label}, {} samples)",
                        samples.len()
                    );
                    if context.notify_error() {
                        send_notification("whisrs", &toast);
                    }
                }
            }
            return Ok(String::new());
        }
    }

    // Progress toast for the command flows — after the gate, so a silent
    // recording only surfaces the skip toast above. An agent's is left out
    // only while an agent overlay shows (the pill never shows agent mode).
    if let Some(msg) = opts.origin.processing_message() {
        let notify = match opts.origin {
            BatchOrigin::Agent { .. } => context.notify_agent_state(),
            _ => context.notify_state(),
        };
        if notify {
            send_notification("whisrs", &msg);
        }
    }

    let wav_data = encode_wav(samples)?;
    info!("encoded WAV: {} bytes", wav_data.len());

    let config = batch_transcription_config(&context.config, language, opts.use_prompt);

    // A failed dictation keeps its audio for `whisrs transcribe-recovery`, so
    // with the user at the keyboard only a rate limit is waited out. A broken
    // connection is sent again once, at once: a new connection often gets
    // through where the stalled one did not.
    let transcribe = || context.transcription_backend.transcribe(&wav_data, &config);
    let result = if opts.wait_out_rate_limits {
        match retry_rate_limits_only(DICTATION_RATE_LIMIT_BUDGET, transcribe).await {
            Err(e) if is_transport_error(&e) => {
                info!(
                    "transcription lost the connection ({}); sending again",
                    e.root_cause()
                );
                retry_rate_limits_only(DICTATION_RATE_LIMIT_BUDGET, transcribe).await
            }
            result => result,
        }
    } else {
        transcribe().await
    };
    let text = match result {
        Ok(t) => t,
        Err(e) => {
            if opts.save_recovery {
                let friendly = format_api_error(&e);
                error!("transcription failed: {friendly}");
                match save_for_recovery(samples) {
                    Ok(path) => {
                        info!(
                            "audio saved for recovery: {} — retry with: whisrs transcribe-recovery",
                            path.display()
                        );
                        if context.notify_error() {
                            send_notification(
                                "whisrs",
                                &format!(
                                    "Transcription failed: {friendly}\nAudio saved to {}\nRetry with: whisrs transcribe-recovery",
                                    path.display()
                                ),
                            );
                        }
                    }
                    Err(re) => {
                        warn!("failed to save recovery audio: {re}");
                    }
                }
            }
            return Err(e);
        }
    };

    // Defence in depth against prompt-echo hallucinations: even with the
    // upstream gate, low-SNR recordings (tap microphones, very brief speech
    // followed by silence) sometimes squeak through and trigger the model to
    // regurgitate the prompt. Drop those before they reach the keyboard (or,
    // for llm-commands, the LLM).
    if opts.should_drop_as_echo(
        context.transcription_backend.sends_prompt(&config),
        config.prompt.as_deref(),
        &text,
    ) {
        warn!(
            "discarding likely prompt-echo response ({} chars) — see prompt_echo crate",
            text.len()
        );
        if context.notify_state() {
            send_notification("whisrs", PROMPT_ECHO_SKIP_TOAST);
        }
        return Ok(String::new());
    }

    // Apply filler word removal if enabled.
    let text = if opts.apply_filler && context.config.general.remove_filler_words {
        let filter = FillerFilter::for_language(&context.config.general.filler_words, language)
            .context("invalid custom filler word in configuration")?;
        let cleaned = if types_paragraphs(&context.config) {
            remove_fillers_by_line(&filter, &text)
        } else {
            filter.apply(&text)
        };
        if cleaned != text {
            info!(
                "filler removal: {} chars -> {} chars",
                text.len(),
                cleaned.len()
            );
        }
        cleaned
    } else {
        text
    };

    let text = if opts.apply_replacements {
        match Replacer::new(&context.config.replacements)
            .context("invalid [replacements] key in configuration")?
        {
            Some(replacer) => replacer.apply(&text),
            None => text,
        }
    } else {
        text
    };

    if text.is_empty() {
        match opts.origin.empty_result_message() {
            // Dictation: nothing to toast, just log.
            None => info!("transcription returned empty text — nothing to type"),
            Some(msg) => {
                if context.notify_error() {
                    send_notification("whisrs", msg);
                }
            }
        }
    }

    Ok(text)
}

/// Whether dictation arrives broken into paragraphs: `[deepgram] paragraphs`
/// on the backend that sends it. Only then are line breaks part of the text.
fn types_paragraphs(config: &Config) -> bool {
    whisrs::transcription::factory::canonical_backend_name(&config.general.backend) == "deepgram"
        && config.deepgram_format().paragraphs
}

/// Run [`FillerFilter::apply`] on each line of `text`, so the breaks of a
/// transcript in paragraphs survive: the filter rejoins words with single
/// spaces. Text without a line break comes out as the filter alone makes it.
fn remove_fillers_by_line(filter: &FillerFilter, text: &str) -> String {
    let lines: Vec<String> = text.split('\n').map(|line| filter.apply(line)).collect();
    lines.join("\n").trim_matches('\n').to_string()
}

/// Save a failed dictation's audio for `whisrs transcribe-recovery`, then
/// keep only the newest [`recovery::RECOVERY_KEEP`] files. A test saves
/// nothing to the real cache: its thread notes the save instead
/// (`take_saved_recoveries`).
///
/// [`recovery::RECOVERY_KEEP`]: whisrs::audio::recovery::RECOVERY_KEEP
fn save_for_recovery(samples: &[i16]) -> Result<std::path::PathBuf> {
    #[cfg(not(test))]
    {
        use whisrs::audio::recovery;
        whisrs::audio::block_off_runtime(|| {
            recovery::save_and_keep_newest(
                &recovery::recovery_dir(),
                samples,
                recovery::RECOVERY_KEEP,
            )
        })
    }
    #[cfg(test)]
    {
        SAVED_RECOVERIES.with(|saved| saved.borrow_mut().push(samples.len()));
        Ok(std::path::PathBuf::from("/nonexistent/recovery_test.wav"))
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam: the length of each recovery save this thread made, never
    /// written to the real cache.
    static SAVED_RECOVERIES: std::cell::RefCell<Vec<usize>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The recovery saves (their lengths in samples) this thread made since the
/// last call.
#[cfg(test)]
pub(crate) fn take_saved_recoveries() -> Vec<usize> {
    SAVED_RECOVERIES.with(|saved| std::mem::take(&mut *saved.borrow_mut()))
}

/// The instruction a finished transcript should be post-processed with, or
/// `None` when the toggle path must inject it unmodified.
///
/// `None` covers both "`llm_post_process` is off" (the default) and "on but
/// the instruction is blank" — an empty instruction buys a round trip and a
/// non-deterministic rewrite for nothing. `Config::validate` warns about the
/// second case at startup.
fn llm_post_process_instruction(config: &Config) -> Option<&str> {
    if !config.general.llm_post_process {
        return None;
    }
    let instruction = config.general.llm_instruction.trim();
    (!instruction.is_empty()).then_some(instruction)
}

/// What a finished dictation produced: the text intended for the cursor, and
/// whether `[general] llm_post_process` is what produced it.
///
/// The flag is carried out of the pipeline purely so `whisrs log` can tell a
/// post-processed dictation from a raw one (see [`history_backend_tag`]). It
/// is `true` only when the LLM actually returned the words that were typed,
/// never for a fallback: with the flag off, a blank instruction, an API error,
/// a timeout or an empty completion, the entry holds the raw transcript and
/// labelling it post-processed would be a lie.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DictationOutcome {
    pub(crate) text: String,
    pub(crate) post_processed: bool,
    /// Preserve history without announcing success after target loss.
    pub(crate) delivery_failed: bool,
}

impl DictationOutcome {
    /// Text untouched by the LLM, including all streaming dictation.
    pub(crate) fn raw(text: String) -> Self {
        Self {
            text,
            post_processed: false,
            delivery_failed: false,
        }
    }
}

/// The history `backend` field for a finished dictation.
///
/// A raw dictation keeps the bare backend name, byte for byte what has always
/// been recorded, so existing history semantics do not shift. A dictation the
/// LLM rewrote gets a `+llm` suffix (`groq` becomes `groq+llm`), so `whisrs
/// log` distinguishes the LLM's words from the microphone's.
///
/// The suffix mirrors the llm-command path's `llm:<name>` tag, which reads as
/// "the LLM produced this". It is a suffix rather than that prefix for two
/// reasons: the transcription backend still matters here (it produced the LLM's
/// input, whereas command mode never logs it), and `llm:<backend>` would be
/// indistinguishable from an `[[llm_commands]]` entry that happens to be named
/// after a backend.
pub(crate) fn history_backend_tag(backend: &str, post_processed: bool) -> String {
    if post_processed {
        format!("{backend}+llm")
    } else {
        backend.to_string()
    }
}

/// Pick the text to inject after a post-processing attempt. `rewritten` is
/// `None` when the call failed or timed out, and a blank completion counts the
/// same: the original transcript wins in every one of those cases.
///
/// This is where the toggle path deliberately diverges from the llm-command
/// path (`llm_command_background_inner`), which propagates the LLM error and
/// injects nothing. There the user pressed a hotkey to run *that command*, so
/// a failure means the command did not happen; here they pressed plain
/// dictate, and losing a whole dictation to a flaky endpoint would make it
/// worse than `llm_post_process = false`.
/// The completion goes through [`llm::clean_llm_output`], the same cleaning
/// the llm-command path uses: line endings normalized, a wrapping code fence
/// stripped, the ends trimmed. A trailing newline typed at a shell prompt
/// submits the line, and unlike the llm-command hotkey this runs on every
/// dictation, so a chatty model would append one every time. Line breaks
/// *inside* the reply are folded later, at injection, once the target is known.
fn post_processed_or_raw(original: String, rewritten: Option<String>) -> DictationOutcome {
    match rewritten.map(|text| llm::clean_llm_output(&text)) {
        Some(text) if !text.is_empty() => DictationOutcome {
            text,
            post_processed: true,
            delivery_failed: false,
        },
        _ => DictationOutcome::raw(original),
    }
}

/// Run a finished transcript through the shared `[llm]` backend when
/// `[general] llm_post_process` is on, returning the text to inject.
///
/// Fails soft on every path — flag off, blank instruction, missing `[llm]`
/// section, API error, timeout, empty completion — by returning `text`
/// unchanged, so a post-processing problem never costs the user their words.
/// Reuses `llm::rewrite_text` exactly as the llm-command path does, with the
/// dictated text as the "selected text" and the configured instruction as the
/// "voice instruction".
pub(crate) async fn apply_llm_post_process(
    text: String,
    context: &DaemonContext,
) -> DictationOutcome {
    let Some(instruction) = llm_post_process_instruction(&context.config) else {
        return DictationOutcome::raw(text);
    };

    info!(
        "llm post-processing: sending {} chars to the LLM",
        text.len()
    );
    // Same resolution as command mode: an absent [llm] section falls back to
    // the defaults, where an empty api_key sends `rewrite_text` to the
    // WHISRS_OPENAI_API_KEY / WHISRS_GROQ_API_KEY env vars.
    let llm_config = context.config.llm.clone().unwrap_or_default();

    let rewritten = match tokio::time::timeout(
        LLM_POST_PROCESS_TIMEOUT,
        llm::rewrite_text(&llm_config, &text, instruction),
    )
    .await
    {
        Ok(Ok(rewritten)) => {
            if rewritten.trim().is_empty() {
                warn!("llm post-processing returned empty text — injecting the raw transcript");
                if context.notify_error() {
                    send_notification(
                        "whisrs",
                        "LLM post-processing returned nothing — typing the raw transcript",
                    );
                }
            }
            Some(rewritten)
        }
        Ok(Err(e)) => {
            let friendly = format_api_error(&e);
            error!("llm post-processing failed: {e:#}");
            if context.notify_error() {
                send_notification(
                    "whisrs",
                    &format!("LLM post-processing failed: {friendly}\nTyping the raw transcript"),
                );
            }
            None
        }
        Err(_elapsed) => {
            let secs = LLM_POST_PROCESS_TIMEOUT.as_secs();
            error!("llm post-processing timed out after {secs}s");
            if context.notify_error() {
                send_notification(
                    "whisrs",
                    &format!(
                        "LLM post-processing timed out after {secs}s\nTyping the raw transcript"
                    ),
                );
            }
            None
        }
    };

    post_processed_or_raw(text, rewritten)
}

/// Batch mode: collect all audio, transcribe in one shot, type result.
/// `language` is the resolved session language (per-toggle override or
/// config default) captured when recording started.
pub(crate) async fn process_recording_batch(
    capture: Option<AudioCaptureHandle>,
    window_id: Option<&str>,
    ratspace_target: Option<Target>,
    context: &DaemonContext,
    language: &str,
) -> Result<DictationOutcome> {
    let mut samples = match capture {
        Some(cap) => cap.stop_and_collect().await?,
        None => anyhow::bail!("no audio capture to collect"),
    };

    if samples.is_empty() {
        anyhow::bail!("no audio samples captured");
    }

    info!("collected {} audio samples", samples.len());

    let general = &context.config.general;
    if general.audio_feedback && general.audio_feedback_volume > 0.0 {
        feedback::StartCueFilter::filter_prefix(&mut samples);
    }

    let text =
        transcribe_batch_audio(&samples, context, language, &BatchOptions::dictation()).await?;

    if text.is_empty() {
        // Gated, echo-dropped, or empty — the helper already said so.
        return Ok(DictationOutcome::raw(text));
    }

    // `[general] llm_post_process`: rewrite the finished transcript through
    // the shared `[llm]` backend before it reaches the cursor.
    // Batch only, even when streaming defers delivery until stop.
    // `Config::validate` warns for streaming backends. The rewritten
    // text is what this function returns, so history records what was actually
    // typed, tagged by `history_backend_tag` with whether the LLM produced it.
    let mut outcome = apply_llm_post_process(text, context).await;

    let keys = KeystrokeSettings::from_config(&context.config.input);
    let paste = context.config.input.paste;
    let clipboard_fallback = context.config.input.clipboard_fallback;
    let clipboard_only = context.config.input.clipboard_only;

    // Restore window focus so the injection lands where the user was typing.
    // Skipped under `[input] clipboard_only`: nothing is injected, so raising
    // the old window would only yank focus away from wherever the user moved
    // to (and burn 100 ms doing it). Matches the streaming path's refocus gate.
    if !clipboard_only {
        if let Some(wid) = window_id {
            if let Err(e) = context.window_tracker.focus_window(wid) {
                warn!("failed to restore window focus: {e}");
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }

    // Inject the text at the cursor — type keystrokes, or paste via the
    // clipboard when `[input] paste = true` (layout-independent).
    // Whether the target is a terminal, read at most once and only when
    // asked: by `paste = true`, by the fold below, or at the typing's first
    // paste of a character the layout lacks.
    if let Some(sanitized) = owned(sanitize_for_injection(&outcome.text)) {
        outcome.text = sanitized;
    }
    let at_terminal = {
        let terminal = Arc::new(std::sync::OnceLock::new());
        let tracker = Arc::clone(&context.window_tracker);
        let terminal_classes = context.config.input.terminal_classes.clone();
        if let Some(value) = prepare_ratspace_text(
            &mut outcome.text,
            ratspace_target.as_ref(),
            &terminal_classes,
        ) {
            let _ = terminal.set(value);
        }
        move || {
            *terminal.get_or_init(|| {
                is_terminal_window(
                    tracker.get_focused_window_class().as_deref(),
                    &terminal_classes,
                )
            })
        }
    };

    // No line break reaches a terminal, where it would be an Enter: a
    // transcript holds one only when `[deepgram] paragraphs` asks for it, and
    // with `llm_post_process` a steered model could otherwise add one on
    // every dictation. The class is
    // only read for text that has a line break to fold (and reused when the
    // injection needs it). Under `clipboard_only` nothing is typed, so
    // nothing is folded. `outcome.text` takes the sanitized, folded form so
    // history records what was typed.
    if !clipboard_only {
        if let Some(folded) = owned(fold_line_breaks_at_terminal(
            &outcome.text,
            at_terminal.clone(),
        )) {
            if types_paragraphs(&context.config) {
                debug!("folded paragraph breaks: the focused window is a terminal");
            } else {
                warn!("folded line breaks in dictation: the focused window is a terminal");
            }
            outcome.text = folded;
        }
    }
    let text_clone = outcome.text.clone();
    let on_ratspace = ratspace_target.is_some();
    match tokio::task::spawn_blocking(move || {
        if let Some(target) = &ratspace_target {
            if target.is_pane() {
                let result = target
                    .verify_pane()
                    .and_then(|()| target.send(&text_clone, paste));
                if clipboard_fallback {
                    ratspace_fallback(&text_clone, paste);
                }
                return result.map(|()| Injection::Delivered);
            }
            target.focus_app().inspect_err(|_| {
                if clipboard_fallback {
                    ratspace_fallback(&text_clone, paste);
                }
            })?;
        }
        inject_text(
            &text_clone,
            at_terminal,
            keys.with_target(ratspace_target.as_ref()),
            paste,
            clipboard_fallback,
            clipboard_only,
        )
    })
    .await
    .unwrap_or_else(|e| Err(e.into()))
    {
        Ok(Injection::Delivered) => {}
        Ok(Injection::CopiedForHeldModifier(copied)) => {
            if context.notify_error() {
                notify_copied_for_held_modifier(&copied);
            }
        }
        Err(e) => {
            warn!("failed to inject text: {e:#}");
            if on_ratspace {
                outcome.delivery_failed = true;
                if context.notify_error() {
                    send_notification("whisrs", RATSPACE_DELIVERY_ERROR);
                }
            }
        }
    }

    Ok(outcome)
}

/// Delivery that never reaches the keyboard still owes an explicit fallback
/// copy. Preserve non-text clipboard contents in paste mode, as usual.
fn ratspace_fallback(text: &str, paste: bool) {
    let clipboard = xkb_type::default_clipboard();
    if !paste || clipboard.get_text().is_ok() {
        if let Err(e) = clipboard.set_text(text) {
            warn!("failed to set clipboard fallback: {e:#}");
        }
    }
}

/// Only Ratspace's built-in terminal receives text through pane.send. That
/// method rejects tabs even in paste mode. External terminals still use keys.
fn prepare_ratspace_text(
    text: &mut String,
    target: Option<&Target>,
    terminal_classes: &[String],
) -> Option<bool> {
    let target = target?;
    if target.is_pane() {
        if text.contains('\t') {
            *text = text.replace('\t', " ");
        }
        Some(true)
    } else {
        Some(is_terminal_window(target.app_id(), terminal_classes))
    }
}

/// Whether a streaming session's target is a terminal. The line-break fold
/// reads the window class at the first delta with a line break and keeps that
/// answer for the session. The typing's paste keys reuse the fold's answer
/// when there is one, else read the class once for themselves; that read never
/// decides a later fold, so a paste before the first line break cannot carry
/// an earlier window's answer into it.
#[derive(Default)]
struct StreamingTerminal {
    fold: std::sync::OnceLock<bool>,
    paste: std::sync::OnceLock<bool>,
}

impl StreamingTerminal {
    fn for_fold(&self, read: impl FnOnce() -> bool) -> bool {
        *self.fold.get_or_init(read)
    }

    fn for_paste(&self, read: impl FnOnce() -> bool) -> bool {
        match self.fold.get() {
            Some(&terminal) => terminal,
            None => *self.paste.get_or_init(read),
        }
    }
}

/// The new text when a `Cow`-returning filter changed something, else `None`,
/// so the caller can overwrite the very string the filter borrowed.
fn owned(text: Cow<'_, str>) -> Option<String> {
    match text {
        Cow::Owned(s) => Some(s),
        Cow::Borrowed(_) => None,
    }
}

/// `device` is the configured `[audio] device`: a stock `"default"` lists
/// ALSA devices only, so this error path never opens a PulseAudio connection.
pub(crate) fn format_no_microphone_error(device: &str) -> String {
    let mut msg = "No microphone found: no default audio input device available.".to_string();
    let devices =
        whisrs::audio::block_off_runtime(|| whisrs::audio::device::list_input_devices_for(device));
    if devices.is_empty() {
        msg.push_str("\nNo audio input devices detected. Check that your microphone is connected and PipeWire/PulseAudio is running.");
    } else {
        msg.push_str("\nAvailable input devices:");
        for d in &devices {
            msg.push_str(&format!("\n  - {} ({})", d.id, d.description));
        }
        msg.push_str(
            "\nSet the device in ~/.config/whisrs/config.toml under [audio] device = \"...\"",
        );
    }
    msg
}

pub(crate) fn format_api_error(err: &anyhow::Error) -> String {
    let msg = format!("{err}");
    if msg.contains("final transcription completion") {
        return "Realtime transcription timed out waiting for the server to finish after stop"
            .to_string();
    }
    let status = http_status(err);
    if status == Some(401) || msg.contains("invalid API key") {
        return "Invalid API key. Check your config at ~/.config/whisrs/config.toml".to_string();
    }
    if status == Some(429) || msg.contains("rate limit") {
        return "Rate limited. Wait a moment and try again".to_string();
    }
    if msg.contains("error sending request")
        || msg.contains("dns error")
        || msg.contains("connection refused")
        || msg.contains("timed out")
        || msg.contains("ConnectError")
    {
        return "Cannot reach API. Check your internet connection".to_string();
    }
    msg
}

/// What the detector heard, the end of a turn's levels line (a diagnostic,
/// it decides nothing): "heard at 0.35 to 8.20 s", the first and the latest
/// frame it heard a voice in before its level floors and arming
/// ([`AutoStopDetector::first_heard`], [`AutoStopDetector::last_heard`], or
/// the batch gate's [`GateOutcome::first_heard`],
/// [`GateOutcome::last_heard`]), "heard at 4.15 s" for one, or "heard
/// nothing".
pub(crate) fn heard_label(first: Option<HeardFrame>, last: Option<HeardFrame>) -> String {
    let at = |frame: HeardFrame| frame.start_sample as f64 / f64::from(SAMPLE_RATE);
    match (first, last) {
        (Some(first), Some(last)) if last.start_sample > first.start_sample => {
            format!("heard at {:.2} to {:.2} s", at(first), at(last))
        }
        (Some(first), _) => format!("heard at {:.2} s", at(first)),
        (None, _) => "heard nothing".to_string(),
    }
}

/// One line of a stream's measured levels, for the log.
pub(crate) fn describe_levels(levels: &Levels) -> String {
    let db = |v: Option<f32>| v.map_or_else(|| "none".to_string(), |v| format!("{v:.1}"));
    format!(
        "{:.2} s, speech {} dBFS ({:.0}% of frames), background {} dBFS, SNR {} dB, peak \
         {:.1} dBFS, clipped {:.2}%",
        levels.duration_ms as f64 / 1000.0,
        db(levels.speech_dbfs),
        levels.speech_share * 100.0,
        db(levels.noise_dbfs),
        db(levels.snr_db),
        levels.peak_dbfs,
        levels.clipped_share * 100.0
    )
}

pub(crate) fn build_transcription_config(config: &Config, language: &str) -> TranscriptionConfig {
    TranscriptionConfig {
        language: language.to_string(),
        model: get_model_for_backend(config),
        prompt: transcription_prompt(config.general.prompt.as_deref(), &config.general.vocabulary),
        keyterms: config.general.vocabulary.clone(),
        diarize: false,
        vad: config.audio.vad(),
        soft_voices: true,
        upload: Some(config.audio.upload_codec()),
    }
}

/// Pick the [`TranscriptionConfig`] for one batch run.
///
/// `use_prompt = false` is the command-mode opt-out: the recording is a spoken
/// instruction, not content, so it gets neither the prompt hint nor the
/// vocabulary keyterms. `keyterms: Vec::new()` is the same opt-out as
/// `prompt: None` — biasing "make this shorter" toward the dictation
/// vocabulary is wrong for exactly the reason the prompt is withheld.
fn batch_transcription_config(
    config: &Config,
    language: &str,
    use_prompt: bool,
) -> TranscriptionConfig {
    if use_prompt {
        build_transcription_config(config, language)
    } else {
        TranscriptionConfig {
            language: language.to_string(),
            model: get_model_for_backend(config),
            prompt: None,
            keyterms: Vec::new(),
            diarize: false,
            vad: config.audio.vad(),
            soft_voices: true,
            upload: Some(config.audio.upload_codec()),
        }
    }
}

/// Save a transcription to the history file, unless `[general] history` is
/// off. `enabled` is a parameter, not a lookup, so no caller can skip the check.
pub(crate) fn save_history_entry(
    enabled: bool,
    text: &str,
    backend: &str,
    language: &str,
    duration_secs: f64,
) {
    if !enabled {
        return;
    }
    let entry = HistoryEntry {
        timestamp: chrono::Local::now(),
        text: text.to_string(),
        backend: backend.to_string(),
        language: language.to_string(),
        duration_secs,
    };
    #[cfg(not(test))]
    if let Err(e) = whisrs::history::append_entry(&entry) {
        warn!("failed to save history entry: {e}");
    }
    #[cfg(test)]
    SAVED_HISTORY.with(|saved| saved.borrow_mut().push(entry.text));
}

#[cfg(test)]
thread_local! {
    /// Test seam: the history entries this thread saved, never written to
    /// the real history.
    static SAVED_HISTORY: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The texts this thread saved to history since the last call.
#[cfg(test)]
pub(crate) fn take_saved_history() -> Vec<String> {
    SAVED_HISTORY.with(|saved| std::mem::take(&mut *saved.borrow_mut()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// A default config with the given vocabulary, for the keyterm routing
    /// tests. Every `Config` field is `#[serde(default)]`, so an empty
    /// document deserializes to the defaults.
    fn config_with_vocabulary(vocabulary: &[&str]) -> Config {
        let mut config: Config = toml::from_str("").expect("empty config uses defaults");
        config.general.vocabulary = vocabulary.iter().map(|t| t.to_string()).collect();
        config
    }

    /// The vocabulary rides as keyterms only with the prompt. Command mode
    /// withholds both: a spoken instruction is not content, so biasing it
    /// toward the dictation vocabulary is wrong for the same reason the prompt
    /// is withheld (see `BatchOptions::command_mode`).
    #[test]
    fn batch_config_sends_the_vocabulary_only_with_the_prompt() {
        let config = config_with_vocabulary(&["whisrs", "Hyprland"]);
        let cases: [(&str, bool, &[&str], bool); 2] = [
            (
                "dictation",
                BatchOptions::dictation().use_prompt,
                &["whisrs", "Hyprland"],
                true,
            ),
            (
                "command mode",
                BatchOptions::command_mode().use_prompt,
                &[],
                false,
            ),
        ];
        for (name, use_prompt, want_keyterms, want_prompt) in cases {
            let built = batch_transcription_config(&config, "en", use_prompt);
            assert_eq!(
                built.keyterms, want_keyterms,
                "{name}: the keyterms (command mode must not leak the dictation vocabulary)"
            );
            assert_eq!(built.prompt.is_some(), want_prompt, "{name}: the prompt");
        }
    }

    /// A streaming session reads the window class at most once for the fold
    /// and once for the paste keys. The fold reads at its first line break even
    /// after a paste has read: focus may have moved to a terminal since. A
    /// paste reuses the fold's answer.
    #[test]
    fn streaming_folds_by_its_own_read_and_pastes_reuse_it() {
        use std::cell::Cell;

        #[derive(Clone, Copy, Debug)]
        enum Ask {
            Fold,
            Paste,
        }
        use Ask::{Fold, Paste};
        // (asks, each with whether the focused window is a terminal when
        // asked; the answers; how many class reads)
        type Row<'a> = (&'a [(Ask, bool)], &'a [bool], usize);
        let rows: [Row; 5] = [
            (&[(Paste, false), (Fold, true)], &[false, true], 2),
            (&[(Fold, true), (Paste, false)], &[true, true], 1),
            (&[(Fold, false), (Fold, true)], &[false, false], 1),
            (&[(Paste, true), (Paste, false)], &[true, true], 1),
            (
                &[(Paste, true), (Fold, true), (Paste, false)],
                &[true, true, true],
                2,
            ),
        ];
        for (asks, want, want_reads) in rows {
            let session = StreamingTerminal::default();
            let reads = Cell::new(0);
            let answers: Vec<bool> = asks
                .iter()
                .map(|&(ask, focused_is_terminal)| {
                    let read = || {
                        reads.set(reads.get() + 1);
                        focused_is_terminal
                    };
                    match ask {
                        Fold => session.for_fold(read),
                        Paste => session.for_paste(read),
                    }
                })
                .collect();
            assert_eq!(answers, want, "{asks:?}");
            assert_eq!(reads.get(), want_reads, "{asks:?}: class reads");
        }
    }

    #[test]
    fn format_api_error_names_the_failure() {
        use tokio_tungstenite::tungstenite;
        use whisrs::transcription::{HttpStatusError, RetryableHttpError};
        let invalid_key = "Invalid API key. Check your config at ~/.config/whisrs/config.toml";
        let unreachable = "Cannot reach API. Check your internet connection";
        let server_error = "ASR sidecar error (500): Traceback, line 401 in decode (request 429f)";
        let refused_handshake = tungstenite::http::Response::builder()
            .status(401)
            .body(None)
            .expect("refused handshake: response");
        let cases: [(&str, anyhow::Error, &str); 6] = [
            (
                "flush timeout",
                anyhow::anyhow!(
                    "timed out waiting for final transcription completion from ws://example \
                     after commit"
                ),
                "Realtime transcription timed out waiting for the server to finish after stop",
            ),
            (
                "connect error to a port holding 401",
                anyhow::anyhow!("error sending request for url (http://127.0.0.1:4010/transcribe)"),
                unreachable,
            ),
            (
                "401 and 429 only in the text",
                anyhow::anyhow!(server_error),
                server_error,
            ),
            (
                "HTTP 401",
                HttpStatusError {
                    status: 401,
                    message: "Unauthorized".into(),
                }
                .into(),
                invalid_key,
            ),
            (
                "HTTP 429",
                RetryableHttpError {
                    status: 429,
                    retry_after: None,
                    message: "Too Many Requests".into(),
                }
                .into(),
                "Rate limited. Wait a moment and try again",
            ),
            (
                "websocket handshake refused with 401",
                tungstenite::Error::Http(refused_handshake).into(),
                invalid_key,
            ),
        ];
        for (name, err, want) in cases {
            assert_eq!(format_api_error(&err), want, "{name}");
        }
    }

    /// The text channel sender, the cancel flag, the sink log, and the join
    /// handle of a test batcher.
    type TestBatcher = (
        tokio::sync::mpsc::Sender<String>,
        Arc<AtomicBool>,
        Arc<StdMutex<Vec<String>>>,
        tokio::task::JoinHandle<String>,
    );

    /// Spawn `run_typing_batcher` for a phrase backend with a recording sink.
    fn spawn_test_batcher() -> TestBatcher {
        spawn_test_batcher_with(StreamText::Phrases, false, str::to_string)
    }

    /// [`spawn_test_batcher`] for a `stream_text` backend, with a sink that
    /// hands on `deliver(text)` instead of `text`, the way the production
    /// sink folds line breaks.
    fn spawn_test_batcher_with(
        stream_text: StreamText,
        paste: bool,
        deliver: fn(&str) -> String,
    ) -> TestBatcher {
        let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let typed = Arc::new(StdMutex::new(Vec::<String>::new()));

        let sink_log = Arc::clone(&typed);
        let batcher = tokio::spawn(run_typing_batcher(
            text_rx,
            stream_text,
            Arc::clone(&cancel),
            None,
            None,
            paste,
            move |text| {
                let sink_log = Arc::clone(&sink_log);
                async move {
                    sink_log.lock().unwrap().push(text.clone());
                    deliver(&text)
                }
            },
        ));

        (text_tx, cancel, typed, batcher)
    }

    /// The streaming clipboard copy and history are built from what the
    /// batcher returns, so it must be the text the sink actually typed:
    /// control characters stripped before the sink sees them, and whatever
    /// the sink changed (line breaks folded at a terminal) kept.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_returns_the_sanitized_text_the_sink_handed_on() {
        for (paste, cancel, want) in [
            (false, false, &["ls\nrm x", " 我Codex"][..]),
            (true, false, &["ls\nrm x 我Codex"][..]),
            (true, true, &[][..]),
        ] {
            let case = format!("paste={paste}, cancel={cancel}");
            let (tx, flag, typed, batcher) =
                spawn_test_batcher_with(StreamText::Phrases, paste, |text| {
                    fold_line_breaks_at_terminal(text, || true).into_owned()
                });
            for batch in ["ls\u{1b}\r\nrm x", "\u{1b}\u{8}", "我Codex"] {
                tx.send(batch.into()).await.expect(&case);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert_eq!(
                typed.lock().unwrap().is_empty(),
                paste,
                "{case}: before stop"
            );
            flag.store(cancel, Ordering::SeqCst);
            drop(tx);
            let full_text = batcher.await.expect(&case);
            assert_eq!(*typed.lock().unwrap(), want, "{case}");
            assert_eq!(
                full_text,
                if cancel { "" } else { "ls rm x 我Codex" },
                "{case}"
            );
        }
    }

    /// Issue: `whisrs cancel` during a streaming recording still typed the
    /// phrase the backend flushed on shutdown. Once the cancel flag is set,
    /// nothing further may reach the sink and the loop must exit.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_discards_text_after_cancel() {
        let (text_tx, cancel, typed, batcher) = spawn_test_batcher();

        // A delta before cancel is batched and typed.
        text_tx.send("hello".to_string()).await.unwrap();
        // Paused clock: sleeping past the 150ms batch window deterministically
        // lets the batcher flush the batch to the sink.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(*typed.lock().unwrap(), vec!["hello".to_string()]);

        // Cancel, then simulate the backend flushing a trailing phrase.
        cancel.store(true, Ordering::SeqCst);
        text_tx
            .send(" flushed trailing phrase".to_string())
            .await
            .unwrap();

        // The sink never fires again and the loop exits, returning only the
        // text typed before cancel.
        let full_text = batcher.await.unwrap();
        assert_eq!(full_text, "hello");
        assert_eq!(*typed.lock().unwrap(), vec!["hello".to_string()]);

        // Exiting dropped text_rx, so backend sends now fail fast.
        assert!(text_tx.send("more".to_string()).await.is_err());
    }

    /// Cancel arriving while a batch is still being coalesced (inside the
    /// 150ms window) must drop that batch before it reaches the sink.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_drops_batch_cancelled_during_window() {
        let (text_tx, cancel, typed, batcher) = spawn_test_batcher();

        text_tx.send("hello".to_string()).await.unwrap();
        // Cancel mid-window, before the batch flushes at 150ms.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.store(true, Ordering::SeqCst);

        let full_text = batcher.await.unwrap();
        assert_eq!(full_text, "");
        assert!(typed.lock().unwrap().is_empty());
    }

    /// `[replacements]` reach the streaming path: the sink, and so the
    /// clipboard copy and history, get the replaced text.
    #[tokio::test]
    async fn typing_batcher_applies_replacements() {
        let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
        let table = [("package build".to_string(), "PKGBUILD".to_string())].into();
        let replacer = Replacer::new(&table).unwrap();
        let batcher = tokio::spawn(run_typing_batcher(
            text_rx,
            StreamText::Phrases,
            Arc::new(AtomicBool::new(false)),
            None,
            replacer,
            false,
            |text| async move { text },
        ));
        text_tx
            .send("edit the Package Build file".to_string())
            .await
            .unwrap();
        drop(text_tx);
        assert_eq!(batcher.await.unwrap(), "edit the PKGBUILD file");
    }

    /// Send `deltas` back to back (one batch window) to a `stream_text`
    /// batcher; return what reached the sink and the transcript. `name` is
    /// the table row, for the failure message.
    async fn type_in_one_batch(
        name: &str,
        stream_text: StreamText,
        deltas: &[&str],
    ) -> (Vec<String>, String) {
        let (text_tx, _cancel, typed, batcher) =
            spawn_test_batcher_with(stream_text, false, str::to_string);
        for delta in deltas {
            text_tx
                .send(delta.to_string())
                .await
                .unwrap_or_else(|e| panic!("{name}: send: {e}"));
        }
        drop(text_tx);
        let full_text = batcher
            .await
            .unwrap_or_else(|e| panic!("{name}: the batcher: {e}"));
        let typed = typed.lock().unwrap().clone();
        (typed, full_text)
    }

    /// Deltas within one batch window are typed as one batch. Phrase backends
    /// (Deepgram streaming, Groq, local whisper) send trimmed phrases: they
    /// get a space between them, but none before closing punctuation, and a
    /// space already at the boundary, on either side, is not doubled. OpenAI
    /// realtime append deltas split words and carry their own spaces, so
    /// fragments are glued as they come.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_spaces_phrases_within_a_batch() {
        let cases: [(&str, StreamText, &[&str], &str); 4] = [
            ("phrases", StreamText::Phrases, &["a", "b"], "a b"),
            (
                "closing punctuation",
                StreamText::Phrases,
                &["word", ", next", "."],
                "word, next.",
            ),
            (
                "space already at the boundary",
                StreamText::Phrases,
                &["one ", "two", " three"],
                "one two three",
            ),
            (
                "fragments glue",
                StreamText::Fragments,
                &["Deep", "gram", " is", " fast"],
                "Deepgram is fast",
            ),
        ];
        for (name, stream_text, deltas, want) in cases {
            let (typed, full_text) = type_in_one_batch(name, stream_text, deltas).await;
            assert_eq!(typed, [want], "{name}: what the sink typed");
            assert_eq!(full_text, want, "{name}: the transcript");
        }
    }

    /// Send each of `batches` in its own batch window to a `stream_text`
    /// batcher with `filler_filter`; return what reached the sink and the
    /// transcript. `name` is the table row, for the failure message.
    async fn type_in_batches(
        name: &str,
        stream_text: StreamText,
        filler_filter: Option<FillerFilter>,
        batches: &[&str],
    ) -> (Vec<String>, String) {
        let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
        let typed = Arc::new(StdMutex::new(Vec::<String>::new()));
        let sink_log = Arc::clone(&typed);
        let batcher = tokio::spawn(run_typing_batcher(
            text_rx,
            stream_text,
            Arc::new(AtomicBool::new(false)),
            filler_filter,
            None,
            false,
            move |text| {
                sink_log.lock().unwrap().push(text.clone());
                async move { text }
            },
        ));
        for batch in batches {
            text_tx
                .send(batch.to_string())
                .await
                .unwrap_or_else(|e| panic!("{name}: send: {e}"));
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        drop(text_tx);
        let full_text = batcher
            .await
            .unwrap_or_else(|e| panic!("{name}: the batcher: {e}"));
        let typed = typed.lock().unwrap().clone();
        (typed, full_text)
    }

    /// Fragments sent in separate batch windows get a space between batches
    /// only where the raw text had a word gap. A word whose append deltas land
    /// in two batches stays whole; a gap is kept, also when filler removal trimmed the
    /// whitespace off the batch. The first batch gets no space, nor does a
    /// batch that opens with closing punctuation, even where the raw text had
    /// a gap before it. `typed` is checked where the batches matter.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_spaces_fragment_batches_only_at_a_raw_gap() {
        // (name, filler removal on, batches, what the sink typed, transcript)
        type Row<'a> = (&'a str, bool, &'a [&'a str], Option<&'a [&'a str]>, &'a str);
        let cases: [Row; 7] = [
            (
                "word split across batches",
                false,
                &["Пон", "иет"],
                Some(&["Пон", "иет"]),
                "Пониет",
            ),
            (
                "word gap before, no filter",
                false,
                &["Hello", " there"],
                None,
                "Hello there",
            ),
            (
                "word gap after, no filter",
                false,
                &["Hello ", "there"],
                None,
                "Hello there",
            ),
            (
                "word gap before, filter",
                true,
                &["Hello", " there"],
                None,
                "Hello there",
            ),
            (
                "word gap after, filter",
                true,
                &["Hello ", "there"],
                None,
                "Hello there",
            ),
            (
                "punctuation batch",
                false,
                &["Hello", "."],
                Some(&["Hello", "."]),
                "Hello.",
            ),
            // The filter trims " Hello" to "Hello" and " um." to ".".
            (
                "filter trims the gap",
                true,
                &[" Hello", " um."],
                Some(&["Hello", "."]),
                "Hello.",
            ),
        ];
        for (name, filler, batches, want_typed, want_full) in cases {
            let filter = filler.then(FillerFilter::builtin);
            let (typed, full_text) =
                type_in_batches(name, StreamText::Fragments, filter, batches).await;
            if let Some(want_typed) = want_typed {
                assert_eq!(typed, want_typed, "{name}: what the sink typed");
            }
            assert_eq!(full_text, want_full, "{name}: the transcript");
        }
    }

    /// The real trigger: phrases that arrive while the sink is still typing
    /// (or waiting on a held modifier) queue up and come out as one batch.
    #[tokio::test(start_paused = true)]
    async fn typing_batcher_spaces_phrases_queued_while_the_sink_is_busy() {
        let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
        let release = Arc::new(tokio::sync::Notify::new());
        let typed = Arc::new(StdMutex::new(Vec::<String>::new()));

        let sink_release = Arc::clone(&release);
        let sink_log = Arc::clone(&typed);
        let batcher = tokio::spawn(run_typing_batcher(
            text_rx,
            StreamText::Phrases,
            Arc::new(AtomicBool::new(false)),
            None,
            None,
            false,
            move |text| {
                let release = Arc::clone(&sink_release);
                let sink_log = Arc::clone(&sink_log);
                async move {
                    let first = {
                        let mut log = sink_log.lock().unwrap();
                        log.push(text.clone());
                        log.len() == 1
                    };
                    // The first batch blocks the sink until released.
                    if first {
                        release.notified().await;
                    }
                    text
                }
            },
        ));

        text_tx.send("it".to_string()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(*typed.lock().unwrap(), ["it"], "the sink is now busy");

        text_tx
            .send("copies to clipboard.".to_string())
            .await
            .unwrap();
        text_tx.send("Okay.".to_string()).await.unwrap();
        release.notify_one();
        drop(text_tx);

        let full_text = batcher.await.unwrap();
        assert_eq!(
            *typed.lock().unwrap(),
            ["it", " copies to clipboard. Okay."]
        );
        assert_eq!(full_text, "it copies to clipboard. Okay.");
    }

    // ── BatchOptions / BatchOrigin decision logic ───────────────────────

    /// Pins the exact option set each production caller uses (dictation in
    /// `process_recording_batch`, the two command flows in `command_mode.rs`).
    /// A flipped flag here is a behavior change on a real path — in
    /// particular, recovery-save and filler removal are dictation-only.
    #[test]
    fn batch_options_canonical_sets() {
        let cases = [
            (
                "dictation",
                BatchOptions::dictation(),
                BatchOptions {
                    use_prompt: true,
                    save_recovery: true,
                    check_prompt_echo: true,
                    apply_filler: true,
                    apply_replacements: true,
                    speech_gate: true,
                    wait_out_rate_limits: true,
                    origin: BatchOrigin::Dictation,
                },
            ),
            (
                "command_mode",
                BatchOptions::command_mode(),
                BatchOptions {
                    use_prompt: false,
                    save_recovery: false,
                    check_prompt_echo: false,
                    apply_filler: false,
                    apply_replacements: false,
                    speech_gate: true,
                    wait_out_rate_limits: false,
                    origin: BatchOrigin::CommandMode,
                },
            ),
            (
                "recovery_retry",
                BatchOptions::recovery_retry(),
                BatchOptions {
                    use_prompt: true,
                    save_recovery: false,
                    check_prompt_echo: true,
                    apply_filler: true,
                    apply_replacements: true,
                    speech_gate: false,
                    wait_out_rate_limits: true,
                    origin: BatchOrigin::Dictation,
                },
            ),
            (
                "llm_command",
                BatchOptions::llm_command("proofread"),
                BatchOptions {
                    use_prompt: true,
                    save_recovery: false,
                    check_prompt_echo: true,
                    apply_filler: false,
                    apply_replacements: false,
                    speech_gate: true,
                    wait_out_rate_limits: false,
                    origin: BatchOrigin::LlmCommand { name: "proofread" },
                },
            ),
        ];
        for (name, actual, expected) in cases {
            assert_eq!(actual, expected, "option set for {name}");
        }
    }

    /// A synthetic voice at an RMS of `dbfs`: a 120 Hz pulse train through
    /// five formants of four vowels in turn, in 0.2 s syllables held at full
    /// level between ramps. earshot hears it under close's -65 dBFS floor:
    /// at -70 dBFS the gate calls it too quiet, its voiced frames at -68 dBFS
    /// (too quiet from -68 to -73 dBFS, never armed). Each syllable is voiced
    /// for 80% of it, rising and falling over 15% of that.
    fn quiet_voice(secs: usize, dbfs: f64) -> Vec<i16> {
        use std::f64::consts::PI;
        const SYLLABLE_SECS: f64 = 0.2;
        const RAMP: f64 = 0.15;
        let rate = f64::from(SAMPLE_RATE);
        let vowels = [
            [700.0, 1220.0, 2600.0, 3300.0, 3750.0],
            [300.0, 2300.0, 3000.0, 3500.0, 4200.0],
            [500.0, 1000.0, 2500.0, 3400.0, 3900.0],
            [400.0, 2000.0, 2600.0, 3300.0, 4000.0],
        ];
        let bandwidths = [80.0, 100.0, 150.0, 250.0, 300.0];
        let mut phase = 0.0;
        let mut state = [[0.0f64; 2]; 5];
        let voice: Vec<f64> = (0..secs * SAMPLE_RATE as usize)
            .map(|i| {
                let t = i as f64 / rate;
                let syllable = (t / SYLLABLE_SECS) as usize;
                let within = (t % SYLLABLE_SECS) / SYLLABLE_SECS / 0.8;
                let envelope = if within < 1.0 {
                    (PI / 2.0 * (within.min(1.0 - within) / RAMP).min(1.0)).sin()
                } else {
                    0.0
                };
                phase += (120.0 + 15.0 * (2.0 * PI * 0.7 * t).sin()) / rate;
                let mut y = if phase >= 1.0 {
                    phase -= 1.0;
                    envelope
                } else {
                    0.0
                };
                let vowel = vowels[syllable % vowels.len()];
                for ((past, f), bandwidth) in state.iter_mut().zip(vowel).zip(bandwidths) {
                    let r: f64 = (-PI * bandwidth / rate).exp();
                    let v = y + 2.0 * r * (2.0 * PI * f / rate).cos() * past[0] - r * r * past[1];
                    *past = [v, past[0]];
                    y = v;
                }
                y
            })
            .collect();
        let rms = (voice.iter().map(|x| x * x).sum::<f64>() / voice.len() as f64).sqrt();
        let gain = 10f64.powf(dbfs / 20.0) * f64::from(i16::MAX) / rms;
        voice
            .iter()
            .map(|x| (x * gain).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }

    #[tokio::test]
    async fn streaming_delivers_the_buffered_tail_once() {
        for (case, len) in [("quick stop", 1_600), ("past the cue window", 19_200)] {
            let samples: Vec<i16> = (0..len).collect();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            for chunk in samples.chunks(800) {
                assert!(tx.send(chunk.to_vec()).is_ok(), "{case}");
            }
            drop(tx);
            let mut cue = Some(feedback::StartCueFilter::new());
            let mut delivered = Vec::new();
            let mut saw_tail = false;
            while let Some(chunk) = next_dictation_chunk(&mut rx, &mut cue).await {
                // Auto-stop must still recognize the last buffered chunk.
                saw_tail |= cue
                    .as_ref()
                    .is_some_and(feedback::StartCueFilter::is_finished);
                delivered.extend(chunk);
            }
            assert!(saw_tail, "{case}");
            assert_eq!(delivered, samples, "{case}");
        }
    }

    enum TestStream {
        Drain,
        Refuse,
        Drafts,
        TwoPhrases,
    }

    #[async_trait::async_trait]
    impl TranscriptionBackend for TestStream {
        fn draft_stream(&self) -> Option<&dyn whisrs::transcription::DraftStream> {
            matches!(self, Self::Drafts).then_some(self)
        }

        async fn transcribe(&self, _audio: &[u8], _config: &TranscriptionConfig) -> Result<String> {
            unreachable!("a streaming session never sends a file")
        }

        fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
            false
        }

        fn stream_text(&self) -> StreamText {
            StreamText::Phrases
        }

        async fn transcribe_segments(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> Result<whisrs::transcription::Transcript> {
            unreachable!("a streaming session never sends a file")
        }

        fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
            None
        }

        async fn transcribe_stream(
            &self,
            mut audio_rx: tokio::sync::mpsc::Receiver<whisrs::audio::AudioChunk>,
            text_tx: tokio::sync::mpsc::Sender<String>,
            _config: &TranscriptionConfig,
        ) -> Result<()> {
            if matches!(self, Self::Refuse) {
                anyhow::bail!("connection refused");
            }
            if matches!(self, Self::TwoPhrases) {
                text_tx.send("one\ttwo\nthree".into()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                text_tx.send("four".into()).await.unwrap();
            }
            while audio_rx.recv().await.is_some() {}
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl whisrs::transcription::DraftStream for TestStream {
        async fn transcribe_drafts(
            &self,
            mut audio_rx: tokio::sync::mpsc::Receiver<whisrs::audio::AudioChunk>,
            events: tokio::sync::mpsc::Sender<StreamEvent>,
            _config: &TranscriptionConfig,
        ) -> Result<()> {
            use StreamEvent::{Draft, Final};
            for event in [
                Draft("Anna".into()),
                Draft("Han\0nah".into()),
                Final("um Hannah".into()),
                Draft("again".into()),
                Final("um".into()),
            ] {
                let _ = events.send(event).await;
            }
            while audio_rx.recv().await.is_some() {}
            let _ = events.send(Final("wins".into())).await;
            Ok(())
        }
    }

    /// What [`streaming_run`] saw.
    #[derive(Debug)]
    struct StreamingRun {
        /// The chunks sent before the session left Recording on its own, and
        /// the state it went to.
        stopped: Option<(usize, State)>,
        text: String,
        cancelled: bool,
        /// The pipeline released its cancel slot.
        released: bool,
        state: State,
        before_stop: Vec<String>,
        toasts: Vec<String>,
        history: Vec<String>,
    }

    /// A streaming dictation over `samples` in 50 ms chunks, paced in
    /// (paused) real time. Stop manually if still recording at the end.
    async fn streaming_run(
        samples: &[i16],
        configure: impl FnOnce(&mut StreamingPipelineParams),
    ) -> StreamingRun {
        crate::notify::take_sent_toasts();
        take_saved_history();
        let config: Config = toml::from_str("").unwrap();
        let daemon_state = Arc::new(tokio::sync::Mutex::new(DaemonState::new()));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut ds = daemon_state.lock().await;
            ds.state_machine.transition(Action::Toggle).unwrap();
            ds.streaming_cancel = Some(Arc::clone(&cancel_flag));
            ds.session_language = Some("en".into());
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut params = StreamingPipelineParams {
            audio_rx: rx,
            backend: Arc::new(TestStream::Drain),
            daemon_state: Arc::clone(&daemon_state),
            window_tracker: Arc::new(whisrs::window::NoopTracker),
            state_tx: StateBus::new(),
            cancel_flag: Arc::clone(&cancel_flag),
            drafts: None,
            config: build_transcription_config(&config, "en"),
            window_id: None,
            ratspace_target: None,
            language: "en".into(),
            notify: true,
            overlay_enabled: false,
            silence_timeout_ms: 2000,
            filler_enabled: false,
            filler_words: Vec::new(),
            replacements: Default::default(),
            audio_feedback: false,
            audio_feedback_volume: 0.5,
            backend_name: "test".into(),
            keys: KeystrokeSettings::from_config(&config.input),
            paste: false,
            clipboard_fallback: false,
            clipboard_only: true,
            terminal_classes: Vec::new(),
            history: true,
        };
        configure(&mut params);
        let pipeline = tokio::spawn(run_streaming_pipeline(params));
        let mut stopped = None;
        for (c, chunk) in samples.chunks(800).enumerate() {
            tx.send(chunk.to_vec()).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let state = daemon_state.lock().await.state_machine.state();
            if state != State::Recording {
                stopped = Some((c + 1, state));
                break;
            }
        }
        // Leave capture open without another chunk so a backend failure
        // has to surface independently of audio arriving or stopping.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before_stop = crate::notify::take_sent_toasts();
        if stopped.is_none() {
            let mut ds = daemon_state.lock().await;
            assert_eq!(ds.state_machine.state(), State::Recording);
            assert!(ds.streaming_cancel.is_some());
            ds.state_machine.transition(Action::Toggle).unwrap();
        }
        // The capture's channel closes, as a stopped capture's does.
        drop(tx);
        let text = pipeline.await.unwrap().unwrap();
        let ds = daemon_state.lock().await;
        StreamingRun {
            stopped,
            text,
            cancelled: cancel_flag.load(Ordering::SeqCst),
            released: ds.streaming_cancel.is_none(),
            state: ds.state_machine.state(),
            before_stop,
            toasts: crate::notify::take_sent_toasts(),
            history: take_saved_history(),
        }
    }

    /// A voice the level floor rejects all of (12 s of [`quiet_voice`] at
    /// -70 dBFS) never arms auto-stop, so the session records to the stop
    /// press; then the toast calls it too quiet with the voice's level, as
    /// the batch gate would. The stream's own levels say only "without
    /// speech", which a too-quiet voice outranks.
    #[tokio::test(start_paused = true)]
    async fn a_too_quiet_streaming_dictation_says_too_quiet() {
        let run = streaming_run(&quiet_voice(12, -70.0), |_| {}).await;
        assert_eq!(run.stopped, None, "{run:?}");
        assert!(!run.cancelled && run.released, "{run:?}");
        assert!(run.before_stop.is_empty(), "{run:?}");
        assert_eq!(
            run.toasts,
            ["Nothing typed: the audio was too quiet (speech at -68 dB)"]
        );
        assert!(run.history.is_empty());
        assert_eq!((run.state, run.text.as_str()), (State::Idle, ""));
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_paste_reports_backend_failure_once_before_stop() {
        let run = streaming_run(&[], |params| {
            params.backend = Arc::new(TestStream::Refuse);
            params.paste = true;
            params.clipboard_only = false;
            params.silence_timeout_ms = 0;
        })
        .await;
        assert_eq!(
            run.before_stop,
            ["Transcription error: Cannot reach API. Check your internet connection"],
            "{run:?}"
        );
        assert!(run.toasts.is_empty() && run.history.is_empty(), "{run:?}");
        assert!(!run.cancelled && run.released, "{run:?}");
        assert_eq!((run.state, run.text.as_str()), (State::Idle, ""));
    }

    #[tokio::test(start_paused = true)]
    async fn ratspace_paste_is_one_send_and_live_typing_stops_on_pane_loss() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (case, paste, attached, expected) in [
            ("paste at stop", true, true, Some("one two three four")),
            ("pane closed", false, true, Some("one two three")),
            ("session detached", false, false, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("api");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let run = streaming_run(&[], |params| {
                params.backend = Arc::new(TestStream::TwoPhrases);
                params.clipboard_only = false;
                params.paste = paste;
                params.ratspace_target = Some(crate::ratspace::test_pane(&path));
            });
            tokio::pin!(run);
            let mut sent = Vec::new();
            let result = loop {
                tokio::select! {
                    done = &mut run => break done,
                    peer = listener.accept() => {
                        let mut socket = BufReader::new(peer.unwrap().0);
                        let mut line = String::new();
                        socket.read_line(&mut line).await.unwrap();
                        let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                        assert_eq!(msg["params"]["id"], "pane-1", "{case}");
                        if msg["method"] == "workspace.snapshot" {
                            let reply = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{
                                "output":{"attached":attached},
                                "panes":[{"id":"pane-1","focused":false,"open":true,"component":null}],
                                "apps":[]
                            }});
                            socket.get_mut().write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                            continue;
                        }
                        assert_eq!(msg["method"], "pane.send", "{case}");
                        assert_eq!(msg["params"]["paste"], paste, "{case}");
                        sent.push(msg["params"]["text"].as_str().unwrap().to_owned());
                        if paste {
                            socket.get_mut().write_all(
                                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"id\":\"pane-1\",\"sent\":true}}\n"
                            ).await.unwrap();
                        }
                    }
                }
            };
            assert_eq!(sent, expected.as_slice(), "{case}");
            assert_eq!(result.history, ["one two three four"], "{case}");
            assert!(result.released && !result.cancelled, "{case}");
            if !paste {
                assert_eq!(result.toasts, [RATSPACE_DELIVERY_ERROR], "{case}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn drafts_are_replaced_and_only_commits_reach_history() {
        for (case, lost) in [("focused", false), ("lost field", true)] {
            let (engine, mut output) = crate::drafts::test_engine();
            let run = streaming_run(&[], |params| {
                params.backend = Arc::new(TestStream::Drafts);
                params.clipboard_only = false;
                params.drafts = engine.begin();
                params.filler_enabled = true;
                params.replacements.insert("Hannah".into(), "Hana".into());
                if lost {
                    engine.cancel();
                }
            })
            .await;
            drop(engine);
            let mut sent = Vec::new();
            while let Some(event) = output.recv().await {
                sent.push(event);
            }
            if lost {
                assert_eq!(sent, [(false, String::new())], "{case}");
                assert!(
                    run.history.is_empty() && run.text.is_empty(),
                    "{case}: {run:?}"
                );
                assert_eq!(run.before_stop.len(), 1, "{case}: {run:?}");
                assert!(run.toasts.is_empty(), "{case}: {run:?}");
            } else {
                assert_eq!(
                    sent,
                    [
                        (false, "Anna".into()),
                        (false, "Hannah".into()),
                        (true, "Hana".into()),
                        (false, " again".into()),
                        (false, String::new()),
                        (true, " wins".into()),
                        (false, String::new()),
                    ],
                    "{case}"
                );
                assert_eq!(run.history, ["Hana wins"], "{case}: {run:?}");
                assert_eq!(run.text, "Hana wins", "{case}");
            }
        }
    }

    /// The end of the levels line names the first and latest heard frames.
    #[test]
    fn heard_label_names_the_first_and_latest_heard_frames() {
        let frame = |start_sample| HeardFrame {
            start_sample,
            score: 0.31,
            dbfs: -48.6,
            soft: true,
        };
        assert_eq!(heard_label(None, None), "heard nothing");
        assert_eq!(
            heard_label(Some(frame(3328)), Some(frame(3328))),
            "heard at 0.21 s"
        );
        assert_eq!(
            heard_label(Some(frame(3328)), Some(frame(128_000))),
            "heard at 0.21 to 8.00 s"
        );
    }

    /// The skip toast names its reason with a level, on every origin, and
    /// silent audio asks about a muted mic after it.
    #[test]
    fn gate_skip_toast_names_a_level_per_reason_and_origin() {
        use audio_silence_gate::GateReason;
        let levels = Levels {
            speech_dbfs: Some(-68.0),
            noise_dbfs: Some(-48.0),
            snr_db: Some(-20.0),
            clipped_share: 0.0,
            dc_offset: 0.0,
            speech_share: 0.0,
            peak_dbfs: -82.0,
            duration_ms: 210,
        };
        let cases = [
            (
                GateReason::Silent,
                "silent (peak -82 dB)",
                ". Is the mic muted?",
            ),
            (GateReason::TooQuiet, "too quiet (speech at -68 dB)", ""),
            (
                GateReason::NoSpeech,
                "without speech (background at -48 dB)",
                "",
            ),
            (GateReason::TooShort, "too short (0.2 s)", ""),
        ];
        for (reason, label, hint) in cases {
            for (origin, expected) in [
                (
                    BatchOrigin::Dictation,
                    format!("Skipped: the audio was {label}{hint}"),
                ),
                (
                    BatchOrigin::CommandMode,
                    format!("Command mode: the audio was {label}{hint}"),
                ),
                (
                    BatchOrigin::LlmCommand { name: "proofread" },
                    format!("Skipped: the audio was {label}{hint}"),
                ),
                (
                    BatchOrigin::Agent { name: "jarvis" },
                    format!("Agent 'jarvis': the audio was {label}, nothing was sent{hint}"),
                ),
            ] {
                assert_eq!(
                    origin.gate_skip_toast(reason, &levels),
                    expected,
                    "{origin:?}"
                );
            }
        }
        // The examples the toasts were designed from.
        assert_eq!(
            BatchOrigin::Dictation.gate_skip_toast(GateReason::Silent, &levels),
            "Skipped: the audio was silent (peak -82 dB). Is the mic muted?"
        );
        assert_eq!(
            BatchOrigin::Agent { name: "jarvis" }.gate_skip_toast(GateReason::TooQuiet, &levels),
            "Agent 'jarvis': the audio was too quiet (speech at -68 dB), nothing was sent"
        );
        // A streaming dictation that typed nothing says the same.
        assert_eq!(
            nothing_typed_message(GateReason::NoSpeech, &levels),
            "Nothing typed: the audio was without speech (background at -48 dB)"
        );
        assert_eq!(
            nothing_typed_message(GateReason::Silent, &levels),
            "Nothing typed: the audio was silent (peak -82 dB). Is the mic muted?"
        );
        // With `vad` = rms a quiet room is silent too: no muted-mic hint.
        let quiet_room = Levels {
            peak_dbfs: -44.0,
            ..levels
        };
        assert_eq!(
            BatchOrigin::Dictation.gate_skip_toast(GateReason::Silent, &quiet_room),
            "Skipped: the audio was silent (peak -44 dB)"
        );
        assert_eq!(
            nothing_typed_message(GateReason::Silent, &quiet_room),
            "Nothing typed: the audio was silent (peak -44 dB)"
        );
    }

    /// Progress toast after the gate: dictation stays quiet; the command
    /// flows announce what they are doing, llm-commands by name.
    #[test]
    fn processing_message_per_origin() {
        let cases = [
            (BatchOrigin::Dictation, None),
            (
                BatchOrigin::CommandMode,
                Some("Processing command...".to_string()),
            ),
            (
                BatchOrigin::LlmCommand { name: "proofread" },
                Some("Processing 'proofread'...".to_string()),
            ),
        ];
        for (origin, expected) in cases {
            assert_eq!(origin.processing_message(), expected, "{origin:?}");
        }
    }

    /// Empty-transcript wording: dictation only logs; command mode blames the
    /// instruction, llm-commands the speech.
    #[test]
    fn empty_result_message_per_origin() {
        let cases = [
            (BatchOrigin::Dictation, None),
            (
                BatchOrigin::CommandMode,
                Some("Could not understand instruction — try again"),
            ),
            (
                BatchOrigin::LlmCommand { name: "proofread" },
                Some("Could not understand speech — try again"),
            ),
        ];
        for (origin, expected) in cases {
            assert_eq!(origin.empty_result_message(), expected, "{origin:?}");
        }
    }

    /// The prompt-echo guard needs all three conditions to fire: the calling
    /// path enables the check, the backend actually transmits the prompt, and
    /// a prompt exists.
    ///
    /// The llm-command path (whose transcript is LLM input) checks, while
    /// command mode (which sends no prompt) never does. The backend gate is
    /// there because `config.prompt` is built for every backend, but Deepgram
    /// and `openai-compatible-realtime` never put it on the wire, so without
    /// that condition genuine speech resembling the user's own
    /// `[general] vocabulary` would be discarded as an echo of something the model
    /// never saw. `openai-realtime` joins them on gpt-realtime-whisper, the
    /// one model that takes no prompt, which is why the flag is read per
    /// request rather than per backend.
    #[test]
    fn prompt_echo_guard_conditions() {
        let prompt = "Embedded Linux dictation about Hyprland and whisrs";
        // Contained verbatim in the prompt → `is_prompt_echo` fires.
        let echoed = "Embedded Linux dictation";
        // Unrelated short utterance → never an echo.
        let genuine = "hello world";

        let cases = [
            (
                "dictation: echo with prompt drops",
                BatchOptions::dictation(),
                true,
                Some(prompt),
                echoed,
                true,
            ),
            (
                "dictation: no prompt sent, nothing to echo",
                BatchOptions::dictation(),
                true,
                None,
                echoed,
                false,
            ),
            (
                "dictation: genuine speech passes",
                BatchOptions::dictation(),
                true,
                Some(prompt),
                genuine,
                false,
            ),
            (
                "dictation: promptless backend, vocabulary-shaped speech passes",
                BatchOptions::dictation(),
                false,
                Some(prompt),
                echoed,
                false,
            ),
            (
                "llm_command: echo with prompt drops",
                BatchOptions::llm_command("proofread"),
                true,
                Some(prompt),
                echoed,
                true,
            ),
            (
                "llm_command: promptless backend, echo-shaped text passes",
                BatchOptions::llm_command("proofread"),
                false,
                Some(prompt),
                echoed,
                false,
            ),
            (
                "command_mode: check disabled, echo-shaped text passes",
                BatchOptions::command_mode(),
                true,
                Some(prompt),
                echoed,
                false,
            ),
        ];
        for (name, opts, backend_sends_prompt, prompt, text, expect_drop) in cases {
            assert_eq!(
                opts.should_drop_as_echo(backend_sends_prompt, prompt, text),
                expect_drop,
                "{name}"
            );
        }
    }

    // ── The backend prompt gate is wired into the batch path ────────────
    //
    // `should_drop_as_echo` is covered above and the per-backend answers are
    // covered next to each backend, but neither proves `transcribe_batch_audio`
    // ever *asks* the backend: with `true` hardcoded at that call site every
    // one of those tests stays green. The table below drives the real
    // function and flips nothing but `sends_prompt()`.

    /// A backend that returns a fixed transcript and answers `sends_prompt()`
    /// however the test asks it to. Nothing else about the batch path cares.
    pub(crate) struct StubBackend {
        pub(crate) text: &'static str,
        pub(crate) sends_prompt: bool,
        /// The answer to the first call instead of `text`, when set.
        pub(crate) fails_first: StdMutex<Option<anyhow::Error>>,
    }

    #[async_trait::async_trait]
    impl TranscriptionBackend for StubBackend {
        async fn transcribe(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<String> {
            if let Some(err) = self.fails_first.lock().unwrap().take() {
                return Err(err);
            }
            Ok(self.text.to_string())
        }

        fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
            self.sends_prompt
        }

        fn stream_text(&self) -> StreamText {
            StreamText::Phrases
        }

        // The batch path never asks for segments; recordings have their own
        // fakes in `whisrs::recording::process`.
        async fn transcribe_segments(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<whisrs::transcription::Transcript> {
            unreachable!("the dictation batch path does not request segments")
        }

        fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
            None
        }
    }

    /// A backend that always fails, like an unreachable API.
    pub(crate) struct FailingBackend;

    #[async_trait::async_trait]
    impl TranscriptionBackend for FailingBackend {
        async fn transcribe(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<String> {
            anyhow::bail!("error sending request: connection refused")
        }

        fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
            false
        }

        fn stream_text(&self) -> StreamText {
            StreamText::Phrases
        }

        async fn transcribe_segments(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<whisrs::transcription::Transcript> {
            unreachable!("the dictation batch path does not request segments")
        }

        fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
            None
        }
    }

    /// Terms a user would put in `[general] vocabulary`. They are what
    /// `batch_transcription_config` turns into the prompt.
    const WIRING_VOCABULARY: [&str; 4] = ["Hyprland", "whisrs", "Wayland", "systemd"];

    /// Genuine speech that normalizes to a substring of the prompt built from
    /// `WIRING_VOCABULARY`, so `is_prompt_echo` flags it. Someone dictating a
    /// run of their own vocabulary terms produces exactly this shape.
    const VOCABULARY_SHAPED_SPEECH: &str = "Hyprland, whisrs, Wayland";

    /// `notify: false` keeps `send_notification` (which spawns a D-Bus thread)
    /// out of the picture on both branches. `[audio] vad = "rms"`: the test
    /// audio is a square wave, loud but no voice, which earshot would gate.
    pub(crate) fn context_with_backend(
        backend: impl TranscriptionBackend + 'static,
    ) -> DaemonContext {
        let mut config = config_with_vocabulary(&WIRING_VOCABULARY);
        config.audio.vad = "rms".to_string();
        DaemonContext {
            config,
            window_tracker: Arc::new(whisrs::window::NoopTracker),
            transcription_backend: Arc::new(backend),
            notify: false,
            state_tx: StateBus::new(),
            overlay_level_tx: None,
            overlay_enabled: false,
            #[cfg(feature = "recording")]
            recording: crate::recording::RecordingRuntime::new().0,
            agents: crate::agent::AgentRuntime::disabled(),
            agent_board: tokio::sync::watch::channel(Vec::new()).0,
            agent_overlay_shown: AtomicBool::new(false),
            started_at: 0,
            profile: crate::profile::ProfileRuntime::inert(),
        }
    }

    /// Half a second of alternating full-ish amplitude: past `AUDIO_GATE_MIN_MS`
    /// and far above `SILENCE_RMS_THRESHOLD`, so the upstream gate lets the
    /// buffer reach the backend instead of short-circuiting to `Ok("")`.
    pub(crate) fn audio_that_passes_the_gate() -> Vec<i16> {
        (0..SAMPLE_RATE as usize / 2)
            .map(|i| if i % 2 == 0 { 8_000 } else { -8_000 })
            .collect()
    }

    /// A dictation waits out a rate limit, or meets a broken connection, and
    /// sends the same audio again; any other error, or a rate limit asking to
    /// wait past the budget, ends it at once with the audio saved. The stub
    /// answers once its one failure is spent, so a transcript means a second
    /// call and an error means one.
    #[tokio::test(start_paused = true)]
    async fn dictation_sends_again_after_a_rate_limit_or_a_broken_connection() {
        let failure = |status, retry_after| -> anyhow::Error {
            whisrs::transcription::RetryableHttpError {
                status,
                retry_after: Some(Duration::from_secs(retry_after)),
                message: format!("API error ({status})"),
            }
            .into()
        };
        let refused = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            anyhow::Error::from(reqwest::Client::new().get(url).send().await.unwrap_err())
        };
        for (name, first, want) in [
            ("a rate limit", failure(429, 0), Ok("sent again")),
            ("a broken connection", refused, Ok("sent again")),
            ("a server error", failure(502, 0), Err("API error (502)")),
            (
                "a rate limit past the budget",
                failure(429, 61),
                Err(
                    "rate limited (HTTP 429); the server asked to wait 61 s, more than the \
                     60 s budget: API error (429)",
                ),
            ),
        ] {
            let context = context_with_backend(StubBackend {
                text: "sent again",
                sends_prompt: false,
                fails_first: StdMutex::new(Some(first)),
            });
            take_saved_recoveries();
            let audio = audio_that_passes_the_gate();
            let got =
                transcribe_batch_audio(&audio, &context, "en", &BatchOptions::dictation()).await;
            assert_eq!(
                got.as_deref().map_err(|e| e.to_string()),
                want.map_err(String::from),
                "{name}"
            );
            let saved = usize::from(want.is_err());
            assert_eq!(take_saved_recoveries().len(), saved, "{name}: saved");
        }
    }

    /// Audio the speech gate rejects (silence) never reaches the backend
    /// from a dictation, but does from a recovery retry: that audio passed
    /// the gate before it was saved, and its file goes only once the backend
    /// answered.
    #[tokio::test]
    async fn a_recovery_retry_skips_the_speech_gate() {
        let context = context_with_backend(StubBackend {
            text: "the backend heard it",
            sends_prompt: false,
            fails_first: Default::default(),
        });
        let silence = vec![0i16; SAMPLE_RATE as usize];

        let gated = transcribe_batch_audio(&silence, &context, "en", &BatchOptions::dictation())
            .await
            .unwrap();
        assert_eq!(gated, "");

        let sent =
            transcribe_batch_audio(&silence, &context, "en", &BatchOptions::recovery_retry())
                .await
                .unwrap();
        assert_eq!(sent, "the backend heard it");
    }

    /// A dictation the backend failed is saved for `whisrs
    /// transcribe-recovery`; a retry of saved audio that fails again is not
    /// saved a second time.
    #[tokio::test]
    async fn only_dictation_saves_failed_audio_for_recovery() {
        let context = context_with_backend(FailingBackend);
        let audio = audio_that_passes_the_gate();
        take_saved_recoveries();

        let failed =
            transcribe_batch_audio(&audio, &context, "en", &BatchOptions::dictation()).await;
        assert!(failed.is_err());
        assert_eq!(take_saved_recoveries(), [audio.len()]);

        let failed =
            transcribe_batch_audio(&audio, &context, "en", &BatchOptions::recovery_retry()).await;
        assert!(failed.is_err());
        assert!(take_saved_recoveries().is_empty());
    }

    /// Echo-shaped text is dropped only from a backend that sent the prompt.
    /// Same audio, same transcript, same options: only the backend's answer
    /// changes, which pins the flag as the thing being consulted.
    #[tokio::test]
    async fn batch_path_drops_echo_shaped_text_only_from_a_prompting_backend() {
        for (name, sends_prompt, want, why) in [
            (
                "promptless backend keeps it",
                false,
                VOCABULARY_SHAPED_SPEECH,
                "the backend never sent the prompt, so this cannot be an echo of it: does \
                 `transcribe_batch_audio` still pass `sends_prompt()` to `should_drop_as_echo`?",
            ),
            (
                "prompting backend drops it",
                true,
                "",
                "a backend that does send the prompt must still have echoes filtered",
            ),
        ] {
            let context = context_with_backend(StubBackend {
                text: VOCABULARY_SHAPED_SPEECH,
                sends_prompt,
                fails_first: Default::default(),
            });

            let text = transcribe_batch_audio(
                &audio_that_passes_the_gate(),
                &context,
                "en",
                &BatchOptions::dictation(),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: the stub backend never fails: {e}"));

            assert_eq!(text, want, "{name}: {why}");
        }
        // The drop's toast is a const, out of reach of the recording module's
        // scan of `send_notification(` calls.
        assert!(
            !PROMPT_ECHO_SKIP_TOAST.to_lowercase().contains("recording"),
            "the echo toast says recording"
        );
    }

    /// The gate runs `[audio] vad`: hiss at -40 dBFS reaches the backend
    /// with the RMS test and is skipped as "without speech" with earshot.
    #[tokio::test]
    async fn batch_gate_runs_the_configured_vad() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let hiss: Vec<i16> = (0..2 * SAMPLE_RATE as usize)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 1141) as i16 - 570
            })
            .collect();
        let mut context = context_with_backend(StubBackend {
            text: "heard",
            sends_prompt: false,
            fails_first: Default::default(),
        });
        let opts = BatchOptions::dictation();
        let sent = transcribe_batch_audio(&hiss, &context, "en", &opts).await;
        assert_eq!(sent.unwrap(), "heard");
        context.config.audio.vad = "earshot".to_string();
        let gated = transcribe_batch_audio(&hiss, &context, "en", &opts).await;
        assert_eq!(gated.unwrap(), "", "earshot heard speech in hiss");
        let gate = speech_gate(
            &hiss,
            SAMPLE_RATE,
            AUDIO_GATE_MIN_MS,
            &VadConfig::close(context.config.audio.vad()),
        );
        assert_eq!(gate.reason, Some(audio_silence_gate::GateReason::NoSpeech));
    }

    /// Filler removal and `[replacements]` are wired into the batch path,
    /// not just the streaming batcher, keep the breaks of a transcript in
    /// paragraphs (and only those), and stay off for command mode, whose
    /// transcript is an instruction for the LLM rather than text to type.
    /// The built-in English fillers stay off in German, where "um" is a word.
    #[tokio::test]
    async fn batch_path_cleans_dictation_only_and_keeps_its_line_breaks() {
        const TWO: &str = "Um, edit the package build file.\n\nThen push it.";
        for (spoken, language, paragraphs, want) in [
            (
                "edit the package build file",
                "en",
                false,
                "edit the PKGBUILD file",
            ),
            (TWO, "en", true, "edit the PKGBUILD file.\n\nThen push it."),
            (TWO, "en", false, "edit the PKGBUILD file. Then push it."),
            (
                "Wir treffen uns um 8 Uhr",
                "de",
                false,
                "Wir treffen uns um 8 Uhr",
            ),
        ] {
            let mut context = context_with_backend(StubBackend {
                text: spoken,
                sends_prompt: false,
                fails_first: Default::default(),
            });
            context.config.general.remove_filler_words = true;
            context.config.general.backend = "deepgram".to_string();
            context.config.deepgram = Some(whisrs::config::DeepgramConfig {
                paragraphs,
                ..Default::default()
            });
            context
                .config
                .replacements
                .insert("package build".to_string(), "PKGBUILD".to_string());

            let dictated = transcribe_batch_audio(
                &audio_that_passes_the_gate(),
                &context,
                language,
                &BatchOptions::dictation(),
            )
            .await
            .expect("the stub backend never fails");
            assert_eq!(dictated, want, "{language}: {spoken:?}");

            let instruction = transcribe_batch_audio(
                &audio_that_passes_the_gate(),
                &context,
                language,
                &BatchOptions::command_mode(),
            )
            .await
            .expect("the stub backend never fails");
            assert_eq!(instruction, spoken, "{language}: {spoken:?}");
        }
    }

    // ── Toggle-path LLM post-processing ─────────────────────────────────

    /// The instruction the toggle path sends. The flag is opt-in: an
    /// untouched config never post-processes, whatever the (defaulted)
    /// instruction says. Flag on: the trimmed instruction; with the key
    /// omitted, the built-in cleanup instruction, so the flag alone is a
    /// working configuration; a blank instruction disables post-processing
    /// rather than sending an empty instruction to the LLM.
    #[test]
    fn llm_post_process_instruction_per_config() {
        type Check = fn(Option<&str>) -> bool;
        let cases: [(&str, &str, Check); 4] = [
            ("off by default", "", |i| i.is_none()),
            (
                "trimmed",
                "llm_post_process = true\nllm_instruction = \"  Translate to German.  \"",
                |i| i == Some("Translate to German."),
            ),
            (
                "key omitted: the built-in instruction",
                "llm_post_process = true",
                |i| i.is_some_and(|i| i.contains("Return only the corrected text")),
            ),
            (
                "blank instruction skips",
                "llm_post_process = true\nllm_instruction = \"   \"",
                |i| i.is_none(),
            ),
        ];
        for (name, general_extra, check) in cases {
            // `[general] backend` is set so only the keys under test are spelled out.
            let config: Config =
                toml::from_str(&format!("[general]\nbackend = \"groq\"\n{general_extra}\n"))
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
            let instruction = llm_post_process_instruction(&config);
            assert!(check(instruction), "{name}: got {instruction:?}");
        }
    }

    /// The failure contract: only a non-blank completion may replace the
    /// transcript. Errors, timeouts (both `None`) and blank completions all
    /// keep the user's words — the toggle path never loses a dictation to a
    /// post-processing problem.
    ///
    /// The `post_processed` flag tracks the same split, because it is what
    /// `whisrs log` is tagged from: a fallback holds the raw transcript, so it
    /// must not be labelled as the LLM's work.
    #[test]
    fn post_processed_or_raw_falls_back_to_the_transcript() {
        let raw = || "hello world".to_string();
        let cases = [
            (
                "rewrite wins",
                Some("Hello, world.".to_string()),
                "Hello, world.",
                true,
            ),
            ("llm error or timeout", None, "hello world", false),
            (
                "empty completion",
                Some(String::new()),
                "hello world",
                false,
            ),
            (
                "whitespace-only completion",
                Some("  \n ".to_string()),
                "hello world",
                false,
            ),
            (
                "trailing newline is trimmed, it would submit the line in a terminal",
                Some("Hello, world.\n".to_string()),
                "Hello, world.",
                true,
            ),
            (
                "surrounding whitespace is trimmed",
                Some("\n  Hello, world.  \n\n".to_string()),
                "Hello, world.",
                true,
            ),
            (
                "a wrapping fence is stripped, as on the llm-command path",
                Some("```text\nHello, world.\n```".to_string()),
                "Hello, world.",
                true,
            ),
            (
                "CRLF is normalized so no bare CR is typed as Return",
                Some("Hello,\r\nworld.".to_string()),
                "Hello,\nworld.",
                true,
            ),
        ];
        for (name, rewritten, expected, post_processed) in cases {
            let outcome = post_processed_or_raw(raw(), rewritten);
            assert_eq!(outcome.text, expected, "{name}");
            assert_eq!(
                outcome.post_processed, post_processed,
                "{name}: post_processed must be true only when the LLM produced the text \
                 that was typed"
            );
        }
    }

    /// A post-processed dictation is tagged `<backend>+llm`, so `whisrs log`
    /// shows which entries hold the LLM's words rather than the microphone's.
    /// One that was not keeps the bare backend name, byte for byte: anything
    /// else would shift the meaning of every existing history entry. The
    /// backend in front and the marker behind keep the tag apart from the
    /// llm-command path's `llm:<name>` entries (`command_mode.rs`), even for a
    /// command named after a backend.
    #[test]
    fn history_backend_tag_marks_only_post_processed_dictation() {
        for (backend, post_processed, want) in [
            ("groq", false, "groq"),
            ("deepgram", false, "deepgram"),
            ("openai", false, "openai"),
            ("local-whisper", false, "local-whisper"),
            ("asr-sidecar", false, "asr-sidecar"),
            ("openai-realtime", false, "openai-realtime"),
            ("groq", true, "groq+llm"),
            ("deepgram", true, "deepgram+llm"),
        ] {
            assert_eq!(
                history_backend_tag(backend, post_processed),
                want,
                "{backend}, post_processed {post_processed}"
            );
        }
    }

    /// A clipboard that records every `set_text`, so the tests below can
    /// assert the copy policy byte for byte, including that nothing is ever
    /// written. Copy-only and fallback copies never read the clipboard.
    #[derive(Default)]
    struct ClipboardLog {
        writes: StdMutex<Vec<String>>,
    }

    impl ClipboardLog {
        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }
    }

    impl ClipboardBackend for ClipboardLog {
        fn get_text(&self) -> anyhow::Result<String> {
            panic!("the streaming path read the clipboard")
        }

        fn set_text(&self, text: &str) -> anyhow::Result<()> {
            self.writes.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn get_primary_selection(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// The streaming stop path copies the final transcript, exactly once and
    /// never a partial delta, only when a clipboard mode asks for it:
    /// `[input] clipboard_fallback`, or `clipboard_only` on its own, where the
    /// copy is the dictation's entire output. Nothing on `whisrs cancel` (the
    /// batch path produces nothing on cancel either), nothing for an empty
    /// transcript (silence, an accidental tap) over what the user had copied,
    /// and nothing with both modes off: typing already delivered the text.
    #[tokio::test]
    async fn streaming_clipboard_gets_the_final_transcript_only_when_asked() {
        // (name, text, clipboard_fallback, clipboard_only, cancelled, writes)
        type Row<'a> = (&'a str, &'a str, bool, bool, bool, &'a [&'a str]);
        let cases: [Row; 5] = [
            (
                "fallback on: one copy",
                "hello world",
                true,
                false,
                false,
                &["hello world"],
            ),
            (
                "clipboard_only alone",
                "hello world",
                false,
                true,
                false,
                &["hello world"],
            ),
            (
                "cancel copies nothing",
                "hello world",
                true,
                false,
                true,
                &[],
            ),
            ("empty transcript", "", true, false, false, &[]),
            ("neither mode", "hello world", false, false, false, &[]),
        ];
        for (name, text, clipboard_fallback, clipboard_only, cancelled, want_writes) in cases {
            let clipboard = Arc::new(ClipboardLog::default());

            write_streaming_clipboard(
                text,
                clipboard_fallback,
                clipboard_only,
                cancelled,
                clipboard.clone(),
            )
            .await;

            assert_eq!(clipboard.writes(), want_writes, "{name}");
        }
    }
}
