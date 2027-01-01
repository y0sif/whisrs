//! GNOME input-source and KDE keyboard-layout switching for uinput typing.
//!
//! A uinput key is read through the compositor's active layout, so with GNOME
//! sources `us,ru` and Russian active, the US-group key for `,` types `б`. When the
//! whisrs Shell extension exports `org.whisrs.Keyboard` (GNOME 50), a
//! [`LayoutSession`] types with one group-restricted [`XkbKeymap`] per GNOME source:
//!
//! 1. One `gdbus` `Snapshot` call reads the sources, their XKB rules and the active
//!    one. Nothing is spawned outside a GNOME or KDE Wayland session ([`prepare`]).
//! 2. The text is split into runs: the current source keeps a character its map has,
//!    else the first source that has it takes over. A character no source has stays
//!    in the current run and is pasted.
//! 3. Text the active source types alone (its group has its own punctuation) is sent
//!    with that source's map and no `Select` call.
//! 4. Otherwise the preflight selects each other source the runs need, then the
//!    active one again. A failure there restores the active source and the caller
//!    types the legacy way. Past the preflight nothing falls back: an error ends the
//!    typing and no text is replayed.
//! 5. Each run is one send, gated per key and per paste with offsets into the whole
//!    text. `Select` runs only between runs, after a drain delay (uinput has no
//!    acknowledgement that a key was consumed). The gate is asked for a run's first
//!    key after its switch, so it sees a modifier pressed during the switch.
//! 6. When the last selected source is not the original one, the original is
//!    selected again: after completion, a stop or an error. A failed restore is an
//!    error, never a fallback.
//!
//! The bridge replies with JSON as an array of bytes, which avoids GVariant string
//! escaping (source IDs and XKB options can contain quotes).
//!
//! KDE Plasma on Wayland lists and switches layouts via `org.kde.keyboard`.
//! Use the model, variants and enabled options from `kxkbrc` only when its layouts
//! match KWin's list. Within each layout run, missing characters share one paste.

use std::ops::{ControlFlow, Range};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::{Typed, XkbKeymap};

/// Wait before a switch, and before the restore, so the compositor reads the last
/// uinput release with the source it was typed for.
const DRAIN: Duration = Duration::from_millis(20);

pub(crate) trait LayoutControl {
    fn select(&mut self, id: &str) -> Result<()>;
}

struct GnomeControl {
    sources: Value,
}

