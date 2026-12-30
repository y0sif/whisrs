use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use whisrs::audio::capture::AudioCaptureHandle;
use whisrs::audio::feedback;
use whisrs::state::Action;
use whisrs::{validate_language_override, HoldAction, Response, State};

use crate::context::{DaemonContext, DaemonState};
use crate::injection::KeystrokeSettings;
use crate::notify::{send_notification, truncate_preview};
use crate::pipeline::{
    build_transcription_config, format_no_microphone_error, history_backend_tag,
    process_recording_batch, run_streaming_pipeline, save_history_entry, DictationOutcome,
    StreamingPipelineParams,
};
#[cfg(feature = "recording")]
use crate::recording::{refuse_while_recording, DictationStart};

pub(crate) async fn handle_toggle(
    daemon_state: Arc<Mutex<DaemonState>>,
    context: Arc<DaemonContext>,
    language: Option<String>,
) -> Response {
    toggle(daemon_state, context, language, None).await
}

/// Where a `hold` came from. The wire command is the same either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HoldOrigin {
    /// whisrsd's own `[hotkeys] hold` listener, which always sends the
    /// release of the key that started it.
    Key,
    /// `whisrs hold` over the socket, such as a compositor's press and
    /// release binds, whose release can be missed.
    Ipc,
}

/// `hold`: push-to-talk. `start` starts a dictation from idle only and
/// claims it; `stop` and `cancel` end only the dictation the hold claimed,
/// so a release never starts a recording, and never ends one a toggle,
/// command mode or an agent began. `origin` decides only whether a pause
/// stops it ([`silence_timeout_for`]).
pub(crate) async fn handle_hold(
    daemon_state: Arc<Mutex<DaemonState>>,
    context: Arc<DaemonContext>,
    action: HoldAction,
    origin: HoldOrigin,
) -> Response {
    if action != HoldAction::Cancel {
        return toggle(daemon_state, context, None, Some((action, origin))).await;
    }
    let mut ds = daemon_state.lock().await;
    if !take_hold_claim(&mut ds) {
        debug!("hold: cancel ignored, no dictation of its own is recording");
        return Response::Ok {
            state: ds.state_machine.state(),
        };
    }
    cancel(&mut ds, &context)
}

/// Whether the dictation recording now is the one the hold claimed. The
/// claim ends either way.
fn take_hold_claim(ds: &mut DaemonState) -> bool {
    let claim = ds.hold_session.take();
    ds.state_machine.state() == State::Recording
        && claim.is_some()
        && claim == ds.recording_started_at
}

/// The streaming auto-stop of a dictation that `hold` starts (`None`: a
/// toggle). The hold key's dictation ends on the key's release, not on a
/// pause. Every other start keeps `configured`
/// (`[general] silence_timeout_ms`): a `whisrs hold start` may never get its
/// `stop`, so a pause ends it as it ends a toggle.
fn silence_timeout_for(hold: Option<(HoldAction, HoldOrigin)>, configured: u64) -> u64 {
    match hold {
        Some((HoldAction::Start, HoldOrigin::Key)) => 0,
        _ => configured,
    }
}

