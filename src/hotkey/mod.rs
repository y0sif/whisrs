//! Global hotkey listener via evdev input devices.
//!
//! Passively monitors keyboard input devices, and mice with a bound mouse
//! button, for configured key combos and sends commands to the daemon when
//! they match. Each device is matched on its own. Each device's listener
//! also runs push-to-talk ([`hold`]) for `[hotkeys] hold`.

mod hold;
mod parse;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use evdev::{AttributeSetRef, Device, EventType, InputEventKind, Key};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::agent::{Agent, AgentAction};
use crate::llm::LlmCommandConfig;
#[cfg(feature = "recording")]
use crate::recording::{RecordingAction, RecordingOptions};
use crate::{Command, HoldAction, HotkeyConfig};
use hold::HoldMachine;
pub use parse::{hotkey_parts, parse_hotkey, HotkeyBinding, KEY_NAMES, MODIFIER_NAMES};

/// How often to discover newly connected or disconnected keyboards and mice.
const HOTKEY_SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Scans in a row with no keyboard listener, or no mouse for the bound
/// buttons, before the one warning about it (~10 s). Boot needs the grace
/// period: devices, and udev's `input` group on their nodes, can arrive
/// after the daemon starts.
const HOTKEY_WARN_SCANS: u32 = 5;

/// Names of whisrs's own uinput devices: the typing keyboard and the selection copy's keyboard.
#[doc(hidden)]
pub const OWN_DEVICE_NAMES: [&str; 2] = ["whisrs virtual keyboard", "whisrs command"];

/// A configured hotkey action.
struct HotkeyAction {
    binding: HotkeyBinding,
    command: Command,
}

/// Start the global hotkey listener.
///
/// Enumerates keyboards, and mice with a bound button, other than whisrs's
/// own, listens for key events, and sends matching commands through the
/// provided channel. Rescans while running so hotplugged devices and late
/// permission changes are picked up.
pub async fn start_hotkey_listener(
    config: &HotkeyConfig,
    llm_commands: &[LlmCommandConfig],
    agents: &[Agent],
    cmd_tx: mpsc::Sender<Command>,
) {
    let actions = build_actions(config, llm_commands, agents);
    let hold = build_hold(config);

    if actions.is_empty() && hold.is_none() {
        debug!("no hotkeys configured");
        return;
    }
    // The mouse buttons bound: mice with one of them are listened to too.
    let mouse_buttons: HashSet<Key> = actions
        .iter()
        .map(|a| a.binding.trigger)
        .chain(hold.iter().map(|b| b.trigger))
        .filter(|&k| parse::is_mouse_button(k))
        .collect();
    let needs_keyboard = actions
        .iter()
        .map(|a| a.binding.trigger)
        .chain(hold.iter().map(|b| b.trigger))
        .any(|k| !parse::is_mouse_button(k));

    // Each listener's task, and whether its device is a keyboard and/or a
    // mouse (a combo device can be both).
    let mut listeners: HashMap<NodeId, (tokio::task::JoinHandle<()>, bool, bool)> = HashMap::new();
    // Not keyboards or mice to use, or our own devices: remembered so they
    // are not reopened.
    let mut non_keyboards = HashSet::new();
    // Scans in a row with no keyboard listener, and whether an open in them
    // was denied; scans in a row with no mouse for the bound buttons.
    let mut idle_scans = 0;
    let mut denied = false;
    let mut mouseless_scans = 0;
    // Each warning below fires once.
    let mut warned = false;
    let mut mouse_warned = false;
    let mut listing_warned = false;
    loop {
        match input_nodes() {
            Ok(nodes) => {
                // A listener that ended is dropped, so its node is reopened.
                listeners.retain(|_, (task, _, _)| !task.is_finished());
                let (added, removed) =
                    diff_nodes(listeners.keys().chain(non_keyboards.iter()), &nodes);
                for node in removed {
                    if let Some((task, _, _)) = listeners.remove(&node) {
                        task.abort();
                    }
                    non_keyboards.remove(&node);
                }
                for node in added {
                    let device = match Device::open(&node.0) {
                        Ok(device) => device,
                        Err(e) => {
                            denied |= e.kind() == std::io::ErrorKind::PermissionDenied;
                            debug!("cannot open {}: {e}", node.0.display());
                            continue;
                        }
                    };
                    let name = device.name().unwrap_or("unknown").to_string();
                    let keyboard = is_keyboard(&device, &node.0, &OWN_DEVICE_NAMES);
                    let mouse = !mouse_buttons.is_empty()
                        && device
                            .supported_keys()
                            .is_some_and(|keys| is_mouse(&name, keys, &mouse_buttons));
                    if !keyboard && !mouse {
                        non_keyboards.insert(node);
                        continue;
                    }
                    let kind = if keyboard { "keyboard" } else { "mouse" };
                    info!("hotkey listener monitoring {kind}: {name}");
                    let bindings: Vec<_> = actions
                        .iter()
                        .filter(|a| accepts_trigger(keyboard, mouse, a.binding.trigger))
                        .map(|a| {
                            (
                                a.binding.modifiers.clone(),
                                a.binding.trigger,
                                a.command.clone(),
                            )
                        })
                        .collect();
                    let hold = hold
                        .clone()
                        .filter(|b| accepts_trigger(keyboard, mouse, b.trigger))
                        .map(|binding| HoldMachine::new(binding, &hold::HOLD_KEY_DOWN));
                    let tx = cmd_tx.clone();
                    listeners.insert(
                        node,
                        (
                            tokio::spawn(async move {
                                if let Err(e) = listen_device(device, &bindings, hold, tx).await {
                                    debug!("hotkey listener for '{name}' stopped: {e}");
                                }
                            }),
                            keyboard,
                            mouse,
                        ),
                    );
                }
                let has_keyboard = listeners.values().any(|(_, keyboard, _)| *keyboard);
                let has_mouse = listeners.values().any(|(_, _, mouse)| *mouse);
                if !needs_keyboard || has_keyboard {
                    idle_scans = 0;
                } else {
                    idle_scans += 1;
                }
                if mouse_buttons.is_empty() || has_mouse {
                    mouseless_scans = 0;
                } else {
                    mouseless_scans += 1;
                }
                if idle_scans == 0 && mouseless_scans == 0 {
                    denied = false;
                }
                if mouseless_scans >= HOTKEY_WARN_SCANS && !mouse_warned {
                    mouse_warned = true;
                    if denied {
                        if !warned {
                            warned = true;
                            warn!(
                                "Cannot open /dev/input devices: permission denied, so hotkeys \
                                 cannot fire.\n\
                                 Fix: sudo usermod -aG input $USER\n\
                                      # Then log out and log back in"
                            );
                        }
                    } else {
                        warn!(
                            "No mouse with the bound buttons found in /dev/input yet. \
                             Mouse-button hotkeys start when one is connected."
                        );
                    }
                }
                if idle_scans >= HOTKEY_WARN_SCANS && !warned {
                    warned = true;
                    if denied {
                        warn!(
                            "Cannot open /dev/input devices: permission denied, so hotkeys \
                             cannot fire.\n\
                             Fix: sudo usermod -aG input $USER\n\
                                  # Then log out and log back in"
                        );
                    } else {
                        warn!(
                            "No keyboard found in /dev/input yet. Hotkeys start when one is \
                             connected."
                        );
                    }
                }
            }
            Err(e) => {
                if !listing_warned {
                    listing_warned = true;
                    warn!("failed to enumerate input devices: {e}");
                }
            }
        }
        tokio::time::sleep(HOTKEY_SCAN_INTERVAL).await;
    }
}