impl GnomeControl {
    fn call(method: &str, id: Option<&str>) -> Result<Value> {
        let mut command = std::process::Command::new("gdbus");
        command.args([
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.gnome.Shell",
            "--object-path",
            "/org/whisrs/Keyboard",
            "--method",
            &format!("org.whisrs.Keyboard.{method}"),
        ]);
        if let Some(id) = id {
            command.arg(id);
        }
        let output = command
            .output()
            .context("cannot run gdbus layout control")?;
        anyhow::ensure!(
            output.status.success(),
            "GNOME layout control: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        decode_reply(&String::from_utf8(output.stdout)?)
    }
}

fn decode_reply(reply: &str) -> Result<Value> {
    let bytes = reply
        .trim()
        .strip_prefix("([byte ")
        .and_then(|s| s.strip_suffix("],)"))
        .context("unexpected GNOME layout reply")?
        .split(',')
        .map(|byte| {
            u8::from_str_radix(
                byte.trim()
                    .strip_prefix("0x")
                    .context("invalid reply byte")?,
                16,
            )
            .context("invalid reply byte")
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::from_slice(&bytes)?)
}

impl LayoutControl for GnomeControl {
    fn select(&mut self, id: &str) -> Result<()> {
        let state = Self::call("Select", Some(id))?;
        anyhow::ensure!(
            state["current"] == id,
            "GNOME did not select requested source"
        );
        anyhow::ensure!(
            state["sources"] == self.sources,
            "GNOME keyboard configuration changed"
        );
        Ok(())
    }
}

/// KWin's layouts, by index into its layout list.
struct KdeControl;

impl KdeControl {
    fn call(method: &str, index: Option<&str>) -> Result<String> {
        let mut command = std::process::Command::new("gdbus");
        command.args([
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.kde.keyboard",
            "--object-path",
            "/Layouts",
            "--method",
            &format!("org.kde.KeyboardLayouts.{method}"),
        ]);
        command.args(index);
        let output = command
            .output()
            .context("cannot run gdbus layout control")?;
        anyhow::ensure!(
            output.status.success(),
            "KDE layout control: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?)
    }
}

impl LayoutControl for KdeControl {
    fn select(&mut self, id: &str) -> Result<()> {
        let reply = Self::call("setLayout", Some(id))?;
        anyhow::ensure!(
            reply.trim() == "(true,)",
            "KDE did not select the requested layout"
        );
        Ok(())
    }
}

/// The XKB layout codes in a `getLayoutsList` reply, such as
/// `([('us', '', 'English (US)'), ('il', '', 'Hebrew')],)`: the first of each
/// three strings. gdbus quotes a string that has a `'` in it with `"`.
fn kde_layout_codes(reply: &str) -> Result<Vec<String>> {
    let mut strings = Vec::new();
    let mut chars = reply.chars();
    while let Some(quote) = chars.find(|c| matches!(c, '\'' | '"')) {
        let mut string = String::new();
        loop {
            match chars.next().context("unterminated string in KDE reply")? {
                '\\' => string.extend(chars.next()),
                c if c == quote => break,
                c => string.push(c),
            }
        }
        strings.push(string);
    }
    anyhow::ensure!(
        !strings.is_empty() && strings.len() % 3 == 0,
        "unexpected KDE layout reply"
    );
    Ok(strings.into_iter().step_by(3).collect())
}

/// The XKB names KWin compiled its keymap from.
#[derive(Debug, Default, PartialEq)]
struct KdeRules {
    layouts: String,
    variants: String,
    model: String,
    options: String,
}

/// The `[Layout]` group of `kxkbrc`.
fn parse_kxkbrc(text: &str, default_options: &str) -> KdeRules {
    let mut rules = KdeRules::default();
    let mut in_layout = false;
    let mut reset_options = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_layout = line == "[Layout]";
        } else if let Some((key, value)) = line.split_once('=').filter(|_| in_layout) {
            let field = match key.trim() {
                "LayoutList" => &mut rules.layouts,
                "VariantList" => &mut rules.variants,
                "Model" => &mut rules.model,
                "Options" => &mut rules.options,
                "ResetOldOptions" => {
                    reset_options = !matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "false" | "no" | "off" | "0"
                    );
                    continue;
                }
                _ => continue,
            };
            *field = value.trim().to_owned();
        }
    }
    // KWin uses the environment unless the user enabled custom options.
    if !reset_options {
        default_options.clone_into(&mut rules.options);
    }
    rules
}

fn read_kxkbrc() -> Result<KdeRules> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::path::Path::new(&std::env::var_os("HOME")?).join(".config")))
        .context("no config folder")?;
    let text = std::fs::read_to_string(config.join("kxkbrc")).context("cannot read kxkbrc")?;
    let defaults = std::env::var("XKB_DEFAULT_OPTIONS").unwrap_or_default();
    Ok(parse_kxkbrc(&text, &defaults))
}

/// Whether this is a Wayland session of `name`: `desktop` is
/// `XDG_CURRENT_DESKTOP` (a `:`-separated list), `wayland` whether
/// `WAYLAND_DISPLAY` is set.
fn is_session(name: &str, desktop: Option<&str>, wayland: bool) -> bool {
    wayland
        && desktop.is_some_and(|value| value.split(':').any(|part| part.eq_ignore_ascii_case(name)))
}

pub(crate) struct LayoutSession<C> {
    control: C,
    pub(crate) join_pastes: bool,
    original: usize,
    maps: Vec<XkbKeymap>,
    ids: Vec<String>,
}

impl LayoutSession<GnomeControl> {
    fn connect() -> Result<Self> {
        let state = GnomeControl::call("Snapshot", None)?;
        let sources = state["sources"]
            .as_array()
            .context("missing GNOME sources")?;
        let mut maps = Vec::new();
        let mut ids = Vec::new();
        for source in sources {
            let string = |key: &str| source[key].as_str().context("missing XKB rule");
            maps.push(XkbKeymap::for_group(
                string("layouts")?,
                string("variants")?,
                string("model")?,
                string("options")?,
                source["group"]
                    .as_u64()
                    .and_then(|n| n.try_into().ok())
                    .context("missing XKB group")?,
            )?);
            ids.push(string("id")?.to_owned());
        }
        let original = ids
            .iter()
            .position(|id| state["current"] == *id)
            .context("unknown active GNOME source")?;
        Ok(Self {
            control: GnomeControl {
                sources: state["sources"].clone(),
            },
            join_pastes: false,
            original,
            maps,
            ids,
        })
    }
}