/// A toggle, or a hold's `start` or `stop`. The hold is checked and claimed
/// under the same lock as the transition, so nothing that starts or stops
/// a dictation in between is taken for the hold's.
async fn toggle(
    daemon_state: Arc<Mutex<DaemonState>>,
    context: Arc<DaemonContext>,
    language: Option<String>,
    hold_from: Option<(HoldAction, HoldOrigin)>,
) -> Response {
    let hold = hold_from.map(|(action, _)| action);
    let mut ds = daemon_state.lock().await;
    if hold == Some(HoldAction::Stop) && !take_hold_claim(&mut ds) {
        debug!("hold: stop ignored, no dictation of its own is recording");
        return Response::Ok {
            state: ds.state_machine.state(),
        };
    }
    // An agent reply playing does not block dictation: it is stopped and
    // the toggle goes ahead (a selection read-aloud still refuses it).
    crate::speak::stop_agent_playback(&mut ds, &context, "toggle");
    let current_state = ds.state_machine.state();
    // A hold starts from idle only, checked after an agent reply was
    // stopped (as for a toggle). A refused start leaves the claim alone: it
    // may be the hold recording now, whose release must still stop it.
    if hold == Some(HoldAction::Start) && current_state != State::Idle {
        info!("hold: not started, the daemon is {current_state:?}");
        return Response::Error {
            message: format!("hold: dictation not started, the daemon is {current_state:?}"),
        };
    }

    match current_state {
        State::Idle => {
            // Refused first while a recording is in progress: no capture, no state
            // change, no start cue. The stop arm below is never refused. A
            // build without the recording feature has no recordings to wait for.
            #[cfg(feature = "recording")]
            if let Some(refused) = refuse_while_recording(&context, DictationStart::Dictation) {
                return refused;
            }

            // Fail fast on a bad `-l` override before any capture or state
            // transition — otherwise the user records a whole session and
            // only finds out when the backend rejects the language.
            let language = match validate_toggle_language(language) {
                Ok(lang) => lang,
                Err(message) => return Response::Error { message },
            };

            // Resolve the session language once: per-toggle override, else
            // config default. Persisted in `DaemonState` below so the
            // stop-toggle can apply it to the batch path and history too.
            let session_language = resolve_language(language, &context.config.general.language);

            // Bind to the current field before opening the microphone. If
            // it loses focus we must never refocus or type into a new field.
            let drafts = ds.drafts.as_ref().and_then(crate::drafts::Engine::begin);

            // Capture the destination before recording. A Ratspace session
            // with no verified target must never fall back to global typing.
            let needs_target = drafts.is_none() && !context.config.input.clipboard_only;
            let mut ratspace_target = if needs_target {
                match crate::ratspace::capture().await {
                    Ok(target) => target,
                    Err(e) => {
                        warn!("failed to capture Ratspace target: {e:#}");
                        let message =
                            "Cannot start dictation. Check the focused Ratspace pane or app.";
                        if context.notify_error() {
                            send_notification("whisrs", message);
                        }
                        return Response::Error {
                            message: message.into(),
                        };
                    }
                }
            } else {
                None
            };
            let window_id = if needs_target && ratspace_target.is_none() {
                context
                    .window_tracker
                    .get_focused_window()
                    .inspect(|id| info!("captured source window: {id}"))
                    .inspect_err(|e| warn!("failed to capture focused window: {e}"))
                    .ok()
            } else {
                None
            };

            // Start recording.
            let mut capture = match AudioCaptureHandle::start_with_level_tx(
                &context.config.audio.device,
                context.overlay_level_tx.clone(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("{e}");
                    let friendly = if msg.contains("no default audio input device") {
                        format_no_microphone_error(&context.config.audio.device)
                    } else {
                        format!("Failed to start audio capture: {e}")
                    };
                    error!("{friendly}");
                    return Response::Error { message: friendly };
                }
            };

            // For streaming backends: start the streaming pipeline immediately.
            if context.transcription_backend.supports_streaming() {
                let audio_rx = match capture.take_receiver() {
                    Some(rx) => rx,
                    None => {
                        return Response::Error {
                            message: "failed to get audio receiver".to_string(),
                        }
                    }
                };

                let config = build_transcription_config(&context.config, &session_language);

                // Per-recording cancel flag: lets `handle_cancel` stop the
                // typing loop, which keeps running detached when the outer
                // pipeline future is aborted.
                let cancel_flag = Arc::new(AtomicBool::new(false));

                // Spawn a task to:
                // 1. Run auto-stop detection + forward audio to transcription
                // 2. Run transcription backend
                // 3. Deliver text live or once at stop
                let params = StreamingPipelineParams {
                    audio_rx,
                    backend: Arc::clone(&context.transcription_backend),
                    daemon_state: Arc::clone(&daemon_state),
                    window_tracker: Arc::clone(&context.window_tracker),
                    state_tx: context.state_tx.clone(),
                    cancel_flag: Arc::clone(&cancel_flag),
                    drafts,
                    config,
                    window_id: window_id.clone(),
                    ratspace_target: ratspace_target.take(),
                    language: session_language.clone(),
                    notify: context.notify,
                    overlay_enabled: context.overlay_enabled,
                    silence_timeout_ms: silence_timeout_for(
                        hold_from,
                        context.config.general.silence_timeout_ms,
                    ),
                    filler_enabled: context.config.general.remove_filler_words,
                    filler_words: context.config.general.filler_words.clone(),
                    replacements: context.config.replacements.clone(),
                    audio_feedback: context.config.general.audio_feedback,
                    audio_feedback_volume: context.config.general.audio_feedback_volume,
                    backend_name: context.config.general.backend.clone(),
                    keys: KeystrokeSettings::from_config(&context.config.input),
                    paste: context.config.input.paste,
                    clipboard_fallback: context.config.input.clipboard_fallback,
                    clipboard_only: context.config.input.clipboard_only,
                    terminal_classes: context.config.input.terminal_classes.clone(),
                    history: context.config.general.history,
                };

                let task = tokio::spawn(run_streaming_pipeline(params));

                ds.streaming_task = Some(task);
                ds.streaming_cancel = Some(cancel_flag);

                // Focus the window now (so text goes to the right place from the start).
                if let Some(wid) = &window_id {
                    if let Err(e) = context.window_tracker.focus_window(wid) {
                        warn!("failed to pre-focus window: {e}");
                    }
                }
            }

            ds.audio_capture = Some(capture);
            ds.recording_window_id = window_id;
            ds.ratspace_target = ratspace_target;
            ds.recording_started_at = Some(std::time::Instant::now());
            ds.session_language = Some(session_language);

            match ds.state_machine.transition(Action::Toggle) {
                Ok(new_state) => {
                    info!("started recording");
                    if hold == Some(HoldAction::Start) {
                        ds.hold_session = ds.recording_started_at;
                    }
                    // Broadcast recording state for tray.
                    context.state_tx.publish(&ds);
                    if context.config.general.audio_feedback {
                        feedback::play_start(context.config.general.audio_feedback_volume);
                    }
                    if context.notify_state() {
                        send_notification("whisrs", "Dictating...");
                    }
                    Response::Ok { state: new_state }
                }
                Err(e) => {
                    ds.audio_capture = None;
                    ds.recording_window_id = None;
                    ds.ratspace_target = None;
                    ds.streaming_task = None;
                    ds.streaming_cancel = None;
                    ds.session_language = None;
                    Response::Error {
                        message: e.to_string(),
                    }
                }
            }
        }
        State::Recording => {
            // Stop recording.
            match ds.state_machine.transition(Action::Toggle) {
                Ok(_) => {
                    info!("stopped recording, transitioning to transcribing");
                    // A plain toggle-stop on a command-mode / llm-command
                    // recording takes the session over as plain dictation: the
                    // audio is transcribed below, and the command context is
                    // discarded here, under the lock this arm already holds.
                    // The clear must happen on this press — the command
                    // background task's claim bails on state != Recording
                    // WITHOUT consuming its slot (`claim_session`'s bail is
                    // deliberately mutation-free), so a slot left `Some` here
                    // would satisfy the second-press command gates in
                    // command_mode.rs during a later unrelated dictation and
                    // silently steal its capture. Before the broadcast: an
                    // agent's voice turn taken over shows on the tray and
                    // pill as the dictation it now is.
                    discard_command_sessions(&mut ds, "toggle-stop");
                    // Broadcast transcribing state for tray.
                    context.state_tx.publish(&ds);
                    if let Some(level_tx) = &context.overlay_level_tx {
                        let _ = level_tx.send(0.0);
                    }
                    if context.config.general.audio_feedback {
                        feedback::play_stop(context.config.general.audio_feedback_volume);
                    }
                    if context.notify_state() {
                        send_notification("whisrs", "Transcribing...");
                    }

                    let capture = ds.audio_capture.take();
                    let window_id = ds.recording_window_id.take();
                    let ratspace_target = ds.ratspace_target.take();
                    let streaming_task = ds.streaming_task.take();
                    // Kept to release the slot once the pipeline task is
                    // awaited, in case it never reached its own tail.
                    let streaming_cancel = ds.streaming_cancel.clone();
                    // Normal stop: leave the cancel flag untriggered so the
                    // pipeline drains and types the remaining text. It stays
                    // in the state until the pipeline ends, so `whisrs
                    // cancel` can still discard a delta that is waiting for a
                    // held modifier key; the pipeline's tail clears
                    // it, and so does the await below if the pipeline exited
                    // early (error or panic) without reaching that tail.
                    let recording_started_at = ds.recording_started_at.take();
                    // The language this session was started with. Consuming it
                    // here ends the language session.
                    let session_language =
                        ds.take_session_language(&context.config.general.language);

                    // A `-l` on the stop-press comes too late to change the
                    // session — tell the user instead of silently dropping it.
                    if let Some(requested) = &language {
                        if *requested != session_language {
                            warn!(
                                "language override '{requested}' ignored — this session was \
                                 started with '{session_language}'; pass -l on the toggle that \
                                 starts recording"
                            );
                        }
                    }

                    // Release lock before slow operations.
                    drop(ds);

                    let result = if let Some(task) = streaming_task {
                        // Streaming path: stop capture to close the channel,
                        // then wait for the pipeline to drain and finish.
                        if let Some(mut cap) = capture {
                            cap.stop();
                            tokio::task::spawn_blocking(move || drop(cap));
                        }
                        match task.await {
                            // Streaming skips the LLM rewrite, even in paste mode.
                            Ok(Ok(text)) => Ok(DictationOutcome::raw(text)),
                            Ok(Err(e)) => Err(e),
                            Err(e) => Err(anyhow::anyhow!("streaming task panicked: {e}")),
                        }
                    } else {
                        // Batch path: collect all audio, then transcribe with
                        // the session language (not the config default).
                        process_recording_batch(
                            capture,
                            window_id.as_deref(),
                            ratspace_target,
                            &context,
                            &session_language,
                        )
                        .await
                    };

                    // Transition back to Idle.
                    let duration_secs = recording_started_at
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    let mut ds = daemon_state.lock().await;
                    if let Some(flag) = &streaming_cancel {
                        ds.release_streaming_cancel(flag);
                    }
                    match ds.state_machine.transition(Action::TranscriptionDone) {
                        Ok(new_state) => {
                            // Broadcast idle state for tray.
                            context.state_tx.publish(&ds);
                            if let Some(level_tx) = &context.overlay_level_tx {
                                let _ = level_tx.send(0.0);
                            }
                            match result {
                                Ok(dictation) => {
                                    info!("transcription complete: {} chars", dictation.text.len());
                                    if !dictation.text.is_empty() {
                                        // The tag records whether the words
                                        // came from the backend or from the
                                        // LLM that rewrote them, so `whisrs
                                        // log` can tell the two apart.
                                        save_history_entry(
                                            context.config.general.history,
                                            &dictation.text,
                                            &history_backend_tag(
                                                &context.config.general.backend,
                                                dictation.post_processed,
                                            ),
                                            &session_language,
                                            duration_secs,
                                        );
                                    }
                                    if dictation.delivery_failed {
                                        return Response::Ok { state: new_state };
                                    }
                                    if context.config.general.audio_feedback {
                                        feedback::play_done(
                                            context.config.general.audio_feedback_volume,
                                        );
                                    }
                                    if context.notify_state() {
                                        let preview = truncate_preview(&dictation.text, 77);
                                        send_notification("whisrs", &format!("Done: {preview}"));
                                    }
                                    Response::Ok { state: new_state }
                                }
                                Err(e) => {
                                    error!("transcription failed: {e:#}");
                                    if context.notify_error() {
                                        send_notification(
                                            "whisrs",
                                            &format!("Transcription failed: {e}"),
                                        );
                                    }
                                    Response::Ok { state: new_state }
                                }
                            }
                        }
                        // For STREAMING backends, run_streaming_pipeline's tail
                        // (pipeline.rs) often already moved Transcribing → Idle,
                        // so this second TranscriptionDone is invalid. That is
                        // not an error — the pipeline finalized everything
                        // (history, done-tone, toast). Report success without
                        // double-saving or double-notifying.
                        Err(_) if ds.state_machine.state() == State::Idle => {
                            context.state_tx.publish(&ds);
                            if let Some(level_tx) = &context.overlay_level_tx {
                                let _ = level_tx.send(0.0);
                            }
                            match &result {
                                Ok(dictation) => {
                                    info!(
                                        "transcription complete (pipeline-finalized): {} chars",
                                        dictation.text.len()
                                    )
                                }
                                Err(e) => error!("transcription failed: {e:#}"),
                            }
                            Response::Ok { state: State::Idle }
                        }
                        Err(e) => Response::Error {
                            message: e.to_string(),
                        },
                    }
                }
                Err(e) => Response::Error {
                    message: e.to_string(),
                },
            }
        }
        State::Transcribing => {
            if let Some(requested) = &language {
                warn!(
                    "language override '{requested}' ignored — daemon is still transcribing \
                     the previous session"
                );
            }
            Response::Error {
                message: "cannot toggle while transcribing".to_string(),
            }
        }
        // Recording is refused while read-aloud is active.
        State::Synthesizing | State::Speaking => Response::Error {
            message: "cannot toggle while reading aloud — cancel read-aloud first".to_string(),
        },
    }
}

