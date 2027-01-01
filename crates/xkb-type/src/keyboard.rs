//! Virtual keyboard via evdev/uinput, or via XTEST on X11.
//!
//! Creates a virtual keyboard device via `/dev/uinput` (or, with the `xtest`
//! feature, an X server connection) and injects key events using the reverse
//! XKB keymap to produce the correct characters regardless of the user's
//! keyboard layout. On GNOME and KDE, a keyboard from [`Keyboard::new`] or
//! [`Keyboard::new_prewarm`] types through `layout_control`, which picks the
//! input source or layout each run of the text needs and falls back to the
//! detected keymap when it is unavailable. Explicit keymaps always type with
//! their own keymap; XTEST types with the X server's keymap in its active
//! group (see the `xtest` module).

use std::ops::{ControlFlow, Range};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::Context;
use evdev::{uinput::VirtualDevice, AttributeSet, EventType, InputEvent, Key};
// Logging via the `log` crate (only active with `logging` feature).
#[cfg(feature = "logging")]
use log::{debug, warn};
#[cfg(not(feature = "logging"))]
macro_rules! debug {
    ($($arg:tt)*) => {};
}
#[cfg(not(feature = "logging"))]
macro_rules! warn {
    ($($arg:tt)*) => {};
}

use crate::keymap::{KeyboardLayout, XkbKeymap};
use crate::{default_clipboard, run_gated, ClipboardBackend, KeyMapping, KeyTap, PasteKeys, Typed};

/// Delay after creating the virtual device on the runtime path (e.g. when
/// the daemon re-creates the keyboard after an error). Short, because this
/// runs on the user's typing path — every error-recovery would otherwise
/// stall typing.
const DEVICE_SETTLE_DELAY: Duration = Duration::from_millis(200);

/// Longer delay used at daemon startup (prewarm), so X11 has time to
/// process MappingNotify and attach the new device's keymap before the
/// first character is typed. Without this, the very first typed character
/// after boot can race the X11 keymap refresh and drop accented keys
/// (notably `<LVL3>` characters like `é` on `us:qwerty-fr`).
const INITIAL_WARMUP_DELAY: Duration = Duration::from_secs(1);

/// See [`Sink::min_delay`].
const UINPUT_MIN_DELAY: Duration = Duration::from_millis(1);

/// How long a fallback paste leaves its text on the clipboard after the
/// paste keystroke, before the next paste or the restore replaces it. The
/// target reads the clipboard when it handles the keystroke, which can be
/// well after the keystroke reached the X server or compositor: Java Swing
/// read its first paste of a text 300 to 400 ms late, and LibreOffice Writer
/// some later ones, and a shorter wait pasted the user's clipboard or a
/// neighbouring run's text there.
const PASTE_READ_WAIT: Duration = Duration::from_millis(400);
/// Allow slower readers more time when one paste replaces several.
const JOINED_PASTE_READ_WAIT: Duration = Duration::from_secs(1);

/// Where a [`Keyboard`]'s key events go.
enum Sink {
    /// A uinput device: each event is written to the kernel immediately.
    Uinput(VirtualDevice),
    /// The X server via XTEST: events are queued on the X connection.
    #[cfg(feature = "xtest")]
    Xtest(Box<crate::xtest::XtestSink>),
    /// Tests: every (code, pressed) event, in order.
    #[cfg(test)]
    Recorder(Vec<(u16, bool)>),
}

impl Sink {
    /// Press (`pressed`) or release the key with evdev code `code`.
    fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        match self {
            Sink::Uinput(device) => {
                device.emit(&[InputEvent::new(EventType::KEY, code, i32::from(pressed))])?;
            }
            #[cfg(feature = "xtest")]
            Sink::Xtest(xtest) => xtest.key(code, pressed)?,
            #[cfg(test)]
            Sink::Recorder(events) => events.push((code, pressed)),
        }
        Ok(())
    }

    /// Hand queued events to the X server. uinput writes are immediate.
    fn flush(&mut self) -> anyhow::Result<()> {
        match self {
            Sink::Uinput(_) => Ok(()),
            #[cfg(feature = "xtest")]
            Sink::Xtest(xtest) => xtest.flush(),
            #[cfg(test)]
            Sink::Recorder(_) => Ok(()),
        }
    }

    /// The shortest wait between events. uinput events pass through the
    /// kernel's evdev queue (about 64 events) to the X server or compositor;
    /// with no wait a burst overflows it and the reader drops the rest of the
    /// text, so a zero `key_delay` is raised to 1 ms there.
    fn min_delay(&self) -> Duration {
        match self {
            Sink::Uinput(_) => UINPUT_MIN_DELAY,
            #[cfg(feature = "xtest")]
            Sink::Xtest(_) => Duration::ZERO,
            #[cfg(test)]
            Sink::Recorder(_) => Duration::ZERO,
        }
    }

    /// Return once every event sent so far has been processed (XTEST only).
    fn sync(&mut self) -> anyhow::Result<()> {
        match self {
            Sink::Uinput(_) => Ok(()),
            #[cfg(feature = "xtest")]
            Sink::Xtest(xtest) => xtest.sync(),
            #[cfg(test)]
            Sink::Recorder(_) => Ok(()),
        }
    }
}