/// Build the dispatch table: every set `[hotkeys]` field but `hold`
/// ([`build_hold`]), every `[[llm_commands]]` entry's `hotkey` and optional
/// `set_hotkey`, and every usable `[[agents]]` entry's `hotkey` (a voice
/// turn) and `new_session_hotkey` (one in a fresh session). Invalid specs are
/// warned about and skipped, so one bad combo never disables the rest.
///
/// Split out of [`start_hotkey_listener`] — which needs real input devices and
/// so cannot be unit-tested — because the failure this guards against is
/// silent: a field added to [`HotkeyConfig`] but not listed here parses fine,
/// validates fine, shows up in the config editor, and simply never fires.
/// `every_fixed_hotkey_field_is_dispatched` below fails when that happens.
fn build_actions(
    config: &HotkeyConfig,
    llm_commands: &[LlmCommandConfig],
    agents: &[Agent],
) -> Vec<HotkeyAction> {
    let mut actions = Vec::new();

    // Every field of `HotkeyConfig` but `hold` must appear in this table.
    let fixed = [
        ("toggle", &config.toggle, Command::Toggle { language: None }),
        ("cancel", &config.cancel, Command::Cancel),
        ("command", &config.command, Command::CommandMode),
        ("speak", &config.speak, Command::Speak),
        // A build without the recording feature binds nothing for it; the
        // config warns that `[hotkeys] recording` is ignored.
        #[cfg(feature = "recording")]
        (
            "recording",
            &config.recording,
            Command::Recording {
                action: RecordingAction::Toggle,
                title: None,
                id: None,
                options: RecordingOptions::default(),
            },
        ),
        (
            "next_profile",
            &config.next_profile,
            Command::SwitchProfile { name: None },
        ),
    ];
    for (label, spec, command) in fixed {
        let Some(spec) = spec else { continue };
        match parse_hotkey(spec) {
            Ok(binding) => {
                info!("hotkey: {label} = {spec}");
                actions.push(HotkeyAction { binding, command });
            }
            Err(e) => warn!("invalid {label} hotkey '{spec}': {e}"),
        }
    }

    for entry in llm_commands {
        match parse_hotkey(&entry.hotkey) {
            Ok(binding) => {
                info!("hotkey: llm-command '{}' = {}", entry.name, entry.hotkey);
                actions.push(HotkeyAction {
                    binding,
                    command: Command::LlmCommand {
                        name: entry.name.clone(),
                    },
                });
            }
            Err(e) => warn!(
                "invalid hotkey '{}' for llm-command '{}': {e}",
                entry.hotkey, entry.name
            ),
        }

        if let Some(set_hotkey) = &entry.set_hotkey {
            match parse_hotkey(set_hotkey) {
                Ok(binding) => {
                    info!(
                        "hotkey: llm-command '{}' set-instruction = {}",
                        entry.name, set_hotkey
                    );
                    actions.push(HotkeyAction {
                        binding,
                        command: Command::SetLlmInstruction {
                            name: entry.name.clone(),
                        },
                    });
                }
                Err(e) => warn!(
                    "invalid set_hotkey '{}' for llm-command '{}': {e}",
                    set_hotkey, entry.name
                ),
            }
        }
    }

    for agent in agents {
        for (key, spec, new) in [
            ("hotkey", &agent.hotkey, false),
            ("new_session_hotkey", &agent.new_session_hotkey, true),
        ] {
            let Some(spec) = spec else { continue };
            match parse_hotkey(spec) {
                Ok(binding) => {
                    info!("hotkey: agent '{}' {key} = {spec}", agent.name);
                    actions.push(HotkeyAction {
                        binding,
                        command: Command::Agent {
                            action: AgentAction::Toggle,
                            name: Some(agent.name.clone()),
                            text: None,
                            new,
                        },
                    });
                }
                Err(e) => warn!("invalid {key} '{spec}' for agent '{}': {e}", agent.name),
            }
        }
    }

    actions
}