pub(crate) async fn handle_cancel(
    daemon_state: Arc<Mutex<DaemonState>>,
    context: Arc<DaemonContext>,
) -> Response {
    cancel(&mut *daemon_state.lock().await, &context)
}

fn cancel(ds: &mut DaemonState, context: &DaemonContext) -> Response {
    // Cancelling an agent reply also drops the replies queued after it.
    // Any cancel drops the queued acknowledgements and progress updates:
    // they are only worth saying while they are new.
    if crate::speak::agent_playback(ds) {
        context.agents.drop_queued();
    } else {
        context.agents.drop_interims();
    }

    // Stop any in-progress TTS playback regardless of recording state.
    let stopped_tts = if let Some(stop) = ds.tts_stop.take() {
        stop.store(true, std::sync::atomic::Ordering::Release);
        info!("cancel: stopped TTS playback");
        true
    } else {
        false
    };

    match ds.state_machine.transition(Action::Cancel) {
        Ok(new_state) => {
            discard_recording_session(ds);
            if let Some(level_tx) = &context.overlay_level_tx {
                let _ = level_tx.send(0.0);
            }
            info!("cancelled recording");
            if context.notify_state() {
                send_notification("whisrs", "Dictation cancelled");
            }
            Response::Ok { state: new_state }
        }
        // Stopped streaming session still draining: the last deltas may be
        // waiting for a held modifier key, uncapped. The state stays
        // Transcribing (the machine has no Transcribing → Idle cancel); the
        // flag ends the wait, the pending text is discarded, and the
        // pipeline's own tail moves the state to Idle.
        Err(_) if ds.streaming_session_draining() => {
            ds.cancel_streaming();
            info!("cancelled streaming session after stop; discarding untyped text");
            if context.notify_state() {
                send_notification("whisrs", "Dictation cancelled");
            }
            Response::Ok {
                state: State::Transcribing,
            }
        }
        // Nothing was recording. If we still interrupted TTS playback, that's a
        // successful cancel — report the current (Idle) state rather than the
        // invalid-transition error.
        Err(_) if stopped_tts => Response::Ok {
            state: ds.state_machine.state(),
        },
        Err(e) => Response::Error {
            message: e.to_string(),
        },
    }
}