/// One gated step of [`Keyboard::type_text_gated`], from [`plan_steps`].
#[derive(Debug, Clone)]
pub(crate) enum Step {
    /// One character the keymap has: tap `main`, then `follow` (a dead
    /// key's base letter) when there is one. The pair is one step, so a
    /// pause can never split it.
    Key(KeyMapping),
    /// A byte range pasted in one go, including any mapped text between
    /// runs joined by [`join_pastes`].
    Paste(Range<usize>),
}

/// Split `text[range]` into the steps [`Keyboard::type_text_gated`] sends,
/// in order, each with the byte offset in `text` of its first character
/// (what the gate is asked with). `lookup` is the keymap lookup. A run of
/// characters it does not map becomes one [`Step::Paste`] that starts where
/// the run does.
pub(crate) fn plan_steps(
    text: &str,
    range: Range<usize>,
    mut lookup: impl FnMut(char) -> Option<KeyMapping>,
) -> Vec<(usize, Step)> {
    let mut steps = Vec::new();
    let mut paste_start = None;
    for (at, ch) in text[range.clone()].char_indices() {
        let at = range.start + at;
        match lookup(ch) {
            Some(mapping) => {
                if let Some(start) = paste_start.take() {
                    steps.push((start, Step::Paste(start..at)));
                }
                steps.push((at, Step::Key(mapping)));
            }
            None => {
                paste_start.get_or_insert(at);
            }
        }
    }
    if let Some(start) = paste_start {
        steps.push((start, Step::Paste(start..range.end)));
    }
    steps
}

/// Join everything from the first [`Step::Paste`] to the last into one paste,
/// mapped characters between them included. This avoids a wait per word
/// when only the spaces map. Return the longer wait only for a joined paste.
fn join_pastes(mut steps: Vec<(usize, Step)>) -> (Vec<(usize, Step)>, Duration) {
    let mut pastes = steps
        .iter()
        .enumerate()
        .filter_map(|(i, (_, step))| match step {
            Step::Paste(range) => Some((i, range)),
            Step::Key(_) => None,
        });
    let (Some((first, head)), Some((last, tail))) = (pastes.next(), pastes.next_back()) else {
        return (steps, PASTE_READ_WAIT);
    };
    let range = head.start..tail.end;
    steps.splice(first..=last, [(range.start, Step::Paste(range))]);
    (steps, JOINED_PASTE_READ_WAIT)
}

/// Virtual keyboard that injects keystrokes via uinput, or via XTEST on X11
/// (see [`Keyboard::new_xtest`]).
pub struct Keyboard {
    sink: Sink,
    keymap: XkbKeymap,
    clipboard: Arc<dyn ClipboardBackend>,
    key_delay: Duration,
    managed_layouts: bool,
    paste_keys: PasteKeySource,
}

impl Keyboard {
    /// Create a new virtual keyboard with auto-detected layout and clipboard.
    ///
    /// This is the most ergonomic constructor: it picks up the active
    /// XKB layout from the compositor (Hyprland / Sway / env vars), picks
    /// the right clipboard backend for the current display server, and
    /// builds the uinput device.
    ///
    /// `key_delay` is the inter-event delay. Raise it for TUIs that drop
    /// characters in raw mode (e.g. Node/Ink-based apps like Claude Code).
    ///
    /// Requires write access to `/dev/uinput`.
    ///
    /// For full control over keymap/clipboard, see
    /// [`Keyboard::with_components`]; to force a specific XKB layout, see
    /// [`Keyboard::with_layout`].
    pub fn new(key_delay: Duration) -> anyhow::Result<Self> {
        let layout = KeyboardLayout::detect();
        let keymap = XkbKeymap::from_layout(&layout)?;
        let mut keyboard = Self::with_components(keymap, default_clipboard(), key_delay)?;
        keyboard.managed_layouts = true;
        keyboard.paste_keys.session = Some(layout);
        Ok(keyboard)
    }

    /// Like [`Keyboard::new`], but uses a longer post-creation settle
    /// delay suited for the **first** virtual keyboard created in a
    /// process. Call this from a startup prewarm so X11 has time to
    /// process MappingNotify and attach the new device's keymap before
    /// any character is typed.
    ///
    /// Subsequent recreates (e.g. on error recovery) should keep using
    /// [`Keyboard::new`], which uses a shorter settle so the user's
    /// typing path is not stalled by 1s on every recovery.
    pub fn new_prewarm(key_delay: Duration) -> anyhow::Result<Self> {
        let layout = KeyboardLayout::detect();
        let keymap = XkbKeymap::from_layout(&layout)?;
        let mut keyboard = Self::with_components_settle(
            keymap,
            default_clipboard(),
            key_delay,
            INITIAL_WARMUP_DELAY,
        )?;
        keyboard.managed_layouts = true;
        keyboard.paste_keys.session = Some(layout);
        Ok(keyboard)
    }

    /// Create a virtual keyboard for a specific XKB layout (and optional
    /// variant), with the auto-detected clipboard backend.
    ///
    /// Useful when the application already knows the user's layout and
    /// wants to skip the compositor probe (e.g. it's stored in a config
    /// file).
    pub fn with_layout(
        layout: &str,
        variant: Option<&str>,
        key_delay: Duration,
    ) -> anyhow::Result<Self> {
        let detected = KeyboardLayout {
            layout: layout.to_string(),
            variant: variant.unwrap_or("").to_string(),
            options: String::new(),
        };
        let keymap = XkbKeymap::from_layout(&detected)?;
        Self::with_components(keymap, default_clipboard(), key_delay)
    }