/// Whether a `[hotkeys] hold` trigger is down on some device now. The
/// daemon drops a hold start that waited in its queue past this.
pub fn hold_key_down() -> bool {
    hold::HOLD_KEY_DOWN.load(std::sync::atomic::Ordering::SeqCst)
}

/// `[hotkeys] hold`, the push-to-talk binding. An invalid one is warned
/// about and skipped, as other bindings are.
fn build_hold(config: &HotkeyConfig) -> Option<HotkeyBinding> {
    let spec = config.hold.as_deref()?;
    match parse_hotkey(spec) {
        Ok(binding) => {
            info!("hotkey: hold = {spec} (push-to-talk)");
            Some(binding)
        }
        Err(e) => {
            warn!("invalid hold hotkey '{spec}': {e}");
            None
        }
    }
}

/// Modifier keys, left and right. A physically held one turns injected
/// keystrokes into shortcuts.
const MODIFIER_KEYS: [Key; 8] = [
    Key::KEY_LEFTMETA,
    Key::KEY_RIGHTMETA,
    Key::KEY_LEFTALT,
    Key::KEY_RIGHTALT,
    Key::KEY_LEFTCTRL,
    Key::KEY_RIGHTCTRL,
    Key::KEY_LEFTSHIFT,
    Key::KEY_RIGHTSHIFT,
];

/// Whether `keys` (a device's `EVIOCGKEY` state) holds any modifier down.
///
/// `pub` only so the `whisrsd` binary crate can reach it. Hidden from the
/// docs to keep it off the supported surface.
#[doc(hidden)]
pub fn any_modifier_down(keys: &AttributeSetRef<Key>) -> bool {
    MODIFIER_KEYS.iter().any(|&k| keys.contains(k))
}

/// Enumerate input nodes by path and inode, so reused event numbers are new devices.
fn input_nodes() -> anyhow::Result<HashSet<NodeId>> {
    use std::os::unix::fs::DirEntryExt;

    let mut nodes = HashSet::new();
    for entry in std::fs::read_dir("/dev/input")? {
        let entry = entry?;
        let path = entry.path();
        if is_event_node(&path) {
            nodes.insert((path, entry.ino()));
        }
    }
    Ok(nodes)
}

/// Whether `path` names an `eventN` node.
fn is_event_node(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("event"))
}

/// Whether `device` is a keyboard to use: it reports both `KEY_A` and
/// `KEY_LEFTMETA`, and is not named in `skip_names` (our own devices).
fn is_keyboard(device: &Device, path: &Path, skip_names: &[&str]) -> bool {
    let Some(keys) = device.supported_keys() else {
        return false;
    };
    if !(keys.contains(Key::KEY_A) && keys.contains(Key::KEY_LEFTMETA)) {
        return false;
    }
    let dev_name = device.name().unwrap_or("unknown");
    if skip_names.contains(&dev_name) {
        debug!("skipping own device: {} ({})", dev_name, path.display());
        return false;
    }
    debug!("found keyboard: {} ({})", dev_name, path.display());
    true
}

