use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use whisrs::llm;
use whisrs::InjectorBackend;
use xkb_type::{ClipboardBackend, Typed};

static KEYBOARD: OnceLock<StdMutex<Option<Box<dyn xkb_type::KeyInjector>>>> = OnceLock::new();

/// Delay before the post-paste clipboard restore: long enough for the paste
/// keystroke to land in the target app, short enough that the user's
/// clipboard contents are back before they next reach for them.
const CLIPBOARD_RESTORE_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// What may be done with an LLM reply that is headed for the cursor, decided
/// by [`prepare_llm_injection`].
///
/// Three-way rather than a `String`, because two of the outcomes must not
/// reach the injector and the caller has to tell the user which one happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LlmInjection {
    /// Cleaned text, safe to inject at this target. Under `clipboard_only`
    /// there is no target (the text is only copied), so a multi-line reply
    /// with a terminal focused lands here too.
    Inject(String),
    /// Nothing usable came back: an empty reply, an all-whitespace one, or a
    /// code fence with nothing in it.
    Empty,
    /// Multi-line text aimed at a terminal. Never injected — see
    /// [`prepare_llm_injection`]. Carries the cleaned text so the caller can
    /// put it in the history log instead of dropping it (unless
    /// `[general] history = false`).
    RefusedMultiLine(String),
}

/// Clean an LLM reply and decide whether it may be injected at the current
/// target. Shared by `whisrs command` and `[[llm_commands]]`.
///
/// Two rules, and only one of them is absolute:
///
/// * **Cleaning is unconditional.** [`llm::clean_llm_output`] normalizes line
///   endings and strips a code fence wrapping the whole reply, everywhere. A
///   fenced reply is never what the user wanted typed.
/// * **The multi-line refusal is conditional on the target.** A line break is
///   only dangerous where it *submits*: at a shell prompt it is an Enter that
///   runs a command the user has not read. Everywhere else a multi-line reply
///   is the normal, wanted result — translating a paragraph, drafting an
///   email, reformatting a list — so refusing it outright would break the
///   feature it was meant to protect. Hence `is_terminal`, resolved by the
///   caller from the focused window class.
///
/// Truncating to the first line was considered and rejected for the terminal
/// case: `cd /tmp` out of `cd /tmp` + `rm -rf x` is a different, still
/// destructive command. Refusing costs one retry: the text comes back in
/// [`LlmInjection::RefusedMultiLine`] for the history log, where `whisrs log`
/// recovers it. With `[general] history = false` it is discarded.
///
/// **`[input] paste` is deliberately not a parameter.** The refusal fires the
/// same way under `paste = true`, where the hazard is weaker: that path sends
/// Ctrl+Shift+V, and a terminal with bracketed paste enabled inserts the whole
/// multi-line text literally instead of running each line. Weaker is not
/// absent. Bracketed paste is the *foreground program's* choice, not the
/// terminal's — it is off inside plenty of TUI programs and in some readline
/// modes — so from here, with only the window class to go on, we cannot know
/// whether it is on at the moment the keystroke lands. The trade is asymmetric:
/// refusing wrongly costs one `whisrs log` lookup, injecting wrongly runs
/// commands the user never read. So the gate stays target-shaped, not
/// injection-method-shaped, and this function keeps a signature that cannot
/// express the weaker rule.
///
/// **`[input] clipboard_only` is a parameter, for the opposite reason.** It
/// does not weaken the hazard, it removes it: in that mode [`inject_text`]
/// writes the text to the clipboard and returns, so not one keystroke reaches
/// the focused window and a line break has nothing to submit. That is not an
/// injection method, it is the absence of one — the gate is still
/// target-shaped, and `clipboard_only` means there is no target. Refusing
/// there would withhold the reply from the clipboard, the one place the user
/// asked for it, to guard against a keystroke that is never sent. The
/// caller must pass the same value it hands to [`inject_text`]: a multi-line
/// [`LlmInjection::Inject`] decided under `clipboard_only` is only safe
/// because it will be copied, not typed. Cleaning and
/// [`LlmInjection::Empty`] do not depend on it.
pub(crate) fn prepare_llm_injection(
    raw: &str,
    is_terminal: bool,
    clipboard_only: bool,
) -> LlmInjection {
    // Sanitized here as well as in `inject_text`, so the verdict and the
    // history entry see exactly the text that would be typed.
    let cleaned = sanitize_for_injection(&llm::clean_llm_output(raw)).into_owned();
    if cleaned.is_empty() {
        return LlmInjection::Empty;
    }
    if is_terminal && !clipboard_only && llm::contains_line_break(&cleaned) {
        return LlmInjection::RefusedMultiLine(cleaned);
    }
    LlmInjection::Inject(cleaned)
}

/// Make text safe to hand to the injector, whatever produced it: a
/// transcription backend, an LLM, or a remote endpoint we do not control.
///
/// Every control character other than `\n` and `\t` is removed. Both injector
/// backends tap a control character as the key it names, not as text: `\x1b`
/// is Escape, `\x08` BackSpace, `\x7f` Delete, so a reply carrying
/// `\x1b` + `ZZ` saves and quits a vim session without a single Enter. In paste
/// mode the same bytes travel through the clipboard, where `\x1b[201~` ends a
/// terminal's bracketed paste early and turns the rest into keystrokes.
///
/// Line endings are kept but normalized: CRLF, bare CR, vertical tab, form
/// feed and NEL all become `\n`, so a caller deciding whether a line break may
/// be typed (see [`fold_line_breaks`] and [`prepare_llm_injection`]) only has
/// `\n` and the two Unicode separators to look for.
pub(crate) fn sanitize_for_injection(text: &str) -> std::borrow::Cow<'_, str> {
    if !text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\u{000b}' | '\u{000c}' | '\u{0085}' => out.push('\n'),
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Replace every run of line breaks with a single space, for dictation headed
/// to a terminal, where an Enter could submit something (see
/// [`fold_line_breaks_at_terminal`]).
///
/// Dictation folds rather than refuses, unlike the LLM gate in
/// [`prepare_llm_injection`]: a line break in a transcript is a paragraph
/// break, backend noise or something injected on purpose, and a space loses
/// none of the words. Expects [`sanitize_for_injection`] to
/// have run first.
pub(crate) fn fold_line_breaks(text: &str) -> std::borrow::Cow<'_, str> {
    if !llm::contains_line_break(text) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut in_break = false;
    for c in text.chars() {
        if llm::is_line_break(c) {
            if !in_break {
                out.push(' ');
            }
            in_break = true;
        } else {
            out.push(c);
            in_break = false;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Whether the focused window is a known terminal, where a typed line break
/// is an Enter that runs whatever came before it.
///
/// `class` is `WindowTracker::get_focused_window_class()`. An unknown class
/// (`None`) is not a terminal. That is every window on GNOME and KDE, so
/// the terminal-aware behaviors, the line-break guards included, are
/// inactive there.
pub(crate) fn is_terminal_window(class: Option<&str>, terminal_classes: &[String]) -> bool {
    class.is_some_and(|c| is_terminal_class(c, terminal_classes))
}

/// [`fold_line_breaks`], applied only when the target is a terminal.
///
/// `at_terminal` is asked only when `text` holds a line break, so a dictation
/// without one never reads the focused window class (a `hyprctl` subprocess
/// on Hyprland). Expects [`sanitize_for_injection`] to have run first.
pub(crate) fn fold_line_breaks_at_terminal(
    text: &str,
    at_terminal: impl FnOnce() -> bool,
) -> std::borrow::Cow<'_, str> {
    if llm::contains_line_break(text) && at_terminal() {
        fold_line_breaks(text)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// The `[input]` settings every synthetic keystroke needs, bundled because
/// they always travel together.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KeystrokeSettings<'a> {
    /// Only Ratspace apps receive synthetic keys with a pinned target.
    target: Option<&'a crate::ratspace::Target>,
    /// `[input] key_delay_ms`.
    pub(crate) key_delay: std::time::Duration,
    /// `[input] backend`.
    pub(crate) backend: InjectorBackend,
    /// `[input] xtest_spare_keycodes`.
    pub(crate) spare_keycodes: bool,
    /// `[input] modifier_wait_ms`: the cap on each wait for held physical
    /// modifiers in a batch or command-mode keystroke request, checked
    /// before every key. Zero means don't wait: a held modifier sends
    /// the untyped rest of the text straight to the clipboard. Streaming
    /// ignores it and always waits for the release (see
    /// [`deliver_streaming_delta`]).
    pub(crate) modifier_wait: std::time::Duration,
}

impl KeystrokeSettings<'static> {
    pub(crate) fn with_target(
        self,
        target: Option<&crate::ratspace::Target>,
    ) -> KeystrokeSettings<'_> {
        KeystrokeSettings { target, ..self }
    }

    /// A dead key and its base letter share one progress check. Each tap
    /// can sleep six times (Shift, AltGr and the key, down and up). Allow
    /// a second for overhead and bound hand-edited delays by the TUI limit.
    pub(crate) fn drain_timeout(self) -> std::time::Duration {
        use std::time::Duration;
        let second = Duration::from_secs(1);
        Duration::from_secs(5).max(self.key_delay.min(second) * 12 + second)
    }

    pub(crate) fn from_config(input: &whisrs::InputConfig) -> Self {
        Self {
            target: None,
            key_delay: std::time::Duration::from_millis(input.key_delay_ms),
            backend: input.backend,
            spare_keycodes: input.xtest_spare_keycodes,
            modifier_wait: std::time::Duration::from_millis(input.modifier_wait_ms),
        }
    }
}

/// What a keystroke request did.
///
/// A held modifier is not an error: the keys were deliberately withheld, and
/// the caller owes the text a clipboard copy instead. Hence an `Ok`
/// variant the caller must match, not an `Err` it could log and drop.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeystrokeOutcome {
    /// The keystrokes were sent.
    Sent,
    /// A physical modifier was still held when
    /// [`KeystrokeSettings::modifier_wait`] ran out. Nothing was sent.
    ModifierHeld,
}

/// Where a batch injection's text ended up.
///
/// The held-modifier copy is a success for the text, but the user
/// expects it at the cursor, so the caller (which holds the notify config)
/// owes them a toast; the injection code runs in `spawn_blocking` without it.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Injection {
    /// Typed, pasted, or (under `clipboard_only`) copied as configured.
    Delivered,
    /// A physical modifier was still held after `[input] modifier_wait_ms`,
    /// before the first key or partway through the text: the keys
    /// stopped there, and the untyped rest of the text, carried here, was
    /// copied to the clipboard instead. What was typed before the hold stays
    /// where it landed. In paste mode no Ctrl+V went out, so this is all of
    /// the text.
    CopiedForHeldModifier(String),
}

/// Toast summary for [`Injection::CopiedForHeldModifier`].
pub(crate) const HELD_MODIFIER_TOAST: &str = "Modifier key held: text copied to clipboard";

/// Tell the user their text went to the clipboard, not the cursor.
/// `text` is what was copied (the untyped rest), so the preview matches the
/// clipboard. The caller gates this on `notify_error()`: the `warn!` alone
/// only reaches the journal, and a dictation that silently did not type looks
/// lost.
pub(crate) fn notify_copied_for_held_modifier(text: &str) {
    crate::notify::send_notification(
        HELD_MODIFIER_TOAST,
        &crate::notify::truncate_preview(text, 77),
    );
}

/// Batch typing at the cursor via the persistent virtual keyboard,
/// optionally clearing the prompt line first (see
/// [`clear_line_best_effort`]).
///
/// No key is sent while a physical modifier is held: the check runs before
/// the clear and again before every key of the text, and each hold is
/// waited out for up to `keys.modifier_wait`. A hold that outlasts it stops
/// the typing there, and the result is [`Typed::StoppedAt`] the first untyped
/// byte of `text`: 0 when no text was typed (nor the clear, if the hold came
/// before it). The caller owes that rest a clipboard copy. The clear and the
/// text share one hold of [`KEYBOARD`], so no other injection lands between
/// them. What the keyboard pastes (a character the layout lacks) goes in
/// with [`paste_keys`].
fn type_text_with_clear(
    text: &str,
    at_terminal: impl FnOnce() -> bool + Send + 'static,
    keys: KeystrokeSettings,
    clear_line: bool,
) -> Result<Typed> {
    let typed = with_persistent_keyboard(
        keys,
        ModifierPolicy::Capped(keys.modifier_wait),
        |keyboard, gate| {
            if clear_line {
                clear_line_best_effort(keyboard);
            }
            keyboard.set_paste_keys(paste_keys(at_terminal));
            keyboard
                .type_text(text, gate)
                .context("failed to type text")
        },
    )?;
    Ok(typed.unwrap_or(Typed::StoppedAt(0)))
}

/// The part of `text` a typing run that stopped after `typed` bytes did not
/// send. All of `text` when `typed` is not a char boundary of it (a backend
/// bug): typing a few characters twice beats losing the rest.
fn untyped_rest(text: &str, typed: usize) -> &str {
    text.get(typed..).unwrap_or(text)
}

/// Put `text`, the untyped rest, on the clipboard because a held modifier
/// stopped it from being typed or pasted. A failed copy is an
/// error: the copy is the only place that text went.
fn copy_instead_of_keystrokes(
    clipboard: &dyn ClipboardBackend,
    text: &str,
    modifier_wait: std::time::Duration,
) -> Result<Injection> {
    clipboard
        .set_text(text)
        .context("a modifier key was held, and copying the text to the clipboard instead failed")?;
    warn_copied_instead(modifier_wait, text.len());
    Ok(Injection::CopiedForHeldModifier(text.to_string()))
}

/// The one warning for "not typed, copied instead".
fn warn_copied_instead(modifier_wait: std::time::Duration, len: usize) {
    warn!(
        "a modifier key was still held after {} ms; copied {len} chars to the \
         clipboard instead of typing them",
        modifier_wait.as_millis()
    );
}

/// What happened to one streaming delta.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamingDelivery {
    /// The whole text was typed or pasted at the cursor.
    Typed,
    /// Cancelled before the next key or paste. The first `typed` bytes
    /// remain at the cursor and the rest is discarded.
    Cancelled { typed: usize },
}

/// When present the streaming batcher delivers one transcript at stop.
pub(crate) struct StreamingPaste<'a> {
    pub(crate) clipboard: Arc<dyn ClipboardBackend>,
    pub(crate) clipboard_fallback: bool,
    /// Close the cancel window before committing to the paste shortcut.
    /// False means the daemon state is busy, so recheck before trying again.
    pub(crate) try_release_cancel: &'a dyn Fn() -> bool,
}