    /// Create a virtual keyboard from explicit components (keymap +
    /// clipboard backend).
    ///
    /// Use this when you need to inject a custom [`XkbKeymap`] (e.g. for
    /// tests) or a non-default clipboard backend
    /// ([`crate::NoopClipboard`] / [`crate::WaylandClipboard`] /
    /// [`crate::X11Clipboard`]).
    ///
    /// Requires write access to `/dev/uinput` (user must be in the `input`
    /// group or have the appropriate udev rule installed).
    ///
    /// `key_delay` is the inter-event delay. Raise it for TUIs that drop
    /// characters in raw mode (e.g. Node/Ink-based apps like Claude Code).
    pub fn with_components(
        keymap: XkbKeymap,
        clipboard: Box<dyn ClipboardBackend>,
        key_delay: Duration,
    ) -> anyhow::Result<Self> {
        Self::with_components_settle(keymap, clipboard, key_delay, DEVICE_SETTLE_DELAY)
    }

    /// Same as [`Keyboard::with_components`], but with an explicit
    /// post-creation settle delay. Kept private — callers should pick
    /// between [`Keyboard::new`] (short settle, runtime path) and
    /// [`Keyboard::new_prewarm`] (long settle, startup path).
    fn with_components_settle(
        keymap: XkbKeymap,
        clipboard: Box<dyn ClipboardBackend>,
        key_delay: Duration,
        settle: Duration,
    ) -> anyhow::Result<Self> {
        // Register all key codes we might need (1..=247 covers standard
        // keys; KEY_MAX on Linux is ~767 but codes beyond 247 are rare).
        let mut keys = AttributeSet::<Key>::new();
        for code in 1..=247 {
            keys.insert(Key::new(code));
        }

        let device = evdev::uinput::VirtualDeviceBuilder::new()
            .context("failed to create VirtualDeviceBuilder")?
            .name("whisrs virtual keyboard")
            .with_keys(&keys)
            .context("failed to register key events")?
            .build()
            .context("failed to build uinput virtual device — check /dev/uinput permissions")?;

        // Give the kernel (and on X11, the server) time to register the
        // new device and refresh its keymap before any keys are sent.
        thread::sleep(settle);

        debug!("uinput virtual keyboard created");

        Ok(Self {
            sink: Sink::Uinput(device),
            keymap,
            clipboard: Arc::from(clipboard),
            key_delay,
            managed_layouts: false,
            paste_keys: PasteKeySource::default(),
        })
    }

    /// Create a keyboard that injects through the X server's XTEST extension
    /// instead of uinput, with auto-detected layout and clipboard.
    ///
    /// The X server processes XTEST events in order even with a zero
    /// `key_delay`. Some applications need a delay to keep up.
    /// Needs no `/dev/uinput` access and no settle delay.
    ///
    /// Each character is typed on the key that gives it in the X server's
    /// keymap and its active XKB group; one the group lacks is pasted, or,
    /// with [`Keyboard::set_spare_keycodes`], typed on a spare keycode.
    ///
    /// Fails on Xwayland (keys would only reach X11 clients) and when the
    /// server's XTEST keyboard has Shift or Ctrl on another key.
    #[cfg(feature = "xtest")]
    pub fn new_xtest(key_delay: Duration) -> anyhow::Result<Self> {
        let layout = KeyboardLayout::detect();
        let keymap = XkbKeymap::from_layout(&layout)?;
        let sink = Sink::Xtest(Box::new(crate::xtest::XtestSink::connect(layout.clone())?));
        debug!("XTEST keyboard connected");
        Ok(Self {
            sink,
            keymap,
            clipboard: Arc::from(default_clipboard()),
            key_delay,
            managed_layouts: false,
            paste_keys: PasteKeySource {
                session: Some(layout),
                ..PasteKeySource::default()
            },
        })
    }

    // -----------------------------------------------------------------------
    // Public API
    // -----------------------------------------------------------------------

    /// Paste what the keymap lacks with the keys `keys` gives (Ctrl+V until
    /// this is called), such as Ctrl+Shift+V for a terminal. Keys that would
    /// switch the layout group as a paste sends them (Ctrl+Shift+V with
    /// `grp:ctrl_shift_toggle`) give way to Ctrl+V. That check needs the
    /// session's XKB options, which only `new`, `new_prewarm` and
    /// `new_xtest` read, from the same source as the layout. See
    /// [`crate::KeyInjector::set_paste_keys`].
    pub fn set_paste_keys(&mut self, keys: PasteKeys) {
        self.paste_keys.set(keys);
    }

    pub fn set_key_delay(&mut self, key_delay: Duration) {
        self.key_delay = key_delay;
    }

    /// On an XTEST keyboard ([`Keyboard::new_xtest`]), type a character the
    /// active XKB group lacks by binding its keysym to a keycode the keymap
    /// leaves empty, instead of pasting it. The binding is undone after the
    /// text. Off by default; other keyboards ignore it.
    #[cfg(feature = "xtest")]
    pub fn set_spare_keycodes(&mut self, enabled: bool) {
        if let Sink::Xtest(xtest) = &mut self.sink {
            xtest.set_spare_keycodes(enabled);
        }
    }

