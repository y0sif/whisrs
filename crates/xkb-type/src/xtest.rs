//! X11 key injection through the XTEST extension.
//!
//! XTEST requests travel over the client's X connection and the server
//! processes them in order. A uinput device instead goes through the
//! kernel's per-reader evdev queue (about 64 events): a burst written
//! faster than the X server reads it overflows that queue, the server's
//! libevdev discards whatever is still queued after `SYN_DROPPED`, and the
//! end of the text never arrives. XTEST has no such queue, so the per-key
//! delay is only pacing and can be zero.
//!
//! # Typing in the active group
//!
//! An X key event carries a keycode; the app turns it into a character
//! with the server's keymap in the *active* XKB group. Before each text,
//! [`XtestSink::plan`] reads that group (`XkbGetState`) and the XTEST
//! keyboard's symbol map (`XkbGetMap`), compiles the server's rule names
//! (`_XKB_RULES_NAMES`) with xkbcommon for that group, and types each
//! character on the key and level that gives it there. A key whose keysyms
//! on the server differ from the compiled ones is not used, so a keymap
//! that is not what its rule names say types no wrong character.
//!
//! # Spare keycodes
//!
//! A character the active group lacks (Latin while a Hebrew group is
//! active, Hebrew while `us` is, `é`, `€`) is pasted, unless spare
//! keycodes are on ([`XtestSink::set_spare_keycodes`]). Then it is typed on
//! a keycode the keymap leaves empty, bound to exactly its keysym with one
//! group and one level, which gives that keysym in every group and with
//! any modifier. This is what mutter's and muffin's on-screen keyboards
//! and enigo do. The rules:
//!
//! - Every keysym a stretch of text needs is bound in one `XkbSetMap` per
//!   device before it is typed: each change wakes every client, so one per
//!   stretch, never one per key.
//! - Each keysym gets its own keycode. An app may translate a key event
//!   late, with the keymap of the moment, so a keycode is rebound or
//!   unbound only [`SPARE_REUSE_DELAY`] after its last event. With more
//!   distinct keysyms than spare keycodes the text is typed in stretches,
//!   rebinding the least recently used keycodes in between.
//! - Spare keycodes are taken from the low end: mutter and muffin take
//!   theirs from the top. Empty keycodes that Chromium gives a key code of
//!   its own are not used: Electron terminals would type U+0000 on them
//!   (see `chromium_names_keycode`).
//! - The keymap is read again before each change. If the group or a key
//!   the text uses changed, the rest of the text is planned again.
//! - Every binding is undone after the text. The bindings are recorded in
//!   a root window property, so a process that died with keys bound has
//!   them undone by the next connection.
//! - The XKB group is never locked: mutter and muffin lock their own group
//!   again whenever a client changes it.
//!
//! # Caps Lock
//!
//! A locked Caps Lock capitalizes a letter on a key that does not use Lock
//! to pick a level, as a spare keycode's, and apps do not agree on when it
//! does (XKB lets a key type use up Lock, the core protocol does not). So
//! [`XtestSink::unlock_caps`] unlocks the Lock modifier before a text,
//! every text is planned without it, and [`XtestSink::relock_caps`] locks
//! it again afterwards. Other locked modifiers (Num Lock) are left alone
//! and planned with: they only change keypad keys, which a character is
//! typed on only when no other key gives it.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use anyhow::Context;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, ModMask, PropMode, Window, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xkbcommon::xkb::keysyms::{KEY_Control_L, KEY_Shift_L};

use crate::keyboard::Step;
use crate::keymap::{compile_names, group_keysyms, KeyboardLayout};
use crate::{Key, KeyMapping, KeyTap, XkbKeymap};

/// Offset from an evdev keycode to the X11 keycode of the server's evdev
/// keymap.
const EVDEV_TO_X11_KEYCODE: u16 = 8;

/// Name of the slave keyboard the X server attaches XTEST key events to.
const XTEST_KEYBOARD_NAME: &[u8] = b"Virtual core XTEST keyboard";

/// How long a spare keycode keeps its keysym after its last key event.
/// Apps translate key events when they read them, with the keymap they
/// hold then (Xlib refetches it on the change notification), so a keycode
/// rebound sooner can be read as its new keysym. enigo uses the same
/// value.
pub(crate) const SPARE_REUSE_DELAY: Duration = Duration::from_millis(150);

/// Root window property recording the spare keycodes bound now, as
/// `CARDINAL` pairs of keycode and keysym.
const SPARE_RECORD_PROPERTY: &[u8] = b"_XKB_TYPE_SPARE_KEYCODES";

/// Root window property with the XKB rule names the server's keymap was
/// built from: rules, model, layout, variant and options, NUL-separated.
const RULES_NAMES_PROPERTY: &[u8] = b"_XKB_RULES_NAMES";

/// The Lock modifier's bit in a modifier mask.
const LOCK_MASK: u8 = 0x02;

/// The locked modifiers a text is planned with: `locked` without Lock,
/// which [`XtestSink::unlock_caps`] unlocks while typing.
fn typing_mods(locked: u8) -> u8 {
    locked & !LOCK_MASK
}

/// How many times a text is planned again after the keymap changed under
/// it before typing gives up.
pub(crate) const MAX_REPLANS: usize = 3;

/// The modifiers [`Keyboard`](crate::Keyboard) presses by keycode, with the
/// keysym each must give: Shift for shifted characters and the terminal
/// paste (Ctrl+Shift+V), Ctrl for the paste batch's Ctrl+V and
/// `send_combo` shortcuts. Each is checked on its own, so an option that
/// acts only on a combination (`grp:ctrl_shift_toggle` switching group on
/// Ctrl+Shift) is not caught; the physical keyboard behaves the same.
const MODIFIERS: [(Key, u32, &str); 2] = [
    (Key::KEY_LEFTSHIFT, KEY_Shift_L, "Shift_L"),
    (Key::KEY_LEFTCTRL, KEY_Control_L, "Control_L"),
];

/// The XKB symbol maps of one device's keys.
#[derive(Clone)]
struct DeviceMap {
    /// The device's keycode range, needed to change its map.
    min_keycode: u8,
    max_keycode: u8,
    /// The X keycode of `keys[0]`.
    first: u8,
    keys: Vec<xkb::KeySymMap>,
}