impl LayoutSession<KdeControl> {
    fn connect() -> Result<Self> {
        let codes = kde_layout_codes(&KdeControl::call("getLayoutsList", None)?)?;
        let reply = KdeControl::call("getLayout", None)?;
        let active = reply
            .trim()
            .strip_prefix("(uint32 ")
            .and_then(|s| s.strip_suffix(",)"))
            .and_then(|s| s.parse().ok())
            .context("unexpected KDE active layout")?;
        Self::new(&codes, active, &read_kxkbrc()?)
    }

    /// `codes` and the index `active` come from KWin, `rules` from `kxkbrc`.
    fn new(codes: &[String], active: usize, rules: &KdeRules) -> Result<Self> {
        anyhow::ensure!(
            rules.layouts.split(',').eq(codes.iter()),
            "kxkbrc does not list the layouts KWin has"
        );
        anyhow::ensure!(active < codes.len(), "unknown active KDE layout");
        let maps = (0..codes.len())
            .map(|group| {
                XkbKeymap::for_group(
                    &rules.layouts,
                    &rules.variants,
                    &rules.model,
                    &rules.options,
                    group as u32,
                )
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            control: KdeControl,
            join_pastes: true,
            original: active,
            maps,
            ids: (0..codes.len()).map(|index| index.to_string()).collect(),
        })
    }
}

impl<C: LayoutControl + 'static> LayoutSession<C> {
    fn boxed(self) -> LayoutSession<Box<dyn LayoutControl>> {
        LayoutSession {
            control: Box::new(self.control),
            join_pastes: self.join_pastes,
            original: self.original,
            maps: self.maps,
            ids: self.ids,
        }
    }
}

impl LayoutControl for Box<dyn LayoutControl> {
    fn select(&mut self, id: &str) -> Result<()> {
        (**self).select(id)
    }
}

/// The session for one typing call, or `None` when the desktop has no layout
/// control and the caller types the legacy way. Nothing is spawned outside a
/// GNOME or KDE Wayland session.
pub(crate) fn prepare() -> Option<LayoutSession<Box<dyn LayoutControl>>> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let session = if is_session("GNOME", desktop.as_deref(), wayland) {
        LayoutSession::<GnomeControl>::connect().map(LayoutSession::boxed)
    } else if is_session("KDE", desktop.as_deref(), wayland) {
        LayoutSession::<KdeControl>::connect().map(LayoutSession::boxed)
    } else {
        return None;
    };
    session
        .map_err(|_error| {
            #[cfg(feature = "logging")]
            log::debug!("layout control unavailable, using legacy input: {_error:#}");
        })
        .ok()
}

impl<C: LayoutControl> LayoutSession<C> {
    /// Split `text` into runs, each typed with one source: (source, byte range).
    /// The current source keeps a character its map has; otherwise the first
    /// source that has it takes over. A character no source has stays in the
    /// current run (it is pasted).
    fn plan(&self, text: &str) -> Vec<(usize, Range<usize>)> {
        let mut runs: Vec<(usize, Range<usize>)> = Vec::new();
        let mut current = self.original;
        for (at, ch) in text.char_indices() {
            if self.maps[current].lookup(ch).is_none() {
                if let Some(source) = self.maps.iter().position(|map| map.lookup(ch).is_some()) {
                    current = source;
                }
            }
            let end = at + ch.len_utf8();
            match runs.last_mut() {
                Some((source, range)) if *source == current => range.end = end,
                _ => runs.push((current, at..end)),
            }
        }
        runs
    }

    /// Select each source `runs` needs besides the original, then the original
    /// again. `Ok(false)`: a select failed and the original is back, so the
    /// caller may still type the legacy way.
    fn preflight(&mut self, runs: &[(usize, Range<usize>)]) -> Result<bool> {
        let original = self.original;
        let checked = (0..self.ids.len())
            .filter(|&source| source != original && runs.iter().any(|(s, _)| *s == source))
            .try_for_each(|source| self.control.select(&self.ids[source]));
        self.control
            .select(&self.ids[original])
            .context("failed to restore layout after preflight")?;
        match checked {
            Ok(()) => Ok(true),
            Err(_error) => {
                #[cfg(feature = "logging")]
                log::debug!("layout preflight failed, original source restored, using legacy input: {_error:#}");
                Ok(false)
            }
        }
    }