    /// Type `text` by injecting keystrokes through the virtual device.
    ///
    /// Type mapped characters with their modifiers and dead keys. Paste
    /// missing characters with Ctrl+V or [`Keyboard::set_paste_keys`], then
    /// restore the clipboard unless it changed. Except during GNOME source
    /// switching, uinput joins the first through last missing character
    /// into one paste per layout run, including mapped text between them.
    ///
    /// Types everything; [`Keyboard::type_text_gated`] (and
    /// [`crate::KeyInjector::type_text`]) can pause or stop between keys.
    pub fn type_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.type_text_gated(text, &mut |_| ControlFlow::Continue(()))
            .map(|_| ())
    }

    /// [`Keyboard::type_text`], asking `gate` once per typed character or
    /// clipboard paste with its starting byte offset. A dead key and its
    /// base letter count as one character. [`ControlFlow::Break`] flushes
    /// the events sent so far and returns [`Typed::StoppedAt`] at that
    /// offset. See [`crate::KeyInjector::type_text`].
    pub fn type_text_gated(
        &mut self,
        text: &str,
        gate: &mut dyn FnMut(usize) -> ControlFlow<()>,
    ) -> anyhow::Result<Typed> {
        #[cfg(feature = "xtest")]
        if let Sink::Xtest(_) = self.sink {
            return self.type_text_xtest(text, gate);
        }
        if self.managed_layouts {
            if let Some(mut session) = crate::layout_control::prepare() {
                let join = session.join_pastes;
                let typed = session.type_text(text, gate, |map, range, gate| {
                    let steps = plan_steps(text, range, |ch| map.lookup(ch).copied());
                    let (steps, wait) = if join {
                        join_pastes(steps)
                    } else {
                        (steps, PASTE_READ_WAIT)
                    };
                    self.send_steps(text, steps, map.level3_keycode(), wait, gate)
                })?;
                if let Some(typed) = typed {
                    return Ok(typed);
                }
            }
        }
        let keymap = &self.keymap;
        let (steps, paste_wait) = join_pastes(plan_steps(text, 0..text.len(), |ch| {
            keymap.lookup(ch).copied()
        }));
        let level3 = self.keymap.level3_keycode();
        self.send_steps(text, steps, level3, paste_wait, gate)
    }

    /// The XTEST sink. Panics on another sink.
    #[cfg(feature = "xtest")]
    fn xtest(&mut self) -> &mut crate::xtest::XtestSink {
        match &mut self.sink {
            Sink::Xtest(xtest) => xtest,
            Sink::Uinput(_) => unreachable!("not an XTEST keyboard"),
            #[cfg(test)]
            Sink::Recorder(_) => unreachable!("not an XTEST keyboard"),
        }
    }

    /// [`Keyboard::type_text_gated`] on XTEST: unlock Caps Lock, plan the
    /// text for the server's keymap and active group, then bind the spare
    /// keycodes of each stretch and send it. When the keymap changed before a
    /// stretch, plan the rest again. The spare keycodes are unbound at the
    /// end, after an error or a stop too, and Caps Lock is locked again if it
    /// was; a failure to do either is only logged.
    #[cfg(feature = "xtest")]
    fn type_text_xtest(
        &mut self,
        text: &str,
        gate: &mut dyn FnMut(usize) -> ControlFlow<()>,
    ) -> anyhow::Result<Typed> {
        use crate::xtest::{BindError, MAX_REPLANS};

        let caps = self.xtest().unlock_caps()?;
        let typed = (|| {
            let mut start = 0;
            for _ in 0..=MAX_REPLANS {
                let plan = self.xtest().plan(text, start..text.len())?;
                let mut changed_at = None;
                for segment in plan.segments {
                    match self.xtest().bind(&segment.bind) {
                        Ok(()) => {}
                        Err(BindError::KeymapChanged) => {
                            changed_at = segment.steps.first().map(|(at, _)| *at);
                            break;
                        }
                        Err(BindError::Failed(e)) => return Err(e),
                    }
                    let typed =
                        self.send_steps(text, segment.steps, plan.level3, PASTE_READ_WAIT, gate);
                    self.xtest().mark_sent();
                    if let Typed::StoppedAt(at) = typed? {
                        return Ok(Typed::StoppedAt(at));
                    }
                }
                match changed_at {
                    Some(at) => {
                        debug!("X keymap changed while typing; planning again from byte {at}");
                        start = at;
                    }
                    None => return Ok(Typed::All),
                }
            }
            anyhow::bail!("the X keymap kept changing while typing; stopped before byte {start}")
        })();
        // The text went out either way; a binding left behind is undone by
        // the next connection.
        if let Err(_e) = self.xtest().unbind_all() {
            warn!("failed to unbind spare keycodes: {_e:#}");
        }
        if let Err(_e) = self.xtest().relock_caps(caps) {
            warn!("failed to lock Caps Lock again: {_e:#}");
        }
        typed
    }

    /// Release the modifiers, send `steps` (planned over `text`) through
    /// [`run_gated`] with AltGr on `level3`, then flush, after a stop too.
    fn send_steps(
        &mut self,
        text: &str,
        steps: Vec<(usize, Step)>,
        level3: u16,
        paste_wait: Duration,
        gate: &mut dyn FnMut(usize) -> ControlFlow<()>,
    ) -> anyhow::Result<Typed> {
        self.release_all_modifiers()?;
        let typed = run_gated(steps, gate, |step| match step {
            Step::Key(mapping) => {
                self.tap_key_using(&mapping.main, level3)?;
                if let Some(follow) = mapping.follow.as_ref() {
                    self.tap_key_using(follow, level3)?;
                }
                Ok(())
            }
            Step::Paste(range) => self.paste_text(&text[range], paste_wait),
        })?;

        self.sink.sync()?;
        Ok(typed)
    }

    /// Emit Backspace `count` times.
    pub fn backspace(&mut self, count: usize) -> anyhow::Result<()> {
        self.release_all_modifiers()?;

        for _ in 0..count {
            self.tap_key(&KeyTap {
                keycode: Key::KEY_BACKSPACE.code(),
                shift: false,
                altgr: false,
            })?;
        }

        self.sink.sync()
    }

    /// Press all keys in `keys`, then release them in reverse order.
    ///
    /// Each press and release is separated by `self.key_delay`.
    pub fn send_combo(&mut self, keys: &[Key]) -> anyhow::Result<()> {
        self.release_all_modifiers()?;

        // Press all keys in order.
        for key in keys {
            self.sink.key(key.code(), true)?;
            self.pause()?;
        }

        // Release in reverse order.
        for key in keys.iter().rev() {
            self.sink.key(key.code(), false)?;
            self.pause()?;
        }

        self.sink.sync()
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Send queued events, then wait `key_delay` (at least
    /// [`Sink::min_delay`]).
    fn pause(&mut self) -> anyhow::Result<()> {
        self.sink.flush()?;
        thread::sleep(self.key_delay.max(self.sink.min_delay()));
        Ok(())
    }

    /// Press or release a modifier key.
    fn set_modifier(&mut self, modifier: Key, pressed: bool) -> anyhow::Result<()> {
        self.sink.key(modifier.code(), pressed)?;
        self.pause()
    }

    /// Press and release a single key, with Shift and/or AltGr held as needed.
    ///
    /// AltGr is the keycode XKB exposes for `ISO_Level3_Shift`. On some
    /// X11 layouts that is a dedicated `<LVL3>` keycode rather than
    /// `KEY_RIGHTALT`; using the XKB keycode keeps third-level characters
    /// like `é` working with uinput.
    fn tap_key(&mut self, tap: &KeyTap) -> anyhow::Result<()> {
        self.tap_key_using(tap, self.keymap.level3_keycode())
    }

    fn tap_key_using(&mut self, tap: &KeyTap, level3: u16) -> anyhow::Result<()> {
        let result = self.tap_key_inner(tap, level3);
        if result.is_err() {
            // Best effort even if a press or flush failed mid-character.
            let _ = self.sink.key(tap.keycode, false);
            let _ = self.sink.key(level3, false);
            let _ = self.sink.key(Key::KEY_LEFTSHIFT.code(), false);
            let _ = self.sink.flush();
        }
        result
    }

    fn tap_key_inner(&mut self, tap: &KeyTap, level3: u16) -> anyhow::Result<()> {
        let level3_key = Key::new(level3);

        if tap.shift {
            self.set_modifier(Key::KEY_LEFTSHIFT, true)?;
        }
        if tap.altgr {
            self.set_modifier(level3_key, true)?;
        }

        self.sink.key(tap.keycode, true)?;
        self.pause()?;
        self.sink.key(tap.keycode, false)?;
        self.pause()?;

        if tap.altgr {
            self.set_modifier(level3_key, false)?;
        }
        if tap.shift {
            self.set_modifier(Key::KEY_LEFTSHIFT, false)?;
        }

        Ok(())
    }

    /// Release all modifier keys to prevent interference with injected text.
    fn release_all_modifiers(&mut self) -> anyhow::Result<()> {
        let level3_key = Key::new(self.keymap.level3_keycode());
        let modifiers = [
            Key::KEY_LEFTSHIFT,
            Key::KEY_RIGHTSHIFT,
            Key::KEY_LEFTCTRL,
            Key::KEY_RIGHTCTRL,
            Key::KEY_LEFTALT,
            Key::KEY_RIGHTALT,
            level3_key,
            Key::KEY_LEFTMETA,
            Key::KEY_RIGHTMETA,
        ];

        for modifier in &modifiers {
            self.sink.key(modifier.code(), false)?;
        }
        self.pause()
    }

    /// Paste `text` through the clipboard with the paste keys (Ctrl+V, or
    /// those from [`Keyboard::set_paste_keys`]), then restore the clipboard
    /// (see [`paste_with_restore`]). [`Keyboard::send_combo`] syncs, so the
    /// keys reach the server before the wait starts.
    fn paste_text(&mut self, text: &str, read_wait: Duration) -> anyhow::Result<()> {
        let clipboard = Arc::clone(&self.clipboard);
        let keys = self.paste_keys.keys().to_vec();
        paste_with_restore(clipboard.as_ref(), text, read_wait, || {
            self.send_combo(&keys)
        })
    }
}

/// The paste keys until [`Keyboard::set_paste_keys`] is called.
const CTRL_V: [Key; 2] = [Key::KEY_LEFTCTRL, Key::KEY_V];

/// The keys a [`Keyboard`] pastes with: Ctrl+V, or what the last
/// [`PasteKeys`] gave, asked at the first paste after it was set.
struct PasteKeySource {
    keys: Vec<Key>,
    pending: Option<PasteKeys>,
    /// The detected layouts and options; `None` keeps the keys as given.
    session: Option<KeyboardLayout>,
    /// The last keys checked against `session`, and whether they switch its
    /// layout group.
    checked: Option<(Vec<Key>, bool)>,
}

impl Default for PasteKeySource {
    fn default() -> Self {
        Self {
            keys: CTRL_V.to_vec(),
            pending: None,
            session: None,
            checked: None,
        }
    }
}

impl PasteKeySource {
    fn set(&mut self, keys: PasteKeys) {
        self.pending = Some(keys);
    }

    fn keys(&mut self) -> &[Key] {
        if let Some(pending) = self.pending.take() {
            self.keys = pending();
            if self.keys != CTRL_V && self.switch_group() {
                debug!("the paste keys switch the keyboard layout; pasting with Ctrl+V");
                self.keys = CTRL_V.to_vec();
            }
        }
        &self.keys
    }

    /// Whether `keys` switch the layout group of `session`, answered again
    /// only when they differ from the last keys checked.
    fn switch_group(&mut self) -> bool {
        match &self.checked {
            Some((keys, switches)) if *keys == self.keys => *switches,
            _ => {
                let switches = self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.paste_keys_switch_group(&self.keys));
                self.checked = Some((self.keys.clone(), switches));
                switches
            }
        }
    }
}