/// The group a key with `group_info` uses while `group` (0-based) is
/// active, as XKB folds a group the key lacks into its range. `None` when
/// the key has no group.
fn effective_group(group_info: u8, group: u8) -> Option<u8> {
    let groups = group_info & 0x0f;
    if groups == 0 {
        return None;
    }
    if group < groups {
        return Some(group);
    }
    // XkbOutOfRangeGroupInfo: wrap (0x00), clamp (0x40), redirect (0x80).
    Some(match group_info & 0xc0 {
        0x40 => groups - 1,
        0x80 => Some((group_info >> 4) & 0x03)
            .filter(|&g| g < groups)
            .unwrap_or(0),
        _ => group % groups,
    })
}

/// Whether two key symbol maps are the same.
fn same_map(a: &xkb::KeySymMap, b: &xkb::KeySymMap) -> bool {
    a.kt_index == b.kt_index
        && a.group_info == b.group_info
        && a.width == b.width
        && a.syms == b.syms
}

/// The symbol map of a spare key bound to `keysym`: one group of the
/// one-level type (XKB's canonical type 0, `ONE_LEVEL`), so every group and
/// modifier state gives `keysym`.
fn spare_map(keysym: u32) -> xkb::KeySymMap {
    xkb::KeySymMap {
        kt_index: [0; 4],
        group_info: 1,
        width: 1,
        syms: vec![keysym],
    }
}

impl DeviceMap {
    fn key(&self, keycode: u8) -> Option<&xkb::KeySymMap> {
        self.keys.get(usize::from(keycode.checked_sub(self.first)?))
    }

    /// The keysyms of `keycode`'s levels while `group` is active, trailing
    /// empty levels left out (as [`group_keysyms`] gives them).
    fn levels(&self, keycode: u8, group: u8) -> &[u32] {
        let Some(map) = self.key(keycode) else {
            return &[];
        };
        let Some(effective) = effective_group(map.group_info, group) else {
            return &[];
        };
        let width = usize::from(map.width);
        let start = usize::from(effective) * width;
        let mut levels = map.syms.get(start..start + width).unwrap_or_default();
        while let [rest @ .., 0] = levels {
            levels = rest;
        }
        levels
    }

    /// Whether `keycode` gives no keysym in any group.
    fn is_empty(&self, keycode: u8) -> bool {
        self.key(keycode)
            .is_some_and(|map| map.group_info & 0x0f == 0 || map.syms.iter().all(|&s| s == 0))
    }

    /// Whether `keycode` is bound to exactly `keysym` the way
    /// [`spare_map`] binds it.
    fn is_spare_for(&self, keycode: u8, keysym: u32) -> bool {
        self.key(keycode)
            .is_some_and(|map| same_map(map, &spare_map(keysym)))
    }

    /// Whether every key outside `spares` has the same map in both.
    fn same_outside(&self, other: &DeviceMap, spares: &[u8]) -> bool {
        self.first == other.first
            && self.keys.len() == other.keys.len()
            && self
                .keys
                .iter()
                .zip(&other.keys)
                .zip(usize::from(self.first)..)
                .all(|((a, b), keycode)| {
                    spares.iter().any(|&s| usize::from(s) == keycode) || same_map(a, b)
                })
    }
}

/// The empty keycodes of both maps, lowest first. Keycode 8 is left out:
/// it is evdev's `KEY_RESERVED`, which some clients drop. So are the
/// keycodes [`chromium_names_keycode`].
fn empty_keycodes(xtest: &DeviceMap, master: &DeviceMap) -> Vec<u8> {
    (9..=xtest.max_keycode)
        .filter(|&keycode| xtest.is_empty(keycode) && master.is_empty(keycode))
        .filter(|&keycode| !chromium_names_keycode(keycode))
        .collect()
}

/// Whether Chromium, and so every Electron app, gives `keycode` a key code
/// of its own when it does not know the key's keysym.
///
/// Chromium does not see a spare binding in its own keymap: on a spare
/// key, its keydown event has `key` U+0000 and the key code of its
/// fallback table for evdev keycodes (`DefaultKeyboardCodeFromHardwareKeycode`:
/// the keys up to Menu, plus a few ChromeOS keys). The keypress event that
/// follows has the right character. xterm.js, the terminal of VS Code and
/// other Electron apps, types `key` on keydown when the key code is 48 or
/// more, so on such a keycode it types U+0000 instead. On evdev `us` and
/// `il` maps the empty keycodes it names are 93 (Zenkaku/Hankaku), 97 (Ro),
/// 103 (keypad JP comma) and 132 (Yen). Its key code 0 for the others
/// leaves the character to the keypress.
fn chromium_names_keycode(keycode: u8) -> bool {
    match keycode {
        // Unknown or unsupported in the fallback table.
        92 | 98 | 99 | 101 | 120 | 126 => false,
        9..=135 | 166 | 167 | 181 | 212 | 232 | 233 => true,
        _ => false,
    }
}

/// One stretch of [`plan_segments`]: keycodes to bind, then keys to send.
#[derive(Debug, Default)]
pub(crate) struct Segment {
    /// Spare X keycodes to bind before `steps`, with the keysym of each.
    pub(crate) bind: Vec<(u8, u32)>,
    /// The steps of the stretch, each with the byte offset of its first
    /// character, as [`crate::keyboard::plan_steps`] gives them.
    pub(crate) steps: Vec<(usize, Step)>,
}