/// Whether a device with the given `keyboard` and `mouse` roles should run
/// a binding for `trigger`. Keeps touchpad-combo keyboards from firing mouse
/// bindings and mouse-only devices from firing keyboard bindings.
fn accepts_trigger(keyboard: bool, mouse: bool, trigger: Key) -> bool {
    if parse::is_mouse_button(trigger) {
        mouse
    } else {
        keyboard
    }
}

/// Whether a device named `name` with `keys` is a mouse with one of the
/// bound `buttons`: it has a left button, is no touchpad (those report
/// finger tools) and is not one of whisrs's own devices.
fn is_mouse(name: &str, keys: &AttributeSetRef<Key>, buttons: &HashSet<Key>) -> bool {
    keys.contains(Key::BTN_LEFT)
        && !keys.contains(Key::BTN_TOOL_FINGER)
        && buttons.iter().any(|&b| keys.contains(b))
        && !OWN_DEVICE_NAMES.contains(&name)
}

/// Identity of a `/dev/input` node: its path plus its inode. The inode
/// changes when a node is recreated, so a replugged device that reuses an
/// `eventN` number is reclassified rather than served from the cache.
type NodeId = (PathBuf, u64);

/// Keyboards open for read-only key-state probes, cached per node so
/// a probe does not reopen every `/dev/input/event*` node each time (that
/// costs 100+ ms; the key-state read itself is microseconds).
///
/// [`refresh`](Self::refresh) lists `/dev/input`, opens only new nodes, and
/// drops vanished ones. A node that fails to open is not cached, so it is
/// retried next time: udev applies the `input` group a few ms after a
/// hotplugged node appears, and a probe in that window must not skip the
/// keyboard for good. [`any_modifier_held`](Self::any_modifier_held)
/// evicts a device whose read fails (unplugged), so it is reclassified if
/// its node comes back. Devices are never grabbed.
///
/// `pub` only so the `whisrsd` binary crate can reach it. Hidden from the
/// docs to keep it off the supported surface.
#[doc(hidden)]
pub struct KeyboardCache {
    /// Device names never probed: our own uinput devices, whose modifiers
    /// are the ones we press.
    skip_names: &'static [&'static str],
    /// `Some` = a keyboard to probe; `None` = not a keyboard, or skipped by
    /// name. Unopenable nodes are left out so they are retried.
    nodes: HashMap<NodeId, Option<Device>>,
}

impl KeyboardCache {
    /// An empty cache that will ignore devices named in `skip_names`.
    pub fn new(skip_names: &'static [&'static str]) -> Self {
        Self {
            skip_names,
            nodes: HashMap::new(),
        }
    }

    /// Bring the cache in line with `/dev/input`: classify new nodes, drop
    /// vanished ones. Cheap when nothing changed (one `read_dir`).
    pub fn refresh(&mut self) -> anyhow::Result<()> {
        let current = input_nodes()?;
        let (added, removed) = diff_nodes(self.nodes.keys(), &current);
        for node in removed {
            self.nodes.remove(&node);
        }
        for node in added {
            let device = match Device::open(&node.0) {
                Ok(device) => device,
                Err(e) => {
                    debug!("cannot open {}: {e}", node.0.display());
                    continue;
                }
            };
            let probe = is_keyboard(&device, &node.0, self.skip_names);
            self.nodes.insert(node, probe.then_some(device));
        }
        Ok(())
    }

    /// Whether any cached keyboard reports a modifier down (`EVIOCGKEY`).
    /// A device whose read fails is evicted and counts as not held.
    pub fn any_modifier_held(&mut self) -> bool {
        let mut held = false;
        let mut failed = Vec::new();
        for (node, device) in &self.nodes {
            let Some(device) = device else { continue };
            match device.get_key_state() {
                Ok(keys) => {
                    if any_modifier_down(&keys) {
                        held = true;
                        break;
                    }
                }
                Err(e) => {
                    debug!("cannot read key state of {}: {e}", node.0.display());
                    failed.push(node.clone());
                }
            }
        }
        for node in failed {
            self.nodes.remove(&node);
        }
        held
    }

    /// Number of cached keyboards (probed devices).
    pub fn keyboard_count(&self) -> usize {
        self.nodes.values().filter(|d| d.is_some()).count()
    }
}

/// Split the node sets: (in `current` but not `cached`, in `cached` but not
/// `current`). Pure, so the cache bookkeeping is testable without
/// `/dev/input`.
fn diff_nodes<'a>(
    cached: impl Iterator<Item = &'a NodeId>,
    current: &HashSet<NodeId>,
) -> (Vec<NodeId>, Vec<NodeId>) {
    let cached: HashSet<&NodeId> = cached.collect();
    let added = current
        .iter()
        .filter(|n| !cached.contains(n))
        .cloned()
        .collect();
    let removed = cached
        .into_iter()
        .filter(|n| !current.contains(*n))
        .cloned()
        .collect();
    (added, removed)
}