/// Put `text` on `clipboard`, run `send_paste` (the paste keystroke), wait
/// `read_wait` for the target to read the clipboard, then put back what the
/// clipboard held before.
///
/// The wait is inline, never on another thread: the pasted runs of one text
/// go out one after another, and a restore still pending when the next run
/// starts would let that run save this run's text as the user's clipboard,
/// and leave it there at the end. The restore is skipped when the clipboard
/// no longer holds `text` (the user or another app copied something during
/// the wait, which a restore would throw away), and when the clipboard could
/// not be read before the paste (non-text content is never overwritten with
/// a guess). A failed `send_paste` leaves `text` on the clipboard.
fn paste_with_restore(
    clipboard: &dyn ClipboardBackend,
    text: &str,
    read_wait: Duration,
    send_paste: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let saved = clipboard.get_text().ok();
    clipboard
        .set_text(text)
        .context("failed to set clipboard for paste")?;

    // Small delay to ensure clipboard is ready.
    thread::sleep(Duration::from_millis(10));

    send_paste()?;
    thread::sleep(read_wait);

    let Some(previous) = saved else {
        return Ok(());
    };
    match clipboard.get_text() {
        Ok(current) if current == text => {
            if let Err(_e) = clipboard.set_text(&previous) {
                warn!("failed to restore clipboard: {_e}");
            }
        }
        Ok(_) => {
            debug!("clipboard changed during paste; not restoring it");
        }
        Err(_e) => {
            warn!("failed to read clipboard before restoring it, not restoring: {_e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tap(keycode: u16) -> KeyTap {
        KeyTap {
            keycode,
            shift: false,
            altgr: false,
        }
    }

    /// A stand-in keymap: ASCII letters are one tap (keycode = the byte),
    /// `ã` is a dead tilde (100) followed by `a`, and nothing else maps
    /// (so it is pasted).
    fn lookup(ch: char) -> Option<KeyMapping> {
        match ch {
            'a'..='z' | ' ' => Some(KeyMapping {
                main: tap(ch as u16),
                follow: None,
            }),
            'ã' => Some(KeyMapping {
                main: tap(100),
                follow: Some(tap('a' as u16)),
            }),
            _ => None,
        }
    }

    /// Each step as (offset, what it sends): `key:<main>[+<follow>]` or
    /// the pasted text.
    fn plan(text: &str) -> Vec<(usize, String)> {
        plan_steps(text, 0..text.len(), lookup)
            .into_iter()
            .map(|(at, step)| {
                let what = match step {
                    Step::Key(m) => match m.follow {
                        Some(f) => format!("key:{}+{}", m.main.keycode, f.keycode),
                        None => format!("key:{}", m.main.keycode),
                    },
                    Step::Paste(range) => {
                        assert_eq!(range.start, at, "a paste is asked about at its start");
                        format!("paste:{}", &text[range])
                    }
                };
                (at, what)
            })
            .collect()
    }

    #[test]
    fn mapped_characters_are_one_step_each_at_their_byte_offset() {
        assert_eq!(
            plan("ab c"),
            vec![
                (0, "key:97".to_string()),
                (1, "key:98".to_string()),
                (2, "key:32".to_string()),
                (3, "key:99".to_string()),
            ]
        );
        assert!(plan("").is_empty());
    }

    #[test]
    fn a_dead_key_pair_is_one_step() {
        // `ã` is two UTF-8 bytes, so `b` sits at offset 2.
        assert_eq!(
            plan("ãb"),
            vec![(0, "key:100+97".to_string()), (2, "key:98".to_string())]
        );
    }

    #[test]
    fn a_run_of_unmapped_characters_is_one_paste_at_its_start() {
        // Each emoji is 4 bytes, `€` is 3.
        assert_eq!(
            plan("a😀😀b€€"),
            vec![
                (0, "key:97".to_string()),
                (1, "paste:😀😀".to_string()),
                (9, "key:98".to_string()),
                (10, "paste:€€".to_string()),
            ]
        );
        assert_eq!(
            plan("😀a"),
            vec![(0, "paste:😀".to_string()), (4, "key:97".to_string())]
        );
    }

    #[test]
    fn pastes_are_joined_with_the_mapped_text_between_them() {
        let rows: [(&str, &[&str], u64); 6] = [
            ("😀", &["0:😀"], 400),
            ("a😀😀b", &["0:key", "1:😀😀", "9:key"], 400),
            ("a😀 b 😀c", &["0:key", "1:😀 b 😀", "12:key"], 1000),
            ("שלום לכל העולם", &["0:שלום לכל העולם"], 1000),
            ("ab", &["0:key", "1:key"], 400),
            ("", &[], 400),
        ];
        for (text, expected, wait_ms) in rows {
            let (steps, wait) = join_pastes(plan_steps(text, 0..text.len(), lookup));
            let joined: Vec<_> = steps
                .into_iter()
                .map(|(at, step)| match step {
                    Step::Key(_) => format!("{at}:key"),
                    Step::Paste(range) => format!("{at}:{}", &text[range]),
                })
                .collect();
            assert_eq!(joined, expected, "{text:?}");
            assert_eq!(wait, Duration::from_millis(wait_ms), "{text:?}");
        }
    }

    #[test]
    fn the_steps_cover_the_text_in_order() {
        let text = "grüße ã 😀 x€y";
        let mut covered = String::new();
        let mut last = None;
        for (at, step) in plan_steps(text, 0..text.len(), lookup) {
            assert!(text.is_char_boundary(at), "offset {at} splits a character");
            if let Some(last) = last {
                assert!(last < at, "offsets go up");
            }
            last = Some(at);
            match step {
                Step::Key(_) => {
                    let ch = text[at..].chars().next().unwrap();
                    covered.push(ch);
                }
                Step::Paste(range) => covered.push_str(&text[range]),
            }
        }
        assert_eq!(covered, text);
    }

    /// A clipboard holding one text, shared with a fake app thread.
    struct FakeClipboard(std::sync::Mutex<String>);

    impl ClipboardBackend for FakeClipboard {
        fn get_text(&self) -> anyhow::Result<String> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn set_text(&self, text: &str) -> anyhow::Result<()> {
            *self.0.lock().unwrap() = text.to_string();
            Ok(())
        }

        fn get_primary_selection(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn recorder(session: KeyboardLayout) -> Keyboard {
        Keyboard {
            sink: Sink::Recorder(Vec::new()),
            keymap: XkbKeymap::from_layout(&session).unwrap(),
            clipboard: Arc::new(FakeClipboard(std::sync::Mutex::new(String::new()))),
            key_delay: Duration::ZERO,
            managed_layouts: false,
            paste_keys: PasteKeySource {
                session: Some(session),
                ..PasteKeySource::default()
            },
        }
    }

    #[test]
    fn kde_switches_and_restores_layouts_and_joins_pastes_within_each_run() -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        // Isolate the simulated KDE session from the other tests and the user's D-Bus.
        const NO_BUS: &str = "disabled:xkb-type-test";
        if std::env::var("DBUS_SESSION_BUS_ADDRESS").as_deref() != Ok(NO_BUS) {
            let exe = std::env::current_exe()?;
            let dir = exe.with_file_name(format!("kde-test-{}", std::process::id()));
            fs::create_dir(&dir)?;
            fs::write(dir.join("kxkbrc"), "[Layout]\nLayoutList=us,ru\n")?;
            let gdbus = dir.join("gdbus");
            fs::write(
                &gdbus,
                r#"#!/bin/sh
args="$*"
case " $args " in *" --dest org.kde.keyboard "*) ;; *) exit 1 ;; esac
case " $args " in *" --object-path /Layouts "*) ;; *) exit 1 ;; esac
case "$args" in
  *" --method org.kde.KeyboardLayouts.getLayoutsList") echo "([('us', '', 'US'), ('ru', '', 'RU')],)" ;;
  *" --method org.kde.KeyboardLayouts.getLayout") echo '(uint32 1,)' ;;
  *" --method org.kde.KeyboardLayouts.setLayout "[01]) echo "${args##* }" >> calls; echo '(true,)' ;;
  *) exit 1 ;;
