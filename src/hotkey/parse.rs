//! Parse hotkey strings like "Super+Shift+D" into evdev key sets.

use evdev::Key;

/// A parsed hotkey binding: a set of modifier keys + one trigger key.
#[derive(Debug, Clone)]
pub struct HotkeyBinding {
    /// Modifier keys that must be held (e.g. Super, Shift, Ctrl, Alt).
    pub modifiers: Vec<Key>,
    /// The trigger key that fires the hotkey when pressed while modifiers are held.
    pub trigger: Key,
}

/// Parse a hotkey string like "Super+Shift+D" into a `HotkeyBinding`.
///
/// Format: `Modifier+Modifier+Key` (case-insensitive).
/// Supported modifiers: Super, Alt, Ctrl, Shift.
///
/// Keys that never type text and have no common desktop binding (ScrollLock,
/// Pause, F13-F24) may also be bound bare, e.g. `"ScrollLock"`. Everything
/// else needs a modifier: devices are not grabbed, so a bare letter would
/// fire on every keystroke while still reaching the focused window. A mouse
/// button ([`is_mouse_button`]) is bound bare only: each device is matched
/// on its own, and a mouse does not see a separate keyboard's modifiers.
pub fn parse_hotkey(s: &str) -> anyhow::Result<HotkeyBinding> {
    let parts: Vec<&str> = s.split('+').map(|p| p.trim()).collect();
    if s.trim().is_empty() {
        anyhow::bail!("empty hotkey string");
    }
    if parts.len() < 2 {
        let trigger = parse_key(s.trim())
            .ok_or_else(|| anyhow::anyhow!("unknown key '{}' in hotkey '{s}'", s.trim()))?;
        if !bare_allowed(trigger) {
            anyhow::bail!(
                "hotkey must have at least one modifier and a key (e.g. \"Super+D\"); only \
                 ScrollLock, Pause, F13-F24 and the mouse buttons can be bound alone, got: {s}"
            );
        }
        return Ok(HotkeyBinding {
            modifiers: Vec::new(),
            trigger,
        });
    }

    let mut modifiers = Vec::new();
    for part in &parts[..parts.len() - 1] {
        let key = parse_modifier(part).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown modifier '{part}' in hotkey '{s}'. Valid: Super, Alt, Ctrl, Shift"
            )
        })?;
        modifiers.push(key);
    }

    let trigger_str = parts.last().unwrap();
    let trigger = parse_key(trigger_str)
        .ok_or_else(|| anyhow::anyhow!("unknown key '{trigger_str}' in hotkey '{s}'"))?;
    if is_mouse_button(trigger) {
        anyhow::bail!(
            "a mouse button is bound alone (e.g. \"{trigger_str}\"): a mouse does not see a \
             separate keyboard's modifiers, got: {s}"
        );
    }

    Ok(HotkeyBinding { modifiers, trigger })
}

/// The modifiers a hotkey can hold, in the order a picker writes them.
pub const MODIFIER_NAMES: [&str; 4] = ["Super", "Ctrl", "Alt", "Shift"];

/// Every key a hotkey can end in, once each, by the name a picker offers.
/// [`parse_hotkey`] takes each one (a test holds both ways), and the other
/// spellings it takes (`Esc`, `PgUp`) are names of keys listed here.
pub const KEY_NAMES: &[&str] = &[
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "F13",
    "F14",
    "F15",
    "F16",
    "F17",
    "F18",
    "F19",
    "F20",
    "F21",
    "F22",
    "F23",
    "F24",
    "Space",
    "Enter",
    "Escape",
    "Tab",
    "Backspace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Up",
    "Down",
    "Left",
    "Right",
    "ScrollLock",
    "Pause",
    "MouseMiddle",
    "MouseSide",
    "MouseExtra",
    "MouseForward",
    "MouseBack",
];