/// Listen on a single device for hotkey combos.
async fn listen_device(
    device: Device,
    actions: &[(Vec<Key>, Key, Command)],
    hold: Option<HoldMachine>,
    cmd_tx: mpsc::Sender<Command>,
) -> anyhow::Result<()> {
    // Track which keys are currently held.
    let mut held_keys: HashSet<Key> = HashSet::new();
    let mut hold = hold.map(|machine| EndHoldOnDrop {
        machine,
        tx: cmd_tx.clone(),
    });

    // Wrap device in async fd.
    let mut stream = device.into_event_stream()?;

    loop {
        let event = stream.next_event().await?;

        if event.event_type() != EventType::KEY {
            continue;
        }

        let key = match event.kind() {
            InputEventKind::Key(k) => k,
            _ => continue,
        };

        match event.value() {
            1 => {
                // Key press.
                held_keys.insert(key);

                // Check if any hotkey combo matches.
                for (modifiers, trigger, command) in actions {
                    if key == *trigger && modifiers_held(&held_keys, modifiers) {
                        debug!("hotkey matched: {:?}", command);
                        let _ = cmd_tx.send(command.clone()).await;
                    }
                }
                if let Some(hold) = &mut hold {
                    let action = hold.machine.press(key, &held_keys, Instant::now());
                    send_hold(&cmd_tx, action).await;
                }
            }
            0 => {
                // Key release.
                held_keys.remove(&key);
                if let Some(hold) = &mut hold {
                    send_hold(&cmd_tx, hold.machine.release(key, Instant::now())).await;
                }
            }
            _ => {} // Repeat (2) — ignore.
        }
    }
}

async fn send_hold(cmd_tx: &mpsc::Sender<Command>, action: Option<HoldAction>) {
    if let Some(action) = action {
        debug!("hold: {action:?}");
        let _ = cmd_tx.send(Command::Hold { action }).await;
    }
}

/// A device's push-to-talk machine. Dropped with its listener, whether the
/// device went away (a read error) or the rescan aborted the task, it ends
/// a hold in progress, so the dictation does not wait for a release that
/// never comes.
struct EndHoldOnDrop {
    machine: HoldMachine,
    tx: mpsc::Sender<Command>,
}

impl Drop for EndHoldOnDrop {
    fn drop(&mut self) {
        let Some(action) = self.machine.end(Instant::now()) else {
            return;
        };
        debug!("hold: {action:?} (its device went away)");
        // Drop cannot await the send; a task does it. Without a runtime the
        // daemon is shutting down and there is nothing to end.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let tx = self.tx.clone();
            runtime.spawn(async move {
                let _ = tx.send(Command::Hold { action }).await;
            });
        }
    }
}