esac
"#,
            )?;
            fs::set_permissions(&gdbus, fs::Permissions::from_mode(0o700))?;
            let child = Command::new(exe)
                .arg("kde_switches_and_restores_layouts_and_joins_pastes_within_each_run")
                .current_dir(&dir)
                .env("DBUS_SESSION_BUS_ADDRESS", NO_BUS)
                .env("PATH", &dir)
                .env("XDG_CONFIG_HOME", &dir)
                .env("XDG_CURRENT_DESKTOP", "KDE")
                .env("WAYLAND_DISPLAY", "test")
                .env_remove("XKB_DEFAULT_OPTIONS")
                .output()?;
            let calls = fs::read_to_string(dir.join("calls"));
            fs::remove_dir_all(dir)?;
            assert!(child.status.success(), "{child:?}");
            assert_eq!(calls?, "0\n1\n0\n1\n", "preflight, switch and restore");
            return Ok(());
        }
        let mut kb = recorder(KeyboardLayout {
            layout: "us".into(),
            variant: String::new(),
            options: String::new(),
        });
        kb.managed_layouts = true;
        // Each layout pastes its two emoji and the text between them together.
        let mut offsets = Vec::new();
        let typed = kb.type_text_gated("я😀 я 😀a😀 hi 😀", &mut |at| {
            offsets.push(at);
            ControlFlow::Continue(())
        })?;
        assert_eq!(typed, Typed::All);
        assert_eq!(offsets, [0, 2, 14, 15]);
        Ok(())
    }

    /// Two pasted runs into an app that reads the clipboard some time after
    /// each paste keystroke, the first time slowly. Each run pastes its own
    /// text, the user's clipboard is back after a run, and a copy the user
    /// makes during a paste is kept, not overwritten by the restore.
    #[test]
    fn a_paste_keeps_its_text_for_a_slow_read_and_restores_only_the_users_copy() {
        let clipboard = Arc::new(FakeClipboard(std::sync::Mutex::new("user's copy".into())));
        // (text, when the app reads it after the keystroke, what the user
        // copies right after that read, the clipboard after the run)
        let runs = [
            ("שלום עולם", 600, None, "user's copy"),
            ("עולם", 5, Some("copied meanwhile"), "copied meanwhile"),
        ];
        let mut apps = Vec::new();
        for (text, read_after_ms, user_copy, clipboard_after) in runs {
            let (steps, wait) = join_pastes(plan_steps(text, 0..text.len(), lookup));
            let [(0, Step::Paste(range))] = steps.as_slice() else {
                panic!("expected one paste for {text:?}");
            };
            paste_with_restore(clipboard.as_ref(), &text[range.clone()], wait, || {
                let clipboard = Arc::clone(&clipboard);
                apps.push(thread::spawn(move || {
                    thread::sleep(Duration::from_millis(read_after_ms));
                    assert_eq!(clipboard.get_text().expect(text), text, "{text:?}");
                    if let Some(copy) = user_copy {
                        clipboard.set_text(copy).expect(text);
                    }
                }));
                Ok(())
            })
            .expect(text);
            assert_eq!(
                clipboard.get_text().expect(text),
                clipboard_after,
                "{text:?}"
            );
        }
        for app in apps {
            app.join().unwrap();
        }
    }

    /// The paste keys are Ctrl+V until set. A source that is set is asked at
    /// the first paste the gate lets through, and its keys serve every later
    /// paste of the text; it is never asked when nothing is pasted. Its
    /// Ctrl+Shift+V becomes Ctrl+V when pressing it switches the session's
    /// layout group.
    #[test]
    fn paste_keys_are_asked_once_at_the_first_paste() {
        use crate::KeyInjector;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const CTRL_V: &[Key] = &[Key::KEY_LEFTCTRL, Key::KEY_V];
        const CTRL_SHIFT_V: &[Key] = &[Key::KEY_LEFTCTRL, Key::KEY_LEFTSHIFT, Key::KEY_V];
        // (text, whether paste keys are set, whether Ctrl+Shift switches the
        // session's layout group, the offset the gate stops at, the keys of
        // each paste, how often the source is asked)
        type Row<'a> = (&'a str, bool, bool, Option<usize>, &'a [&'a [Key]], usize);
        let rows: [Row; 5] = [
            ("a✓", false, false, None, &[CTRL_V], 0),
            ("✓a✓", true, false, None, &[CTRL_SHIFT_V], 1),
            ("ab", true, false, None, &[], 0),
            ("a✓", true, false, Some(1), &[], 0),
            ("✓a✓", true, true, None, &[CTRL_V], 1),
        ];
        for (text, set, switches, stop_at, want, want_asked) in rows {
            let case = format!("{text:?} set = {set}, switches = {switches}, stop at {stop_at:?}");
            let (layouts, options) = if switches {
                ("us,ru", "grp:ctrl_shift_toggle")
            } else {
                ("us", "")
            };
            let session = KeyboardLayout {
                layout: layouts.into(),
                variant: String::new(),
                options: options.into(),
            };
            let mut keyboard = recorder(session);
            let asked = Arc::new(AtomicUsize::new(0));
            if set {
                let counter = Arc::clone(&asked);
                KeyInjector::set_paste_keys(
                    &mut keyboard,
                    Box::new(move || {
                        counter.fetch_add(1, Ordering::SeqCst);
                        CTRL_SHIFT_V.to_vec()
                    }),
                );
            }
            let mut gate = |at: usize| match stop_at {
                Some(stop) if at >= stop => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            };
            let typed = KeyInjector::type_text(&mut keyboard, text, &mut gate).expect(&case);
            assert_eq!(
                typed,
                stop_at.map_or(Typed::All, Typed::StoppedAt),
                "{case}"
            );
            let Sink::Recorder(events) = &keyboard.sink else {
                unreachable!()
            };
            // The keys held when V goes down: one entry per paste.
            let mut held = Vec::new();
            let mut pastes = Vec::new();
            for &(code, pressed) in events {
                let key = Key::new(code);
                if pressed {
                    held.push(key);
                    if key == Key::KEY_V {
                        pastes.push(held.clone());
                    }
                } else {
                    held.retain(|&k| k != key);
                }
            }
            assert_eq!(pastes, want, "{case}");
            assert_eq!(asked.load(Ordering::SeqCst), want_asked, "{case}: asked");
        }
    }

    /// The gate is asked once per step, so a break mid-text stops at a step
    /// boundary: never between a dead key and its letter, never inside a
    /// paste run. What is left is exactly the untyped rest.
    #[test]
    fn a_break_leaves_the_rest_from_a_step_boundary() {
        let text = "aã😀😀b";
        let steps = plan_steps(text, 0..text.len(), lookup);
        let offsets: Vec<usize> = steps.iter().map(|(at, _)| *at).collect();
        assert_eq!(offsets, vec![0, 1, 3, 11]);

        for (n, &stop) in offsets.iter().enumerate() {
            let mut gate = |at: usize| {
                if at == stop {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            };
            let mut sent = 0;
            let typed = run_gated(plan_steps(text, 0..text.len(), lookup), &mut gate, |_| {
                sent += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(typed, Typed::StoppedAt(stop));
            assert_eq!(sent, n, "steps before the break");
        }
    }
}