/// A hotkey as the names of its modifiers ([`MODIFIER_NAMES`]) and its key
/// ([`KEY_NAMES`]), whatever spelling it was written in: `alt+shift+m` is
/// `(["Alt", "Shift"], "M")`. `None` for a hotkey [`parse_hotkey`] refuses.
pub fn hotkey_parts(s: &str) -> Option<(Vec<&'static str>, &'static str)> {
    let binding = parse_hotkey(s).ok()?;
    let mut modifiers: Vec<&'static str> = MODIFIER_NAMES
        .into_iter()
        .filter(|name| parse_modifier(name).is_some_and(|key| binding.modifiers.contains(&key)))
        .collect();
    modifiers.dedup();
    let key = KEY_NAMES
        .iter()
        .copied()
        .find(|name| parse_key(name) == Some(binding.trigger))?;
    Some((modifiers, key))
}

fn parse_modifier(s: &str) -> Option<Key> {
    match s.to_lowercase().as_str() {
        "super" | "meta" | "win" | "hyper" => Some(Key::KEY_LEFTMETA),
        "alt" => Some(Key::KEY_LEFTALT),
        "ctrl" | "control" => Some(Key::KEY_LEFTCTRL),
        "shift" => Some(Key::KEY_LEFTSHIFT),
        _ => None,
    }
}

/// Keys that may be bound without a modifier (see [`parse_hotkey`]).
fn bare_allowed(key: Key) -> bool {
    is_mouse_button(key)
        || matches!(
            key,
            Key::KEY_SCROLLLOCK
                | Key::KEY_PAUSE
                | Key::KEY_F13
                | Key::KEY_F14
                | Key::KEY_F15
                | Key::KEY_F16
                | Key::KEY_F17
                | Key::KEY_F18
                | Key::KEY_F19
                | Key::KEY_F20
                | Key::KEY_F21
                | Key::KEY_F22
                | Key::KEY_F23
                | Key::KEY_F24
        )
}

/// Whether `key` is a mouse button a hotkey can name: the middle button and
/// the side buttons. Not the left and right buttons: a hotkey on them would
/// fire on every click.
pub(super) fn is_mouse_button(key: Key) -> bool {
    matches!(
        key,
        Key::BTN_MIDDLE | Key::BTN_SIDE | Key::BTN_EXTRA | Key::BTN_FORWARD | Key::BTN_BACK
    )
}