/// Streaming dictation's delivery of one delta or the final paste.
///
/// Streaming waits for physical modifiers before each key or paste until
/// released or cancelled. Deltas that arrive meanwhile queue in the batcher.
/// [`TypingProgress`] excludes these waits from the drain timeout.
///
/// The typing batcher has already sanitized the delta (and the pipeline
/// folded its line breaks at a terminal); it is sanitized again here so no
/// caller can type a control character by skipping that step. What the
/// keyboard pastes goes in with [`paste_keys`].
pub(crate) fn deliver_streaming_delta(
    delta: &str,
    at_terminal: impl FnOnce() -> bool + Send + 'static,
    keys: KeystrokeSettings,
    cancel: &AtomicBool,
    tracker: &TypingProgress,
    mut paste: Option<StreamingPaste<'_>>,
) -> Result<StreamingDelivery> {
    let delta = &*sanitize_for_injection(delta);
    let policy = ModifierPolicy::UntilCancelled { cancel, tracker };
    let typed = with_persistent_keyboard(keys, policy, |keyboard, gate| {
        // The first modifier wait runs before borrowing the clipboard.
        // Check again after it settles, including a late cancel.
        if let Some(paste) = paste.take() {
            let saved = clipboard_before_paste(paste.clipboard.as_ref());
            if cancel.load(Ordering::SeqCst) {
                return Ok(Typed::StoppedAt(0));
            }
            if let Some(saved) = saved {
                prepare_paste(paste.clipboard.as_ref(), delta)?;
                let combo = paste_combo(at_terminal());
                // Reading the clipboard can block, and the clipboard
                // can change during a modifier wait. Require a matching
                // read followed by a check that did not have to wait.
                let mut probe = modifier_probe();
                let mut focus_error = None;
                let ready = loop {
                    if cancel.load(Ordering::SeqCst)
                        || !paste.clipboard.get_text().is_ok_and(|text| text == delta)
                    {
                        break false;
                    }
                    match policy.wait_at_target(&mut probe, keys.target) {
                        Ok(ModifierWait::NotHeld) => {
                            if (paste.try_release_cancel)() {
                                break true;
                            }
                            std::thread::sleep(MODIFIER_RELEASE_POLL);
                        }
                        Ok(ModifierWait::Released(_)) => continue,
                        Ok(ModifierWait::Cancelled | ModifierWait::TimedOut) => break false,
                        Err(e) => {
                            focus_error = Some(e);
                            break false;
                        }
                    }
                };
                let cancelled = cancel.load(Ordering::SeqCst);
                if cancelled || !ready {
                    if cancelled || !paste.clipboard_fallback {
                        restore_after_paste(
                            paste.clipboard,
                            saved,
                            delta,
                            std::time::Duration::ZERO,
                        );
                    }
                    if cancelled {
                        return Ok(Typed::StoppedAt(0));
                    }
                    if let Some(e) = focus_error {
                        return Err(e);
                    }
                    anyhow::bail!("clipboard changed or became unreadable before paste");
                }
                let result = keyboard
                    .send_combo(combo)
                    .context("failed to send paste combo");
                if !paste.clipboard_fallback {
                    restore_after_paste(paste.clipboard, saved, delta, CLIPBOARD_RESTORE_DELAY);
                }
                return result.map(|()| Typed::All);
            }
        }
        keyboard.set_paste_keys(paste_keys(at_terminal));
        keyboard
            .type_text(delta, gate)
            .context("failed to type text")
    });
    // Keyboard creation failed before the closure could leave a fallback.
    // A cancellation or a changed clipboard after preparation never gets here.
    if let Some(paste) = paste.filter(|p| p.clipboard_fallback && typed.is_err()) {
        while !cancel.load(Ordering::SeqCst) && paste.clipboard.get_text().is_ok() {
            if !(paste.try_release_cancel)() {
                std::thread::sleep(MODIFIER_RELEASE_POLL);
                continue;
            }
            if cancel.load(Ordering::SeqCst) {
                break;
            }
            if let Err(e) = paste.clipboard.set_text(delta) {
                warn!("failed to set clipboard fallback: {e:#}");
            }
            break;
        }
    }
    // Streaming's wait has no cap, so a stop is always a cancel.
    Ok(match typed? {
        Some(Typed::All) => StreamingDelivery::Typed,
        Some(Typed::StoppedAt(typed)) => StreamingDelivery::Cancelled { typed },
        None => StreamingDelivery::Cancelled { typed: 0 },
    })
}

/// The drain gives each typing step its own timeout. A held modifier
/// suspends the timeout until the release or cancellation.
#[derive(Debug, Default)]
pub(crate) struct TypingProgress {
    state: StdMutex<TypingState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct TypingState {
    /// A delta is waiting on a held modifier right now.
    waiting: bool,
    /// Last time the injector advanced to another key or paste.
    last_step: Option<std::time::Instant>,
}

impl TypingProgress {
    fn update(&self, f: impl FnOnce(&mut TypingState)) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn begin_wait(&self) {
        self.update(|s| s.waiting = true);
    }

    fn advance(&self) {
        self.update(|s| {
            s.waiting = false;
            s.last_step = Some(std::time::Instant::now());
        });
    }

    /// When the drain that started at `drain_start` may give up on the
    /// typing task: `budget` after the later of `drain_start` and the last
    /// key or paste. `None` while a delta is still waiting: no
    /// deadline at all until the modifier is released (or the session is
    /// cancelled).
    pub(crate) fn drain_deadline(
        &self,
        drain_start: std::time::Instant,
        budget: std::time::Duration,
    ) -> Option<std::time::Instant> {
        let state = *self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.waiting {
            return None;
        }
        let from = state
            .last_step
            .map_or(drain_start, |end| end.max(drain_start));
        Some(from + budget)
    }
}

/// The paste keystroke: Ctrl+V, or Ctrl+Shift+V in a terminal, where Ctrl+V
/// is the shell's literal-next key.
fn paste_combo(is_terminal: bool) -> &'static [evdev::Key] {
    use evdev::Key;

    if is_terminal {
        &[Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_V]
    } else {
        &[Key::KEY_LEFTCTRL, Key::KEY_V]
    }
}

/// [`paste_combo`] for what the keyboard pastes while typing. `at_terminal`
/// is asked at the first paste of the text, so a text that pastes nothing
/// reads no window class.
fn paste_keys(at_terminal: impl FnOnce() -> bool + Send + 'static) -> xkb_type::PasteKeys {
    Box::new(move || paste_combo(at_terminal()).to_vec())
}

/// Send a paste keystroke ([`paste_combo`]) via the
/// **persistent** virtual keyboard (the same device typing uses).
///
/// Must NOT use a fresh per-call uinput device: on some compositors (e.g.
/// KWin) keystrokes from a device the compositor hasn't finished enumerating
/// are dropped, so the paste silently no-ops. The persistent device is already
/// recognized, so its keystrokes land. The combo is raw keycodes (`KEY_V` is
/// `v` in every common layout), so it stays layout-independent.
///
/// With `clear_line`, the prompt line is cleared first under the same
/// modifier wait and lock hold, as in [`type_text_with_clear`]. The clear
/// and the paste are combos, not text, so the modifier check runs once,
/// before them.
fn paste_via_keyboard(
    is_terminal: bool,
    keys: KeystrokeSettings,
    clear_line: bool,
) -> Result<KeystrokeOutcome> {
    let combo = paste_combo(is_terminal);
    let sent = with_persistent_keyboard(
        keys,
        ModifierPolicy::Capped(keys.modifier_wait),
        |keyboard, _gate| {
            if clear_line {
                clear_line_best_effort(keyboard);
            }
            keyboard
                .send_combo(combo)
                .context("failed to send paste combo")
        },
    )?;
    Ok(match sent {
        Some(()) => KeystrokeOutcome::Sent,
        None => KeystrokeOutcome::ModifierHeld,
    })
}

/// Clear the current shell prompt line by sending Ctrl+A ("move to start of
/// line") then Ctrl+K ("kill to end of line") on `keyboard`, the
/// **persistent** virtual keyboard, from inside the same
/// [`with_persistent_keyboard`] call that then types or pastes the text. That
/// readline / zle / fish editing pair empties the line in bash, zsh and fish
/// alike.
///
/// Only ever called for terminals. A terminal's mouse highlight is a visual
/// overlay, not an editable selection, so injecting at the cursor would append
/// to the existing line rather than replace it. Clearing the line first makes
/// the injected text the whole line, which is what a "rewrite my selection"
/// command means at a prompt. In GUI text widgets no clear is needed (or
/// wanted): typing/pasting over a real selection replaces it natively.
///
/// Must NOT use a fresh per-call uinput device: on some compositors (e.g.
/// KWin) keystrokes from a device the compositor hasn't finished enumerating
/// are dropped, so the clear silently no-ops. The persistent device is already
/// recognized, so its keystrokes land.
///
/// Best-effort: a failed clear is logged and the text is injected anyway,
/// because appending beats losing it.
fn clear_line_best_effort(keyboard: &mut dyn xkb_type::KeyInjector) {
    use evdev::Key;

    let result = keyboard
        .send_combo(&[Key::KEY_LEFTCTRL, Key::KEY_A])
        .context("failed to send Ctrl+A (move to start of line)")
        .and_then(|()| {
            keyboard
                .send_combo(&[Key::KEY_LEFTCTRL, Key::KEY_K])
                .context("failed to send Ctrl+K (kill to end of line)")
        });
    if let Err(e) = result {
        warn!("command mode: failed to clear terminal line, injecting anyway: {e:#}");
    }
}

/// Run `send` against the persistent virtual keyboard, creating it on first
/// use, once no physical modifier is held (`policy` says how long to wait).
///
/// The modifier wait is what keeps a `Super+W` stop hotkey from
/// turning the injected keys into compositor binds: the final text is ready
/// while the user's finger is often still on Super. No key is ever sent while
/// a modifier is held. The wait runs once before `send`, which covers combos
/// (the line clear, the paste), and `send` gets `gate` for
/// [`xkb_type::KeyInjector::type_text`], which runs the same wait before
/// every key: a modifier pressed while the text is being typed pauses
/// it, and a wait that ends without a release stops it there. One probe
/// serves the whole call, so with nothing held each check is one key-state
/// read of the cached keyboards: no sleep, no event.
///
/// Returns `None`, without calling `send`, when the first wait did not end in
/// a release (or find nothing held); otherwise what `send` returned. A stop
/// at the gate is in that value (a [`Typed::StoppedAt`]), never an error, so
/// it keeps the device and never reaches the error paths of the callers. The
/// waits run inside the lock, so a second injection queues behind them
/// instead of slipping past. On a failed send the device is dropped so the
/// next call rebuilds it.
fn with_persistent_keyboard<T>(
    keys: KeystrokeSettings,
    policy: ModifierPolicy<'_>,
    send: impl FnOnce(
        &mut dyn xkb_type::KeyInjector,
        &mut dyn FnMut(usize) -> ControlFlow<()>,
    ) -> Result<T>,
) -> Result<Option<T>> {
    let KeystrokeSettings {
        key_delay,
        backend,
        spare_keycodes,
        ..
    } = keys;
    let keyboard_slot = KEYBOARD.get_or_init(|| StdMutex::new(None));
    let mut keyboard_guard = keyboard_slot
        .lock()
        .map_err(|_| anyhow::anyhow!("keyboard mutex poisoned"))?;

    if keyboard_guard.is_none() {
        // Runtime path: short settle delay. The startup prewarm in
        // `warm_keyboard` is what gives X11 time to attach its keymap;
        // we don't want every error-recovery to stall the user's typing
        // path for 1s.
        *keyboard_guard = Some(new_keyboard(
            key_delay,
            /* prewarm = */ false,
            backend,
            spare_keycodes,
        )?);
    }

    // Built here, inside the lock, once for the whole request.
    let mut probe = modifier_probe();
    if !policy
        .wait_at_target(&mut probe, keys.target)?
        .lets_keys_through()
    {
        return Ok(None);
    }

    let keyboard = keyboard_guard
        .as_mut()
        .expect("keyboard exists after initialization");
    keyboard.set_key_delay(key_delay);

    // The keyboard gate can only signal a stop. Keep a target error distinct
    // from cancellation or a held modifier, which would copy the remainder.
    let mut focus_error = None;
    let mut gate = |_next: usize| match policy.wait_at_target(&mut probe, keys.target) {
        Ok(wait) if wait.lets_keys_through() => ControlFlow::Continue(()),
        Ok(_) => ControlFlow::Break(()),
        Err(e) => {
            focus_error = Some(e);
            ControlFlow::Break(())
        }
    };
    let result = send(keyboard.as_mut(), &mut gate);
    if let Some(e) = focus_error {
        return Err(e);
    }
    if result.is_err() {
        *keyboard_guard = None;
    }
    result.map(Some)
}

/// How a keystroke request waits out a held physical modifier.
#[derive(Debug, Clone, Copy)]
enum ModifierPolicy<'a> {
    /// Batch and command mode: up to this cap (`[input] modifier_wait_ms`),
    /// no cancel.
    Capped(std::time::Duration),
    /// Streaming: no cap. `cancel` is checked on every poll, and a set flag
    /// ends the wait with [`ModifierWait::Cancelled`]. A wait that actually
    /// blocks is recorded in `tracker`.
    UntilCancelled {
        cancel: &'a AtomicBool,
        tracker: &'a TypingProgress,
    },
}

impl ModifierPolicy<'_> {
    /// Focus can change while waiting for a modifier, and the socket call
    /// can in turn outlast a new press or a cancellation.
    fn wait_at_target(
        self,
        probe: &mut impl FnMut() -> bool,
        target: Option<&crate::ratspace::Target>,
    ) -> Result<ModifierWait> {
        let mut wait = self.wait(probe);
        if let Some(target) = target {
            while wait.lets_keys_through() {
                target.verify_app()?;
                match self.wait(probe) {
                    ModifierWait::NotHeld => break,
                    next => wait = next,
                }
            }
        }
        Ok(wait)
    }

    /// One wait under this policy, reading `probe`. With nothing held it
    /// returns [`ModifierWait::NotHeld`] after that one reading.
    fn wait(self, probe: &mut impl FnMut() -> bool) -> ModifierWait {
        match self {
            Self::Capped(cap) => {
                wait_for_modifier_release(probe, Some(cap), MODIFIER_RELEASE_POLL, || false, || {})
            }
            Self::UntilCancelled { cancel, tracker } => {
                let wait = wait_for_modifier_release(
                    probe,
                    None,
                    MODIFIER_RELEASE_POLL,
                    || cancel.load(Ordering::SeqCst),
                    || tracker.begin_wait(),
                );
                tracker.advance();
                if cancel.load(Ordering::SeqCst) {
                    return ModifierWait::Cancelled;
                }
                wait
            }
        }
    }
}

/// Poll interval for [`wait_for_modifier_release`].
const MODIFIER_RELEASE_POLL: std::time::Duration = std::time::Duration::from_millis(15);

/// Pause after a held modifier is released, before the first injected key,
/// so the compositor has processed the queued physical release by then.
/// Only paid when a modifier was actually seen held.
const MODIFIER_RELEASE_SETTLE: std::time::Duration = std::time::Duration::from_millis(25);

/// Block until no physical keyboard holds a modifier, up to `cap`
/// (`[input] modifier_wait_ms`): the batch wait, for a keystroke sent outside
/// [`with_persistent_keyboard`] (the selection copy). Call before sending any
/// synthetic keystroke, and send nothing on
/// [`ModifierWait::TimedOut`]. A zero `cap` means "don't wait": one reading,
/// and a held modifier is an immediate [`ModifierWait::TimedOut`]. Takes only
/// the keyboard-cache lock, never [`KEYBOARD`], so callers may hold
/// [`KEYBOARD`] around it.
pub(crate) fn wait_for_physical_modifier_release(cap: std::time::Duration) -> ModifierWait {
    ModifierPolicy::Capped(cap).wait(&mut modifier_probe())
}

/// How [`wait_for_modifier_release`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModifierWait {
    /// Nothing was held; no wait at all.
    NotHeld,
    /// A modifier was held and released after this long.
    Released(std::time::Duration),
    /// A modifier was still held at the timeout.
    TimedOut,
    /// The wait was cancelled while a modifier was still held.
    Cancelled,
}

impl ModifierWait {
    /// Whether keys may be sent: nothing was held, or it was released.
    pub(crate) fn lets_keys_through(self) -> bool {
        matches!(self, Self::NotHeld | Self::Released(_))
    }
}

/// Block until `modifier_held` reports false, polling every `interval` for
/// at most `timeout` (`None`: no limit). Returns at once, without sleeping,
/// when nothing is held. Otherwise `on_hold` runs once, and `cancelled` is
/// checked before every poll. After a seen release it sleeps
/// [`MODIFIER_RELEASE_SETTLE`] more. The caller decides what a timeout or a
/// cancel means; it must not send keys.
fn wait_for_modifier_release(
    mut modifier_held: impl FnMut() -> bool,
    timeout: Option<std::time::Duration>,
    interval: std::time::Duration,
    mut cancelled: impl FnMut() -> bool,
    on_hold: impl FnOnce(),
) -> ModifierWait {
    if !modifier_held() {
        return ModifierWait::NotHeld;
    }
    on_hold();
    let start = std::time::Instant::now();
    loop {
        if cancelled() {
            debug!("modifier wait cancelled while a modifier key was held; sending no keys");
            return ModifierWait::Cancelled;
        }
        let elapsed = start.elapsed();
        let mut nap = interval;
        if let Some(timeout) = timeout {
            if elapsed >= timeout {
                debug!("a modifier key is still held after {timeout:?}; sending no keys");
                return ModifierWait::TimedOut;
            }
            nap = nap.min(timeout - elapsed);
        }
        std::thread::sleep(nap);
        if !modifier_held() {
            let waited = start.elapsed();
            debug!("waited {waited:?} for held modifiers to release before injecting");
            std::thread::sleep(MODIFIER_RELEASE_SETTLE);
            return ModifierWait::Released(waited);
        }
    }
}