    /// Type `text`, one run at a time. `send` types `text[range]` with the map
    /// given, asking the gate it is handed with offsets into `text`, and returns
    /// [`Typed::StoppedAt`] such an offset on a stop. `Ok(None)`: the preflight
    /// failed with the original source restored and nothing sent, so the caller
    /// types the text the legacy way.
    pub(crate) fn type_text(
        &mut self,
        text: &str,
        gate: &mut dyn FnMut(usize) -> ControlFlow<()>,
        mut send: impl FnMut(
            &XkbKeymap,
            Range<usize>,
            &mut dyn FnMut(usize) -> ControlFlow<()>,
        ) -> Result<Typed>,
    ) -> Result<Option<Typed>> {
        let runs = self.plan(text);
        if runs.iter().all(|(source, _)| *source == self.original) {
            return send(&self.maps[self.original], 0..text.len(), gate)
                .context("injection failed; part of the text may have been sent, no replay")
                .map(Some);
        }
        if !self.preflight(&runs)? {
            return Ok(None);
        }
        let mut current = self.original;
        let result = (|| {
            for (source, range) in runs {
                let (start, end) = (range.start, range.end);
                if source != current {
                    std::thread::sleep(DRAIN);
                    // A switch can take effect even when its acknowledgement fails.
                    current = source;
                    self.control.select(&self.ids[source]).with_context(|| {
                        format!("layout switch failed before byte {start}; prefix already sent, no replay")
                    })?;
                }
                // The gate sees a modifier pressed during the switch.
                let typed = send(&self.maps[source], range, gate).with_context(|| {
                    format!("injection failed in bytes {start}..{end}; part of them may have been sent, no replay")
                })?;
                if typed != Typed::All {
                    return Ok(typed);
                }
            }
            Ok(Typed::All)
        })();
        if current == self.original {
            return result.map(Some);
        }
        // Let the compositor consume the final uinput release before restoring.
        std::thread::sleep(DRAIN);
        let restored = self.control.select(&self.ids[self.original]);
        match (result, restored) {
            (Ok(typed), Ok(())) => Ok(Some(typed)),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => {
                Err(error
                    .context("text sent or stopped; failed to restore original layout; no replay"))
            }
            (Err(error), Err(restore)) => Err(error.context(format!(
                "also failed to restore original layout: {restore:#}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyboard::{plan_steps, Step};
    use crate::run_gated;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn byte_array_replies_decode_without_gvariant_string_unescaping() {
        let json = r#"{"current":"us","sources":[{"id":"us+intl","options":"compose:ralt"}]}"#;
        let encoded = json
            .bytes()
            .map(|byte| format!("0x{byte:02x}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            decode_reply(&format!("([byte {encoded}],)\n")).unwrap(),
            serde_json::from_str::<Value>(json).unwrap()
        );
        for invalid in [
            "('',)",
            "(@ay [],)",
            "([byte 0xff],)",
            "([byte 0x100],)",
            "([byte nope],)",
        ] {
            assert!(decode_reply(invalid).is_err());
        }
    }

    #[test]
    fn only_a_gnome_or_kde_wayland_session_has_layout_control() {
        for (desktop, wayland, gnome, kde) in [
            (Some("GNOME"), true, true, false),
            (Some("ubuntu:GNOME"), true, true, false),
            (Some("KDE"), true, false, true),
            (Some("Hyprland"), true, false, false),
            (None, true, false, false),
            (Some("GNOME"), false, false, false),
            (Some("KDE"), false, false, false),
        ] {
            let row = format!("{desktop:?}, wayland {wayland}");
            assert_eq!(is_session("GNOME", desktop, wayland), gnome, "{row}");
            assert_eq!(is_session("KDE", desktop, wayland), kde, "{row}");
        }
    }

    #[test]
    fn kde_replies_give_the_layout_codes() {
        for (reply, codes) in [
            (
                "([('us', '', 'English (US)'), ('il', '', 'Hebrew')],)\n",
                Some(vec!["us", "il"]),
            ),
            // A `'` in a name changes the quotes, a `"` too is escaped.
            (
                r#"([('us', 'a', "it's"), ('ru', "'b", 'x'), ('de', '', 'a\'b"c')],)"#,
                Some(vec!["us", "ru", "de"]),
            ),
            ("(@a(sss) [],)", None),
            ("([('us', '')],)", None),
            ("([('us', '', 'Engl", None),
        ] {
            assert_eq!(
                kde_layout_codes(reply).ok(),
                codes.map(|codes| codes.into_iter().map(str::to_owned).collect()),
                "{reply}"
            );
        }
    }

    /// The variants come from `kxkbrc`, and only while it lists KWin's layouts.
    #[test]
    fn a_kde_session_needs_a_kxkbrc_that_matches_kwin() {
        let rules = parse_kxkbrc(
            "[Other]\nLayoutList=fr\n[Layout]\nLayoutList=us,ru\nVariantList=,phonetic\n\
             Model=pc105\nOptions=grp:alt_shift_toggle\nResetOldOptions=true\nUse=true\n",
            "",
        );
        assert_eq!(
            rules,
            KdeRules {
                layouts: "us,ru".into(),
                variants: ",phonetic".into(),
                model: "pc105".into(),
                options: "grp:alt_shift_toggle".into(),
            }
        );
        let codes = |list: &str| list.split(',').map(str::to_owned).collect::<Vec<_>>();
        let session = LayoutSession::<KdeControl>::new(&codes("us,ru"), 1, &rules).unwrap();
        assert_eq!((session.original, session.ids.join(" ")), (1, "0 1".into()));
        // Phonetic Russian has `а` on the key of `a`.
        let key = |map: &XkbKeymap, ch| map.lookup(ch).unwrap().main.keycode;
        assert_eq!(key(&session.maps[1], 'а'), key(&session.maps[0], 'a'));
        for (settings, defaults, expected) in [
            ("Options=lv3:ralt_switch,misc:typo", "", ""),
            (
                "Options=lv3:ralt_switch,misc:typo\nResetOldOptions=false",
                "compose:ralt",
                "compose:ralt",
            ),
            ("ResetOldOptions=true\nOptions=", "compose:ralt", ""),
        ] {
            let text = format!("[Layout]\n{settings}");
            assert_eq!(
                parse_kxkbrc(&text, defaults).options,
                expected,
                "{settings}"
            );
        }
        for (list, active) in [("us", 0), ("us,ru,de", 0), ("ru,us", 0), ("us,ru", 2)] {
            assert!(
                LayoutSession::<KdeControl>::new(&codes(list), active, &rules).is_err(),
                "{list}, layout {active} active"
            );
        }
    }

    #[derive(Default)]
    struct State {
        selected: String,
        calls: Vec<String>,
        fail_at: Option<usize>,
    }
    struct Mock(Rc<RefCell<State>>);
    impl LayoutControl for Mock {
        fn select(&mut self, id: &str) -> Result<()> {
            let mut state = self.0.borrow_mut();
            state.calls.push(id.to_owned());
            // Model a switch which took effect but whose acknowledgement failed.
            state.selected = id.to_owned();
            anyhow::ensure!(
                state.fail_at != Some(state.calls.len()),
                "lost switch acknowledgement"
            );
            Ok(())
        }
    }

    fn session(layouts: &str, original: usize) -> (LayoutSession<Mock>, Rc<RefCell<State>>) {
        let ids: Vec<_> = layouts.split(',').map(str::to_owned).collect();
        let state = Rc::new(RefCell::new(State {
            selected: ids[original].clone(),
            ..State::default()
        }));
        let maps = ids
            .iter()
            .enumerate()
            .map(|(group, _)| XkbKeymap::for_group(layouts, "", "", "", group as u32).unwrap())
            .collect();
        (
            LayoutSession {
                control: Mock(state.clone()),
                join_pastes: false,
                original,
                maps,
                ids,
            },
            state,
        )
    }

    fn produced(layouts: &str, group: u32, mapping: crate::KeyMapping) -> char {
        use xkbcommon::xkb;
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "",
            layouts,
            "",
            Some(String::new()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let mut state = xkb::State::new(&keymap);
        state.update_mask(0, 0, 0, 0, 0, group);
        assert!(mapping.follow.is_none());
        if mapping.main.shift {
            state.update_key(
                xkb::Keycode::new(u32::from(crate::Key::KEY_LEFTSHIFT.code()) + 8),
                xkb::KeyDirection::Down,
            );
        }
        if mapping.main.altgr {
            state.update_key(
                xkb::Keycode::new(u32::from(crate::Key::KEY_RIGHTALT.code()) + 8),
                xkb::KeyDirection::Down,
            );
        }
        char::from_u32(state.key_get_utf32(xkb::Keycode::new(u32::from(mapping.main.keycode) + 8)))
            .unwrap()
    }

    /// What goes wrong in a [`run`]: the gate stops at a byte, the select call
    /// with this number fails, the key for a character fails.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        None,
        Stop(usize),
        Select(usize),
        Key(char),
    }

    struct Outcome {
        result: Result<Option<Typed>>,
        /// The offsets the gate was asked about.
        asked: Vec<usize>,
        /// The select calls, space-separated.
        calls: String,
        /// The source selected at the end.
        selected: String,
        /// Each send as `source[text]`: the source selected while it went out.
        runs: String,
        /// The text of every send.
        sent: String,
        pasted: String,
    }

    /// Type `text` on sources `layouts` with source `original` active. Each run
    /// is planned and gated as `Keyboard` does it, and each key is checked to
    /// type its character on the source selected at the time.
    fn run(layouts: &str, original: usize, text: &str, fault: Fault) -> Outcome {
        let (mut session, state) = session(layouts, original);
        if let Fault::Select(call) = fault {
            state.borrow_mut().fail_at = Some(call);
        }
        let mut asked = Vec::new();
        let mut runs: Vec<(String, String)> = Vec::new();
        let mut pasted = String::new();
        let result = session.type_text(
            text,
            &mut |at| {
                asked.push(at);
                if fault == Fault::Stop(at) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
            |map, range, gate| {
                let selected = state.borrow().selected.clone();
                let group = layouts.split(',').position(|id| id == selected).unwrap() as u32;
                runs.push((selected.clone(), String::new()));
                let sent = &mut runs.last_mut().unwrap().1;
                let steps = plan_steps(text, range, |ch| map.lookup(ch).copied());
                run_gated(
                    steps.into_iter().map(|(at, step)| (at, (at, step))),
                    gate,
                    |(at, step)| {
                        match step {
                            Step::Key(mapping) => {
                                let ch = text[at..].chars().next().unwrap();
                                anyhow::ensure!(fault != Fault::Key(ch), "device disconnected");
                                if ch == '\n' {
                                    assert_eq!(
                                        mapping.main.keycode,
                                        crate::Key::KEY_ENTER.code(),
                                        "a line break is Enter on {selected}"
                                    );
                                } else {
                                    assert_eq!(
                                        produced(layouts, group, mapping),
                                        ch,
                                        "{ch:?} on {selected}"
                                    );
                                }
                                sent.push(ch);
                            }
                            Step::Paste(range) => {
                                pasted.push_str(&text[range.clone()]);
                                sent.push_str(&text[range]);
                            }
                        }
                        Ok(())
                    },
                )
            },
        );
        let state = state.borrow();
        Outcome {
            result,
            asked,
            calls: state.calls.join(" "),
            selected: state.selected.clone(),
            runs: runs
                .iter()
                .map(|(source, text)| format!("{source}[{text}]"))
                .collect(),
            sent: runs.iter().map(|(_, text)| text.as_str()).collect(),
            pasted,
        }
    }

    #[test]
    fn mixed_text_and_punctuation_use_only_the_selected_group() {
        for (layouts, text) in [
            ("us,ru,fr", "Сегодня нужно проверить pull request и сделать deploy на production. Да, всё!\nBonjour, été."),
            ("us,gr,de", "Hello, κοσμε.\nGrüße, Welt!"),
        ] {
            for original in 0..3 {
                let out = run(layouts, original, text, Fault::None);
                let row = format!("{layouts} with source {original} active");
                assert_eq!(out.result.unwrap(), Some(Typed::All), "{row}");
                assert_eq!(out.sent, text, "{row}");
                assert_eq!(out.pasted, "", "{row}");
                assert_eq!(
                    out.asked,
                    text.char_indices().map(|(at, _)| at).collect::<Vec<_>>(),
                    "{row}: the gate is asked once per character"
                );
                assert_eq!(
                    out.selected,
                    layouts.split(',').nth(original).unwrap(),
                    "{row}"
                );
            }
        }
    }

    #[test]
    fn selects_only_the_sources_the_text_needs() {
        for (layouts, original, text, calls, runs) in [
            // The active source types it all, its own punctuation included.
            ("us,ru", 1, "Привет, мир.\nДа!", "", "ru[Привет, мир.\nДа!]"),
            ("us", 0, "Hello, world.\n", "", "us[Hello, world.\n]"),
            // The preflight checks only the sources needed, then the text
            // switches once per run and restores the original at the end.
            (
                "us,ru,fr",
                0,
                "hello мир",
                "ru us ru us",
                "us[hello ]ru[мир]",
            ),
            (
                "us,ru",
                0,
                "a мир b мир",
                "ru us ru us ru us",
                "us[a ]ru[мир ]us[b ]ru[мир]",
            ),
            // Ending on the original source needs no restore.
            ("us,ru", 0, "мир hello", "ru us ru us", "ru[мир ]us[hello]"),
            // One run on another source still switches to it and back.
            ("us,ru", 0, "мир", "ru us ru us", "ru[мир]"),
        ] {
            let out = run(layouts, original, text, Fault::None);
            assert_eq!(out.result.unwrap(), Some(Typed::All), "{text:?}");
            assert_eq!(out.calls, calls, "{text:?}: select calls");
            assert_eq!(out.runs, runs, "{text:?}: one send per run");
            assert_eq!(out.pasted, "", "{text:?}");
        }
    }

    #[test]
    fn failed_preflight_restores_before_allowing_legacy_fallback() {
        // From ru, "hi été" needs us and fr: the preflight selects us, fr, then ru.
        for (fail_at, calls) in [(1, "us ru"), (2, "us fr ru"), (3, "us fr ru")] {
            let out = run("us,ru,fr", 1, "hi été", Fault::Select(fail_at));
            let row = format!("select {fail_at} fails");
            if fail_at == 3 {
                assert!(out.result.is_err(), "{row}: a failed restore is an error");
            } else {
                assert!(matches!(out.result, Ok(None)), "{row}: falls back");
                assert_eq!(out.selected, "ru", "{row}");
            }
            assert_eq!(out.calls, calls, "{row}");
            assert!(
                out.runs.is_empty() && out.asked.is_empty(),
                "{row}: nothing sent"
            );
        }
    }

    #[test]
    fn stops_and_errors_restore_without_replaying_the_prefix() {
        // From us, "aя." is "a" on us, then "я." on ru; "ab" needs no switch.
        // `stopped`: where a stop leaves off; `None` for an error.
        for (text, fault, stopped, sent, calls) in [
            ("aя.", Fault::Stop(3), Some(3), "aя", "ru us ru us"),
            // A stop right after a switch is restored like any other.
            ("aя.", Fault::Stop(1), Some(1), "a", "ru us ru us"),
            ("aя.", Fault::Key('я'), None, "a", "ru us ru us"),
            // A failed send with no switch is an error too, never a fallback.
            ("ab", Fault::Key('b'), None, "a", ""),
            // The switch to ru, then the restore.
            ("aя.", Fault::Select(3), None, "a", "ru us ru us"),
            ("aя.", Fault::Select(4), None, "aя.", "ru us ru us"),
        ] {
            let out = run("us,ru", 0, text, fault);
            match stopped {
                Some(at) => {
                    assert_eq!(out.result.unwrap(), Some(Typed::StoppedAt(at)), "{fault:?}")
                }
                None => assert!(out.result.is_err(), "{fault:?}"),
            }
            assert_eq!(out.sent, sent, "{fault:?}: no replay");
            assert_eq!(out.calls, calls, "{fault:?}: restored once");
            assert_eq!(out.selected, "us", "{fault:?}");
        }
    }

    #[test]
    fn missing_characters_keep_clipboard_runs_and_gate_offsets() {
        let out = run("us,ru", 1, "я😀🎉a", Fault::None);
        assert_eq!(out.result.unwrap(), Some(Typed::All));
        assert_eq!(out.runs, "ru[я😀🎉]us[a]");
        assert_eq!(out.pasted, "😀🎉");
        assert_eq!(out.asked, [0, 2, 10]);
        assert_eq!(out.selected, "ru");
    }
}