/// Split `text[range]` into stretches that each need at most
/// `spares.len()` spare keycodes bound at once.
///
/// A character `lookup` maps is a key step. Any other character with a
/// keysym from `spare_keysym` is typed on a spare keycode bound to that
/// keysym: a keycode already bound to it is reused, else a keycode no
/// character of the stretch uses is rebound, an unbound one first, then
/// the least recently used. When every keycode is in use by the stretch, a
/// new stretch starts. Characters with neither are pasted, a run of them
/// in one step.
pub(crate) fn plan_segments(
    text: &str,
    range: Range<usize>,
    spares: &[u8],
    mut lookup: impl FnMut(char) -> Option<KeyMapping>,
    mut spare_keysym: impl FnMut(char) -> Option<u32>,
) -> Vec<Segment> {
    let mut bound: Vec<Option<u32>> = vec![None; spares.len()];
    // The stretch each keycode was last used in.
    let mut last_used: Vec<Option<usize>> = vec![None; spares.len()];
    let mut in_segment = vec![false; spares.len()];
    let mut segments = vec![Segment::default()];
    let mut paste_start = None;
    for (at, ch) in text[range.clone()].char_indices() {
        let at = range.start + at;
        let mapping = lookup(ch).or_else(|| {
            let keysym = spare_keysym(ch).filter(|_| !spares.is_empty())?;
            let slot = match bound.iter().position(|&b| b == Some(keysym)) {
                Some(slot) => slot,
                None => {
                    let free = (0..spares.len())
                        .filter(|&slot| !in_segment[slot])
                        .min_by_key(|&slot| (bound[slot].is_some(), last_used[slot]));
                    let slot = free.unwrap_or_else(|| {
                        segments.push(Segment::default());
                        in_segment.fill(false);
                        (0..spares.len())
                            .min_by_key(|&slot| last_used[slot])
                            .unwrap_or(0)
                    });
                    bound[slot] = Some(keysym);
                    let segment = segments.last_mut().expect("never empty");
                    segment.bind.push((spares[slot], keysym));
                    slot
                }
            };
            in_segment[slot] = true;
            last_used[slot] = Some(segments.len() - 1);
            Some(KeyMapping {
                main: KeyTap {
                    keycode: u16::from(spares[slot]) - EVDEV_TO_X11_KEYCODE,
                    shift: false,
                    altgr: false,
                },
                follow: None,
            })
        });
        let steps = &mut segments.last_mut().expect("never empty").steps;
        match mapping {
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
        let steps = &mut segments.last_mut().expect("never empty").steps;
        steps.push((start, Step::Paste(start..range.end)));
    }
    segments
}

/// The keysym a spare keycode is bound to for `ch`: the legacy keysym when
/// there is one (`hebrew_aleph`), else the Unicode one (`U1F600`). `None`
/// for control characters, which are never bound.
fn spare_keysym(ch: char) -> Option<u32> {
    if ch.is_control() {
        return None;
    }
    let keysym = xkbcommon::xkb::utf32_to_keysym(u32::from(ch)).raw();
    (keysym != 0).then_some(keysym)
}

/// How the active group types, derived from the server's rule names.
struct GroupKeymap {
    /// The cache key: rule names, group, locked modifiers.
    key: (Vec<u8>, u8, u8),
    keymap: XkbKeymap,
    /// The compiled keysyms of each key, to check against the server's.
    levels: HashMap<u8, Vec<u32>>,
}

impl GroupKeymap {
    /// Compile the rule names of `key` (or `fallback` when they name no
    /// layout) for its group and locked modifiers.
    fn compile(key: (Vec<u8>, u8, u8), fallback: &KeyboardLayout) -> Option<Self> {
        let parts: Vec<String> = key
            .0
            .split(|&b| b == 0)
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        let part = |i: usize| parts.get(i).map_or("", String::as_str);
        let compiled = if part(2).is_empty() {
            compile_names("evdev", "", &fallback.layout, &fallback.variant, "")
        } else {
            compile_names(part(0), part(1), part(2), part(3), part(4))
        }?;
        let group = u32::from(key.1).min(compiled.num_layouts().saturating_sub(1));
        Some(Self {
            keymap: XkbKeymap::from_compiled_group(&compiled, group, u32::from(key.2)),
            levels: group_keysyms(&compiled, group),
            key,
        })
    }
}

/// How to type `ch` with `compiled`, if the server keyboard `server` gives
/// every key it presses (Shift and AltGr included) the same keysyms in
/// `group` as `compiled` does. A key the server maps otherwise (a layout
/// set by other means than its rule names, a keysym its keymap compiler
/// did not know) types no character.
fn verified_lookup(
    compiled: &GroupKeymap,
    server: &DeviceMap,
    group: u8,
    ch: char,
) -> Option<KeyMapping> {
    let key_ok = |evdev: u16| {
        let Some(keycode) = evdev
            .checked_add(EVDEV_TO_X11_KEYCODE)
            .and_then(|k| u8::try_from(k).ok())
        else {
            return false;
        };
        let levels = server.levels(keycode, group);
        !levels.is_empty() && compiled.levels.get(&keycode).map(Vec::as_slice) == Some(levels)
    };
    let tap_ok = |tap: &KeyTap| {
        key_ok(tap.keycode)
            && (!tap.shift || key_ok(Key::KEY_LEFTSHIFT.code()))
            && (!tap.altgr || key_ok(compiled.keymap.level3_keycode()))
    };
    let mapping = *compiled.keymap.lookup(ch)?;
    (tap_ok(&mapping.main) && mapping.follow.as_ref().map_or(true, tap_ok)).then_some(mapping)
}

/// A plan for one text from [`XtestSink::plan`].
pub(crate) struct XtestPlan {
    pub(crate) segments: Vec<Segment>,
    /// The evdev keycode of the AltGr key in the active group.
    pub(crate) level3: u16,
}

/// Why [`XtestSink::bind`] did not bind.
#[derive(Debug)]
pub(crate) enum BindError {
    /// The group or a key the plan relies on changed since it was made:
    /// plan the rest of the text again.
    KeymapChanged,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for BindError {
    fn from(e: anyhow::Error) -> Self {
        BindError::Failed(e)
    }
}

/// An X server connection that sends fake key events via XTEST.
pub(crate) struct XtestSink {
    conn: RustConnection,
    root: Window,
    /// X keycodes this sink has pressed and not yet released.
    pressed: [bool; 256],
    /// The XTEST keyboard and the master keyboard it is attached to.
    xtest_id: u8,
    master_id: u8,
    /// Whether characters the active group lacks go on spare keycodes.
    spare_keycodes: bool,
    /// The layout to compile when the server names none.
    fallback: KeyboardLayout,
    group_keymap: Option<GroupKeymap>,
    /// The group and XTEST map the current plan was made with.
    planned: Option<(u8, DeviceMap)>,
    /// Spare keycodes bound now, with their keysym and the map they had.
    bound: HashMap<u8, (u32, xkb::KeySymMap)>,
    /// When each keycode was last sent, as of the last [`Self::mark_sent`].
    last_sent: HashMap<u8, Instant>,
    /// Keycodes sent since the last [`Self::mark_sent`].
    sent_since_mark: [bool; 256],
    record_atom: u32,
}

impl XtestSink {
    /// Connect to `$DISPLAY`, check that it is a real X server with XTEST
    /// whose XTEST keyboard has Shift and Ctrl where evdev has them,
    /// undo spare keycodes a previous connection left bound, and release
    /// any key a previous connection left down.
    pub(crate) fn connect(fallback: KeyboardLayout) -> anyhow::Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("failed to connect to the X server")?;
        if conn
            .extension_information(xtest::X11_EXTENSION_NAME)
            .context("failed to query the XTEST extension")?
            .is_none()
        {
            anyhow::bail!("the X server does not support the XTEST extension");
        }
        // Under Xwayland, XTEST keys reach only X11 clients, not the
        // Wayland session.
        if conn
            .extension_information("XWAYLAND")
            .context("failed to query the XWAYLAND extension")?
            .is_some()
        {
            anyhow::bail!("the X server is Xwayland; XTEST keys would only reach X11 clients");
        }
        if !conn
            .xkb_use_extension(1, 0)
            .context("failed to query the XKB extension")?
            .reply()
            .context("failed to query the XKB extension")?
            .supported
        {
            anyhow::bail!("the X server does not support the XKB extension");
        }
        let root = conn.setup().roots[screen].root;
        let (xtest_id, master_id) = xtest_keyboard_ids(&conn)?;
        let record_atom = conn
            .intern_atom(false, SPARE_RECORD_PROPERTY)
            .context("failed to intern an atom")?
            .reply()
            .context("failed to intern an atom")?
            .atom;
        let mut sink = Self {
            conn,
            root,
            pressed: [false; 256],
            xtest_id,
            master_id,
            spare_keycodes: false,
            fallback,
            group_keymap: None,
            planned: None,
            bound: HashMap::new(),
            last_sent: HashMap::new(),
            sent_since_mark: [false; 256],
            record_atom,
        };
        sink.check_modifiers()?;
        sink.undo_recorded_spares()?;
        sink.release_all_keys()?;
        Ok(sink)
    }

    /// Type characters the active group lacks on spare keycodes instead of
    /// pasting them.
    pub(crate) fn set_spare_keycodes(&mut self, enabled: bool) {
        self.spare_keycodes = enabled;
    }

    /// Fail unless Shift and Ctrl, which the sink presses by keycode, give
    /// Shift and Ctrl on the XTEST keyboard. `ctrl:swapcaps` would turn
    /// the paste's Ctrl+V into Caps Lock and `v`.
    fn check_modifiers(&self) -> anyhow::Result<()> {
        let map = self.get_map(self.xtest_id)?;
        let wrong = modifier_mismatches(&map);
        if !wrong.is_empty() {
            anyhow::bail!(
                "the X server's XTEST keyboard has [{}] on other keys than evdev; if an XKB \
                 option moves them (e.g. ctrl:swapcaps), use backend = \"auto\"",
                wrong.join(", ")
            );
        }
        Ok(())
    }

    /// The symbol maps of every key of `device`.
    fn get_map(&self, device: u8) -> anyhow::Result<DeviceMap> {
        // The symbols of every key (`full`); the ranges below are only read
        // for `partial` parts, of which there are none.
        let reply = self
            .conn
            .xkb_get_map(
                device.into(),
                xkb::MapPart::KEY_SYMS,
                xkb::MapPart::default(),
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                xkb::VMod::default(),
                0,
                0,
                0,
                0,
                0,
                0,
            )
            .context("failed to request the keyboard mapping")?
            .reply()
            .context("failed to read the keyboard mapping")?;
        Ok(DeviceMap {
            min_keycode: reply.min_key_code,
            max_keycode: reply.max_key_code,
            first: reply.first_key_sym,
            keys: reply.map.syms_rtrn.unwrap_or_default(),
        })
    }

    /// The active group and locked modifiers of the master keyboard, which
    /// is what apps see in key events.
    fn get_state(&self) -> anyhow::Result<(u8, u8)> {
        let state = self
            .conn
            .xkb_get_state(self.master_id.into())
            .context("failed to request the keyboard state")?
            .reply()
            .context("failed to read the keyboard state")?;
        // Only the eight real modifiers are defined.
        let locked = u16::from(state.locked_mods) as u8;
        Ok((u8::from(state.group), locked))
    }

    /// Lock or unlock the Lock modifier (Caps Lock) of the master keyboard;
    /// the server passes the lock on to its keyboards.
    fn lock_caps(&self, locked: bool) -> anyhow::Result<()> {
        let lock = if locked {
            ModMask::LOCK
        } else {
            ModMask::from(0u16)
        };
        self.conn
            .xkb_latch_lock_state(
                self.master_id.into(),
                ModMask::LOCK,
                lock,
                false,
                xkb::Group::M1,
                ModMask::from(0u16),
                false,
                0,
            )
            .context("failed to request a Caps Lock change")?
            .check()
            .context("the X server refused the Caps Lock change")?;
        Ok(())
    }

    /// Unlock Caps Lock for typing; returns whether it was locked, which
    /// is what [`Self::relock_caps`] must be told.
    pub(crate) fn unlock_caps(&mut self) -> anyhow::Result<bool> {
        let (_, locked) = self.get_state()?;
        let caps = locked & LOCK_MASK != 0;
        if caps {
            self.lock_caps(false)?;
        }
        Ok(caps)
    }

    /// Lock Caps Lock again after typing if [`Self::unlock_caps`] unlocked
    /// it, once the server has processed every key sent.
    pub(crate) fn relock_caps(&mut self, was_locked: bool) -> anyhow::Result<()> {
        if !was_locked {
            return Ok(());
        }
        self.sync()?;
        self.lock_caps(true)
    }

    /// The server's XKB rule names as NUL-separated bytes, empty if unset.
    fn rules_names(&self) -> anyhow::Result<Vec<u8>> {
        let atom = self
            .conn
            .intern_atom(true, RULES_NAMES_PROPERTY)
            .context("failed to intern an atom")?
            .reply()
            .context("failed to intern an atom")?
            .atom;
        if atom == 0 {
            return Ok(Vec::new());
        }
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::STRING, 0, 1024)
            .context("failed to request the XKB rule names")?
            .reply()
            .context("failed to read the XKB rule names")?;
        Ok(reply.value)
    }

    /// The keymap of `group` with `locked` modifiers, compiled from `names`
    /// (or the fallback layout), cached.
    fn group_keymap(&mut self, names: Vec<u8>, group: u8, locked: u8) -> anyhow::Result<()> {
        let key = (names, group, locked);
        if self.group_keymap.as_ref().is_some_and(|g| g.key == key) {
            return Ok(());
        }
        self.group_keymap = Some(
            GroupKeymap::compile(key, &self.fallback)
                .context("failed to compile the X server's keymap")?,
        );
        Ok(())
    }

    /// Plan `text[range]` for the keymap and group active now.
    pub(crate) fn plan(&mut self, text: &str, range: Range<usize>) -> anyhow::Result<XtestPlan> {
        let (group, locked) = self.get_state()?;
        let xtest = self.get_map(self.xtest_id)?;
        let master = self.get_map(self.master_id)?;
        let names = self.rules_names()?;
        self.group_keymap(names, group, typing_mods(locked))?;
        let compiled = self.group_keymap.as_ref().expect("just set");
        let level3 = compiled.keymap.level3_keycode();
        let lookup = |ch| verified_lookup(compiled, &xtest, group, ch);
        let spares = if self.spare_keycodes {
            let mut spares = empty_keycodes(&xtest, &master);
            // Keycodes still bound from this sink count as spare too.
            spares.extend(self.bound.keys());
            spares.sort_unstable();
            spares
        } else {
            Vec::new()
        };
        let segments = plan_segments(text, range, &spares, lookup, spare_keysym);
        self.planned = Some((group, xtest));
        Ok(XtestPlan { segments, level3 })
    }

    /// Bind each keycode of `bind` to its keysym, once its last key event
    /// is [`SPARE_REUSE_DELAY`] old, in one map change.
    pub(crate) fn bind(&mut self, bind: &[(u8, u32)]) -> Result<(), BindError> {
        if bind.is_empty() {
            return Ok(());
        }
        self.wait_reusable(bind.iter().map(|(keycode, _)| *keycode));
        let (group, _) = self.get_state()?;
        let xtest = self.get_map(self.xtest_id)?;
        let mut ours: Vec<u8> = self.bound.keys().copied().collect();
        ours.extend(bind.iter().map(|(keycode, _)| *keycode));
        let unchanged = self.planned.as_ref().is_some_and(|(planned_group, map)| {
            *planned_group == group && map.same_outside(&xtest, &ours)
        });
        let available = bind
            .iter()
            .all(|&(keycode, _)| match self.bound.get(&keycode) {
                Some((keysym, _)) => xtest.is_spare_for(keycode, *keysym),
                None => xtest.is_empty(keycode),
            });
        if !unchanged || !available {
            return Err(BindError::KeymapChanged);
        }
        for &(keycode, keysym) in bind {
            let original = match self.bound.remove(&keycode) {
                Some((_, original)) => original,
                None => xtest.key(keycode).cloned().context("no such keycode")?,
            };
            self.bound.insert(keycode, (keysym, original));
        }
        self.write_record()?;
        let maps: Vec<(u8, xkb::KeySymMap)> = bind
            .iter()
            .map(|&(keycode, keysym)| (keycode, spare_map(keysym)))
            .collect();
        self.set_maps(&xtest, &maps)?;
        self.sync()?;
        Ok(())
    }

    /// Note that every key event so far has been sent now: the spare
    /// keycodes among them may be reused [`SPARE_REUSE_DELAY`] from now.
    pub(crate) fn mark_sent(&mut self) {
        let now = Instant::now();
        for detail in 0..=u8::MAX {
            if self.bound.contains_key(&detail) && self.sent_since_mark[usize::from(detail)] {
                self.last_sent.insert(detail, now);
            }
        }
        self.sent_since_mark = [false; 256];
    }

    /// Sleep until every keycode of `keycodes` may be rebound.
    fn wait_reusable(&self, keycodes: impl Iterator<Item = u8>) {
        let now = Instant::now();
        let wait = keycodes
            .filter_map(|keycode| self.last_sent.get(&keycode))
            .map(|&sent| (sent + SPARE_REUSE_DELAY).saturating_duration_since(now))
            .max();
        if let Some(wait) = wait.filter(|w| !w.is_zero()) {
            std::thread::sleep(wait);
        }
    }

    /// Give every bound spare keycode its map back, once it may be reused,
    /// in one change per device, and clear the record. A keycode something
    /// else rebound since is left alone.
    pub(crate) fn unbind_all(&mut self) -> anyhow::Result<()> {
        if self.bound.is_empty() {
            return Ok(());
        }
        self.wait_reusable(self.bound.keys().copied().collect::<Vec<_>>().into_iter());
        let bound = std::mem::take(&mut self.bound);
        let map = self.get_map(self.xtest_id)?;
        let maps: Vec<(u8, xkb::KeySymMap)> = bound
            .iter()
            .filter(|(&keycode, (keysym, _))| map.is_spare_for(keycode, *keysym))
            .map(|(&keycode, (_, original))| (keycode, original.clone()))
            .collect();
        self.set_maps(&map, &maps)?;
        self.conn
            .delete_property(self.root, self.record_atom)
            .context("failed to clear the spare keycode record")?;
        self.sync()
    }

    /// Record the bound spare keycodes on the root window.
    fn write_record(&mut self) -> anyhow::Result<()> {
        let record: Vec<u32> = self
            .bound
            .iter()
            .flat_map(|(&keycode, (keysym, _))| [u32::from(keycode), *keysym])
            .collect();
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.root,
                self.record_atom,
                AtomEnum::CARDINAL,
                &record,
            )
            .context("failed to record the spare keycodes")?;
        Ok(())
    }

    /// Unbind the spare keycodes a previous connection recorded and left
    /// bound (it died while typing), and clear the record.
    fn undo_recorded_spares(&mut self) -> anyhow::Result<()> {
        let reply = self
            .conn
            .get_property(
                false,
                self.root,
                self.record_atom,
                AtomEnum::CARDINAL,
                0,
                1024,
            )
            .context("failed to read the spare keycode record")?
            .reply()
            .context("failed to read the spare keycode record")?;
        let Some(values) = reply.value32() else {
            return Ok(());
        };
        let recorded: Vec<(u8, u32)> = values
            .collect::<Vec<u32>>()
            .chunks_exact(2)
            .filter_map(|pair| Some((u8::try_from(pair[0]).ok()?, pair[1])))
            .collect();
        let map = self.get_map(self.xtest_id)?;
        let empty = xkb::KeySymMap {
            kt_index: [0; 4],
            group_info: 0,
            width: 0,
            syms: Vec::new(),
        };
        let maps: Vec<(u8, xkb::KeySymMap)> = recorded
            .iter()
            .filter(|&&(keycode, keysym)| map.is_spare_for(keycode, keysym))
            .map(|&(keycode, _)| (keycode, empty.clone()))
            .collect();
        self.set_maps(&map, &maps)?;
        self.conn
            .delete_property(self.root, self.record_atom)
            .context("failed to clear the spare keycode record")?;
        self.sync()
    }

    /// Give each keycode of `maps` its map on the XTEST keyboard, in one
    /// `XkbSetMap` over the keycodes from the lowest to the highest of them.
    /// The keys in between get their map from `current` back unchanged.
    ///
    /// Only the XTEST keyboard is changed. The server gives its master
    /// keyboard, whose map apps read, the XTEST keyboard's map when the
    /// XTEST keyboard sends its next key, or at once when it sent the last
    /// one. Changing the master too would only wake every app twice.
    fn set_maps(
        &mut self,
        current: &DeviceMap,
        maps: &[(u8, xkb::KeySymMap)],
    ) -> anyhow::Result<()> {
        let (Some(low), Some(high)) = (
            maps.iter().map(|(k, _)| *k).min(),
            maps.iter().map(|(k, _)| *k).max(),
        ) else {
            return Ok(());
        };
        let syms: Vec<xkb::KeySymMap> = (low..=high)
            .map(|keycode| {
                maps.iter()
                    .find(|(k, _)| *k == keycode)
                    .map(|(_, map)| map.clone())
                    .or_else(|| current.key(keycode).cloned())
                    .context("keycode outside the keyboard's map")
            })
            .collect::<anyhow::Result<_>>()?;
        let total_syms = syms.iter().map(|m| m.syms.len()).sum::<usize>();
        let values = xkb::SetMapAux {
            syms: Some(syms),
            ..Default::default()
        };
        self.conn
            .xkb_set_map(
                self.xtest_id.into(),
                xkb::SetMapFlags::default(),
                current.min_keycode,
                current.max_keycode,
                0,
                0,
                low,
                high - low + 1,
                u16::try_from(total_syms).context("too many keysyms")?,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                xkb::VMod::default(),
                &values,
            )
            .context("failed to change the keyboard mapping")?
            .check()
            .context("the X server refused the keyboard mapping")?;
        Ok(())
    }

    /// Release every keycode, so nothing a previous connection left down
    /// (a crash mid-keystroke) stays held. Releasing a key that is not down
    /// is a no-op.
    fn release_all_keys(&mut self) -> anyhow::Result<()> {
        let setup = self.conn.setup();
        for detail in setup.min_keycode..=setup.max_keycode {
            self.fake_key(detail, false)?;
        }
        self.sync()
    }

    fn fake_key(&mut self, detail: u8, pressed: bool) -> anyhow::Result<()> {
        let kind = if pressed {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        // time 0 = now; deviceid is ignored for core key events.
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, 0, 0, 0)
            .context("failed to send XTEST key event")?;
        self.pressed[usize::from(detail)] = pressed;
        self.sent_since_mark[usize::from(detail)] = true;
        Ok(())
    }

    /// Queue a press or release of the key with evdev code `code`.
    pub(crate) fn key(&mut self, code: u16, pressed: bool) -> anyhow::Result<()> {
        let detail = u8::try_from(code + EVDEV_TO_X11_KEYCODE)
            .with_context(|| format!("evdev keycode {code} has no X11 keycode"))?;
        self.fake_key(detail, pressed)
    }

    /// Write queued requests to the server.
    pub(crate) fn flush(&mut self) -> anyhow::Result<()> {
        self.conn.flush().context("failed to flush X connection")?;
        Ok(())
    }

    /// Return once the server has processed every event sent so far.
    pub(crate) fn sync(&mut self) -> anyhow::Result<()> {
        self.conn
            .get_input_focus()
            .context("failed to send X round-trip")?
            .reply()
            .context("X server round-trip failed")?;
        // Nothing reads events (MappingNotify and the like); drop them so
        // they do not pile up for the life of the connection.
        while self
            .conn
            .poll_for_event()
            .context("failed to read X events")?
            .is_some()
        {}
        Ok(())
    }
}