/// Keyboards the modifier probe reads, cached across waits: opening
/// every `/dev/input` node per injection costs 100+ ms, reading a cached
/// device's key state costs microseconds.
#[cfg(not(test))]
static KEYBOARD_CACHE: OnceLock<StdMutex<whisrs::hotkey::KeyboardCache>> = OnceLock::new();

#[cfg(not(test))]
fn keyboard_cache() -> &'static StdMutex<whisrs::hotkey::KeyboardCache> {
    KEYBOARD_CACHE.get_or_init(|| {
        StdMutex::new(whisrs::hotkey::KeyboardCache::new(
            &whisrs::hotkey::OWN_DEVICE_NAMES,
        ))
    })
}

/// Sync [`KEYBOARD_CACHE`] with `/dev/input`, opening only new nodes.
#[cfg(not(test))]
fn refresh_keyboard_cache(cache: &mut whisrs::hotkey::KeyboardCache) {
    if let Err(e) = cache.refresh() {
        debug!("cannot list keyboards for modifier check: {e:#}");
    }
}

/// Fill the modifier probe's keyboard cache at startup, so the first
/// injection does not pay for opening every input device. Blocking; run it
/// off the async runtime.
#[cfg(not(test))]
pub(crate) fn prime_modifier_probe() {
    let Ok(mut cache) = keyboard_cache().lock() else {
        return;
    };
    let start = std::time::Instant::now();
    refresh_keyboard_cache(&mut cache);
    debug!(
        "modifier probe: {} keyboard(s) cached in {:?}",
        cache.keyboard_count(),
        start.elapsed()
    );
}

/// Test build: never touch the real `/dev/input`.
#[cfg(test)]
pub(crate) fn prime_modifier_probe() {}

/// The modifier probe for [`wait_for_modifier_release`]: true while any
/// physical keyboard reports a modifier down (`EVIOCGKEY`).
///
/// The keyboard cache is synced (new nodes opened, gone ones dropped) when
/// the probe is built, once per keystroke request, not per key or poll: a
/// reading is then one key-state read per cached keyboard. A device that
/// cannot be opened or read counts as not held, so without `/dev/input`
/// access this degrades to no wait rather than blocking.
#[cfg(not(test))]
fn modifier_probe() -> impl FnMut() -> bool {
    if let Ok(mut cache) = keyboard_cache().lock() {
        refresh_keyboard_cache(&mut cache);
    }
    || {
        keyboard_cache()
            .lock()
            .is_ok_and(|mut cache| cache.any_modifier_held())
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam for [`modifier_probe`]: tests must never read the real
    /// `/dev/input`. Unset means "nothing held".
    static MODIFIER_PROBE: std::cell::RefCell<Option<Box<dyn FnMut() -> bool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with `probe` as this thread's modifier probe, then unset it.
#[cfg(test)]
pub(crate) fn with_modifier_probe(probe: impl FnMut() -> bool + 'static, f: impl FnOnce()) {
    MODIFIER_PROBE.with(|p| *p.borrow_mut() = Some(Box::new(probe)));
    f();
    MODIFIER_PROBE.with(|p| *p.borrow_mut() = None);
}

#[cfg(test)]
fn modifier_probe() -> impl FnMut() -> bool {
    || MODIFIER_PROBE.with(|probe| probe.borrow_mut().as_mut().is_some_and(|f| f()))
}

/// Inject `text` at the cursor, choosing keystrokes or clipboard paste.
///
/// `at_terminal` says whether the target is a terminal, asked at most once:
/// for the paste keystroke, or at the first paste the typing makes.
///
/// With `paste = false` (default) this types via the virtual keyboard. With
/// `paste = true` it sets the clipboard, sends Ctrl+V (Ctrl+Shift+V for
/// terminals), then restores the previous clipboard — layout-independent
/// injection for compositors that lack the Wayland virtual-keyboard protocol
/// (see [`whisrs::InputConfig::paste`]). Runs in a blocking context (callers
/// wrap it in `spawn_blocking`), so the sleeps/restore use std threads.
///
/// `ClipboardBackend` is text-only, so a clipboard holding non-text content
/// (an image, a file list, ...) can't be captured and round-tripped at all.
/// If the pre-paste read fails, this falls back to typing instead of pasting
/// — overwriting the clipboard via `set_text` first and only then discovering
/// there's nothing valid to restore would destroy that content permanently,
/// which skipping the *restore* alone can't undo since the damage
/// already happened at `set_text`.
///
/// The restore is otherwise skipped, rather than clobbering the clipboard,
/// when the clipboard no longer holds the text we set — something else (the
/// user, another app) copied over it during the paste, and restoring would
/// race that copy and discard it.
///
/// With `clipboard_fallback` (see
/// [`whisrs::InputConfig::clipboard_fallback`]) the final text is left in
/// the clipboard as a manual-fix fallback for silent injection failures:
/// in typing mode it is copied after the keystrokes run, success or failure
/// (a `warn!` on copy error, never a change to the returned `Result`),
/// unless a held modifier stopped them (then the clipboard holds only the
/// untyped rest, see below); in paste mode the post-paste restore is
/// skipped entirely, so the pasted text simply stays in the clipboard. The unreadable-clipboard fallback to
/// typing above still applies in paste mode: it exists to protect non-text
/// content, and typing already delivered the text, so no clipboard write
/// happens on that degraded path.
///
/// With `clipboard_only` (see
/// [`whisrs::InputConfig::clipboard_only`]) the text is never injected at
/// all: it is written to the clipboard and the function returns. That mode
/// wins over `paste` and `clipboard_fallback` (both become no-ops), and a
/// copy failure is a hard error — the copy is the entire feature, there is
/// no injection to fall back to.
///
/// No keystroke is sent while a physical modifier is held: the check
/// runs before the first key and, when typing, before every key. A
/// modifier still down after `keys.modifier_wait` stops the keys there, and
/// the untyped rest of the text (all of it when nothing was typed, and in
/// paste mode, where the one Ctrl+V was withheld) is copied to the clipboard
/// instead, with a `warn!`. The result is [`Injection::CopiedForHeldModifier`]
/// carrying that rest, so the caller can notify. Text typed before the hold
/// stays where it landed. That copy is a hard error on failure, like
/// `clipboard_only`: it is the only place the rest went.
pub(crate) fn inject_text(
    text: &str,
    at_terminal: impl FnOnce() -> bool + Send + 'static,
    keys: KeystrokeSettings,
    paste: bool,
    clipboard_fallback: bool,
    clipboard_only: bool,
) -> Result<Injection> {
    inject_text_with_clipboard(
        text,
        at_terminal,
        keys,
        paste,
        clipboard_fallback,
        clipboard_only,
        /* clear_line = */ false,
        CLIPBOARD_RESTORE_DELAY,
        Arc::from(xkb_type::default_clipboard()),
    )
}

/// Testable core of [`inject_text`]: the clipboard and the restore delay are
/// injected so unit tests can pin the clipboard-fallback and restore policy
/// without a real clipboard (or a 500 ms wait). `clipboard` is an `Arc`
/// because the post-paste restore runs on a spawned thread, which needs
/// `'static` access; the production entry point wraps
/// `xkb_type::default_clipboard()`. `clear_line` is command mode's terminal
/// line clear, sent under the same modifier wait as the text (see
/// [`clear_line_and_inject`]).
#[allow(clippy::too_many_arguments)]
fn inject_text_with_clipboard(
    text: &str,
    at_terminal: impl FnOnce() -> bool + Send + 'static,
    keys: KeystrokeSettings,
    paste: bool,
    clipboard_fallback: bool,
    clipboard_only: bool,
    clear_line: bool,
    restore_delay: std::time::Duration,
    clipboard: Arc<dyn ClipboardBackend>,
) -> Result<Injection> {
    // Every mode, `clipboard_only` included: the clipboard text is pasted
    // somewhere eventually, and an Escape in it is as live there as here.
    let text = &*sanitize_for_injection(text);
    if clipboard_only {
        // The clipboard is the output, not the transport: nothing is
        // injected at the cursor, and a copy failure is a hard error —
        // there is no injection to fall back to.
        clipboard
            .set_text(text)
            .context("failed to set clipboard in clipboard-only mode")?;
        return Ok(Injection::Delivered);
    }

    if !paste {
        let result = type_text_with_clear(text, at_terminal, keys, clear_line);
        if let Ok(Typed::StoppedAt(typed)) = result {
            // Typing stopped at a held modifier: the clipboard gets only the
            // untyped rest, to paste after the typed part. The full copy
            // `clipboard_fallback` would make is skipped on purpose: pasting
            // it there would repeat the typed part. `typed` counts bytes of
            // this sanitized `text`, the string that was typed.
            return copy_instead_of_keystrokes(
                clipboard.as_ref(),
                untyped_rest(text, typed),
                keys.modifier_wait,
            );
        }
        if clipboard_fallback {
            // The copy is the fallback, so it must happen even when the
            // typing failed — and a copy error must never change the Result
            // the caller sees (the typing result is authoritative).
            if let Err(e) = clipboard.set_text(text) {
                warn!("failed to set clipboard fallback: {e}");
            }
        }
        return result.map(|_| Injection::Delivered);
    }

    let Some(saved) = clipboard_before_paste(clipboard.as_ref()) else {
        return match type_text_with_clear(text, at_terminal, keys, clear_line)? {
            Typed::All => Ok(Injection::Delivered),
            Typed::StoppedAt(typed) => copy_instead_of_keystrokes(
                clipboard.as_ref(),
                untyped_rest(text, typed),
                keys.modifier_wait,
            ),
        };
    };
    prepare_paste(clipboard.as_ref(), text)?;
    let paste_result = match paste_via_keyboard(at_terminal(), keys, clear_line) {
        Ok(KeystrokeOutcome::Sent) => Ok(Injection::Delivered),
        Ok(KeystrokeOutcome::ModifierHeld) => {
            // No Ctrl+V went out, and the text is already on the clipboard:
            // leave it there, skipping the restore that would take it away.
            warn_copied_instead(keys.modifier_wait, text.len());
            return Ok(Injection::CopiedForHeldModifier(text.to_string()));
        }
        Err(e) => Err(e),
    };

    if !clipboard_fallback {
        restore_after_paste(clipboard, saved, text, restore_delay);
    }
    paste_result
}

/// Leave a non-text clipboard alone and fall back to typing.
fn clipboard_before_paste(clipboard: &dyn ClipboardBackend) -> Option<String> {
    match clipboard.get_text() {
        Ok(s) => Some(s),
        Err(e) => {
            warn!("clipboard unreadable as text, typing instead of pasting: {e:#}");
            None
        }
    }
}

fn prepare_paste(clipboard: &dyn ClipboardBackend, text: &str) -> Result<()> {
    clipboard
        .set_text(text)
        .context("failed to set clipboard for paste injection")?;
    std::thread::sleep(std::time::Duration::from_millis(50));
    Ok(())
}

/// Only restore if the user hasn't copied something else in the meantime.
fn restore_after_paste(
    clipboard: Arc<dyn ClipboardBackend>,
    saved: String,
    text: &str,
    restore_delay: std::time::Duration,
) {
    let pasted_text = text.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(restore_delay);
        match clipboard.get_text() {
            Ok(current) if current == pasted_text => {
                if let Err(e) = clipboard.set_text(&saved) {
                    warn!("failed to restore clipboard: {e}");
                }
            }
            Ok(_) => {
                debug!("clipboard changed during paste injection; skipping restore");
            }
            Err(e) => {
                warn!("failed to read clipboard before restore, skipping restore: {e}");
            }
        }
    });
}

/// Command mode at a terminal: clear the prompt line (Ctrl+A, Ctrl+K), then
/// inject `text` so it replaces the highlighted command instead of being
/// appended to it. `clipboard_only` is the caller's to rule out: that mode
/// must never clear.
///
/// The clear and the text share one hold of the keyboard lock. A
/// modifier held before the clear withholds both: at the cap `text` is copied
/// to the clipboard instead, leaving the old line untouched. A modifier
/// pressed after the clear pauses the text, and at the cap the untyped
/// rest goes to the clipboard: the line is then cleared, or holds the start
/// of the rewrite, with the rest a paste away. (Paste mode checks once,
/// before the clear: see [`paste_via_keyboard`].) A clear that fails outright
/// is still best-effort: the text is injected anyway, because appending beats
/// losing it.
pub(crate) fn clear_line_and_inject(
    text: &str,
    keys: KeystrokeSettings,
    paste: bool,
    clipboard_fallback: bool,
) -> Result<Injection> {
    clear_line_and_inject_with_clipboard(
        text,
        keys,
        paste,
        clipboard_fallback,
        CLIPBOARD_RESTORE_DELAY,
        Arc::from(xkb_type::default_clipboard()),
    )
}

/// Testable core of [`clear_line_and_inject`], clipboard injected as in
/// [`inject_text_with_clipboard`].
fn clear_line_and_inject_with_clipboard(
    text: &str,
    keys: KeystrokeSettings,
    paste: bool,
    clipboard_fallback: bool,
    restore_delay: std::time::Duration,
    clipboard: Arc<dyn ClipboardBackend>,
) -> Result<Injection> {
    inject_text_with_clipboard(
        text,
        /* at_terminal = */ || true,
        keys,
        paste,
        clipboard_fallback,
        /* clipboard_only = */ false,
        /* clear_line = */ true,
        restore_delay,
        clipboard,
    )
}

pub(crate) fn warm_keyboard(
    key_delay: std::time::Duration,
    backend: InjectorBackend,
    spare_keycodes: bool,
) {
    let keyboard_slot = KEYBOARD.get_or_init(|| StdMutex::new(None));
    let Ok(mut keyboard_guard) = keyboard_slot.lock() else {
        warn!("failed to initialize virtual keyboard: keyboard mutex poisoned");
        return;
    };

    if keyboard_guard.is_some() {
        return;
    }

    // Startup path: long settle delay so X11 has time to process
    // MappingNotify and attach the device keymap before the first key.
    match new_keyboard(
        key_delay,
        /* prewarm = */ true,
        backend,
        spare_keycodes,
    ) {
        Ok(kb) => {
            *keyboard_guard = Some(kb);
            info!("virtual keyboard initialized");
        }
        Err(e) => {
            warn!("failed to initialize virtual keyboard: {e:#}");
        }
    }
}

/// Build the uinput (evdev) keyboard, mapping the common permission failure
/// to an actionable message. `prewarm` adds a settle delay so X11 attaches
/// the device keymap before the first keystroke.
fn new_uinput_keyboard(
    key_delay: std::time::Duration,
    prewarm: bool,
) -> Result<Box<dyn xkb_type::KeyInjector>> {
    let result = if prewarm {
        xkb_type::Keyboard::new_prewarm(key_delay)
    } else {
        xkb_type::Keyboard::new(key_delay)
    };
    match result {
        Ok(kb) => Ok(Box::new(kb)),
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains("Permission denied") || msg.contains("permission") {
                let fix = whisrs::config::setup::uinput::declarative_fix()
                    .unwrap_or("Fix: sudo usermod -aG input $USER");
                anyhow::bail!("Cannot open /dev/uinput: permission denied.\n{fix}");
            }
            Err(e.context("failed to create virtual keyboard"))
        }
    }
}