/// Tear down every per-session resource a cancelled recording leaves behind.
/// Called by `handle_cancel` under the daemon-state lock, after the
/// Recording→Idle transition succeeded.
///
/// Streaming: stop the typing loop BEFORE aborting the pipeline. Aborting
/// only drops the outer pipeline future; the detached backend and typing
/// tasks keep running, the backend treats the dropped audio channel as a
/// normal end-of-stream and flushes the trailing phrase — without the flag
/// the typing task would type it.
///
/// Command mode / llm-command: taking the session context is what cancels
/// the background task. It wakes on the closed audio channel and re-checks
/// under this same lock (`claim_session` in command_mode.rs) — context gone
/// means cancelled, so it discards the recording instead of transcribing,
/// calling the LLM, and injecting text the user threw away.
/// No other cleanup is owed for command mode: `capture_selection` restores
/// the clipboard before recording ever starts, so the context holds only
/// owned strings.
fn discard_recording_session(ds: &mut DaemonState) {
    if let Some(mut capture) = ds.audio_capture.take() {
        capture.stop();
        tokio::task::spawn_blocking(move || drop(capture));
    }
    ds.cancel_streaming();
    if let Some(task) = ds.streaming_task.take() {
        task.abort();
    }
    discard_command_sessions(ds, "cancel");
    ds.recording_window_id = None;
    ds.ratspace_target = None;
    ds.recording_started_at = None;
    ds.session_language = None;
}