fn parse_key(s: &str) -> Option<Key> {
    // Single letter keys. Any other one-character key (a digit) is a named
    // key below.
    if s.len() == 1 {
        let ch = s.to_uppercase().chars().next()?;
        let letter = match ch {
            'A' => Some(Key::KEY_A),
            'B' => Some(Key::KEY_B),
            'C' => Some(Key::KEY_C),
            'D' => Some(Key::KEY_D),
            'E' => Some(Key::KEY_E),
            'F' => Some(Key::KEY_F),
            'G' => Some(Key::KEY_G),
            'H' => Some(Key::KEY_H),
            'I' => Some(Key::KEY_I),
            'J' => Some(Key::KEY_J),
            'K' => Some(Key::KEY_K),
            'L' => Some(Key::KEY_L),
            'M' => Some(Key::KEY_M),
            'N' => Some(Key::KEY_N),
            'O' => Some(Key::KEY_O),
            'P' => Some(Key::KEY_P),
            'Q' => Some(Key::KEY_Q),
            'R' => Some(Key::KEY_R),
            'S' => Some(Key::KEY_S),
            'T' => Some(Key::KEY_T),
            'U' => Some(Key::KEY_U),
            'V' => Some(Key::KEY_V),
            'W' => Some(Key::KEY_W),
            'X' => Some(Key::KEY_X),
            'Y' => Some(Key::KEY_Y),
            'Z' => Some(Key::KEY_Z),
            _ => None,
        };
        if letter.is_some() {
            return letter;
        }
    }

    // Named keys (case-insensitive).
    match s.to_lowercase().as_str() {
        "space" => Some(Key::KEY_SPACE),
        "enter" | "return" => Some(Key::KEY_ENTER),
        "escape" | "esc" => Some(Key::KEY_ESC),
        "tab" => Some(Key::KEY_TAB),
        "backspace" => Some(Key::KEY_BACKSPACE),
        "delete" | "del" => Some(Key::KEY_DELETE),
        "insert" | "ins" => Some(Key::KEY_INSERT),
        "home" => Some(Key::KEY_HOME),
        "end" => Some(Key::KEY_END),
        "pageup" | "pgup" => Some(Key::KEY_PAGEUP),
        "pagedown" | "pgdn" => Some(Key::KEY_PAGEDOWN),
        "up" => Some(Key::KEY_UP),
        "down" => Some(Key::KEY_DOWN),
        "left" => Some(Key::KEY_LEFT),
        "right" => Some(Key::KEY_RIGHT),
        "scrolllock" | "scroll_lock" | "scroll" => Some(Key::KEY_SCROLLLOCK),
        "pause" | "break" => Some(Key::KEY_PAUSE),
        "f1" => Some(Key::KEY_F1),
        "f2" => Some(Key::KEY_F2),
        "f3" => Some(Key::KEY_F3),
        "f4" => Some(Key::KEY_F4),
        "f5" => Some(Key::KEY_F5),
        "f6" => Some(Key::KEY_F6),
        "f7" => Some(Key::KEY_F7),
        "f8" => Some(Key::KEY_F8),
        "f9" => Some(Key::KEY_F9),
        "f10" => Some(Key::KEY_F10),
        "f11" => Some(Key::KEY_F11),
        "f12" => Some(Key::KEY_F12),
        // F13–F24: no default binding in graphical Linux sessions, so ideal
        // for macro-key hotkeys. (VT switching is Ctrl+Alt+F1–F12 only.)
        "f13" => Some(Key::KEY_F13),
        "f14" => Some(Key::KEY_F14),
        "f15" => Some(Key::KEY_F15),
        "f16" => Some(Key::KEY_F16),
        "f17" => Some(Key::KEY_F17),
        "f18" => Some(Key::KEY_F18),
        "f19" => Some(Key::KEY_F19),
        "f20" => Some(Key::KEY_F20),
        "f21" => Some(Key::KEY_F21),
        "f22" => Some(Key::KEY_F22),
        "f23" => Some(Key::KEY_F23),
        "f24" => Some(Key::KEY_F24),
        "0" => Some(Key::KEY_0),
        "1" => Some(Key::KEY_1),
        "2" => Some(Key::KEY_2),
        "3" => Some(Key::KEY_3),
        "4" => Some(Key::KEY_4),
        "5" => Some(Key::KEY_5),
        "6" => Some(Key::KEY_6),
        "7" => Some(Key::KEY_7),
        "8" => Some(Key::KEY_8),
        "9" => Some(Key::KEY_9),
        // `Side` and `Extra` are the thumb buttons of most mice (Back and
        // Forward in a browser); `Forward` and `Back` are separate codes
        // some mice send.
        "mousemiddle" => Some(Key::BTN_MIDDLE),
        "mouseside" => Some(Key::BTN_SIDE),
        "mouseextra" => Some(Key::BTN_EXTRA),
        "mouseforward" => Some(Key::BTN_FORWARD),
        "mouseback" => Some(Key::BTN_BACK),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_super_d() {
        let binding = parse_hotkey("Super+D").unwrap();
        assert_eq!(binding.modifiers, vec![Key::KEY_LEFTMETA]);
        assert_eq!(binding.trigger, Key::KEY_D);
    }

    #[test]
    fn parse_super_shift_c() {
        let binding = parse_hotkey("Super+Shift+C").unwrap();
        assert_eq!(binding.modifiers.len(), 2);
        assert_eq!(binding.trigger, Key::KEY_C);
    }

    #[test]
    fn parse_ctrl_alt_f5() {
        let binding = parse_hotkey("Ctrl+Alt+F5").unwrap();
        assert_eq!(binding.modifiers.len(), 2);
        assert_eq!(binding.trigger, Key::KEY_F5);
    }

    #[test]
    fn parse_case_insensitive() {
        let binding = parse_hotkey("super+shift+d").unwrap();
        assert_eq!(binding.trigger, Key::KEY_D);
    }

    #[test]
    fn parse_high_function_keys() {
        assert_eq!(parse_hotkey("Shift+F13").unwrap().trigger, Key::KEY_F13);
        let b = parse_hotkey("Shift+Ctrl+F14").unwrap();
        assert_eq!(b.trigger, Key::KEY_F14);
        assert_eq!(b.modifiers.len(), 2);
        assert_eq!(parse_hotkey("Alt+F24").unwrap().trigger, Key::KEY_F24);
    }

    #[test]
    fn parse_every_high_function_key() {
        // Pin all twelve arms: a copy-paste mis-map inside the f13-f24 block
        // is otherwise silent, and picks the wrong physical key at runtime.
        let expected = [
            ("F13", Key::KEY_F13),
            ("F14", Key::KEY_F14),
            ("F15", Key::KEY_F15),
            ("F16", Key::KEY_F16),
            ("F17", Key::KEY_F17),
            ("F18", Key::KEY_F18),
            ("F19", Key::KEY_F19),
            ("F20", Key::KEY_F20),
            ("F21", Key::KEY_F21),
            ("F22", Key::KEY_F22),
            ("F23", Key::KEY_F23),
            ("F24", Key::KEY_F24),
        ];
        for (name, key) in expected {
            let binding = parse_hotkey(&format!("Super+{name}")).unwrap();
            assert_eq!(binding.trigger, key, "{name} mapped to the wrong keycode");
        }
    }

    #[test]
    fn parse_every_digit_key() {
        // A one-character key can be a digit, not only a letter: `Super+1` is
        // a known key.
        let expected = [
            ("0", Key::KEY_0),
            ("1", Key::KEY_1),
            ("2", Key::KEY_2),
            ("3", Key::KEY_3),
            ("4", Key::KEY_4),
            ("5", Key::KEY_5),
            ("6", Key::KEY_6),
            ("7", Key::KEY_7),
            ("8", Key::KEY_8),
            ("9", Key::KEY_9),
        ];
        for (name, key) in expected {
            let binding = parse_hotkey(&format!("Super+{name}")).unwrap();
            assert_eq!(binding.modifiers, vec![Key::KEY_LEFTMETA], "{name}");
            assert_eq!(binding.trigger, key, "{name} mapped to the wrong keycode");
        }
    }

    #[test]
    fn parse_ctrl_alt_0() {
        let binding = parse_hotkey("Ctrl+Alt+0").unwrap();
        assert!(binding.modifiers.contains(&Key::KEY_LEFTCTRL));
        assert!(binding.modifiers.contains(&Key::KEY_LEFTALT));
        assert_eq!(binding.trigger, Key::KEY_0);
        assert_eq!(parse_hotkey("alt+shift+5").unwrap().trigger, Key::KEY_5);
    }

    #[test]
    fn parse_bare_digit_fails() {
        // A digit is a key now, but one that types text: it still needs a
        // modifier, and says so rather than calling it unknown.
        let err = parse_hotkey("1").unwrap_err().to_string();
        assert!(err.contains("must have at least one modifier"), "{err}");
        assert!(!err.contains("unknown key"), "{err}");
    }

    #[test]
    fn parse_other_single_characters_are_unknown() {
        for hotkey in ["Super+!", "Super+-", "Super+é"] {
            let err = parse_hotkey(hotkey).unwrap_err().to_string();
            assert!(err.contains("unknown key"), "{hotkey}: {err}");
        }
    }

    #[test]
    fn parse_no_modifier_fails() {
        assert!(parse_hotkey("D").is_err());
        assert!(parse_hotkey("F5").is_err());
        assert!(parse_hotkey("Space").is_err());
    }

    #[test]
    fn parse_empty_fails() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("  ").is_err());
    }

    #[test]
    fn parse_bare_scroll_lock() {
        for name in ["ScrollLock", "scroll_lock", "Scroll"] {
            let binding = parse_hotkey(name).unwrap();
            assert!(
                binding.modifiers.is_empty(),
                "{name} should have no modifiers"
            );
            assert_eq!(binding.trigger, Key::KEY_SCROLLLOCK);
        }
    }

    #[test]
    fn parse_bare_pause_and_high_function_keys() {
        assert_eq!(parse_hotkey("Pause").unwrap().trigger, Key::KEY_PAUSE);
        let binding = parse_hotkey("F13").unwrap();
        assert!(binding.modifiers.is_empty());
        assert_eq!(binding.trigger, Key::KEY_F13);
    }

    #[test]
    fn parse_scroll_lock_with_modifier() {
        let binding = parse_hotkey("Shift+ScrollLock").unwrap();
        assert_eq!(binding.modifiers, vec![Key::KEY_LEFTSHIFT]);
        assert_eq!(binding.trigger, Key::KEY_SCROLLLOCK);
    }

    /// Mouse buttons bind alone, never with a modifier.
    #[test]
    fn mouse_buttons_bind_alone_only() {
        for (name, key) in [
            ("MouseMiddle", Key::BTN_MIDDLE),
            ("MouseSide", Key::BTN_SIDE),
            ("MouseExtra", Key::BTN_EXTRA),
            ("MouseForward", Key::BTN_FORWARD),
            ("MouseBack", Key::BTN_BACK),
        ] {
            assert_eq!(parse_hotkey(name).unwrap().trigger, key, "{name}");
            assert!(
                parse_hotkey(&format!("Super+{name}")).is_err(),
                "Super+{name}"
            );
        }
    }

    #[test]
    fn parse_unknown_key_fails() {
        assert!(parse_hotkey("Super+Unknown").is_err());
    }

    /// Every spelling `parse_key` takes, by hand from its arms; a new arm
    /// belongs here and, under its main name, in `KEY_NAMES`.
    const EVERY_SPELLING: &[&str] = &[
        "a",
        "z",
        "space",
        "enter",
        "return",
        "escape",
        "esc",
        "tab",
        "backspace",
        "delete",
        "del",
        "insert",
        "ins",
        "home",
        "end",
        "pageup",
        "pgup",
        "pagedown",
        "pgdn",
        "up",
        "down",
        "left",
        "right",
        "scrolllock",
        "scroll_lock",
        "scroll",
        "pause",
        "break",
        "f1",
        "f12",
        "f13",
        "f24",
        "0",
        "9",
        "mousemiddle",
        "mouseside",
        "mouseextra",
        "mouseforward",
        "mouseback",
    ];

    /// A picker offers `KEY_NAMES`, so each must parse, each once, and every
    /// key the parser knows must be offered under one name.
    #[test]
    fn key_names_are_exactly_the_keys_the_parser_takes() {
        let mut keys = Vec::new();
        for name in KEY_NAMES {
            let key = parse_key(name).unwrap_or_else(|| panic!("{name} does not parse"));
            assert!(!keys.contains(&key), "{name} names a key twice");
            keys.push(key);
            if is_mouse_button(key) {
                assert!(parse_hotkey(name).is_ok(), "{name}");
                assert!(
                    parse_hotkey(&format!("Super+{name}")).is_err(),
                    "Super+{name}"
                );
            } else {
                assert!(parse_hotkey(&format!("Super+{name}")).is_ok(), "{name}");
            }
        }
        for spelling in EVERY_SPELLING {
            if let Some(key) = parse_key(spelling) {
                assert!(keys.contains(&key), "{spelling} parses but is not offered");
            }
        }
        // Each letter, digit and function key, not just the ends listed above.
        for c in 'a'..='z' {
            assert!(keys.contains(&parse_key(&c.to_string()).unwrap()));
        }
        for d in 0..=9 {
            let key = parse_key(&d.to_string()).unwrap_or_else(|| panic!("{d} does not parse"));
            assert!(keys.contains(&key), "{d} parses but is not offered");
        }
        for n in 1..=24 {
            assert!(keys.contains(&parse_key(&format!("f{n}")).unwrap()));
        }
    }

    #[test]
    fn modifier_names_parse() {
        for name in MODIFIER_NAMES {
            assert!(parse_modifier(name).is_some(), "{name}");
        }
    }

    #[test]
    fn hotkey_parts_name_any_spelling() {
        assert_eq!(
            hotkey_parts("alt+shift+m"),
            Some((vec!["Alt", "Shift"], "M"))
        );
        // Written in the picker's order, whatever order it was typed in.
        assert_eq!(
            hotkey_parts("Shift+Meta+pgup"),
            Some((vec!["Super", "Shift"], "PageUp"))
        );
        assert_eq!(hotkey_parts("ScrollLock"), Some((vec![], "ScrollLock")));
        assert_eq!(hotkey_parts("D"), None);
        assert_eq!(hotkey_parts("super+1"), Some((vec!["Super"], "1")));
    }
}