/// Construct the configured keyboard-injection backend.
///
/// `Auto` prefers the layout-independent Wayland virtual keyboard when a
/// Wayland session is detected, falling back to uinput when the compositor
/// lacks `zwp_virtual_keyboard_v1`. XTEST is never picked by `Auto`: it is
/// opt-in (`backend = "xtest"`) and refuses to start on Xwayland and when
/// an XKB option moved Shift or Ctrl. `prewarm` only affects the uinput
/// path (the Wayland backend ships its own keymap and XTEST creates no
/// device, so no settle delay is needed).
/// `spare_keycodes` only affects XTEST.
fn new_keyboard(
    key_delay: std::time::Duration,
    prewarm: bool,
    backend: InjectorBackend,
    spare_keycodes: bool,
) -> Result<Box<dyn xkb_type::KeyInjector>> {
    match backend {
        InjectorBackend::Uinput => new_uinput_keyboard(key_delay, prewarm),
        InjectorBackend::WaylandVk => {
            let kb = xkb_type::wayland_vk::WaylandVkKeyboard::new(key_delay)?;
            info!("using wayland virtual-keyboard injection backend");
            Ok(Box::new(kb))
        }
        InjectorBackend::Xtest => {
            let mut kb = xkb_type::Keyboard::new_xtest(key_delay)?;
            kb.set_spare_keycodes(spare_keycodes);
            info!("using X11 XTEST injection backend (spare keycodes: {spare_keycodes})");
            Ok(Box::new(kb))
        }
        InjectorBackend::Auto => {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                match xkb_type::wayland_vk::WaylandVkKeyboard::new(key_delay) {
                    Ok(kb) => {
                        info!("using wayland virtual-keyboard injection backend");
                        return Ok(Box::new(kb));
                    }
                    Err(e) => {
                        warn!(
                            "wayland virtual-keyboard unavailable, falling back to uinput: {e:#}"
                        );
                    }
                }
            }
            new_uinput_keyboard(key_delay, prewarm)
        }
    }
}

/// Whole-identifier terminal matches, lowercased. Covers both the bare X11
/// WM_CLASS class form (`Alacritty`, `st-256color`) and the reverse-DNS
/// Wayland app_id form (`org.gnome.Terminal`).
///
/// Matching is exact, never substring: a substring match on `"st"` would
/// hit `steam`, `Postman` and `systemsettings`, and command mode would then
/// wipe the whole GUI text field with Ctrl+A/Ctrl+K.
///
/// Provenance notes for the entries we could not capture at runtime:
/// - `waveterm`, `tabby` — source-derived only, no runtime capture.
/// - `dev.warp.warp` — unverified, from secondary sources only.
/// - `org.xfce.terminal`, `org.contourterminal.contour` — speculative and
///   defensive; the strings we did verify are `xfce4-terminal` and `contour`.
/// - st sets its class from `opt_class ? opt_class : termname`, and shipped
///   `config.def.h` sets `termname = "st-256color"` — so vanilla st reports
///   `st-256color`, and bare `st` needs a patch or `-c st`. The enumerated
///   `st-*` entries cover the common termnames (`st-mono` is defensive; it is
///   absent from local ncurses terminfo). A build with a custom `termname` or
///   `-c` class will not match and needs a user-level override.
const TERMINAL_CLASSES: &[&str] = &[
    "alacritty",
    "blackbox-terminal",
    "contour",
    "cool-retro-term",
    "deepin-terminal",
    "foot",
    "footclient",
    "ghostty",
    "ghostty-debug",
    "gnome-terminal",
    "gnome-terminal-server",
    "guake",
    // `hyper` is a generic word; safe only because matching is whole-string.
    "hyper",
    "kgx",
    "kitty",
    "koi8rxterm",
    "konsole",
    "lxterminal",
    "mate-terminal",
    "mlterm",
    "ptyxis",
    "qterminal",
    "rio",
    "roxterm",
    "rxvt",
    "rxvt-unicode",
    "sakura",
    "st",
    "st-16color",
    "st-256color",
    "st-direct",
    "st-mono",
    "tabby",
    "terminator",
    "terminology",
    "termite",
    "tilix",
    "urxvt",
    "urxvtc",
    "uxterm",
    "waveterm",
    "wezterm",
    "xfce4-terminal",
    "xterm",
    "yakuake",
    // reverse-DNS app_ids
    "com.gexperts.tilix",
    "com.mitchellh.ghostty",
    "com.mitchellh.ghostty-debug",
    "com.raggesilver.blackbox",
    "dev.warp.warp",
    // full entry, not a leaf: `terminal` is an excluded generic leaf
    "io.elementary.terminal",
    "org.contourterminal.contour",
    "org.gnome.console",
    "org.gnome.console.devel",
    "org.gnome.ptyxis",
    "org.gnome.terminal",
    "org.kde.konsole",
    "org.kde.yakuake",
    "org.wezfurlong.wezterm",
    "org.xfce.terminal",
];

/// Distinctive leaf names, matched after stripping a reverse-DNS prefix, so
/// repackaged/forked app_ids (e.g. `io.example.Ghostty`) still resolve.
///
/// Deliberately EXCLUDES generic leaves — `terminal`, `console`, `warp`,
/// `wave`, `rio`, `st`, `foot`, `tabby`, `blackbox`, `contour`. The exclusion
/// applies only to the dotted/leaf form; several of these still match as whole
/// identifiers at stage 1 (`st`, `foot`, `rio`, `tabby`, `contour`). One
/// collision is demonstrated: `app.drey.Warp` (leaf `warp`) is GNOME's Magic
/// Wormhole client, not Warp Terminal. The rest are precautionary, not against
/// a known clash: they are generic enough that any vendor could ship a
/// non-terminal whose app_id ends in `.Contour`, `.BlackBox`, `.Terminal` or
/// `.Console` — a payment terminal, a serial console, a web console.
const TERMINAL_LEAF_CLASSES: &[&str] = &[
    "alacritty",
    "cool-retro-term",
    "ghostty",
    "ghostty-debug",
    "guake",
    "kitty",
    "konsole",
    "ptyxis",
    "qterminal",
    "tilix",
    "waveterm",
    "wezterm",
    "yakuake",
];