/// The XInput ids of the XTEST slave keyboard and its master keyboard.
fn xtest_keyboard_ids(conn: &RustConnection) -> anyhow::Result<(u8, u8)> {
    conn.xinput_xi_query_version(2, 0)
        .context("failed to query XInput")?
        .reply()
        .context("the X server does not support XInput 2")?;
    let devices = conn
        .xinput_xi_query_device(xinput::Device::ALL)
        .context("failed to list input devices")?
        .reply()
        .context("failed to list input devices")?;
    let device = devices
        .infos
        .iter()
        .find(|d| d.type_ == xinput::DeviceType::SLAVE_KEYBOARD && d.name == XTEST_KEYBOARD_NAME)
        .context("the X server has no XTEST keyboard")?;
    Ok((
        u8::try_from(device.deviceid).context("XTEST keyboard device id out of range")?,
        u8::try_from(device.attachment).context("master keyboard device id out of range")?,
    ))
}

/// The modifiers of [`MODIFIERS`] whose key gives another keysym in group 1
/// of `map`.
fn modifier_mismatches(map: &DeviceMap) -> Vec<&'static str> {
    MODIFIERS
        .iter()
        .filter(|(key, keysym, _)| {
            let keycode = u8::try_from(key.code() + EVDEV_TO_X11_KEYCODE).unwrap_or(0);
            map.levels(keycode, 0).first() != Some(keysym)
        })
        .map(|(_, _, name)| *name)
        .collect()
}