/// Take every command-session context slot (command mode, llm-command and
/// an agent's voice turn),
/// logging any session actually discarded. `reason` names the trigger in the
/// log line ("cancel", "toggle-stop").
///
/// Shared by `discard_recording_session` and `handle_toggle`'s stop arm:
/// both are exits from `Recording` after which the command background task's
/// claim bails without consuming its slot (`claim_session`'s bail is
/// mutation-free by design), so the exit itself must clear the slots — a
/// stale `Some` would satisfy the second-press command gates in
/// command_mode.rs during a later unrelated dictation and steal its capture.
pub(crate) fn discard_command_sessions(ds: &mut DaemonState, reason: &str) {
    if ds.command_mode.take().is_some() {
        info!("{reason}: discarded command mode session");
    }
    if let Some(cmd) = ds.llm_command.take() {
        info!("{reason}: discarded llm-command '{}' session", cmd.name);
    }
    if let Some(agent) = ds.agent_recording.take() {
        info!("{reason}: discarded agent '{}' voice turn", agent.name);
    }
    // Only set while an agent's voice turn is transcribed, which neither
    // exit from Recording reaches; cleared all the same.
    ds.agent_transcribing = None;
}

/// Resolve the effective session language: the per-toggle `override_lang` when
/// present, otherwise the configured default.
pub(crate) fn resolve_language(override_lang: Option<String>, default_lang: &str) -> String {
    override_lang.unwrap_or_else(|| default_lang.to_string())
}