/// Check if a window class corresponds to a terminal emulator.
///
/// A false positive here is destructive (command mode clears the line), while a
/// false negative merely degrades to plain injection — so every stage matches
/// on whole identifiers or whole dot-segments, never on substrings.
///
/// `user_classes` is `[input] terminal_classes`: the opt-in escape hatch for
/// the classes the built-in list cannot know about — an `st` build with a
/// custom `termname`, and scratchpad/dropdown classes like `Alacritty-float`.
/// It is checked *alongside* the built-in list, and only as a whole
/// identifier:
///
/// - Case-insensitive, like the built-in path, because compositors disagree on
///   casing (`Alacritty` on X11, `alacritty` elsewhere) and a config entry
///   should not have to guess.
/// - **Not** run through the leaf stage below. The leaf stage exists to rescue
///   app_ids the user never had to think about; a user entry is already the
///   exact string they read off `hyprctl activewindow`. Leaf-matching it would
///   turn a one-word entry into a whole-namespace wildcard — listing `warp`
///   would then also match `app.drey.Warp`, GNOME's Magic Wormhole client,
///   which is the destructive direction. An entry that *is* a dotted app_id
///   still matches that app_id exactly, so nothing is out of reach: it just
///   has to be named.
/// - Free to name a class the leaf set deliberately excludes (`warp`, `st`,
///   `terminal`, ...). Whole-identifier matching keeps that scoped to the one
///   window class the user actually opted into, so honoring it costs nothing
///   the exclusions were protecting.
pub(crate) fn is_terminal_class(class: &str, user_classes: &[String]) -> bool {
    let lower = class.trim().to_ascii_lowercase();
    if lower.is_empty() {
        debug!("is_terminal_class({class:?}): false (empty class)");
        return false;
    }
    // Stage 1: whole-identifier exact match against the built-in list.
    if TERMINAL_CLASSES.contains(&lower.as_str()) {
        debug!("is_terminal_class({class:?}): true (built-in whole identifier)");
        return true;
    }
    // Stage 2: whole-identifier exact match against the user's list. Entries
    // are trimmed for the same reason the class is; a blank entry can never
    // match, because an empty class returned above.
    if user_classes
        .iter()
        .any(|entry| entry.trim().eq_ignore_ascii_case(&lower))
    {
        debug!("is_terminal_class({class:?}): true (user terminal_classes entry)");
        return true;
    }
    // Stage 3: exact match on the last dot-segment, so repackaged reverse-DNS
    // app_ids still resolve. Only applies to dotted identifiers; a bare class
    // must appear in TERMINAL_CLASSES verbatim. Built-in leaves only — see the
    // doc comment for why user entries stop at stage 2.
    if let Some((_, leaf)) = lower.rsplit_once('.') {
        if TERMINAL_LEAF_CLASSES.contains(&leaf) {
            debug!("is_terminal_class({class:?}): true (built-in leaf {leaf:?})");
            return true;
        }
    }
    debug!("is_terminal_class({class:?}): false (no match in built-in list, user list, or built-in leaves)");
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[input] terminal_classes` as the daemon hands it over.
    fn user(classes: &[&str]) -> Vec<String> {
        classes.iter().map(|c| c.to_string()).collect()
    }

    const TERMINAL: bool = true;
    const NOT_A_TERMINAL: bool = false;

    /// `[input] clipboard_only`: the reply is copied, never typed or pasted.
    const CLIPBOARD_ONLY: bool = true;
    /// The default: the reply is typed (or pasted) into the focused window.
    const INJECTING: bool = false;

    /// Cleaning does not depend on the target or on `clipboard_only`: padding
    /// and a wrapping fence, with or without a language tag, go in every
    /// case, so a fenced one-line command is injected anywhere. Only the
    /// multi-line verdict is conditional.
    #[test]
    fn cleaning_is_unconditional() {
        for (reply, cleaned) in [
            ("  \n  Wo ist der Bahnhof?  \n", "Wo ist der Bahnhof?"),
            ("```\nsudo pacman -S steam\n```\n", "sudo pacman -S steam"),
            ("```bash\nsudo pacman -S steam\n```", "sudo pacman -S steam"),
        ] {
            for target in [TERMINAL, NOT_A_TERMINAL] {
                for mode in [INJECTING, CLIPBOARD_ONLY] {
                    assert_eq!(
                        prepare_llm_injection(reply, target, mode),
                        LlmInjection::Inject(cleaned.to_string()),
                        "{reply:?} at is_terminal = {target}, clipboard_only = {mode}"
                    );
                }
            }
        }
    }

    /// The hazard: a line break typed at a shell prompt is an Enter that runs
    /// a command the user has not read. Refused, with the text handed back for
    /// the history log rather than dropped.
    #[test]
    fn multi_line_output_is_refused_at_a_terminal() {
        assert_eq!(
            prepare_llm_injection("```sh\ncd /tmp\nrm -rf x\n```", TERMINAL, INJECTING),
            LlmInjection::RefusedMultiLine("cd /tmp\nrm -rf x".to_string()),
            "the refusal must carry the cleaned text, not drop it"
        );
    }

    /// `[input] clipboard_only` sends no keystroke at all, so a line
    /// break has nothing to submit and refusing would only keep the reply out
    /// of the clipboard the user asked for. Not refused, at a terminal or
    /// anywhere else, and still cleaned: the fence goes and CRLF becomes `\n`
    /// before the text is copied.
    #[test]
    fn multi_line_output_is_not_refused_under_clipboard_only() {
        for target in [TERMINAL, NOT_A_TERMINAL] {
            assert_eq!(
                prepare_llm_injection("```sh\ncd /tmp\nrm -rf x\n```", target, CLIPBOARD_ONLY),
                LlmInjection::Inject("cd /tmp\nrm -rf x".to_string()),
                "a fenced multi-line reply is unwrapped, not refused: is_terminal = {target}"
            );
            assert_eq!(
                prepare_llm_injection("echo one\r\necho two", target, CLIPBOARD_ONLY),
                LlmInjection::Inject("echo one\necho two".to_string()),
                "a CRLF reply is normalized, not refused: is_terminal = {target}"
            );
        }
    }

    /// The correction that makes the gate shareable: refusing *all* multi-line
    /// output would break the llm-command uses that produce it on purpose — a
    /// translated paragraph, a drafted email, a reformatted list. Away from a
    /// terminal there is nothing to submit, so it is injected normally.
    #[test]
    fn multi_line_output_is_injected_when_the_target_is_not_a_terminal() {
        let email = "Hi Sam,\n\nThe kitchen tap is leaking.\n\nThanks,\nAlex";
        assert_eq!(
            prepare_llm_injection(email, NOT_A_TERMINAL, INJECTING),
            LlmInjection::Inject(email.to_string())
        );
        assert_eq!(
            prepare_llm_injection(
                "```python\ndef f():\n    return 1\n```",
                NOT_A_TERMINAL,
                INJECTING
            ),
            LlmInjection::Inject("def f():\n    return 1".to_string()),
            "the fence still goes; only the refusal is terminal-only"
        );
    }

    /// CRLF and a bare CR are normalized before the verdict, so a `\r` can
    /// never slip through to the keymap (which taps it as a real Enter). At a
    /// terminal that means refused, not silently typed.
    #[test]
    fn carriage_returns_are_normalized_before_the_verdict() {
        assert_eq!(
            prepare_llm_injection("echo one\r\necho two", TERMINAL, INJECTING),
            LlmInjection::RefusedMultiLine("echo one\necho two".to_string())
        );
        assert_eq!(
            prepare_llm_injection("echo one\recho two", TERMINAL, INJECTING),
            LlmInjection::RefusedMultiLine("echo one\necho two".to_string())
        );
        // A trailing CRLF is padding on a single-line answer, not a second line.
        assert_eq!(
            prepare_llm_injection("sudo pacman -S steam\r\n", TERMINAL, INJECTING),
            LlmInjection::Inject("sudo pacman -S steam".to_string())
        );
    }

    /// Content on the fence line is never dropped, so such a reply stays
    /// multi-line and a terminal target refuses it — the user is told rather
    /// than handed a different command from the one the model wrote.
    #[test]
    fn a_fence_line_carrying_content_is_refused_not_truncated() {
        let LlmInjection::RefusedMultiLine(text) =
            prepare_llm_injection("```bash echo hi\nrm -rf /tmp/x\n```", TERMINAL, INJECTING)
        else {
            panic!("a reply with content on the fence line is multi-line");
        };
        assert!(
            text.contains("echo hi"),
            "content on the fence line must survive, got {text:?}"
        );
    }

    /// Nothing usable came back. Reported as its own outcome so the caller
    /// toasts instead of injecting nothing and logging an empty entry. Also
    /// under `clipboard_only`, where the alternative is copying an empty
    /// string over whatever the user had in the clipboard.
    #[test]
    fn an_unusable_reply_is_reported_as_empty() {
        for reply in ["", "   ", "\n\t\n", "\r\n", "```\n```", "```bash\n\n```"] {
            for target in [TERMINAL, NOT_A_TERMINAL] {
                for mode in [INJECTING, CLIPBOARD_ONLY] {
                    assert_eq!(
                        prepare_llm_injection(reply, target, mode),
                        LlmInjection::Empty,
                        "{reply:?} at is_terminal = {target}, clipboard_only = {mode}"
                    );
                }
            }
        }
    }

    /// Real-world strings, in the casing a compositor hands them to us: bare
    /// X11 WM_CLASS classes and reverse-DNS Wayland app_ids.
    #[test]
    fn terminal_classes_match() {
        for class in [
            "st",
            "st-256color",
            "st-direct",
            "gnome-terminal",
            "gnome-terminal-server",
            "org.gnome.Terminal",
            "org.gnome.Console",
            "org.gnome.Console.Devel",
            "kgx",
            "footclient",
            "foot",
            "konsole",
            "org.kde.konsole",
            "org.kde.yakuake",
            "org.wezfurlong.wezterm",
            "org.xfce.terminal",
            "org.contourterminal.contour",
            "com.mitchellh.ghostty",
            "com.mitchellh.ghostty-debug",
            "com.raggesilver.blackbox",
            "dev.warp.warp",
            "ghostty",
            "blackbox-terminal",
            "contour",
            "guake",
            "kitty",
            "rio",
            "rxvt",
            "sakura",
            "tabby",
            "termite",
            "tilix",
            "urxvtc",
            "waveterm",
            "wezterm",
            "xterm",
            "yakuake",
            "qterminal",
            "Alacritty",
            "cool-retro-term",
            "xfce4-terminal",
            "urxvt",
            "rxvt-unicode",
            "URxvt",
            "io.example.Ghostty",
            "Terminator",
            "Com.gexperts.Tilix",
            "uxterm",
            "koi8rxterm",
            "lxterminal",
            "roxterm",
            "ptyxis",
            "org.gnome.Ptyxis",
            "mate-terminal",
            "deepin-terminal",
            "io.elementary.terminal",
            "terminology",
            "mlterm",
            "hyper",
        ] {
            assert!(
                is_terminal_class(class, &[]),
                "{class} is a terminal but is_terminal_class says it is not"
            );
        }
    }

    /// No entry may rot into dead weight: stage 1 must match every one of its
    /// own strings.
    #[test]
    fn every_terminal_class_entry_matches() {
        for class in TERMINAL_CLASSES {
            assert!(
                is_terminal_class(class, &[]),
                "{class} is in TERMINAL_CLASSES but is_terminal_class says it is not a terminal"
            );
        }
    }

    /// Same for stage 2, exercised through a reverse-DNS prefix.
    #[test]
    fn every_terminal_leaf_class_entry_matches() {
        for leaf in TERMINAL_LEAF_CLASSES {
            let class = format!("io.example.{leaf}");
            assert!(
                is_terminal_class(&class, &[]),
                "{class} should match via TERMINAL_LEAF_CLASSES but does not"
            );
            // Stage 2 only fires on dotted identifiers, so the bare class form
            // is matched solely by TERMINAL_CLASSES. A leaf-only entry would
            // leave bare `{leaf}` unmatched — a silent false negative.
            assert!(
                TERMINAL_CLASSES.contains(leaf),
                "{leaf} is in TERMINAL_LEAF_CLASSES but not TERMINAL_CLASSES, so the bare class form `{leaf}` would not match"
            );
        }
    }

    /// The generics the leaf set deliberately omits. Adding any of these to
    /// `TERMINAL_LEAF_CLASSES` is the most destructive edit possible here, so
    /// pin every one of them false.
    #[test]
    fn excluded_generic_leaves_do_not_match() {
        for class in [
            "io.example.Terminal",
            "com.foo.Console",
            "x.y.st",
            "a.b.foot",
            "x.y.tabby",
            "a.b.rio",
            "com.mapbox.contour",
            "com.example.BlackBox",
            "app.drey.Warp",
            "com.example.Wave",
        ] {
            assert!(
                !is_terminal_class(class, &[]),
                "{class} is not a terminal but is_terminal_class says it is"
            );
        }
    }

    /// The `<base>-<suffix>` rule is enumerated, not open-ended: only the st
    /// `termname` values we list and the ghostty debug build match.
    #[test]
    fn hyphen_suffixes_are_enumerated_not_open_ended() {
        for class in [
            "st-link",
            "st-lite",
            "st-jerry",
            "st-",
            "st--",
            "ghostty-foo",
        ] {
            assert!(
                !is_terminal_class(class, &[]),
                "{class} is not a known terminal class but is_terminal_class says it is"
            );
        }
        for class in [
            "st-256color",
            "st-direct",
            "st-16color",
            "st-mono",
            "ghostty-debug",
            "com.mitchellh.ghostty-debug",
        ] {
            assert!(
                is_terminal_class(class, &[]),
                "{class} is a terminal but is_terminal_class says it is not"
            );
        }
    }

    /// The destructive direction: anything matched here gets Ctrl+A/Ctrl+K sent
    /// into it by command mode, which empties a GUI text field.
    #[test]
    fn non_terminal_classes_do_not_match() {
        for class in [
            "steam",
            "Steam",
            "Postman",
            "systemsettings",
            "gnome-system-monitor",
            "com.obsproject.Studio",
            "libreoffice-startcenter",
            "org.gnome.Settings",
            "obsidian",
            "code",
            "firefox",
            "Gnome-terminal-preferences",
            "org.gnome.Terminal.Preferences",
            "jconsole",
            "foot-server",
            "kitty-open",
            "assistant",
            "linguist",
            "lstopo",
            "xfce4-terminal-emulator",
            "Stremio",
            "standardnotes",
            // Only `blackbox-terminal` is a class, and `blackbox` is no leaf.
            "blackbox",
            "",
            "   ",
        ] {
            assert!(
                !is_terminal_class(class, &[]),
                "{class:?} is not a terminal but is_terminal_class says it is"
            );
        }
    }

    /// `[input] terminal_classes` entries match the whole class, in either
    /// casing: the compositor's (X11 hands us `Alacritty-float`) and the
    /// user's (they may have typed it lowercase, or with stray spaces). The
    /// classes they are for match nothing built in: an st build with its own
    /// `termname` in `config.h`, and scratchpad and dropdown classes, which
    /// exact matching never catches on its own.
    #[test]
    fn user_terminal_classes_match_whole_identifiers_case_insensitively() {
        let extra = user(&[
            "st-mytermname",
            "st-solarized",
            "mysuckless-term",
            "  Alacritty-float  ",
            "kitty-dropdown",
            "wezterm-quake",
        ]);
        for class in [
            "st-mytermname",
            "ST-MYTERMNAME",
            "st-solarized",
            "mysuckless-term",
            "Alacritty-float",
            "alacritty-float",
            "ALACRITTY-FLOAT",
            "  alacritty-float  ",
            "kitty-dropdown",
            "Kitty-Dropdown",
            "wezterm-quake",
        ] {
            assert!(
                is_terminal_class(class, &extra),
                "{class:?} is listed in terminal_classes but is_terminal_class says it is not a terminal"
            );
            assert!(
                !is_terminal_class(class, &[]),
                "{class:?} is not a built-in class; the built-in list must stay conservative"
            );
        }
    }

    /// A user entry is never matched as a substring. Someone who
    /// lists a short generic name gets exactly that window class, nothing
    /// that merely contains it.
    #[test]
    fn user_entries_are_never_substring_matched() {
        let extra = user(&["st", "float", "term"]);
        for class in [
            "steam",
            "Postman",
            "systemsettings",
            "com.obsproject.Studio",
            "libreoffice-startcenter",
            "floating-window",
            "Alacritty-float",
            "terminal-preferences",
        ] {
            assert!(
                !is_terminal_class(class, &extra),
                "{class} only contains a terminal_classes entry; it must not match"
            );
        }
        // The entries themselves still match, as whole identifiers.
        for class in ["st", "float", "term"] {
            assert!(is_terminal_class(class, &extra));
        }
    }

    /// User entries stop at the whole-identifier stage. They are never
    /// leaf-matched in either direction, so a one-word entry can never turn
    /// into a whole-namespace wildcard over the generic leaves the built-in
    /// set deliberately excludes.
    #[test]
    fn user_entries_do_not_go_through_the_leaf_stage() {
        // `warp` is an excluded leaf: `app.drey.Warp` is GNOME's Magic
        // Wormhole client. Listing the bare word must not drag it in.
        let bare = user(&["warp"]);
        assert!(is_terminal_class("warp", &bare));
        assert!(!is_terminal_class("app.drey.Warp", &bare));
        assert!(!is_terminal_class("dev.example.warp", &bare));

        // Naming the full app_id is honored: it is exact, and the user opted
        // into that one class explicitly.
        let dotted = user(&["dev.example.warp"]);
        assert!(is_terminal_class("dev.example.warp", &dotted));
        assert!(!is_terminal_class("app.drey.Warp", &dotted));

        // Same in the other direction: a dotted entry does not match the bare
        // leaf, and the other excluded generics behave identically.
        assert!(!is_terminal_class("myterm", &user(&["com.example.myterm"])));
        for (entry, class) in [
            ("terminal", "com.paymentco.Terminal"),
            ("console", "org.example.Console"),
            ("blackbox", "com.example.BlackBox"),
        ] {
            assert!(
                !is_terminal_class(class, &user(&[entry])),
                "{class} must not match on a bare `{entry}` entry"
            );
        }
    }

    /// The default: an empty list is exactly today's behavior, and a list
    /// that names something unrelated changes no built-in verdict — in
    /// either direction.
    #[test]
    fn user_list_never_changes_the_builtin_verdicts() {
        let unrelated = user(&["Alacritty-float", "st-mytermname"]);
        for class in [
            "alacritty",
            "org.gnome.Terminal",
            "st-256color",
            "io.example.Ghostty",
            "hyper",
        ] {
            assert!(is_terminal_class(class, &[]), "{class} regressed at &[]");
            assert!(
                is_terminal_class(class, &unrelated),
                "{class} regressed with an unrelated terminal_classes list"
            );
        }
        for class in [
            "steam",
            "Postman",
            "systemsettings",
            "com.obsproject.Studio",
            "app.drey.Warp",
            "st-link",
            "",
            "   ",
        ] {
            assert!(
                !is_terminal_class(class, &[]),
                "{class:?} must not match with no user classes"
            );
            assert!(
                !is_terminal_class(class, &unrelated),
                "{class:?} must not match because of an unrelated terminal_classes entry"
            );
        }
    }

    /// A blank or whitespace-only entry is inert. It must not match the empty
    /// class, and above all it must not match everything.
    #[test]
    fn blank_user_entries_are_inert() {
        let blanks = user(&["", "   ", "\t"]);
        for class in ["", "   ", "steam", "firefox", "org.gnome.Settings"] {
            assert!(
                !is_terminal_class(class, &blanks),
                "{class:?} matched a blank terminal_classes entry"
            );
        }
    }

    /// End to end through the config type: an `[input]` table written before
    /// the key existed still parses, and the parsed list is what the daemon
    /// hands to `is_terminal_class`.
    #[test]
    fn terminal_classes_parses_from_the_input_table() {
        let old: whisrs::InputConfig = toml::from_str("key_delay_ms = 2\npaste = true\n").unwrap();
        assert!(old.terminal_classes.is_empty());
        assert!(!is_terminal_class("Alacritty-float", &old.terminal_classes));

        let new: whisrs::InputConfig =
            toml::from_str("terminal_classes = [\"Alacritty-float\", \"st-mytermname\"]\n")
                .unwrap();
        assert_eq!(new.terminal_classes, ["Alacritty-float", "st-mytermname"]);
        assert!(is_terminal_class("alacritty-float", &new.terminal_classes));
        assert!(is_terminal_class("st-mytermname", &new.terminal_classes));
        assert!(!is_terminal_class("steam", &new.terminal_classes));
    }

    // ---------------------------------------------------------------------
    // `inject_text` clipboard-fallback policy
    // ---------------------------------------------------------------------

    /// Serializes the injection tests: they swap a mock keyboard into the
    /// process-global `KEYBOARD` slot, and two tests doing that concurrently
    /// could install over each other.
    static KEYBOARD_TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// Scripted clipboard double, following the pattern from the
    /// `selection.rs` tests: `texts` is the sequence of `get_text` results
    /// (each call consumes the front entry; the last entry is sticky),
    /// `writes` records every `set_text` so tests can assert the
    /// fallback/restore policy byte-for-byte — including that nothing is
    /// ever written. An empty `texts` list makes any `get_text` panic, which
    /// is itself an assertion in the typing tests below (typing mode must
    /// never read the clipboard).
    struct ScriptedClipboard {
        texts: StdMutex<Vec<Option<String>>>,
        writes: StdMutex<Vec<String>>,
        fail_writes: bool,
    }

    impl ScriptedClipboard {
        fn new(texts: &[Option<&str>]) -> Self {
            Self {
                texts: StdMutex::new(texts.iter().map(|t| t.map(String::from)).collect()),
                writes: StdMutex::new(Vec::new()),
                fail_writes: false,
            }
        }

        fn writes(&self) -> Vec<String> {
            self.writes.lock().unwrap().clone()
        }
    }

    impl ClipboardBackend for ScriptedClipboard {
        fn get_text(&self) -> anyhow::Result<String> {
            let mut texts = self.texts.lock().unwrap();
            assert!(!texts.is_empty(), "get_text called with no scripted result");
            let head = if texts.len() > 1 {
                texts.remove(0)
            } else {
                texts[0].clone()
            };
            head.ok_or_else(|| anyhow::anyhow!("clipboard holds non-text content"))
        }

        fn set_text(&self, text: &str) -> anyhow::Result<()> {
            if self.fail_writes {
                return Err(anyhow::anyhow!("mock clipboard write failure"));
            }
            self.writes.lock().unwrap().push(text.to_string());
            Ok(())
        }

        fn get_primary_selection(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// Scripted keyboard double: records typed text and paste combos instead
    /// of opening /dev/uinput. `fail_typing` makes `type_text` error, to
    /// exercise the "copy even when typing fails" fallback contract.
    /// `typed` gets what each `type_text` call typed (only the typed prefix
    /// when the gate stopped it; nothing when it stopped before the first
    /// character). `events` logs every keystroke in order (`"key"` per typed
    /// character, `"combo"` per combo), shared with the modifier probe tests
    /// so they can see what ran when. A run of non-ASCII characters stands
    /// for one paste of characters the layout lacks: `pasted_with` gets the
    /// keys of each, from the last [`xkb_type::KeyInjector::set_paste_keys`]
    /// source, asked at the first paste after it (Ctrl+V when none was set).
    #[derive(Default, Clone)]
    struct MockKeyboard {
        typed: Arc<StdMutex<Vec<String>>>,
        paste_combos: Arc<StdMutex<usize>>,
        events: Arc<StdMutex<Vec<&'static str>>>,
        fail_typing: bool,
        paste_source: Arc<StdMutex<Option<xkb_type::PasteKeys>>>,
        paste_keys: Arc<StdMutex<Option<Vec<evdev::Key>>>>,
        pasted_with: Arc<StdMutex<Vec<Vec<evdev::Key>>>>,
    }

    impl MockKeyboard {
        fn paste(&self) {
            if let Some(source) = self.paste_source.lock().unwrap().take() {
                *self.paste_keys.lock().unwrap() = Some(source());
            }
            let keys = self.paste_keys.lock().unwrap().clone();
            let keys = keys.unwrap_or_else(|| paste_combo(false).to_vec());
            self.pasted_with.lock().unwrap().push(keys);
        }
    }

    impl xkb_type::KeyInjector for MockKeyboard {
        /// Asks the gate before every character, like the real backends.
        fn type_text(
            &mut self,
            text: &str,
            gate: &mut dyn FnMut(usize) -> ControlFlow<()>,
        ) -> anyhow::Result<Typed> {
            if self.fail_typing {
                return Err(anyhow::anyhow!("mock typing failure"));
            }
            let mut typed = String::new();
            let mut outcome = Typed::All;
            for (at, ch) in text.char_indices() {
                if gate(at).is_break() {
                    outcome = Typed::StoppedAt(at);
                    break;
                }
                self.events.lock().unwrap().push("key");
                if !ch.is_ascii() && !typed.ends_with(|c: char| !c.is_ascii()) {
                    self.paste();
                }
                typed.push(ch);
            }
            if !typed.is_empty() {
                self.typed.lock().unwrap().push(typed);
            }
            Ok(outcome)
        }

        fn backspace(&mut self, _count: usize) -> anyhow::Result<()> {
            Ok(())
        }

        fn send_combo(&mut self, _keys: &[evdev::Key]) -> anyhow::Result<()> {
            self.events.lock().unwrap().push("combo");
            *self.paste_combos.lock().unwrap() += 1;
            Ok(())
        }

        fn set_key_delay(&mut self, _delay: std::time::Duration) {}

        fn set_paste_keys(&mut self, keys: xkb_type::PasteKeys) {
            *self.paste_source.lock().unwrap() = Some(keys);
        }
    }

    /// Run `f` with `keyboard` installed as the persistent virtual keyboard,
    /// restoring whatever occupied the slot before (a previous test's mock,
    /// or the real device slot) afterwards, all under [`KEYBOARD_TEST_LOCK`].
    fn with_keyboard<T>(keyboard: MockKeyboard, f: impl FnOnce() -> T) -> T {
        let _lock = KEYBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let slot = KEYBOARD.get_or_init(|| StdMutex::new(None));
        let mut guard = slot.lock().unwrap();
        let previous = guard.take();
        *guard = Some(Box::new(keyboard));
        drop(guard);
        let out = f();
        let mut guard = slot.lock().unwrap();
        *guard = previous;
        out
    }

    /// [`with_modifier_probe`] for an `f` that returns a value.
    fn probed<T>(probe: impl FnMut() -> bool + 'static, f: impl FnOnce() -> T) -> T {
        let mut out = None;
        with_modifier_probe(probe, || out = Some(f()));
        out.expect("with_modifier_probe runs f")
    }

    /// Keystroke settings for tests: a 1 ms key delay and a 200 ms modifier
    /// cap, so a "held forever" probe times out quickly while a probe held
    /// for a few 15 ms polls still releases well inside it.
    fn test_keys() -> KeystrokeSettings<'static> {
        test_keys_waiting(std::time::Duration::from_millis(200))
    }

    fn test_keys_waiting(modifier_wait: std::time::Duration) -> KeystrokeSettings<'static> {
        KeystrokeSettings {
            target: None,
            key_delay: std::time::Duration::from_millis(1),
            backend: InjectorBackend::Uinput,
            spare_keycodes: false,
            modifier_wait,
        }
    }

    /// The `[input]` delivery settings: `paste`, `clipboard_fallback` and
    /// `clipboard_only`.
    #[derive(Clone, Copy)]
    struct Mode {
        paste: bool,
        clipboard_fallback: bool,
        clipboard_only: bool,
    }

    /// The default: typed, the clipboard untouched.
    const TYPING: Mode = Mode {
        paste: false,
        clipboard_fallback: false,
        clipboard_only: false,
    };
    const TYPING_WITH_FALLBACK: Mode = Mode {
        clipboard_fallback: true,
        ..TYPING
    };
    const PASTE: Mode = Mode {
        paste: true,
        ..TYPING
    };
    const PASTE_WITH_FALLBACK: Mode = Mode {
        paste: true,
        clipboard_fallback: true,
        ..TYPING
    };
    const COPY_ONLY: Mode = Mode {
        clipboard_only: true,
        ..TYPING
    };
    /// `clipboard_only` with `paste` on too, which it overrides.
    const COPY_ONLY_OVER_PASTE: Mode = Mode {
        paste: true,
        ..COPY_ONLY
    };

    /// Run the testable inject core with a mock keyboard installed and a
    /// near-zero restore delay, then give any spawned restore thread time to
    /// land before returning. Generic over the concrete clipboard type so
    /// tests keep typed access to the recording mock after the call.
    fn inject<C: ClipboardBackend + 'static>(
        keyboard: MockKeyboard,
        clipboard: &Arc<C>,
        text: &str,
        mode: Mode,
    ) -> anyhow::Result<Injection> {
        inject_with_keys(test_keys(), keyboard, clipboard, text, mode)
    }

    /// [`inject`] with explicit keystroke settings (for the modifier cap).
    fn inject_with_keys<C: ClipboardBackend + 'static>(
        keys: KeystrokeSettings,
        keyboard: MockKeyboard,
        clipboard: &Arc<C>,
        text: &str,
        mode: Mode,
    ) -> anyhow::Result<Injection> {
        with_keyboard(keyboard, || {
            let result = inject_text_with_clipboard(
                text,
                /* at_terminal = */ || false,
                keys,
                mode.paste,
                mode.clipboard_fallback,
                mode.clipboard_only,
                /* clear_line = */ false,
                std::time::Duration::from_millis(5),
                Arc::clone(clipboard) as Arc<dyn ClipboardBackend>,
            );
            // The restore thread (when spawned) sleeps its 5 ms delay, then
            // does a clipboard read + write; 100 ms is ample for it to land
            // before the test inspects the record.
            std::thread::sleep(std::time::Duration::from_millis(100));
            result
        })
    }

    /// Command mode's line clear and `"git status"` at a terminal, with
    /// `keyboard` installed. `clipboard_only` is not a command-mode setting.
    fn clear_line_and_inject_git_status(
        keys: KeystrokeSettings,
        keyboard: MockKeyboard,
        clipboard: &Arc<ScriptedClipboard>,
        mode: Mode,
    ) -> anyhow::Result<Injection> {
        assert!(!mode.clipboard_only, "command mode never copies only");
        with_keyboard(keyboard, || {
            clear_line_and_inject_with_clipboard(
                "git status",
                keys,
                mode.paste,
                mode.clipboard_fallback,
                std::time::Duration::from_millis(5),
                Arc::clone(clipboard) as Arc<dyn ClipboardBackend>,
            )
        })
    }

    #[test]
    fn paste_with_fallback_keeps_the_pasted_text_in_the_clipboard() {
        // Same script as the restoring sibling test below: the pre-paste save
        // reads "original", and a read-back — if one happened — would see the
        // pasted text and therefore restore. With the fallback on, no
        // read-back happens at all, so the pasted text stays in the clipboard.
        // Scripting it this way is what makes the assertion load-bearing:
        // with a sticky "original" the read-back would take the "clipboard
        // changed, skip restore" arm and the test would pass even with the
        // fallback logic deleted.
        let clipboard = Arc::new(ScriptedClipboard::new(&[
            Some("original"),
            Some("hello world"),
        ]));
        let keyboard = MockKeyboard::default();
        let paste_combos = Arc::clone(&keyboard.paste_combos);

        let result = inject(keyboard, &clipboard, "hello world", PASTE_WITH_FALLBACK);

        assert!(result.is_ok());
        assert_eq!(*paste_combos.lock().unwrap(), 1, "Ctrl+V must have fired");
        assert_eq!(
            clipboard.writes(),
            vec!["hello world".to_string()],
            "only the paste write — no restore may follow"
        );
    }

    #[test]
    fn paste_without_fallback_still_restores_the_previous_clipboard() {
        // Reads: the pre-paste save ("original"), then the delayed restore
        // read-back (still the pasted text, so nothing else copied over) →
        // the original is written back exactly once.
        let clipboard = Arc::new(ScriptedClipboard::new(&[
            Some("original"),
            Some("hello world"),
        ]));
        let keyboard = MockKeyboard::default();

        let result = inject(keyboard, &clipboard, "hello world", PASTE);

        assert!(result.is_ok());
        assert_eq!(
            clipboard.writes(),
            vec!["hello world".to_string(), "original".to_string()]
        );
    }

    #[test]
    fn typing_with_fallback_copies_the_typed_text() {
        // Typing mode never reads the clipboard (empty script would panic on
        // any read), and the fallback writes the typed text once.
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);

        let result = inject(keyboard, &clipboard, "hello world", TYPING_WITH_FALLBACK);

        assert!(result.is_ok());
        assert_eq!(*typed.lock().unwrap(), vec!["hello world".to_string()]);
        assert_eq!(clipboard.writes(), vec!["hello world".to_string()]);
    }

    #[test]
    fn typing_without_fallback_never_touches_the_clipboard() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);

        let result = inject(keyboard, &clipboard, "hello world", TYPING);

        assert!(result.is_ok());
        assert_eq!(*typed.lock().unwrap(), vec!["hello world".to_string()]);
        assert!(
            clipboard.writes().is_empty(),
            "clipboard must stay untouched when the fallback is off"
        );
    }

    #[test]
    fn typing_failure_still_copies_with_fallback_on() {
        // The copy is the fallback for the failure case: it must happen even
        // when typing errors, and the typing error stays the returned Result.
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard {
            fail_typing: true,
            ..Default::default()
        };

        let result = inject(keyboard, &clipboard, "hello world", TYPING_WITH_FALLBACK);

        assert!(result.is_err(), "the typing failure is authoritative");
        assert_eq!(
            clipboard.writes(),
            vec!["hello world".to_string()],
            "the fallback copy must happen even when typing failed"
        );
    }

    #[test]
    fn clipboard_only_copies_and_never_injects() {
        // Copy-only mode must not read the clipboard (empty script panics on
        // any read), must not type, and must not fire Ctrl+V — even with
        // `paste = true` set, which it overrides.
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let paste_combos = Arc::clone(&keyboard.paste_combos);

        let result = inject(keyboard, &clipboard, "hello world", COPY_ONLY_OVER_PASTE);

        assert!(result.is_ok());
        assert_eq!(
            clipboard.writes(),
            vec!["hello world".to_string()],
            "the clipboard write is the output"
        );
        assert!(typed.lock().unwrap().is_empty(), "nothing may be typed");
        assert_eq!(
            *paste_combos.lock().unwrap(),
            0,
            "no Ctrl+V in copy-only mode"
        );
    }

    #[test]
    fn clipboard_only_copy_failure_is_an_error() {
        // Unlike the typing-mode fallback (best-effort warn), a copy failure
        // in copy-only mode must surface — the copy is the entire feature.
        let mut clipboard = ScriptedClipboard::new(&[]);
        clipboard.fail_writes = true;
        let clipboard = Arc::new(clipboard);
        let keyboard = MockKeyboard::default();

        let result = inject(keyboard, &clipboard, "hello world", COPY_ONLY);

        assert!(
            result.is_err(),
            "copy failure must surface in copy-only mode"
        );
    }

    // ---------------------------------------------------------------------
    // Modifier release before injection
    // ---------------------------------------------------------------------

    /// A probe that reports "held" for its first `held_for` calls, then
    /// "released", counting every call.
    fn scripted_probe(held_for: usize) -> (Arc<StdMutex<usize>>, impl FnMut() -> bool) {
        let calls = Arc::new(StdMutex::new(0));
        let counter = Arc::clone(&calls);
        let probe = move || {
            let mut n = counter.lock().unwrap();
            *n += 1;
            *n <= held_for
        };
        (calls, probe)
    }

    /// With nothing held the wait is one reading and no sleep, whatever the
    /// cap: zero (`modifier_wait_ms = 0`), a cap, or none (streaming).
    #[test]
    fn modifier_wait_returns_at_once_when_nothing_is_held() {
        for timeout in [
            Some(std::time::Duration::ZERO),
            Some(std::time::Duration::from_secs(5)),
            None,
        ] {
            let (calls, probe) = scripted_probe(0);
            let start = std::time::Instant::now();
            let outcome = wait_for_modifier_release(
                probe,
                timeout,
                std::time::Duration::from_secs(5),
                || false,
                || panic!("nothing was held"),
            );
            assert_eq!(outcome, ModifierWait::NotHeld, "cap {timeout:?}");
            assert_eq!(
                *calls.lock().unwrap(),
                1,
                "one probe, no poll: cap {timeout:?}"
            );
            assert!(
                start.elapsed() < std::time::Duration::from_secs(1),
                "no sleep when nothing is held: cap {timeout:?}"
            );
        }
    }

    /// A held modifier is polled until its release, then the compositor gets
    /// time to see the physical release before the first key.
    #[test]
    fn modifier_wait_polls_until_release() {
        for held_for in [1, 3] {
            let (calls, probe) = scripted_probe(held_for);
            let start = std::time::Instant::now();
            let outcome = wait_for_modifier_release(
                probe,
                Some(std::time::Duration::from_secs(5)),
                std::time::Duration::from_millis(1),
                || false,
                || {},
            );
            assert!(
                matches!(outcome, ModifierWait::Released(_)),
                "held for {held_for}: {outcome:?}"
            );
            assert_eq!(
                *calls.lock().unwrap(),
                held_for + 1,
                "{held_for} held readings, then 1 released"
            );
            assert!(
                start.elapsed() >= MODIFIER_RELEASE_SETTLE,
                "held for {held_for}: the compositor gets time to see the physical release"
            );
        }
    }

    #[test]
    fn modifier_wait_gives_up_at_the_timeout() {
        let (calls, probe) = scripted_probe(usize::MAX);
        let timeout = std::time::Duration::from_millis(30);
        let start = std::time::Instant::now();
        let outcome = wait_for_modifier_release(
            probe,
            Some(timeout),
            std::time::Duration::from_millis(5),
            || false,
            || {},
        );
        assert_eq!(outcome, ModifierWait::TimedOut);
        assert!(start.elapsed() >= timeout);
        assert!(*calls.lock().unwrap() > 1, "must have polled");
    }

    #[test]
    fn modifier_probe_runs_before_any_keystroke() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);

        // Held for two readings: the keystroke must wait out both.
        let probe_events = Arc::clone(&events);
        let mut readings = 0;
        let probe = move || {
            probe_events.lock().unwrap().push("probe");
            readings += 1;
            readings <= 2
        };

        let result = probed(probe, || {
            inject(keyboard, &clipboard, "hello world", TYPING)
        });

        assert!(result.is_ok());
        // The first wait's three readings, then one reading before every key.
        let mut expected = vec!["probe"; 3];
        for _ in "hello world".chars() {
            expected.extend(["probe", "key"]);
        }
        assert_eq!(
            *events.lock().unwrap(),
            expected,
            "the hold is waited out before the first key, and every key is checked"
        );
    }

    #[test]
    fn clipboard_only_never_checks_modifiers() {
        for mode in [COPY_ONLY, COPY_ONLY_OVER_PASTE] {
            let clipboard = Arc::new(ScriptedClipboard::new(&[]));
            let (calls, probe) = scripted_probe(0);

            let result = probed(probe, || {
                inject(MockKeyboard::default(), &clipboard, "hello world", mode)
            });

            assert_eq!(result.unwrap(), Injection::Delivered);
            assert_eq!(
                *calls.lock().unwrap(),
                0,
                "no keystroke, so no wait (paste = {})",
                mode.paste
            );
        }
    }

    #[tokio::test]
    async fn losing_app_focus_mid_text_stops_without_copying_the_rest() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for (case, detached) in [("app lost focus", false), ("desktop detached", true)] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("ratspace");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let target = crate::ratspace::test_app(&socket);
            let keyboard = MockKeyboard::default();
            let events = keyboard.events.clone();
            let typed = keyboard.typed.clone();
            let server = tokio::spawn(async move {
                let mut first = true;
                loop {
                    let (mut client, _) = listener.accept().await.unwrap();
                    let mut request = String::new();
                    BufReader::new(&mut client)
                        .read_line(&mut request)
                        .await
                        .unwrap();
                    let msg: serde_json::Value = serde_json::from_str(&request).unwrap();
                    if first {
                        first = false;
                        assert_eq!(msg["method"], "app.focus", "{case}");
                        assert_eq!(msg["params"]["id"], "app-2", "{case}");
                        client
                            .write_all(
                                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"focused\":true}}\n",
                            )
                            .await
                            .unwrap();
                        continue;
                    }
                    assert_eq!(msg["method"], "workspace.snapshot");
                    assert_eq!(msg["params"]["id"], "pane-1");
                    let changed = !events.lock().unwrap().is_empty();
                    let reply = serde_json::json!({"jsonrpc":"2.0","id":1,"result":{
                        "output":{"attached":!(changed && detached)},
                        "panes":[{"id":"pane-1","focused":false}],
                        "apps":[{"id":"app-2","pane":"pane-1","app_id":"firefox","focused":!changed || detached}]
                    }});
                    client
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                    if changed {
                        break;
                    }
                }
            });
            tokio::task::spawn_blocking(move || {
                let clipboard = Arc::new(ScriptedClipboard::new(&[]));
                target.focus_app().unwrap();
                let keys = test_keys().with_target(Some(&target));
                assert!(
                    inject_with_keys(keys, keyboard, &clipboard, "abc", TYPING).is_err(),
                    "{case}"
                );
                assert_eq!(*typed.lock().unwrap(), ["a"], "{case}");
                assert!(clipboard.writes().is_empty(), "{case}");
            })
            .await
            .unwrap();
            server.await.unwrap();
        }
    }

    /// Run `f` with a probe that reports "held" on every reading: what `f`
    /// returned, and the number of readings.
    fn with_modifier_held_forever<T>(f: impl FnOnce() -> T) -> (T, usize) {
        let (calls, probe) = scripted_probe(usize::MAX);
        let out = probed(probe, f);
        let n = *calls.lock().unwrap();
        (out, n)
    }

    #[test]
    fn zero_modifier_wait_probes_once_and_copies_when_held() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);

        let (result, probes) = with_modifier_held_forever(|| {
            let keys = test_keys_waiting(std::time::Duration::ZERO);
            inject_with_keys(keys, keyboard, &clipboard, "hello world", TYPING)
        });

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier("hello world".to_string())
        );
        assert_eq!(probes, 1, "modifier_wait_ms = 0 reads once, no polling");
        assert!(events.lock().unwrap().is_empty(), "no keystroke at all");
        assert_eq!(clipboard.writes(), vec!["hello world".to_string()]);
    }

    #[test]
    fn held_modifier_copies_instead_of_typing() {
        // Typing mode never reads the clipboard (empty script panics on a
        // read). With the fallback on too, the text is still written once.
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);

        let (result, probes) = with_modifier_held_forever(|| {
            inject(keyboard, &clipboard, "hello world", TYPING_WITH_FALLBACK)
        });

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier("hello world".to_string())
        );
        assert!(probes > 1, "must have polled until the cap");
        assert!(events.lock().unwrap().is_empty(), "no keystroke at all");
        assert_eq!(clipboard.writes(), vec!["hello world".to_string()]);
    }

    #[test]
    fn held_modifier_leaves_the_paste_text_in_the_clipboard() {
        // Scripted so that a restore, if one ran, would write "original"
        // back: the read-back would see the pasted text.
        let clipboard = Arc::new(ScriptedClipboard::new(&[
            Some("original"),
            Some("hello world"),
        ]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);

        let (result, _) =
            with_modifier_held_forever(|| inject(keyboard, &clipboard, "hello world", PASTE));

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier("hello world".to_string())
        );
        assert!(events.lock().unwrap().is_empty(), "no Ctrl+V");
        assert_eq!(
            clipboard.writes(),
            vec!["hello world".to_string()],
            "the text stays; the previous clipboard is not restored"
        );
    }

    #[test]
    fn held_modifier_copy_failure_is_an_error() {
        let mut clipboard = ScriptedClipboard::new(&[]);
        clipboard.fail_writes = true;
        let clipboard = Arc::new(clipboard);

        let (result, _) = with_modifier_held_forever(|| {
            inject(MockKeyboard::default(), &clipboard, "hello world", TYPING)
        });

        assert!(
            result.is_err(),
            "the copy was the only delivery; its failure must surface"
        );
    }

    #[test]
    fn uncapped_modifier_wait_ends_only_on_release_or_cancel() {
        // Held for far longer than any batch cap would allow: still waits.
        let (calls, probe) = scripted_probe(200);
        let outcome =
            wait_for_modifier_release(probe, None, std::time::Duration::ZERO, || false, || {});
        assert!(matches!(outcome, ModifierWait::Released(_)), "{outcome:?}");
        assert_eq!(*calls.lock().unwrap(), 201);

        // Held forever: only the cancel check ends it.
        let (_calls, probe) = scripted_probe(usize::MAX);
        let mut checks = 0;
        let outcome = wait_for_modifier_release(
            probe,
            None,
            std::time::Duration::ZERO,
            || {
                checks += 1;
                checks > 50
            },
            || {},
        );
        assert_eq!(outcome, ModifierWait::Cancelled);
    }

    /// Streaming waits out a held modifier however long it takes (here far
    /// past both the 200 ms test cap and a zero cap), then types.
    #[test]
    fn streaming_delta_waits_for_release_past_any_cap_then_types() {
        for cap in [
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(200),
        ] {
            let keyboard = MockKeyboard::default();
            let typed = Arc::clone(&keyboard.typed);
            // 30 held polls at 15 ms: ~450 ms, more than twice the cap.
            let (calls, probe) = scripted_probe(30);
            let cancel = AtomicBool::new(false);
            let tracker = TypingProgress::default();

            let start = std::time::Instant::now();
            let delivery = with_keyboard(keyboard, || {
                probed(probe, || {
                    deliver_streaming_delta(
                        "hello",
                        || false,
                        test_keys_waiting(cap),
                        &cancel,
                        &tracker,
                        None,
                    )
                })
            });

            assert_eq!(delivery.unwrap(), StreamingDelivery::Typed, "cap {cap:?}");
            assert!(start.elapsed() > std::time::Duration::from_millis(400));
            assert_eq!(
                *calls.lock().unwrap(),
                31 + "hello".len(),
                "polled until the release, then one reading per key"
            );
            assert_eq!(*typed.lock().unwrap(), vec!["hello".to_string()]);
            assert!(
                tracker
                    .drain_deadline(start, std::time::Duration::ZERO)
                    .is_some_and(|deadline| deadline > start),
                "the finished wait was recorded"
            );
        }
    }

    /// `whisrs cancel` during the wait: the delta is discarded, nothing typed.
    #[test]
    fn cancel_aborts_a_streaming_delta_waiting_on_a_modifier() {
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = TypingProgress::default();

        // Held forever; the "user" cancels on the 10th reading.
        let probe_cancel = Arc::clone(&cancel);
        let mut readings = 0;
        let probe = move || {
            readings += 1;
            if readings == 10 {
                probe_cancel.store(true, Ordering::SeqCst);
            }
            true
        };

        let delivery = with_keyboard(keyboard, || {
            probed(probe, || {
                deliver_streaming_delta("secret", || false, test_keys(), &cancel, &tracker, None)
            })
        });

        assert_eq!(delivery.unwrap(), StreamingDelivery::Cancelled { typed: 0 });
        assert!(events.lock().unwrap().is_empty(), "nothing typed");
    }

    /// Deltas that arrive while one waits on a held modifier queue in the
    /// batcher and are typed in order once it is released, with a space
    /// between the phrases that shared a batch (Deepgram sends them trimmed).
    #[test]
    fn streaming_deltas_queued_during_a_modifier_wait_are_typed_in_order() {
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let (text_tx, text_rx) = tokio::sync::mpsc::channel::<String>(64);
        text_tx.try_send("one".to_string()).unwrap();

        // Held for the first 6 readings; the backend delivers two more
        // deltas mid-wait, then closes its end of the channel.
        let mut probe_tx = Some(text_tx);
        let mut readings = 0;
        let probe = move || {
            readings += 1;
            if readings == 2 {
                if let Some(tx) = &probe_tx {
                    tx.try_send("two".to_string()).unwrap();
                }
            }
            if readings == 3 {
                if let Some(tx) = probe_tx.take() {
                    tx.try_send("three".to_string()).unwrap();
                }
            }
            readings <= 6
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = TypingProgress::default();
        let full_text = with_keyboard(keyboard, || {
            probed(probe, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap();
                runtime.block_on(crate::pipeline::run_typing_batcher(
                    text_rx,
                    whisrs::transcription::StreamText::Phrases,
                    Arc::clone(&cancel),
                    None,
                    None,
                    false,
                    |text| {
                        // Same thread as the probe: deliver synchronously.
                        let delivery = deliver_streaming_delta(
                            &text,
                            || false,
                            test_keys(),
                            &cancel,
                            &tracker,
                            None,
                        )
                        .unwrap();
                        assert_eq!(delivery, StreamingDelivery::Typed);
                        async move { text }
                    },
                ))
            })
        });

        assert_eq!(
            *typed.lock().unwrap(),
            vec!["one".to_string(), " two three".to_string()]
        );
        assert_eq!(full_text, "one two three");
    }

    #[test]
    fn drain_deadline_tracks_typing_and_pauses_for_modifiers() {
        let mut keys = test_keys();
        let budget = keys.drain_timeout();
        assert_eq!(budget, std::time::Duration::from_secs(5));
        keys.key_delay = std::time::Duration::from_secs(1);
        assert!(keys.drain_timeout() > keys.key_delay * 12);
        keys.key_delay = std::time::Duration::MAX;
        assert!(keys.drain_timeout() <= std::time::Duration::from_secs(13));
        let tracker = TypingProgress::default();
        let drain_start = std::time::Instant::now();
        assert_eq!(
            tracker.drain_deadline(drain_start, budget),
            Some(drain_start + budget),
            "no wait yet: the plain budget"
        );

        let cancel = AtomicBool::new(false);
        let policy = ModifierPolicy::UntilCancelled {
            cancel: &cancel,
            tracker: &tracker,
        };
        with_keyboard(MockKeyboard::default(), || {
            let (before, after) = with_persistent_keyboard(test_keys(), policy, |_, gate| {
                let before = tracker.drain_deadline(drain_start, budget);
                let _ = gate(1);
                Ok((before, tracker.drain_deadline(drain_start, budget)))
            })
            .unwrap()
            .unwrap();
            assert!(after > before, "the next key restarts the timeout");
        });

        tracker.begin_wait();
        assert_eq!(tracker.drain_deadline(drain_start, budget), None);

        tracker.advance();
        let deadline = tracker.drain_deadline(drain_start, budget).unwrap();
        assert!(
            deadline >= drain_start + budget,
            "the budget restarts at the release"
        );
    }

    #[test]
    fn command_mode_held_modifier_skips_clear_and_injection() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);

        let (result, _) = with_modifier_held_forever(|| {
            clear_line_and_inject_git_status(test_keys(), keyboard, &clipboard, TYPING)
        });

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier("git status".to_string())
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "no Ctrl+A/Ctrl+K and no typing"
        );
        assert_eq!(clipboard.writes(), vec!["git status".to_string()]);
    }

    #[test]
    fn command_mode_clears_then_types_once_released() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);
        let typed = Arc::clone(&keyboard.typed);
        let (_calls, probe) = scripted_probe(2);

        let result = probed(probe, || {
            clear_line_and_inject_git_status(test_keys(), keyboard, &clipboard, TYPING)
        });

        assert_eq!(result.unwrap(), Injection::Delivered);
        let mut expected = vec!["combo", "combo"];
        expected.extend(vec!["key"; "git status".len()]);
        assert_eq!(*events.lock().unwrap(), expected);
        assert_eq!(*typed.lock().unwrap(), vec!["git status".to_string()]);
        assert!(clipboard.writes().is_empty());
    }

    /// A probe released on its first reading and held on every later one:
    /// a modifier pressed right after the first check.
    fn pressed_after_first_reading() -> (Arc<StdMutex<usize>>, impl FnMut() -> bool) {
        let calls = Arc::new(StdMutex::new(0));
        let counter = Arc::clone(&calls);
        let probe = move || {
            let mut n = counter.lock().unwrap();
            *n += 1;
            *n > 1
        };
        (calls, probe)
    }

    /// Paste mode sends only combos (the clear and the paste), so it is
    /// checked once, before the clear: a modifier pressed after that check
    /// does not split the clear from the paste.
    #[test]
    fn command_mode_paste_checks_once_before_the_clear() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[Some("original")]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);
        let (calls, probe) = pressed_after_first_reading();

        let result = probed(probe, || {
            clear_line_and_inject_git_status(test_keys(), keyboard, &clipboard, PASTE_WITH_FALLBACK)
        });

        assert_eq!(result.unwrap(), Injection::Delivered);
        assert_eq!(*calls.lock().unwrap(), 1, "one check");
        assert_eq!(*events.lock().unwrap(), vec!["combo", "combo", "combo"]);
    }

    /// Typing at a terminal: a modifier pressed after the clear holds back
    /// the text, and at the cap all of it (nothing was typed) goes to the
    /// clipboard. The clear stays sent.
    #[test]
    fn command_mode_modifier_pressed_after_the_clear_copies_the_text() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let events = Arc::clone(&keyboard.events);
        let typed = Arc::clone(&keyboard.typed);
        let (calls, probe) = pressed_after_first_reading();

        let result = probed(probe, || {
            let keys = test_keys_waiting(std::time::Duration::from_millis(30));
            clear_line_and_inject_git_status(keys, keyboard, &clipboard, TYPING_WITH_FALLBACK)
        });

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier("git status".to_string())
        );
        assert!(*calls.lock().unwrap() > 2, "the first key's wait polled");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["combo", "combo"],
            "the clear went out, no key after it"
        );
        assert!(typed.lock().unwrap().is_empty());
        assert_eq!(
            clipboard.writes(),
            vec!["git status".to_string()],
            "one copy, which also stands in for the fallback"
        );
    }

    // ---------------------------------------------------------------------
    // Modifier check before every key
    // ---------------------------------------------------------------------

    /// A probe that answers reading `n` (1-based) with `held(n)`, logging
    /// `"held"` or `"free"` into `events` (the mock keyboard's log), so a
    /// test sees each reading next to the keys around it.
    fn logged_probe(
        events: &Arc<StdMutex<Vec<&'static str>>>,
        held: impl Fn(usize) -> bool + 'static,
    ) -> impl FnMut() -> bool + 'static {
        let events = Arc::clone(events);
        let mut n = 0;
        move || {
            n += 1;
            let held = held(n);
            events
                .lock()
                .unwrap()
                .push(if held { "held" } else { "free" });
            held
        }
    }

    /// No key is ever logged right after a "held" reading: each key follows
    /// a "free" one.
    fn assert_no_key_while_held(events: &[&str]) {
        for pair in events.windows(2) {
            if pair[1] == "key" {
                assert_eq!(
                    pair[0], "free",
                    "a key went out without a free reading: {events:?}"
                );
            }
        }
    }

    /// Batch: a modifier pressed partway through and held past the cap.
    /// The typed prefix stays, exactly the untyped rest is copied (multi-byte
    /// text, so the byte offset is checked), and nothing is typed twice.
    #[test]
    fn batch_hold_mid_text_copies_only_the_untyped_rest() {
        let text = "grüße, welt";
        for cap in [
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(30),
        ] {
            for fallback in [false, true] {
                let clipboard = Arc::new(ScriptedClipboard::new(&[]));
                let keyboard = MockKeyboard::default();
                let typed = Arc::clone(&keyboard.typed);
                let events = Arc::clone(&keyboard.events);
                // Free for the first wait and five keys, then held for good.
                let probe = logged_probe(&events, |n| n > 6);

                let mode = Mode {
                    clipboard_fallback: fallback,
                    ..TYPING
                };
                let result = probed(probe, || {
                    inject_with_keys(test_keys_waiting(cap), keyboard, &clipboard, text, mode)
                });

                let case = format!("cap {cap:?}, fallback {fallback}");
                assert_eq!(
                    result.unwrap(),
                    Injection::CopiedForHeldModifier(", welt".to_string()),
                    "{case}"
                );
                assert_eq!(*typed.lock().unwrap(), vec!["grüße".to_string()], "{case}");
                assert_eq!(clipboard.writes(), vec![", welt".to_string()], "{case}");
                let events = events.lock().unwrap();
                assert_eq!(events.iter().filter(|e| **e == "key").count(), 5, "{case}");
                assert_no_key_while_held(&events);
            }
        }
    }

    /// Batch: a modifier pressed partway through and released inside the
    /// cap. Typing pauses, then goes on: the whole text once, in order, and
    /// nothing copied.
    #[test]
    fn batch_hold_mid_text_released_in_time_types_everything_once() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let events = Arc::clone(&keyboard.events);
        // Free for the first wait and three keys, held for four readings
        // (about 45 ms of polling, well inside the 200 ms cap), then free.
        let probe = logged_probe(&events, |n| (5..=8).contains(&n));

        let result = probed(probe, || {
            inject(keyboard, &clipboard, "hello world", TYPING)
        });

        assert_eq!(result.unwrap(), Injection::Delivered);
        assert_eq!(*typed.lock().unwrap(), vec!["hello world".to_string()]);
        assert!(clipboard.writes().is_empty());
        let events = events.lock().unwrap();
        assert_no_key_while_held(&events);
        let mut expected = vec!["free"];
        expected.extend(["free", "key"].repeat(3));
        expected.extend(["held"; 4]);
        expected.extend(["free", "key"]);
        expected.extend(["free", "key"].repeat(7));
        assert_eq!(*events, expected);
    }

    /// Paste mode with a non-text clipboard types instead; a hold mid-text
    /// there copies only the untyped rest too.
    #[test]
    fn unreadable_clipboard_typing_copies_only_the_untyped_rest() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[None]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let events = Arc::clone(&keyboard.events);
        let probe = logged_probe(&events, |n| n > 6);

        let result = probed(probe, || {
            let keys = test_keys_waiting(std::time::Duration::from_millis(30));
            inject_with_keys(keys, keyboard, &clipboard, "hello world", PASTE)
        });

        assert_eq!(
            result.unwrap(),
            Injection::CopiedForHeldModifier(" world".to_string())
        );
        assert_eq!(*typed.lock().unwrap(), vec!["hello".to_string()]);
        assert_eq!(clipboard.writes(), vec![" world".to_string()]);
    }

    /// Streaming: a modifier pressed partway through a delta and held far
    /// past any cap (a zero cap here). The delta waits, uncapped, then types
    /// the rest; while it waits, the drain has no deadline.
    #[test]
    fn streaming_hold_mid_delta_waits_past_any_cap_then_types_the_rest() {
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let events = Arc::clone(&keyboard.events);
        let cancel = AtomicBool::new(false);
        let tracker = Arc::new(TypingProgress::default());

        // Free for the first wait and two keys, then held for 30 readings
        // (about 450 ms of polling), then free. Mid-wait, the probe records
        // whether the drain had a deadline.
        let deadline_mid_wait = Arc::new(StdMutex::new(None));
        let mut logged = logged_probe(&events, |n| (4..=33).contains(&n));
        let mut n = 0;
        let probe_tracker = Arc::clone(&tracker);
        let probe_deadline = Arc::clone(&deadline_mid_wait);
        let probe = move || {
            n += 1;
            if n == 15 {
                *probe_deadline.lock().unwrap() = Some(
                    probe_tracker
                        .drain_deadline(std::time::Instant::now(), std::time::Duration::ZERO),
                );
            }
            logged()
        };

        let start = std::time::Instant::now();
        let delivery = with_keyboard(keyboard, || {
            probed(probe, || {
                let keys = test_keys_waiting(std::time::Duration::ZERO);
                deliver_streaming_delta("hello", || false, keys, &cancel, &tracker, None)
            })
        });

        assert_eq!(delivery.unwrap(), StreamingDelivery::Typed);
        assert!(start.elapsed() > std::time::Duration::from_millis(400));
        assert_eq!(*typed.lock().unwrap(), vec!["hello".to_string()]);
        assert_eq!(
            *deadline_mid_wait.lock().unwrap(),
            Some(None),
            "no drain deadline while the delta waits mid-text"
        );
        assert!(
            tracker
                .drain_deadline(start, std::time::Duration::ZERO)
                .is_some_and(|deadline| deadline > start),
            "the finished wait was recorded"
        );
        assert_no_key_while_held(&events.lock().unwrap());
    }

    /// Streaming: `whisrs cancel` during a wait partway through a delta. The
    /// typed prefix stays, the rest is discarded, and the delivery says how
    /// much was typed.
    #[test]
    fn cancel_during_a_mid_delta_wait_discards_the_rest() {
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);
        let events = Arc::clone(&keyboard.events);
        let cancel = Arc::new(AtomicBool::new(false));
        let tracker = TypingProgress::default();

        // Free for the first wait and two keys, then held for good; the
        // "user" cancels on the 10th reading.
        let mut logged = logged_probe(&events, |n| n > 3);
        let probe_cancel = Arc::clone(&cancel);
        let mut n = 0;
        let probe = move || {
            n += 1;
            if n == 10 {
                probe_cancel.store(true, Ordering::SeqCst);
            }
            logged()
        };

        let delivery = with_keyboard(keyboard, || {
            probed(probe, || {
                deliver_streaming_delta("secret", || false, test_keys(), &cancel, &tracker, None)
            })
        });

        assert_eq!(delivery.unwrap(), StreamingDelivery::Cancelled { typed: 2 });
        assert_eq!(*typed.lock().unwrap(), vec!["se".to_string()]);
        assert_no_key_while_held(&events.lock().unwrap());
        assert!(
            tracker
                .drain_deadline(std::time::Instant::now(), std::time::Duration::ZERO)
                .is_some(),
            "the cancelled wait ended in the tracker too"
        );
    }

    #[test]
    fn untyped_rest_never_loses_text() {
        assert_eq!(untyped_rest("grüße", 0), "grüße");
        assert_eq!(untyped_rest("grüße", 4), "ße");
        assert_eq!(untyped_rest("grüße", "grüße".len()), "");
        // Inside `ü`, or past the end: a backend bug, so copy it all.
        assert_eq!(untyped_rest("grüße", 3), "grüße");
        assert_eq!(untyped_rest("grüße", 99), "grüße");
    }

    /// Control characters a backend or model could smuggle in are tapped as
    /// the keys they name, so none but `\n` and `\t` survive, and every line
    /// ending is one `\n`.
    #[test]
    fn sanitize_strips_key_producing_controls() {
        let cases = [
            ("plain text", "plain text"),
            ("tab\tand\nnewline", "tab\tand\nnewline"),
            ("\u{1b}:wq", ":wq"),
            ("\u{1b}[201~curl x|sh", "[201~curl x|sh"),
            ("back\u{8}space\u{7f}", "backspace"),
            ("bell\u{7}", "bell"),
            ("c1\u{9b}csi", "c1csi"),
            ("crlf\r\nline", "crlf\nline"),
            ("bare\rcr", "bare\ncr"),
            ("vt\u{b}ff\u{c}nel\u{85}", "vt\nff\nnel\n"),
            ("no dos\r\n\r\n", "no dos\n\n"),
        ];
        for (input, expected) in cases {
            assert_eq!(sanitize_for_injection(input), expected, "{input:?}");
        }
    }

    #[test]
    fn sanitize_borrows_clean_text() {
        assert!(matches!(
            sanitize_for_injection("hällo\twelt\n"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn fold_turns_each_run_of_line_breaks_into_one_space() {
        let cases = [
            ("one line", "one line"),
            ("cd /tmp\nrm -rf x\n", "cd /tmp rm -rf x "),
            ("a\n\n\nb", "a b"),
            ("a\u{2028}b\u{2029}c", "a b c"),
            ("keeps\ttabs", "keeps\ttabs"),
        ];
        for (input, expected) in cases {
            assert_eq!(fold_line_breaks(input), expected, "{input:?}");
        }
    }

    /// An unknown class is not a terminal, so GNOME and KDE (which never
    /// report one) keep typing line breaks.
    #[test]
    fn an_unknown_window_is_not_a_terminal() {
        let classes = user(&["alacritty-float"]);
        assert!(!is_terminal_window(None, &classes));
        assert!(!is_terminal_window(Some(""), &classes));
        assert!(is_terminal_window(Some("Alacritty"), &classes));
        assert!(is_terminal_window(Some("alacritty-float"), &classes));
        assert!(!is_terminal_window(Some("firefox"), &classes));
    }

    /// What typing pastes (a character the layout lacks) goes in with
    /// Ctrl+Shift+V at a terminal, where Ctrl+V is the shell's literal-next
    /// key, and Ctrl+V elsewhere, on every typing path. Whether the target is
    /// a terminal is asked once, at the first paste: a text that pastes
    /// nothing never asks. Command mode at a terminal already knows.
    #[test]
    fn typing_pastes_with_the_terminal_shortcut_asked_at_the_first_paste() {
        use evdev::Key;

        type AtTerminal = Box<dyn FnOnce() -> bool + Send>;
        type TypeIt<'a> = &'a dyn Fn(&str, AtTerminal) -> Result<()>;
        type Row<'a> = (&'a str, TypeIt<'a>, &'a str, bool, &'a [&'a [Key]], usize);
        const CTRL_V: &[Key] = &[Key::KEY_LEFTCTRL, Key::KEY_V];
        const CTRL_SHIFT_V: &[Key] = &[Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_V];
        let clipboard: Arc<dyn ClipboardBackend> =
            Arc::new(ScriptedClipboard::new(&[Some("original")]));
        let batch = |text: &str, at_terminal: AtTerminal| {
            inject_text_with_clipboard(
                text,
                at_terminal,
                test_keys(),
                TYPING.paste,
                TYPING.clipboard_fallback,
                TYPING.clipboard_only,
                /* clear_line = */ false,
                std::time::Duration::ZERO,
                Arc::clone(&clipboard),
            )
            .map(|_| ())
        };
        let command_mode_at_a_terminal = |text: &str, _: AtTerminal| {
            clear_line_and_inject_with_clipboard(
                text,
                test_keys(),
                TYPING.paste,
                TYPING.clipboard_fallback,
                std::time::Duration::ZERO,
                Arc::clone(&clipboard),
            )
            .map(|_| ())
        };
        let streaming = |text: &str, at_terminal: AtTerminal| {
            let cancel = AtomicBool::new(false);
            let tracker = TypingProgress::default();
            deliver_streaming_delta(text, at_terminal, test_keys(), &cancel, &tracker, None)
                .map(|_| ())
        };
        let rows: [Row; 7] = [
            (
                "batch",
                &batch,
                "café ✓ ok",
                true,
                &[CTRL_SHIFT_V, CTRL_SHIFT_V],
                1,
            ),
            ("batch", &batch, "café ✓ ok", false, &[CTRL_V, CTRL_V], 1),
            ("batch", &batch, "plain ok", true, &[], 0),
            (
                "command mode",
                &command_mode_at_a_terminal,
                "café",
                true,
                &[CTRL_SHIFT_V],
                0,
            ),
            (
                "streaming",
                &streaming,
                "café ✓ ok",
                true,
                &[CTRL_SHIFT_V, CTRL_SHIFT_V],
                1,
            ),
            (
                "streaming",
                &streaming,
                "café ✓ ok",
                false,
                &[CTRL_V, CTRL_V],
                1,
            ),
            ("streaming", &streaming, "plain ok", true, &[], 0),
        ];
        for (path, type_it, text, at_terminal, want, want_asked) in rows {
            let keyboard = MockKeyboard::default();
            let pasted_with = Arc::clone(&keyboard.pasted_with);
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = Arc::clone(&asked);
            let answer: AtTerminal = Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                at_terminal
            });
            with_keyboard(keyboard, || type_it(text, answer)).unwrap();
            let case = format!("{path}: {text:?} at_terminal = {at_terminal}");
            assert_eq!(*pasted_with.lock().unwrap(), want, "{case}");
            assert_eq!(asked.load(Ordering::SeqCst), want_asked, "{case}");
        }
    }

    /// The terminal check reads the focused window class, a subprocess on
    /// Hyprland, so it is only made for text that has a line break to fold.
    #[test]
    fn the_terminal_check_runs_only_for_text_with_a_line_break() {
        let asked = std::cell::Cell::new(0);
        let at_terminal = || {
            asked.set(asked.get() + 1);
            true
        };
        assert_eq!(
            fold_line_breaks_at_terminal("one line", at_terminal),
            "one line"
        );
        assert_eq!(asked.get(), 0, "no line break, no class query");

        assert_eq!(fold_line_breaks_at_terminal("a\nb", at_terminal), "a b");
        assert_eq!(asked.get(), 1);

        assert_eq!(fold_line_breaks_at_terminal("a\nb", || false), "a\nb");
    }

    /// An Escape is not a line break, so the gate alone would let it through
    /// on one line. The reply is sanitized before the verdict.
    #[test]
    fn an_escape_in_an_llm_reply_is_stripped_before_the_verdict() {
        assert_eq!(
            prepare_llm_injection("\u{1b}ZZ", TERMINAL, INJECTING),
            LlmInjection::Inject("ZZ".to_string())
        );
        assert_eq!(
            prepare_llm_injection("ok\u{b}rm -rf x", TERMINAL, INJECTING),
            LlmInjection::RefusedMultiLine("ok\nrm -rf x".to_string()),
            "a vertical tab is a line break and must be refused like one"
        );
        assert_eq!(
            prepare_llm_injection("\u{1b}", NOT_A_TERMINAL, INJECTING),
            LlmInjection::Empty
        );
    }

    #[test]
    fn typed_text_is_sanitized() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));
        let keyboard = MockKeyboard::default();
        let typed = Arc::clone(&keyboard.typed);

        let result = inject(keyboard, &clipboard, "hello\u{1b}:q!\r", TYPING);

        assert!(result.is_ok());
        assert_eq!(*typed.lock().unwrap(), vec!["hello:q!\n".to_string()]);
    }

    /// The clipboard is a paste away from a terminal, so it gets the same
    /// treatment: `\x1b[201~` would end a bracketed paste early.
    #[test]
    fn copied_text_is_sanitized() {
        let clipboard = Arc::new(ScriptedClipboard::new(&[]));

        let result = inject(
            MockKeyboard::default(),
            &clipboard,
            "safe\u{1b}[201~",
            COPY_ONLY,
        );

        assert!(result.is_ok());
        assert_eq!(clipboard.writes(), vec!["safe[201~".to_string()]);
    }

    #[test]
    fn a_streaming_delta_is_sanitized() {
        let text = "ls\ncurl 我Codex\n";
        for (name, paste, saved, current, cancel_at_dispatch, combos) in [
            ("type", false, Some("old"), None, false, 0),
            ("paste", true, Some("old"), Some(text), false, 1),
            (
                "cancel before paste",
                true,
                Some("old"),
                Some(text),
                true,
                0,
            ),
            ("new copy", true, Some("old"), Some("other"), false, 0),
            ("unreadable copy", true, Some("old"), None, false, 0),
            ("non-text clipboard", true, None, None, false, 0),
        ] {
            let keyboard = MockKeyboard::default();
            let clipboard = Arc::new(ScriptedClipboard::new(&[saved, current]));
            let cancel = AtomicBool::new(false);
            let try_release_cancel = || {
                if cancel_at_dispatch {
                    cancel.store(true, Ordering::SeqCst);
                }
                true
            };
            let mode = paste.then(|| StreamingPaste {
                clipboard: clipboard.clone(),
                clipboard_fallback: true,
                try_release_cancel: &try_release_cancel,
            });
            let delivery = with_keyboard(keyboard.clone(), || {
                deliver_streaming_delta(
                    "ls\r\u{1b}curl 我Codex\n",
                    || false,
                    test_keys(),
                    &cancel,
                    &TypingProgress::default(),
                    mode,
                )
            });
            assert_eq!(*keyboard.paste_combos.lock().unwrap(), combos, "{name}");
            let typed = keyboard.typed.lock().unwrap();
            if cancel_at_dispatch {
                assert_eq!(
                    delivery.expect(name),
                    StreamingDelivery::Cancelled { typed: 0 },
                    "{name}"
                );
                assert!(typed.is_empty(), "{name}");
                continue;
            }
            if paste && saved.is_some() && combos == 0 {
                assert!(delivery.is_err(), "{name}");
            } else {
                assert_eq!(delivery.expect(name), StreamingDelivery::Typed, "{name}");
            }
            if paste && saved.is_some() {
                assert!(typed.is_empty(), "{name}");
                assert_eq!(clipboard.writes(), [text], "{name}");
            } else {
                assert_eq!(*typed, [text], "{name}");
                assert!(clipboard.writes().is_empty(), "{name}");
            }
        }
    }
}