/// True iff *exactly* the required modifiers are held — no more, no fewer —
/// with left/right variants treated as equivalent.
///
/// Requiring an exact set (not just a subset) means a less-specific binding
/// (e.g. `Ctrl+Alt+X`) does NOT also match when a more-specific one
/// (`Ctrl+Alt+Shift+X`) is pressed, so both can be bound to the same trigger
/// key with different modifier sets without shadowing each other.
fn modifiers_held(held: &HashSet<Key>, required: &[Key]) -> bool {
    /// Collapse right-hand modifier variants onto their left counterpart;
    /// non-modifier keys map to themselves.
    fn canon(k: Key) -> Key {
        match k {
            Key::KEY_RIGHTMETA => Key::KEY_LEFTMETA,
            Key::KEY_RIGHTALT => Key::KEY_LEFTALT,
            Key::KEY_RIGHTCTRL => Key::KEY_LEFTCTRL,
            Key::KEY_RIGHTSHIFT => Key::KEY_LEFTSHIFT,
            other => other,
        }
    }
    fn is_modifier(k: Key) -> bool {
        matches!(
            canon(k),
            Key::KEY_LEFTMETA | Key::KEY_LEFTALT | Key::KEY_LEFTCTRL | Key::KEY_LEFTSHIFT
        )
    }

    let required_canon: HashSet<Key> = required.iter().map(|k| canon(*k)).collect();

    // Every required modifier must be held...
    if !required_canon
        .iter()
        .all(|m| held.iter().any(|h| canon(*h) == *m))
    {
        return false;
    }
    // ...and no modifier outside the required set may be held.
    !held
        .iter()
        .any(|h| is_modifier(*h) && !required_canon.contains(&canon(*h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_modifier_match() {
        let ctrl_alt = [Key::KEY_LEFTCTRL, Key::KEY_LEFTALT];
        let ctrl_alt_shift = [Key::KEY_LEFTCTRL, Key::KEY_LEFTALT, Key::KEY_LEFTSHIFT];

        // Ctrl+Alt held → matches Ctrl+Alt, not Ctrl+Alt+Shift.
        let held: HashSet<Key> =
            HashSet::from([Key::KEY_LEFTCTRL, Key::KEY_LEFTALT, Key::KEY_PAGEUP]);
        assert!(modifiers_held(&held, &ctrl_alt));
        assert!(!modifiers_held(&held, &ctrl_alt_shift));

        // Ctrl+Alt+Shift held → matches Ctrl+Alt+Shift, NOT the Ctrl+Alt
        // subset (the extra Shift must disqualify it — the shadowing bug).
        let held: HashSet<Key> = HashSet::from([
            Key::KEY_LEFTCTRL,
            Key::KEY_LEFTALT,
            Key::KEY_LEFTSHIFT,
            Key::KEY_PAGEUP,
        ]);
        assert!(modifiers_held(&held, &ctrl_alt_shift));
        assert!(!modifiers_held(&held, &ctrl_alt));
    }

    #[test]
    fn right_hand_modifiers_are_equivalent() {
        let held: HashSet<Key> = HashSet::from([Key::KEY_RIGHTCTRL, Key::KEY_PAGEUP]);
        assert!(modifiers_held(&held, &[Key::KEY_LEFTCTRL]));
    }

    #[test]
    fn bare_binding_requires_no_modifier_held() {
        // A bare binding ("ScrollLock") fires only when no modifier is held,
        // so it stays distinct from "Shift+ScrollLock".
        let held: HashSet<Key> = HashSet::from([Key::KEY_SCROLLLOCK]);
        assert!(modifiers_held(&held, &[]));

        for m in [Key::KEY_LEFTSHIFT, Key::KEY_RIGHTCTRL, Key::KEY_LEFTMETA] {
            let held: HashSet<Key> = HashSet::from([m, Key::KEY_SCROLLLOCK]);
            assert!(!modifiers_held(&held, &[]), "{m:?} held must not match");
        }
    }

    fn all_hotkeys_set() -> HotkeyConfig {
        HotkeyConfig {
            toggle: Some("Super+Shift+W".to_string()),
            cancel: Some("Super+Shift+D".to_string()),
            command: Some("Super+Shift+G".to_string()),
            speak: Some("Super+Shift+R".to_string()),
            recording: Some("Super+Shift+M".to_string()),
            next_profile: Some("Super+Shift+P".to_string()),
            hold: Some("Super+Shift+H".to_string()),
        }
    }

    /// Every field of [`HotkeyConfig`] must be wired to a command in
    /// [`build_actions`], or be `hold` ([`build_hold`]). Derived from serde rather than a hand-written count,
    /// so a new field added to the struct fails here instead of shipping as
    /// a binding that parses, validates, and silently never fires.
    #[test]
    fn every_fixed_hotkey_field_is_dispatched() {
        let config = all_hotkeys_set();
        let fields = toml::Value::try_from(&config)
            .expect("HotkeyConfig serializes")
            .as_table()
            .expect("as a table")
            .len();

        let actions =
            build_actions(&config, &[], &[]).len() + usize::from(build_hold(&config).is_some());
        // `[hotkeys] recording` alone binds nothing in a build without the
        // recording feature, which warns that it is ignored.
        let ignored = usize::from(!cfg!(feature = "recording"));
        assert_eq!(
            actions,
            fields - ignored,
            "every set [hotkeys] field must produce a listener action — a new field \
             needs a line in build_actions' `fixed` table"
        );
    }

    /// `[hotkeys] next_profile` sends the switch with no name: the daemon
    /// picks the next profile.
    #[test]
    fn next_profile_hotkey_switches_to_the_next_profile() {
        let config = HotkeyConfig {
            next_profile: Some("Super+Shift+P".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(actions[0].command, Command::SwitchProfile { name: None }),
            "{:?}",
            actions[0].command
        );
    }

    /// Built without the recording feature, `[hotkeys] recording` registers
    /// no key: pressing it would only reach a daemon that refuses it.
    #[cfg(not(feature = "recording"))]
    #[test]
    fn recording_hotkey_binds_nothing_without_the_feature() {
        let config = HotkeyConfig {
            recording: Some("ScrollLock".to_string()),
            ..Default::default()
        };
        assert!(build_actions(&config, &[], &[]).is_empty());
        let actions = build_actions(&all_hotkeys_set(), &[], &[]);
        assert!(actions
            .iter()
            .all(|a| !matches!(a.command, Command::Recording { .. })));
    }

    /// `[hotkeys] recording` takes the same forms as the other fields, the
    /// bare ScrollLock/Pause/F13-F24 bindings included.
    #[cfg(feature = "recording")]
    #[test]
    fn recording_hotkey_accepts_a_bare_binding() {
        let config = HotkeyConfig {
            recording: Some("ScrollLock".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].binding.modifiers.is_empty());
        assert_eq!(actions[0].binding.trigger, Key::KEY_SCROLLLOCK);
        assert!(matches!(
            actions[0].command,
            Command::Recording {
                action: RecordingAction::Toggle,
                ..
            }
        ));
    }

    /// Each field is wired to its own command — a mis-ordered `fixed` table
    /// would silently send one key's press through another's handler.
    #[test]
    fn each_field_dispatches_its_own_command() {
        let actions = build_actions(&all_hotkeys_set(), &[], &[]);
        for expected in [
            Command::Toggle { language: None },
            Command::Cancel,
            Command::CommandMode,
            Command::Speak,
            #[cfg(feature = "recording")]
            Command::Recording {
                action: RecordingAction::Toggle,
                title: None,
                id: None,
                options: RecordingOptions::default(),
            },
        ] {
            assert_eq!(
                actions
                    .iter()
                    .filter(
                        |a| std::mem::discriminant(&a.command) == std::mem::discriminant(&expected)
                    )
                    .count(),
                1,
                "{expected:?} must be dispatched exactly once"
            );
        }
    }

    /// An unset binding registers nothing.
    #[test]
    fn an_unset_binding_registers_nothing() {
        let config = HotkeyConfig {
            command: Some("Super+Shift+G".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0].command, Command::CommandMode));
    }

    /// One invalid spec must not take the others down with it.
    #[test]
    fn an_invalid_binding_is_skipped_not_fatal() {
        let config = HotkeyConfig {
            toggle: Some("Super+Shift+W".to_string()),
            speak: Some("NotAKey".to_string()),
            ..Default::default()
        };
        let actions = build_actions(&config, &[], &[]);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0].command, Command::Toggle { .. }));
    }

    /// An agent's hotkey records a voice turn for that agent, and its
    /// `new_session_hotkey` one in a fresh session; one without a hotkey
    /// binds nothing.
    #[test]
    fn agent_hotkeys_dispatch_a_voice_turn() {
        use crate::agent::{Harness, Permissions};
        let agent = |name: &str, hotkey: Option<&str>| Agent {
            name: name.to_string(),
            hotkey: hotkey.map(str::to_string),
            new_session_hotkey: None,
            harness: Harness::Claude,
            dir: PathBuf::from("/proj"),
            permissions: Permissions::Auto,
            command: "claude".to_string(),
            args: Vec::new(),
            instruction: String::new(),
            feedback: crate::agent::progress::Feedback::Brief,
        };
        let mut jarvis = agent("jarvis", Some("Super+Shift+J"));
        jarvis.new_session_hotkey = Some("Super+Shift+N".to_string());
        let mut broken = agent("broken", Some("Super+Nope"));
        broken.new_session_hotkey = Some("Super+Nada".to_string());
        let mut only_new = agent("fresh", None);
        only_new.new_session_hotkey = Some("Super+Shift+F".to_string());
        let agents = [jarvis, agent("quiet", None), broken, only_new];
        let actions = build_actions(&HotkeyConfig::default(), &[], &agents);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0].binding.trigger, Key::KEY_J);
        assert!(matches!(
            &actions[0].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), text: None, new: false }
                if n == "jarvis"
        ));
        assert_eq!(actions[1].binding.trigger, Key::KEY_N);
        assert!(matches!(
            &actions[1].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), text: None, new: true }
                if n == "jarvis"
        ));
        assert_eq!(actions[2].binding.trigger, Key::KEY_F);
        assert!(matches!(
            &actions[2].command,
            Command::Agent { action: AgentAction::Toggle, name: Some(n), new: true, .. }
                if n == "fresh"
        ));
    }

    fn key_set(keys: &[Key]) -> evdev::AttributeSet<Key> {
        let mut set = evdev::AttributeSet::new();
        for &k in keys {
            set.insert(k);
        }
        set
    }

    /// A mouse is listened to when it has a left button and a bound button,
    /// and is no touchpad and not whisrs's own.
    #[test]
    fn a_mouse_is_listened_to_for_its_bound_buttons() {
        const BTN_EXTRA: Key = Key::BTN_EXTRA;
        const BTN_LEFT: Key = Key::BTN_LEFT;
        const BTN_SIDE: Key = Key::BTN_SIDE;
        const BTN_TOOL_FINGER: Key = Key::BTN_TOOL_FINGER;
        let bound = HashSet::from([BTN_SIDE]);
        for (what, name, keys, listened) in [
            (
                "a mouse with the button",
                "mouse",
                &[BTN_LEFT, BTN_SIDE][..],
                true,
            ),
            ("no left button", "remote", &[BTN_SIDE], false),
            (
                "another button only",
                "mouse",
                &[BTN_LEFT, BTN_EXTRA],
                false,
            ),
            (
                "a touchpad",
                "touchpad",
                &[BTN_LEFT, BTN_SIDE, BTN_TOOL_FINGER],
                false,
            ),
            (
                "whisrs's own",
                OWN_DEVICE_NAMES[0],
                &[BTN_LEFT, BTN_SIDE],
                false,
            ),
        ] {
            assert_eq!(is_mouse(name, &key_set(keys), &bound), listened, "{what}");
        }
        for (what, keyboard, mouse, trigger, accepted) in [
            ("keyboard takes key", true, false, Key::KEY_F13, true),
            ("keyboard skips mouse button", true, false, BTN_SIDE, false),
            ("mouse takes mouse button", false, true, BTN_SIDE, true),
            ("mouse skips key", false, true, Key::KEY_F13, false),
            ("combo takes mouse button", true, true, BTN_SIDE, true),
            ("combo takes key", true, true, Key::KEY_F13, true),
        ] {
            assert_eq!(
                accepts_trigger(keyboard, mouse, trigger),
                accepted,
                "{what}"
            );
        }
    }

    /// Every modifier counts, on either side of the keyboard.
    #[test]
    fn any_modifier_down_sees_left_and_right_modifiers() {
        for &k in &MODIFIER_KEYS {
            assert!(any_modifier_down(&key_set(&[k])), "{k:?} is a modifier");
        }
        assert!(any_modifier_down(&key_set(&[
            Key::KEY_W,
            Key::KEY_RIGHTALT
        ])));
    }

    /// Ordinary keys, and no keys at all, are not a held modifier.
    #[test]
    fn any_modifier_down_ignores_non_modifiers_and_empty() {
        assert!(!any_modifier_down(&key_set(&[])));
        assert!(!any_modifier_down(&key_set(&[
            Key::KEY_W,
            Key::KEY_A,
            Key::KEY_CAPSLOCK,
            Key::KEY_SPACE,
        ])));
    }

    fn node(path: &str, ino: u64) -> NodeId {
        (PathBuf::from(path), ino)
    }

    fn sorted(mut v: Vec<NodeId>) -> Vec<NodeId> {
        v.sort();
        v
    }

    /// Unchanged nodes need no work: nothing reopened, nothing dropped.
    #[test]
    fn diff_nodes_is_empty_when_nothing_changed() {
        let cached = [node("/dev/input/event0", 1), node("/dev/input/event1", 2)];
        let current: HashSet<NodeId> = cached.iter().cloned().collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert!(added.is_empty() && removed.is_empty());
    }

    /// A plugged node is classified, an unplugged one dropped.
    #[test]
    fn diff_nodes_sees_hotplug_both_ways() {
        let cached = [node("/dev/input/event0", 1), node("/dev/input/event1", 2)];
        let current: HashSet<NodeId> = [node("/dev/input/event0", 1), node("/dev/input/event5", 9)]
            .into_iter()
            .collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert_eq!(added, vec![node("/dev/input/event5", 9)]);
        assert_eq!(removed, vec![node("/dev/input/event1", 2)]);
    }

    /// A node number reused by a new device (new inode) is reclassified.
    #[test]
    fn diff_nodes_reclassifies_a_reused_node_number() {
        let cached = [node("/dev/input/event3", 7)];
        let current: HashSet<NodeId> = [node("/dev/input/event3", 8)].into_iter().collect();
        let (added, removed) = diff_nodes(cached.iter(), &current);
        assert_eq!(sorted(added), vec![node("/dev/input/event3", 8)]);
        assert_eq!(sorted(removed), vec![node("/dev/input/event3", 7)]);
    }

    #[test]
    fn is_event_node_only_matches_event_nodes() {
        assert!(is_event_node(Path::new("/dev/input/event12")));
        assert!(!is_event_node(Path::new("/dev/input/mice")));
        assert!(!is_event_node(Path::new("/dev/input/by-id")));
    }

    /// A listener dropped mid-hold (the rescan aborts it when its device
    /// goes away) ends the hold, so no dictation waits for a release that
    /// never comes.
    #[tokio::test]
    async fn a_listener_dropped_mid_hold_ends_the_hold() {
        let rows = [
            (
                "held 1 s: stop",
                Some(Duration::from_secs(1)),
                Some(HoldAction::Stop),
            ),
            (
                "just pressed: cancel",
                Some(Duration::ZERO),
                Some(HoldAction::Cancel),
            ),
            ("nothing held: nothing sent", None, None),
        ];
        for (what, held_for, expected) in rows {
            let binding = parse_hotkey("ScrollLock").unwrap();
            let trigger = binding.trigger;
            let key_down = Box::leak(Box::new(std::sync::atomic::AtomicBool::new(false)));
            let mut machine = HoldMachine::new(binding, key_down);
            if let Some(held_for) = held_for {
                machine.press(
                    trigger,
                    &HashSet::from([trigger]),
                    Instant::now() - held_for,
                );
            }
            let (tx, mut rx) = mpsc::channel(1);
            let hold = EndHoldOnDrop { machine, tx };
            let listener = tokio::spawn(async move {
                let _hold = hold;
                std::future::pending::<()>().await;
            });
            listener.abort();
            let _ = listener.await;
            // Every sender is gone once the guard's send is done, so this
            // returns `None` when nothing was sent.
            let sent = match rx.recv().await {
                Some(Command::Hold { action }) => Some(action),
                Some(other) => panic!("{what}: sent {other:?}"),
                None => None,
            };
            assert_eq!(sent, expected, "{what}");
        }
    }
}