/// Validate a per-toggle language override before recording starts.
///
/// Returns the normalized override on success, or the error message to
/// send back to the CLI. Called on the start-press before any capture or
/// state transition so a bad `-l` value (e.g. `english`) is rejected up
/// front instead of failing a whole session at transcription time. The
/// config default (`general.language`) is deliberately not validated.
pub(crate) fn validate_toggle_language(language: Option<String>) -> Result<Option<String>, String> {
    match language {
        None => Ok(None),
        Some(lang) => match validate_language_override(&lang) {
            Ok(normalized) => Ok(Some(normalized)),
            Err(message) => {
                warn!("rejected language override: {message}");
                Err(message)
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use whisrs::Config;

    #[test]
    fn resolve_language_prefers_override() {
        assert_eq!(resolve_language(Some("pl".to_string()), "en"), "pl");
    }

    #[test]
    fn resolve_language_falls_back_to_default() {
        assert_eq!(resolve_language(None, "en"), "en");
    }

    /// Mirrors handle_toggle's start-press: validation runs first and its
    /// error response is returned before the Idle→Recording transition, so
    /// a bad `-l` override never starts a recording.
    #[test]
    fn start_press_rejects_invalid_language_override_before_recording() {
        let ds = DaemonState::new();

        let message = validate_toggle_language(Some("english".to_string())).unwrap_err();
        assert!(message.starts_with("invalid language"), "{message}");

        // handle_toggle returns that response without touching the state
        // machine — the daemon stays idle and no capture is started.
        assert_eq!(ds.state_machine.state(), State::Idle);
    }

    /// Valid overrides are normalized (whisper.cpp needs lowercase codes);
    /// a plain toggle passes through untouched.
    #[test]
    fn start_press_normalizes_valid_language_override() {
        assert_eq!(
            validate_toggle_language(Some("PL".to_string())).unwrap(),
            Some("pl".to_string())
        );
        assert_eq!(validate_toggle_language(None).unwrap(), None);
    }

    /// Minimal config with a batch (non-streaming) backend and an `en` default
    /// language, so a batch path that ignores `-l` shows up as `en`.
    fn batch_config() -> Config {
        toml::from_str(
            r#"
            [general]
            backend = "groq"
            language = "en"
            "#,
        )
        .unwrap()
    }

    /// The batch path must transcribe with the language the session was
    /// started with (`toggle -l pl`), not the config default. Mirrors the
    /// handle_toggle flow: the start-press persists the resolved language in
    /// `DaemonState`; the stop-press consumes it and builds the batch
    /// `TranscriptionConfig` from it.
    #[test]
    fn batch_stop_uses_session_language_override() {
        let config = batch_config();
        let mut ds = DaemonState::new();

        // Start press with `-l pl`: resolve and persist the session language.
        ds.state_machine.transition(Action::Toggle).unwrap();
        ds.session_language = Some(resolve_language(
            Some("pl".to_string()),
            &config.general.language,
        ));

        // Stop press: the batch path consumes the stored session language.
        ds.state_machine.transition(Action::Toggle).unwrap();
        let session_language = ds.take_session_language(&config.general.language);
        assert_eq!(session_language, "pl");

        // This is the config `process_recording_batch` sends to the backend
        // (and the language `save_history_entry` records).
        let tc = build_transcription_config(&config, &session_language);
        assert_eq!(tc.language, "pl");
    }

    /// Consuming the session language ends the language session: the next
    /// recording must fall back to the config default, not inherit `pl`.
    #[test]
    fn session_language_does_not_leak_into_next_session() {
        let config = batch_config();
        let mut ds = DaemonState::new();

        ds.session_language = Some("pl".to_string());
        assert_eq!(ds.take_session_language(&config.general.language), "pl");

        // Session over — a plain toggle now uses the default again.
        assert_eq!(ds.take_session_language(&config.general.language), "en");
    }

    /// Without an override the batch path keeps using the config default.
    #[test]
    fn batch_stop_defaults_to_config_language() {
        let config = batch_config();
        let mut ds = DaemonState::new();

        ds.session_language = Some(resolve_language(None, &config.general.language));
        let session_language = ds.take_session_language(&config.general.language);
        let tc = build_transcription_config(&config, &session_language);
        assert_eq!(tc.language, "en");
    }

    /// Mirrors `handle_cancel` on an active command-mode / llm-command
    /// recording: after Cancel the session teardown must take BOTH command
    /// contexts (that is the signal the background tasks bail on), flip the
    /// streaming cancel flag, and clear every per-session
    /// field, leaving the machine in Idle.
    #[tokio::test]
    async fn cancel_discards_command_and_llm_command_sessions() {
        use crate::context::{CommandModeContext, LlmCommandContext};

        let mut ds = DaemonState::new();
        ds.state_machine.transition(Action::Toggle).unwrap(); // → Recording
        ds.command_mode = Some(CommandModeContext {
            selected_text: "selected".to_string(),
            llm_config: Default::default(),
        });
        ds.llm_command = Some(LlmCommandContext {
            name: "german".to_string(),
            instruction: "translate to German".to_string(),
            llm_config: Default::default(),
        });
        ds.recording_window_id = Some("0xdead".to_string());
        ds.recording_started_at = Some(std::time::Instant::now());
        ds.session_language = Some("pl".to_string());
        let streaming_flag = Arc::new(AtomicBool::new(false));
        ds.streaming_cancel = Some(Arc::clone(&streaming_flag));
        let (engine, _output) = crate::drafts::test_engine();
        let session = engine.begin().unwrap();
        ds.drafts = Some(engine);

        ds.state_machine.transition(Action::Cancel).unwrap(); // → Idle
        discard_recording_session(&mut ds);

        assert!(
            ds.command_mode.is_none(),
            "command_mode context must be taken"
        );
        assert!(
            ds.llm_command.is_none(),
            "llm_command context must be taken"
        );
        assert!(ds.recording_window_id.is_none());
        assert!(ds.recording_started_at.is_none());
        assert!(ds.session_language.is_none());
        assert!(ds.streaming_cancel.is_none());
        assert!(!session.is_valid(), "the recording's draft was revoked");
        assert!(
            streaming_flag.load(Ordering::SeqCst),
            "streaming typing loop must be told to discard its tail"
        );
        assert_eq!(ds.state_machine.state(), State::Idle);
    }

    /// A context that never opens a device: nothing notified, no cue, a
    /// batch backend that is never reached (a stop with no capture has no
    /// audio to send).
    fn hold_context() -> Arc<DaemonContext> {
        Arc::new(DaemonContext {
            config: toml::from_str("[general]\nbackend = \"groq\"\naudio_feedback = false\n")
                .unwrap(),
            window_tracker: Arc::new(whisrs::window::NoopTracker),
            transcription_backend: Arc::new(whisrs::transcription::groq::GroqBackend::new(
                String::new(),
            )),
            notify: false,
            state_tx: crate::context::StateBus::new(),
            overlay_level_tx: None,
            overlay_enabled: false,
            #[cfg(feature = "recording")]
            recording: crate::recording::RecordingRuntime::new().0,
            agents: crate::agent::AgentRuntime::disabled(),
            agent_board: tokio::sync::watch::channel(Vec::new()).0,
            agent_overlay_shown: AtomicBool::new(false),
            started_at: 0,
            profile: crate::profile::ProfileRuntime::inert(),
        })
    }

    #[derive(Debug, Clone, Copy)]
    enum Step {
        /// A dictation starts recording, as a start from idle leaves it:
        /// claimed by the hold when `hold` (no mic is opened in a test).
        Recording {
            hold: bool,
        },
        Hold(HoldAction),
        /// A toggle while recording: it stops.
        ToggleStop,
    }

    /// Only the hold key's dictation ignores a pause; a `whisrs hold start`
    /// keeps the auto-stop, as a toggle does.
    #[test]
    fn only_the_hold_key_turns_the_pause_auto_stop_off() {
        use HoldOrigin::{Ipc, Key};
        let rows = [
            ("a toggle", None, 2000),
            ("the hold key", Some((HoldAction::Start, Key)), 0),
            ("whisrs hold start", Some((HoldAction::Start, Ipc)), 2000),
        ];
        for (what, hold, expected) in rows {
            assert_eq!(silence_timeout_for(hold, 2000), expected, "{what}");
        }
    }

    /// A hold's stop and cancel end the dictation its start began, and
    /// nothing else; a refused start never takes the claim away.
    #[tokio::test]
    async fn a_hold_ends_only_its_own_dictation() {
        use HoldAction::{Cancel, Start, Stop};
        use Step::{Hold, Recording, ToggleStop};
        let rows: [(&str, &[Step], State); 6] = [
            (
                "start, start, stop: the release still stops",
                &[Recording { hold: true }, Hold(Start), Hold(Stop)],
                State::Idle,
            ),
            (
                "start, start, cancel: the release still cancels",
                &[Recording { hold: true }, Hold(Start), Hold(Cancel)],
                State::Idle,
            ),
            (
                "a toggle's dictation: a hold neither stops nor cancels it",
                &[
                    Recording { hold: false },
                    Hold(Start),
                    Hold(Stop),
                    Hold(Cancel),
                ],
                State::Recording,
            ),
            (
                "a toggle stops the hold's dictation and starts its own",
                &[
                    Recording { hold: true },
                    ToggleStop,
                    Recording { hold: false },
                    Hold(Stop),
                ],
                State::Recording,
            ),
            (
                "the claim ends with the hold's release",
                &[
                    Recording { hold: true },
                    Hold(Stop),
                    Recording { hold: false },
                    Hold(Cancel),
                ],
                State::Recording,
            ),
            (
                "a stop with nothing recording stays idle",
                &[Hold(Stop), Hold(Cancel)],
                State::Idle,
            ),
        ];
        let context = hold_context();
        for (what, steps, expected) in rows {
            let ds = Arc::new(Mutex::new(DaemonState::new()));
            // The recording's cancel flag: set by a cancel, never by a stop.
            let mut cancel_flag = Arc::new(AtomicBool::new(false));
            for &step in steps {
                match step {
                    Recording { hold } => {
                        let mut ds = ds.lock().await;
                        ds.state_machine.transition(Action::Toggle).unwrap();
                        ds.recording_started_at = Some(std::time::Instant::now());
                        if hold {
                            ds.hold_session = ds.recording_started_at;
                        }
                        cancel_flag = Arc::new(AtomicBool::new(false));
                        ds.streaming_cancel = Some(Arc::clone(&cancel_flag));
                    }
                    Hold(action) => {
                        let before = ds.lock().await.state_machine.state();
                        let idle = before == State::Idle;
                        let response = handle_hold(
                            Arc::clone(&ds),
                            Arc::clone(&context),
                            action,
                            HoldOrigin::Ipc,
                        )
                        .await;
                        if action == Start {
                            assert!(
                                matches!(response, Response::Error { .. }),
                                "{what}: a start while recording is refused, got {response:?}"
                            );
                        } else if idle {
                            // Not only the state: with no mic a start would
                            // fail back to idle too.
                            assert!(
                                matches!(response, Response::Ok { state: State::Idle }),
                                "{what}: {action:?} with nothing recording starts nothing, \
                                 got {response:?}"
                            );
                        }
                        if action != Start {
                            let ds = ds.lock().await;
                            assert_eq!(ds.hold_session, None, "{what}: {action:?} ends the claim");
                            let ended = before == State::Recording
                                && ds.state_machine.state() != State::Recording;
                            assert_eq!(
                                cancel_flag.load(Ordering::SeqCst),
                                ended && action == Cancel,
                                "{what}: {action:?} transcribes or discards"
                            );
                        }
                    }
                    ToggleStop => {
                        handle_toggle(Arc::clone(&ds), Arc::clone(&context), None).await;
                    }
                }
            }
            assert_eq!(ds.lock().await.state_machine.state(), expected, "{what}");
        }
    }

    /// A stopped streaming session is cancellable only while its flag
    /// is still installed. Releasing it (pipeline tail, or `handle_toggle`
    /// after an early pipeline error/panic) must leave a later
    /// `Transcribing` (e.g. command mode) on the plain "cannot cancel" path,
    /// and must never clear a newer session's flag.
    #[tokio::test]
    async fn release_streaming_cancel_ends_post_stop_cancel_window() {
        let mut ds = DaemonState::new();
        let old_flag = Arc::new(AtomicBool::new(false));
        ds.streaming_cancel = Some(Arc::clone(&old_flag));
        ds.state_machine.transition(Action::Toggle).unwrap(); // → Recording
        assert!(
            !ds.streaming_session_draining(),
            "recording is not draining"
        );
        ds.state_machine.transition(Action::Toggle).unwrap(); // → Transcribing
        assert!(ds.streaming_session_draining());

        let (engine, _output) = crate::drafts::test_engine();
        let session = engine.begin().unwrap();
        ds.drafts = Some(engine);
        cancel(&mut ds, &hold_context());
        assert!(!session.is_valid(), "the draining draft was revoked");
        assert!(old_flag.load(Ordering::SeqCst));

        // A newer session's flag is never cleared by the old session.
        let new_flag = Arc::new(AtomicBool::new(false));
        ds.streaming_cancel = Some(Arc::clone(&new_flag));
        ds.release_streaming_cancel(&old_flag);
        assert!(ds
            .streaming_cancel
            .as_ref()
            .is_some_and(|f| Arc::ptr_eq(f, &new_flag)));

        ds.release_streaming_cancel(&new_flag);
        assert!(ds.streaming_cancel.is_none());
        assert_eq!(ds.state_machine.state(), State::Transcribing);
        assert!(
            !ds.streaming_session_draining(),
            "a Transcribing with no streaming flag must keep the old cancel error"
        );
    }
}
