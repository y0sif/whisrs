//! Push-to-talk: the hold state machine behind `[hotkeys] hold`.
//!
//! Each device's listener runs one machine. The trigger pressed with exactly
//! its modifiers held starts dictation; its release stops and transcribes,
//! or cancels when it came sooner than [`HOLD_MIN`]. Any other key pressed on
//! that device while the trigger is down makes the hold a shortcut: the
//! dictation is cancelled, and nothing more happens until the release. Mouse
//! clicks do not count as other keys. Key repeats never reach the machine.
//! A listener that ends mid-hold (the device went away) ends the hold as a
//! release would ([`HoldMachine::end`]).
//!
//! The machine only decides; the listener feeds it presses and releases with
//! their instants and sends the [`HoldAction`]s it returns as `hold`
//! commands. The daemon side (`handle_hold`) ends only a dictation a hold
//! started.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use evdev::Key;

use super::{modifiers_held, HotkeyBinding};
use crate::HoldAction;

/// A hold released sooner than this cancels instead of transcribing: a tap
/// is a slip, not a phrase.
pub(crate) const HOLD_MIN: Duration = Duration::from_millis(300);

/// The hold in progress.
#[derive(Debug)]
struct Active {
    pressed_at: Instant,
    /// Another key was pressed meanwhile: a shortcut, not a hold.
    shortcut: bool,
}

#[derive(Debug)]
pub(crate) struct HoldMachine {
    binding: HotkeyBinding,
    active: Option<Active>,
}

impl HoldMachine {
    pub(crate) fn new(binding: HotkeyBinding) -> Self {
        Self {
            binding,
            active: None,
        }
    }

    /// `key` went down; `held` is every key down now, `key` included.
    pub(crate) fn press(
        &mut self,
        key: Key,
        held: &HashSet<Key>,
        now: Instant,
    ) -> Option<HoldAction> {
        if let Some(active) = &mut self.active {
            if key == self.binding.trigger || active.shortcut || is_click(key) {
                return None;
            }
            active.shortcut = true;
            return Some(HoldAction::Cancel);
        }
        if key != self.binding.trigger || !modifiers_held(held, &self.binding.modifiers) {
            return None;
        }
        self.active = Some(Active {
            pressed_at: now,
            shortcut: false,
        });
        Some(HoldAction::Start)
    }

    /// `key` went up.
    pub(crate) fn release(&mut self, key: Key, now: Instant) -> Option<HoldAction> {
        if key != self.binding.trigger {
            return None;
        }
        self.end(now)
    }

    /// The hold ends now, by its release or because the listener ended:
    /// stop, or cancel when it was shorter than [`HOLD_MIN`]; nothing after a
    /// shortcut, which cancelled already.
    pub(crate) fn end(&mut self, now: Instant) -> Option<HoldAction> {
        let active = self.active.take()?;
        if active.shortcut {
            return None;
        }
        Some(
            if now.saturating_duration_since(active.pressed_at) >= HOLD_MIN {
                HoldAction::Stop
            } else {
                HoldAction::Cancel
            },
        )
    }
}

/// Whether `key` is a button, not a key: the evdev button block (`BTN_0` up
/// to `KEY_OK`, 0x100-0x15f: mouse, joystick, touchpad touches). A click
/// while holding is no shortcut. The keyboard keys past that block (Fn,
/// brightness, `KEY_OK` on) are.
fn is_click(key: Key) -> bool {
    (Key::BTN_0.code()..Key::KEY_OK.code()).contains(&key.code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::parse_hotkey;

    enum Step {
        Press(Key, u64),
        Release(Key, u64),
        /// The listener ended (the device went away).
        End(u64),
    }
    use Step::{End, Press, Release};

    const SCROLL: Key = Key::KEY_SCROLLLOCK;

    /// What a hold does, by its timing, by what else is pressed, and when
    /// its device goes away.
    #[test]
    fn a_hold_starts_stops_or_cancels_by_its_timing() {
        use HoldAction::{Cancel, Start, Stop};
        let rows: Vec<(&str, &str, Vec<Step>, Vec<HoldAction>)> = vec![
            (
                "held past the threshold: start, then stop",
                "ScrollLock",
                vec![Press(SCROLL, 0), Release(SCROLL, 1200)],
                vec![Start, Stop],
            ),
            (
                "released exactly at the threshold counts as a hold",
                "ScrollLock",
                vec![Press(SCROLL, 0), Release(SCROLL, 300)],
                vec![Start, Stop],
            ),
            (
                "a quick tap cancels",
                "ScrollLock",
                vec![Press(SCROLL, 0), Release(SCROLL, 120)],
                vec![Start, Cancel],
            ),
            (
                "another key while held is a shortcut: cancelled once, release silent",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_A, 500),
                    Press(Key::KEY_B, 600),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "a modifier pressed while held is a shortcut too",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_LEFTCTRL, 500),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "a key past the button codes (Fn) is a shortcut",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_FN, 500),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "the first key past the button codes (KEY_OK) is a shortcut",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Press(Key::KEY_OK, 500),
                    Release(SCROLL, 900),
                ],
                vec![Start, Cancel],
            ),
            (
                "a click while held is not",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Press(Key::BTN_LEFT, 400),
                    Release(Key::BTN_LEFT, 450),
                    Release(SCROLL, 900),
                ],
                vec![Start, Stop],
            ),
            (
                "keys released while held change nothing",
                "ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Release(Key::KEY_A, 100),
                    Release(SCROLL, 900),
                ],
                vec![Start, Stop],
            ),
            (
                "the binding's modifiers must be held, exactly",
                "Super+ScrollLock",
                vec![
                    Press(SCROLL, 0),
                    Release(SCROLL, 900),
                    Press(Key::KEY_LEFTMETA, 1000),
                    Press(Key::KEY_LEFTSHIFT, 1010),
                    Press(SCROLL, 1020),
                    Release(SCROLL, 1900),
                    Release(Key::KEY_LEFTSHIFT, 2000),
                    Press(SCROLL, 2100),
                    Release(SCROLL, 2900),
                ],
                vec![Start, Stop],
            ),
            (
                "the device goes away mid-hold: stop",
                "ScrollLock",
                vec![Press(SCROLL, 0), End(800)],
                vec![Start, Stop],
            ),
            (
                "the device goes away right after the press: cancel",
                "ScrollLock",
                vec![Press(SCROLL, 0), End(100)],
                vec![Start, Cancel],
            ),
            (
                "the device goes away after a shortcut, or with nothing held: nothing more",
                "ScrollLock",
                vec![Press(SCROLL, 0), Press(Key::KEY_A, 500), End(800), End(900)],
                vec![Start, Cancel],
            ),
        ];
        for (what, spec, steps, expected) in rows {
            let t0 = Instant::now();
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            let mut machine = HoldMachine::new(parse_hotkey(spec).unwrap());
            let mut held = HashSet::new();
            let mut actions = Vec::new();
            for step in steps {
                actions.extend(match step {
                    Press(key, ms) => {
                        held.insert(key);
                        machine.press(key, &held, at(ms))
                    }
                    Release(key, ms) => {
                        held.remove(&key);
                        machine.release(key, at(ms))
                    }
                    End(ms) => machine.end(at(ms)),
                });
            }
            assert_eq!(actions, expected, "{what}");
        }
    }
}