impl Drop for XtestSink {
    /// XTEST keys stay down when the client disconnects, unlike a uinput
    /// device whose keys go up when it is destroyed. Spare keycodes would
    /// stay bound.
    fn drop(&mut self) {
        for detail in 0..=u8::MAX {
            if self.pressed[usize::from(detail)] {
                let _ = self.fake_key(detail, false);
            }
        }
        let _ = self.conn.flush();
        let _ = self.unbind_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rule names as the server stores them.
    fn names(layouts: &str, options: &str) -> Vec<u8> {
        format!("evdev\0pc105\0{layouts}\0\0{options}\0").into_bytes()
    }

    fn compiled(layouts: &str, group: u8) -> GroupKeymap {
        let fallback = KeyboardLayout {
            layout: String::new(),
            variant: String::new(),
        };
        GroupKeymap::compile((names(layouts, ""), group, 0), &fallback).unwrap()
    }

    /// The symbol maps a server with this keymap would report, built with
    /// xkbcommon so no X server is needed.
    fn server(layouts: &str, options: &str) -> DeviceMap {
        let keymap = compile_names("evdev", "pc105", layouts, "", options).unwrap();
        let keys = (8..=255u32)
            .map(|raw| {
                let keycode = xkbcommon::xkb::Keycode::new(raw);
                let groups = keymap.num_layouts_for_key(keycode);
                let width = (0..groups)
                    .map(|g| keymap.num_levels_for_key(keycode, g))
                    .max()
                    .unwrap_or(0);
                let mut syms = Vec::new();
                for g in 0..groups {
                    for level in 0..width {
                        let sym = keymap.key_get_syms_by_level(keycode, g, level);
                        syms.push(sym.first().map_or(0, |s| s.raw()));
                    }
                }
                xkb::KeySymMap {
                    kt_index: [0; 4],
                    group_info: groups as u8,
                    width: width as u8,
                    syms,
                }
            })
            .collect();
        DeviceMap {
            min_keycode: 8,
            max_keycode: 255,
            first: 8,
            keys,
        }
    }

    fn evdev(key: Key) -> u16 {
        key.code()
    }

    #[test]
    fn effective_group_folds_like_xkb() {
        for (group_info, group, want) in [
            (0x00, 0, None),
            (0x01, 0, Some(0)),
            (0x01, 1, Some(0)),
            (0x02, 1, Some(1)),
            (0x02, 3, Some(1)),
            (0x03, 3, Some(0)),
            (0x42, 3, Some(1)),
            (0x82, 3, Some(0)),
            (0x92, 3, Some(1)),
        ] {
            assert_eq!(
                effective_group(group_info, group),
                want,
                "{group_info:#x} {group}"
            );
        }
    }

    /// A text is planned for an unlocked Caps Lock, whatever the lock and
    /// Num Lock are: lowercase without Shift, capitals with it.
    #[test]
    fn letters_are_planned_without_caps_lock() {
        let fallback = KeyboardLayout {
            layout: String::new(),
            variant: String::new(),
        };
        let server = server("us,il", "");
        const NUM_LOCK: u8 = 0x10;
        for locked in [0, LOCK_MASK, NUM_LOCK, LOCK_MASK | NUM_LOCK] {
            for group in [0, 1] {
                let key = (names("us,il", ""), group, typing_mods(locked));
                let keymap = GroupKeymap::compile(key, &fallback).unwrap();
                let shift = |ch| verified_lookup(&keymap, &server, group, ch).map(|m| m.main.shift);
                assert_eq!(
                    shift('A'),
                    Some(true),
                    "'A', locked {locked:#x}, group {group}"
                );
                if group == 0 {
                    assert_eq!(shift('a'), Some(false), "'a', locked {locked:#x}");
                    assert_eq!(shift('1'), Some(false), "'1', locked {locked:#x}");
                } else {
                    assert_eq!(shift('ש'), Some(false), "'ש', locked {locked:#x}");
                }
            }
        }
    }

    #[test]
    fn characters_are_typed_on_their_key_in_the_active_group() {
        let server = server("us,il", "");
        let us = compiled("us,il", 0);
        let il = compiled("us,il", 1);
        let tap =
            |m: Option<KeyMapping>| m.map(|m| (m.main.keycode, m.main.shift, m.follow.is_some()));
        for (keymap, group, ch, want) in [
            (&us, 0, 'a', Some((evdev(Key::KEY_A), false, false))),
            (&us, 0, ',', Some((evdev(Key::KEY_COMMA), false, false))),
            (
                &us,
                0,
                '\'',
                Some((evdev(Key::KEY_APOSTROPHE), false, false)),
            ),
            (&us, 0, 'ש', None),
            (&il, 1, 'ש', Some((evdev(Key::KEY_A), false, false))),
            (&il, 1, 'A', Some((evdev(Key::KEY_A), true, false))),
            (&il, 1, 'a', None),
            // `,` is on the `'` key in `il`; the `,` key gives `ת`.
            (
                &il,
                1,
                ',',
                Some((evdev(Key::KEY_APOSTROPHE), false, false)),
            ),
            (&il, 1, '\n', Some((evdev(Key::KEY_ENTER), false, false))),
            (&us, 0, '😀', None),
        ] {
            assert_eq!(
                tap(verified_lookup(keymap, &server, group, ch)),
                want,
                "{ch:?} in group {group}"
            );
        }
    }

    #[test]
    fn keys_the_server_maps_otherwise_type_nothing() {
        // The server's XTEST keyboard is `us` while its rule names say `de`
        // (a layout set only for hotplugged devices): `z` and `y` swap.
        let de = compiled("de", 0);
        assert!(verified_lookup(&de, &server("us", ""), 0, 'z').is_none());
        assert!(verified_lookup(&de, &server("us", ""), 0, 'y').is_none());
        // Only the keys that differ are left out.
        let us = compiled("us", 0);
        let x11 = |key: Key| usize::from(evdev(key) + EVDEV_TO_X11_KEYCODE - 8);
        let mut z_is_y = server("us", "");
        z_is_y.keys[x11(Key::KEY_Z)] = z_is_y.keys[x11(Key::KEY_Y)].clone();
        assert!(verified_lookup(&us, &z_is_y, 0, 'z').is_none());
        assert!(verified_lookup(&us, &z_is_y, 0, 'a').is_some());
        // Shifted characters need the server's Shift key to match too.
        let mut moved_shift = server("us", "");
        moved_shift.keys[x11(Key::KEY_LEFTSHIFT)].syms = vec![KEY_Control_L];
        assert!(verified_lookup(&us, &moved_shift, 0, 'A').is_none());
        assert!(verified_lookup(&us, &moved_shift, 0, 'a').is_some());
        // AltGr characters need its AltGr key too (`@` is AltGr+Q on `de`).
        let mut moved_altgr = server("de", "");
        moved_altgr.keys[x11(Key::new(de.keymap.level3_keycode()))].syms =
            vec![xkbcommon::xkb::keysyms::KEY_Alt_R];
        assert!(verified_lookup(&de, &moved_altgr, 0, '@').is_none());
    }

    #[test]
    fn moved_modifiers_are_reported() {
        assert!(modifier_mismatches(&server("us,il", "grp:alt_shift_toggle")).is_empty());
        assert_eq!(
            modifier_mismatches(&server("us", "ctrl:swapcaps")),
            ["Control_L"]
        );
    }

    /// A map up to keycode 255, as X servers have, compares without
    /// overflowing the keycode.
    #[test]
    fn maps_up_to_the_last_keycode_compare() {
        let map = server("us", "");
        assert!(map.same_outside(&map.clone(), &[100]));
        let mut other = map.clone();
        other.keys[usize::from(255 - map.first)] = spare_map(0x61);
        assert!(!map.same_outside(&other, &[100]));
        assert!(map.same_outside(&other, &[255]));
    }

    #[test]
    fn spare_keycodes_are_the_empty_ones_from_the_bottom() {
        let mut xtest = server("us", "");
        // Empty on evdev `us` in older xkeyboard-config; newer releases
        // bind some of them, so empty them here.
        for keycode in [93, 97, 103, 120, 132] {
            xtest.keys[usize::from(keycode - xtest.first)] = spare_map(0);
        }
        let master = xtest.clone();
        let spares = empty_keycodes(&xtest, &master);
        assert!(!spares.contains(&8), "keycode 8 is never used");
        for keycode in [93, 97, 103, 132] {
            assert!(
                !spares.contains(&keycode),
                "Chromium names keycode {keycode}, so xterm.js would type U+0000"
            );
        }
        assert!(spares.contains(&120), "Chromium leaves keycode 120 unknown");
        assert!(spares.windows(2).all(|w| w[0] < w[1]));
        assert!(spares.iter().all(|&k| xtest.is_empty(k)));
        let first = spares[0];
        xtest.keys[usize::from(first - 8)] = spare_map(0x61);
        assert!(xtest.is_spare_for(first, 0x61));
        // Another keysym, or the same one on another map (the `a` key), is
        // not ours to undo.
        assert!(!xtest.is_spare_for(first, 0x62));
        assert!(!xtest.is_spare_for(38, 0x61));
        assert!(!empty_keycodes(&xtest, &master).contains(&first));
    }

    /// A stand-in keymap: ASCII lowercase and space are keys (keycode =
    /// the byte); everything else needs a spare keycode or a paste.
    fn lookup(ch: char) -> Option<KeyMapping> {
        matches!(ch, 'a'..='z' | ' ').then_some(KeyMapping {
            main: KeyTap {
                keycode: ch as u16,
                shift: false,
                altgr: false,
            },
            follow: None,
        })
    }

    /// Plan `text` with `spares` and check what an app would read: replay
    /// each stretch's bindings, then every key step on a spare keycode must
    /// give its character's keysym. Returns the plan.
    fn plan_and_replay(text: &str, spares: &[u8]) -> Vec<Segment> {
        let segments = plan_segments(text, 0..text.len(), spares, lookup, spare_keysym);
        let mut bound: HashMap<u8, u32> = HashMap::new();
        let mut covered = String::new();
        for segment in &segments {
            let used: Vec<u8> = segment
                .steps
                .iter()
                .filter_map(|(_, step)| match step {
                    Step::Key(m) => u8::try_from(m.main.keycode + EVDEV_TO_X11_KEYCODE).ok(),
                    Step::Paste(_) => None,
                })
                .filter(|k| spares.contains(k))
                .collect();
            for &(keycode, keysym) in &segment.bind {
                assert!(spares.contains(&keycode));
                bound.insert(keycode, keysym);
            }
            let mut distinct = used.clone();
            distinct.sort_unstable();
            distinct.dedup();
            assert!(distinct.len() <= spares.len());
            for (at, step) in &segment.steps {
                match step {
                    Step::Key(m) => {
                        let ch = text[*at..].chars().next().unwrap();
                        covered.push(ch);
                        let x11 = u8::try_from(m.main.keycode + EVDEV_TO_X11_KEYCODE).unwrap();
                        if spares.contains(&x11) {
                            assert_eq!(bound.get(&x11).copied(), spare_keysym(ch), "{ch:?}");
                        }
                    }
                    Step::Paste(range) => covered.push_str(&text[range.clone()]),
                }
            }
        }
        assert_eq!(covered, text, "the steps cover the text in order");
        segments
    }

    /// The (bind count, step count) of each stretch.
    fn shape(segments: &[Segment]) -> Vec<(usize, usize)> {
        segments
            .iter()
            .map(|s| (s.bind.len(), s.steps.len()))
            .collect()
    }

    #[test]
    fn characters_without_a_key_go_on_spare_keycodes() {
        // (text, spare keycodes, (binds, steps) per stretch)
        for (text, spares, want) in [
            ("ab c", &[][..], vec![(0, 4)]),
            // Without spares, a run of missing characters is one paste.
            ("aБВb", &[], vec![(0, 3)]),
            // Each keysym is bound once, a repeat reuses its keycode.
            ("aБВБb", &[100, 101], vec![(2, 5)]),
            // A third keysym with two keycodes starts a stretch that
            // rebinds the least recently used one.
            ("БВГБ", &[100, 101], vec![(2, 2), (2, 2)]),
            ("БВВГ", &[100, 101], vec![(2, 3), (1, 1)]),
            // Control characters are never bound; they are pasted.
            ("a\u{7}b", &[100], vec![(0, 3)]),
        ] {
            let segments = plan_and_replay(text, spares);
            assert_eq!(shape(&segments), want, "{text:?} with {spares:?}");
        }
    }

    #[test]
    fn long_texts_fit_any_number_of_spare_keycodes() {
        let text = "Шалом, мир! Съешь же ещё этих мягких французских булок, да выпей чаю. \
                    ÀÉÎÕÜ àéîõü 😀😃😄😁 ½¾ שלום עולם";
        for spares in [1, 2, 5, 18] {
            let spares: Vec<u8> = (100..100 + spares).collect();
            plan_and_replay(text, &spares);
        }
    }
}
