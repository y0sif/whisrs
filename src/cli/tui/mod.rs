//! The TUI behind `whisrs config` and `whisrs setup`: a full-screen editor
//! for config.toml and its profiles, the onboarding wizard, a microphone
//! test, the recordings and the dictation history, with Home as the hub,
//! built on ratatui.
//!
//! It lives in the CLI binary, so the daemon never links ratatui. Everything
//! it decides is in [`app::App::update`], which is pure: keys and worker
//! answers in, an [`app::Effect`] out. This module runs the effects (save,
//! restart, `$EDITOR`, setup's sudo step) and owns the terminal. The daemon,
//! the network and the sound server are only ever asked from [`worker`]
//! threads, so none of them can freeze the screen.
//!
//! Agents reach it through a taria layer that `run` binds before the
//! alternate screen (`TariaLayer::bind_or_disabled("whisrs")`): a failed
//! bind prints one line and the TUI opens anyway. Each pass of `event_loop`
//! applies the agent input queued (`agent::apply`, each input's effects run
//! before the next), draws only when `redraw` is set, then publishes
//! `tree::build` while the layer is enabled.

mod agent;
mod app;
mod complete;
mod field_value;
mod form;
mod glyphs;
mod keys;
mod options;
#[cfg(test)]
mod reference;
#[cfg(test)]
mod render_tests;
mod schema;
mod screens;
#[cfg(test)]
mod testing;
mod theme;
mod tree;
mod widgets;
mod worker;

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
use taria_ratatui::{InputStatus, LayerStats, TariaLayer};
use whisrs::service::ServiceManager;

use app::{App, Effect, Msg, Origin};
use glyphs::Glyphs;
#[cfg(feature = "recording")]
pub use screens::recordings::{delete_question, duration_label, Holds};
use theme::{Depth, Ground, Theme};
use widgets::Ui;

/// Which screen opens first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Config,
    Setup,
}

impl Entry {
    fn command(self) -> &'static str {
        match self {
            Entry::Config => "whisrs config",
            Entry::Setup => "whisrs setup",
        }
    }
}

/// `whisrs config` or `whisrs setup` refused because it is not on an
/// interactive terminal.
/// Its text is the whole message, printed without a prefix.
#[derive(Debug)]
pub struct NotATerminal(String);

impl std::fmt::Display for NotATerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotATerminal {}

/// The environment variables the TUI reads, taken once at start: nothing
/// below reads the process environment, so tests pass their own and never
/// mutate it.
#[derive(Debug, Clone, Default)]
pub struct Env(HashMap<String, String>);

impl Env {
    fn capture() -> Env {
        Env(std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect())
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    #[cfg(test)]
    pub fn from_pairs(pairs: &[(&str, &str)]) -> Env {
        Env(pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect())
    }
}

/// The files and socket the TUI works on.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config: PathBuf,
    pub vocabulary: PathBuf,
    pub socket: PathBuf,
    /// Where `whisrs setup` puts whisper models.
    pub models: PathBuf,
    /// The user's config folder (`~/.config`): compositor configs, OpenRC
    /// tunables.
    pub xdg_config: PathBuf,
    /// The user's data folder (`~/.local/share`): GNOME extensions.
    pub xdg_data: PathBuf,
    /// `profiles/` beside config.toml.
    pub profiles: PathBuf,
    /// The active profile's name: `$XDG_STATE_HOME/whisrs/active-profile`.
    pub state: PathBuf,
}

impl Paths {
    fn detect() -> Paths {
        let data = dirs::data_dir().unwrap_or_else(|| PathBuf::from("~/.local/share"));
        Paths {
            config: whisrs::config_path(),
            vocabulary: whisrs::config::vocabulary::vocabulary_path(),
            socket: whisrs::socket_path(),
            models: whisrs::config::setup::default_model_dir(),
            xdg_config: dirs::config_dir().unwrap_or_else(|| PathBuf::from("~/.config")),
            xdg_data: data,
            profiles: whisrs::config::profile::profiles_dir(),
            state: whisrs::config::profile::active_profile_path(),
        }
    }

    /// Where the profiles and the active name are, for `config::profile`.
    fn profile_paths(&self) -> whisrs::config::profile::Paths {
        whisrs::config::profile::Paths {
            config: self.config.clone(),
            profiles: self.profiles.clone(),
            state: self.state.clone(),
        }
    }

    /// The dictation history: `history.jsonl` in the data folder.
    fn history(&self) -> PathBuf {
        self.xdg_data.join("whisrs").join("history.jsonl")
    }

    fn setup_dirs(&self) -> worker::SetupDirs {
        worker::SetupDirs {
            config: self.xdg_config.clone(),
            data: self.xdg_data.clone(),
        }
    }
}

/// Open the TUI at `entry`. Refuses, touching nothing, when stdin or stdout
/// is not a terminal or `TERM` is `dumb`, and before the TUI opens when the
/// config cannot be used.
pub fn run(entry: Entry) -> anyhow::Result<()> {
    let env = Env::capture();
    let paths = Paths::detect();
    if let Some(refusal) = terminal_refusal(
        entry,
        &env,
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        &paths.config,
    ) {
        return Err(NotATerminal(refusal).into());
    }
    let service = ServiceManager::detect();
    let mut app = App::prepare(entry, paths, env, service).map_err(anyhow::Error::msg)?;

    // Agent access: inert until a taria bridge connects, and never a reason
    // not to open. A good bind says nothing (the socket path is in the man
    // page); a failed one says so here, before the alternate screen and the
    // hush, so the line stays on screen after the TUI is gone.
    let mut layer = TariaLayer::bind_or_disabled("whisrs");
    if let Some(line) = bind_warning(&layer) {
        eprintln!("{line}");
    }

    let glyphs = Glyphs::detect(&app.env);
    let depth = Depth::detect(&app.env);
    // Asked before raw mode and before anything reads keys, so the answer
    // is not taken for keystrokes (`Ground::probe` skips it over SSH, where
    // it can come late). NO_COLOR needs no ground.
    let ground = match depth {
        Depth::NoColor => Ground::default(),
        _ => Ground::probe(&app.env),
    };

    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(e) => {
            // Raw mode may be on already, with the alternate screen not.
            ratatui::restore();
            return Err(e).context("cannot open the terminal");
        }
    };
    // From here until the TUI is gone, stderr is /dev/null: ALSA and
    // PipeWire print to it, over the screen. The real one comes back for
    // `$EDITOR` and sudo, in a panic (before ratatui's hook and the default
    // one print), and when `hushed` drops, on every way out of here.
    let hushed = worker::hush();
    unhush_on_panic();
    let (tx, rx) = mpsc::channel();
    let workers = worker::Workers::start(
        tx,
        &app.paths.socket,
        app.service,
        worker::Lister {
            devices: worker::list_devices_quietly,
            models: app.paths.models.clone(),
            home: app.env.get("HOME").map(str::to_string),
        },
        app.env.clone(),
        worker::Tools::real(),
    );
    let result = restoring(ratatui::restore, || {
        drain_early_input()?;
        event_loop(
            &mut terminal,
            &mut app,
            &workers,
            &rx,
            &mut layer,
            Looks {
                glyphs,
                depth,
                ground,
            },
        )
    });
    let stopped = wind_down(&app, &workers, &rx);
    drop(hushed);
    for line in &app.farewell {
        println!("{line}");
    }
    if stopped {
        println!("Stopped the model download; nothing of it is left behind.");
    }
    for line in layer_report(&layer.stats()) {
        eprintln!("{line}");
    }
    result
}

/// The line a failed bind says; a good one says nothing.
fn bind_warning(layer: &TariaLayer) -> Option<String> {
    layer
        .bind_error()
        .map(|err| format!("whisrs: agent access (taria) is off: {err}"))
}

/// What the agent layer threw away or cut, a line per count that is not
/// zero: said once the terminal is the user's again.
fn layer_report(stats: &LayerStats) -> Vec<String> {
    // The two cuts name where, which is what a fix needs.
    let last = |what: Option<String>| what.map(|w| format!("; the last: {w}")).unwrap_or_default();
    [
        (
            stats.dropped_inputs,
            "agent input(s) dropped, sent faster than the TUI took them".to_string(),
        ),
        (
            stats.stale_inputs,
            "agent input(s) discarded, their bridge connection gone first".to_string(),
        ),
        (
            stats.unknown_inputs,
            "agent input(s) of a kind this build cannot read: a newer taria-mcp".to_string(),
        ),
        (
            stats.dropped_acks,
            "answer(s) to agent inputs lost, the bridge reading too slowly".to_string(),
        ),
        (
            stats.truncated_snapshots,
            format!(
                "agent tree(s) cut to the depth limit{}",
                last(stats.last_truncation.as_ref().map(ToString::to_string))
            ),
        ),
        (
            stats.oversized_snapshots,
            format!(
                "agent tree(s) trimmed to fit one line{}",
                last(stats.last_oversize.as_ref().map(ToString::to_string))
            ),
        ),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, text)| format!("whisrs: {count} {text}"))
    .collect()
}

/// Put the real stderr back first thing in a panic, then run the hooks
/// that were there (ratatui's, which restores the terminal, then the
/// default one, which prints the panic).
fn unhush_on_panic() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        worker::unhush();
        previous(info);
    }));
}

/// Stop what still runs once the TUI is gone: the capture, and the
/// downloads, whose `.part` is removed here if their worker did not get to
/// it in time. Whether there was a download to stop.
fn wind_down(app: &App, workers: &worker::Workers, rx: &mpsc::Receiver<Msg>) -> bool {
    workers.mic_stop();
    workers.stop_speaking();
    workers.stop_recordings();
    let mut left: Vec<(u64, PathBuf)> = app.orphans.clone();
    left.extend(app.setup.as_ref().and_then(|setup| setup.partial()));
    if left.is_empty() {
        return false;
    }
    workers.cancel_downloads();
    let until = Instant::now() + Duration::from_secs(3);
    while !left.is_empty() {
        let Some(wait) = until.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(wait) {
            Ok(Msg::Download(worker::Download::Done { id, .. })) => {
                left.retain(|(other, _)| *other != id);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    // The workers remove them on their way out; this is for those that did
    // not in time.
    for (_, part) in &left {
        let _ = std::fs::remove_file(part);
    }
    true
}

/// Run `body` in the TUI, then `restore` the terminal, whatever `body`
/// returned: an error from anywhere in it leaves a usable shell.
fn restoring<T>(
    restore: impl FnOnce(),
    body: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let result = body();
    restore();
    result
}

/// Read away whatever arrived before the first frame: it is not a key for
/// it. A colour reply that came late would read as Alt+], r, g, b and hex
/// digits.
fn drain_early_input() -> std::io::Result<()> {
    while event::poll(Duration::ZERO)? {
        event::read()?;
    }
    Ok(())
}

/// The refusal for a session that is not on an interactive terminal, or
/// `None` when it is.
fn terminal_refusal(entry: Entry, env: &Env, tty: bool, config: &Path) -> Option<String> {
    (!tty || env.get("TERM") == Some("dumb")).then(|| {
        format!(
            "{} needs an interactive terminal. Edit {} (reference: docs/config-reference.md), then \
             run whisrs restart.",
            entry.command(),
            tilde(config, env.get("HOME")).display()
        )
    })
}

/// `path` with the home directory written `~`.
fn tilde(path: &Path, home: Option<&str>) -> PathBuf {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => Path::new("~").join(rest),
        None => path.to_path_buf(),
    }
}

/// How often the loop wakes with nothing to do, to take worker answers.
const TICK: Duration = Duration::from_millis(200);

/// How long a changed value shows reversed.
const FLASH: Duration = Duration::from_millis(150);

/// What the frames are drawn with, as the terminal was found at start.
struct Looks {
    glyphs: Glyphs,
    depth: Depth,
    ground: Ground,
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    workers: &worker::Workers,
    rx: &mpsc::Receiver<Msg>,
    layer: &mut TariaLayer,
    looks: Looks,
) -> anyhow::Result<()> {
    let first = app.opened();
    perform(terminal, app, workers, first)?;
    let mut redraw = true;
    let mut flash_until: Option<Instant> = None;
    loop {
        // What an agent sent, all of it applied before the tree goes out
        // again: the first tree after a drain is the answer to it.
        redraw |= drain(terminal, app, workers, layer)?;
        if redraw {
            // From the config as edited, so a new `[overlay] theme` shows at
            // once.
            let theme = Theme::new(&app.overlay(), looks.depth, looks.ground);
            let ui = Ui {
                theme: &theme,
                glyphs: &looks.glyphs,
            };
            terminal.draw(|frame| app.view(frame, &ui))?;
            redraw = false;
        }
        // Every pass, changed or not: the layer sends nothing for a tree it
        // has, and the same tree again, stamped, to answer an input that
        // changed nothing. A disabled layer builds none.
        if layer.is_enabled() {
            layer.publish(tree::build(app));
        }
        if app.quit {
            return Ok(());
        }

        // Faster while something moves: worker answers are taken after the
        // wait, so the meter would otherwise run at the tick's pace.
        let tick = app.frame().unwrap_or(TICK);
        let wait = flash_until
            .map(|until| until.saturating_duration_since(Instant::now()))
            .map_or(tick, |left| left.min(tick));
        if !event::poll(wait)? {
            if app.spinning() {
                app.update(Msg::Tick);
                redraw = true;
            }
        } else {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let effect = app.update(Msg::Key(key));
                    perform(terminal, app, workers, effect)?;
                    redraw = true;
                }
                Event::Resize(..) => redraw = true,
                _ => {}
            }
        }
        while let Ok(msg) = rx.try_recv() {
            let before = app.daemon.clone();
            let is_daemon = matches!(msg, Msg::Daemon(_));
            let effect = app.update(msg);
            perform(terminal, app, workers, effect)?;
            // The poll answers every 2 s; only a change is worth a frame.
            redraw |= !is_daemon || app.daemon != before;
        }

        match (app.flash.is_some(), flash_until) {
            (true, None) => flash_until = Some(Instant::now() + FLASH),
            (true, Some(until)) if Instant::now() >= until => {
                app.flash = None;
                flash_until = None;
                redraw = true;
            }
            (false, Some(_)) => flash_until = None,
            _ => {}
        }
    }
}

/// Apply each agent input queued, its effects run before the next input as
/// a key's are; after a quit, or an effect that failed, the rest is
/// refused. Whether any came; the failure, kept, after the drain.
fn drain(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    workers: &worker::Workers,
    layer: &TariaLayer,
) -> anyhow::Result<bool> {
    let mut came = false;
    let mut failed = None;
    layer.drain(|input| {
        came = true;
        if app.quit || failed.is_some() {
            return InputStatus::Ignored;
        }
        let mut effects = Vec::new();
        let status = agent::apply(app, input, &mut effects);
        for effect in effects {
            if let Err(e) = perform(terminal, app, workers, Some(effect)) {
                failed = Some(e);
                break;
            }
        }
        status
    });
    match failed {
        Some(e) => Err(e),
        None => Ok(came),
    }
}

/// Run `effect`, and whatever the answers to it ask for next.
fn perform(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    workers: &worker::Workers,
    effect: Option<Effect>,
) -> anyhow::Result<()> {
    let mut queue: std::collections::VecDeque<Effect> = effect.into_iter().collect();
    while let Some(next) = queue.pop_front() {
        let effect = match next {
            Effect::All(effects) => {
                queue.extend(effects);
                None
            }
            Effect::TestKey {
                origin,
                path,
                target,
            } => {
                let config = match (origin, &app.setup, &app.profile_config) {
                    (Origin::Setup, Some(setup), _) => setup.editor.form.config().clone(),
                    (Origin::Profile, _, Some(screen)) => screen.form.config().clone(),
                    _ => app.config.form.config().clone(),
                };
                workers.test_key(origin, path, config, target);
                None
            }
            Effect::Download { source, id } => {
                workers.download(source, app.paths.models.clone(), id);
                None
            }
            Effect::CancelDownload(id) => {
                workers.cancel_download(id);
                None
            }
            Effect::SaveDevice { overwrite } => {
                let keys = ["audio.device".to_string()];
                let saved =
                    screens::config::save_keys(&app.config, &keys, false, &app.paths, overwrite);
                app.update(Msg::DeviceSaved(saved))
            }
            Effect::MicStart { session, device } => {
                workers.mic_start(session, device, app.mic_vad());
                None
            }
            Effect::MicStop => {
                workers.mic_stop();
                None
            }
            Effect::OpenSetup => {
                let load = app::setup_load(&app.paths);
                app.update(Msg::SetupReady(load))
            }
            Effect::WriteSetup { overwrite } => match &app.setup {
                Some(setup) => {
                    // Only what setup asked, onto the file as it is now,
                    // kept as config.toml.bak first.
                    let written = screens::config::save_keys(
                        &setup.editor,
                        &setup.asked(),
                        true,
                        &app.paths,
                        overwrite,
                    );
                    let again = match written {
                        Ok(_) => screens::config::reload(&app.paths).ok(),
                        Err(_) => None,
                    };
                    app.update(Msg::SetupWritten(written, again))
                }
                None => None,
            },
            Effect::Checks => {
                let overlay = match &app.setup {
                    Some(setup) if setup.fresh => setup.editor.form.config().general.overlay,
                    _ => app.config.form.config().general.overlay,
                };
                workers.checks(app.paths.setup_dirs(), overlay);
                None
            }
            Effect::System(action) => {
                if let Some(checks) = app.setup.as_ref().and_then(|s| s.checks.as_deref()) {
                    workers.system(action, app.paths.setup_dirs(), checks.clone());
                }
                None
            }
            Effect::FixUinput => {
                let failed = suspend_for_sudo(terminal, &app.env)?;
                app.update(Msg::Fixed(failed))
            }
            Effect::Speak { id } => {
                workers.speak(id, app.edited_config().clone());
                None
            }
            Effect::StopSpeaking => {
                workers.stop_speaking();
                None
            }
            Effect::WatchRecordings => {
                workers.watch_recordings(app.paths.config.clone(), app.paths.xdg_data.clone());
                None
            }
            Effect::RefreshRecordings => {
                workers.refresh_recordings();
                None
            }
            Effect::StopRecordings => {
                workers.stop_recordings();
                None
            }
            Effect::ReadRecording(wanted) => {
                workers.read_recording(wanted);
                None
            }
            Effect::Recording(act) => {
                workers.recording(act);
                None
            }
            Effect::ReadHistory => {
                workers.read_history(app.paths.history());
                None
            }
            Effect::ClearHistory => {
                workers.clear_history();
                None
            }
            Effect::ReadProfiles => {
                workers.read_profiles(app.paths.profile_paths());
                None
            }
            Effect::PollSoon => {
                workers.poll_soon();
                None
            }
            Effect::SwitchProfile(name) => {
                workers.switch_profile(name, app.paths.profile_paths());
                None
            }
            Effect::CreateProfile(name) => {
                let made = screens::profiles::create(&app.paths.profile_paths(), &name);
                app.update(Msg::ProfileCreated(name, made))
            }
            Effect::DeleteProfile(name) => {
                let deleted = screens::profiles::delete(&app.paths.profile_paths(), &name);
                app.update(Msg::ProfileDeleted(name, deleted))
            }
            Effect::OpenProfile(name) => {
                let opened = screens::config::load_profile(&app.paths, &name);
                app.update(Msg::ProfileOpened(name, opened))
            }
            Effect::SaveProfile => match &app.profile_config {
                Some(screen) => {
                    let saved = screens::config::save_profile(screen, &app.paths);
                    app.update(Msg::ProfileSaved(saved))
                }
                None => None,
            },
            Effect::EditProfile(name) => {
                let file = app.paths.profile_paths().profile(&name);
                let edited = suspend_for_editor(terminal, &app.env, &file)?.map(|_| ());
                app.update(Msg::ProfileEdited(name, edited))
            }
            Effect::Save | Effect::SaveOver => {
                let overwrite = next == Effect::SaveOver;
                let saved = screens::config::save(&app.config, &app.paths, overwrite);
                app.update(Msg::Saved(saved))
            }
            Effect::Restart | Effect::RestartAnyway => {
                workers.restart(next == Effect::RestartAnyway);
                None
            }
            Effect::List(kind) => {
                workers.list(kind);
                None
            }
            Effect::Reclaim => {
                // A worker's panic: the hooks gave the terminal and stderr
                // back.
                reclaim(terminal)?;
                worker::rehush();
                None
            }
            Effect::Reload => {
                let reload = screens::config::reload(&app.paths);
                app.update(Msg::Reloaded(reload))
            }
            Effect::EditValue(key, value) => match field_value::Draft::new(&key, &value) {
                Err(e) => app.update(Msg::EditorFailed(format!(
                    "Cannot open field for editing: {e}"
                ))),
                Ok(draft) => match suspend_for_editor(terminal, &app.env, &draft.path)? {
                    Err(why) => app.update(Msg::EditorFailed(why)),
                    Ok(false) => app.update(Msg::EditorFailed(
                        "Editor exited unsuccessfully. Field unchanged.".into(),
                    )),
                    Ok(true) => match draft.changed() {
                        Ok(Some(value)) => app.update(Msg::FieldEdited(key, value)),
                        Ok(None) => None,
                        Err(e) => {
                            app.update(Msg::EditorFailed(format!("Cannot read edited field: {e}")))
                        }
                    },
                },
            },
            Effect::OpenEditor => {
                match suspend_for_editor(terminal, &app.env, &app.paths.config)? {
                    Ok(_) => {
                        let reload = screens::config::reload(&app.paths);
                        app.update(Msg::Reloaded(reload))
                    }
                    Err(why) => app.update(Msg::EditorFailed(why)),
                }
            }
            Effect::Quit => {
                app.quit = true;
                None
            }
        };
        queue.extend(effect);
    }
    Ok(())
}

/// Leave the TUI to run setup's uinput fix with sudo, where it can ask for
/// a password, and come back; the commands that failed. Nothing here
/// restarts systemd-udevd.
fn suspend_for_sudo(
    terminal: &mut ratatui::DefaultTerminal,
    env: &Env,
) -> anyhow::Result<Vec<String>> {
    use whisrs::config::setup::{find_contrib_file, uinput};
    let rule = find_contrib_file("70-whisrs.rules");
    let user = env.get("USER").unwrap_or("unknown");
    let commands = uinput::fix_commands(rule.as_deref(), user);
    let mut failed = Vec::new();
    {
        let _stderr = worker::stderr_lock();
        let _real = worker::speaking();
        ratatui::restore();
        println!();
        println!(
            "whisrs setup: giving {user} access to /dev/uinput. sudo may ask for your password."
        );
        for command in &commands {
            println!("$ {}", command.join(" "));
            let status = std::process::Command::new(&command[0])
                .args(&command[1..])
                .status();
            match status {
                Ok(status) if status.success() => {}
                Ok(status) => failed.push(format!(
                    "{} {} ({status})",
                    command[0],
                    command.get(1).map_or("", String::as_str)
                )),
                Err(e) => failed.push(format!("cannot run {}: {e}", command[0])),
            }
        }
    }
    reclaim(terminal)?;
    Ok(failed)
}

/// The editors tried, in order, when neither `$VISUAL` nor `$EDITOR` is
/// set. Arch installs no `vi` by default.
const EDITORS: [&str; 4] = ["nvim", "vim", "vi", "nano"];

/// What `e` runs: `$VISUAL`, else `$EDITOR`, else the first of [`EDITORS`]
/// on `PATH`; `None` when there is none.
fn editor_command(env: &Env) -> Option<String> {
    ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|key| env.get(key).filter(|value| !value.trim().is_empty()))
        .map(str::to_string)
        .or_else(|| {
            EDITORS
                .into_iter()
                .find(|name| find_on_path(env, name).is_some())
                .map(str::to_string)
        })
}

/// The executable `name` in `env`'s `PATH`, as a shell would find it.
pub fn find_on_path(env: &Env, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    env.get("PATH")?
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(|dir| Path::new(dir).join(name))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

/// How the editor's run ended: `Err` when it never started (`sh` answers
/// 126 for a command it cannot run, 127 for one it cannot find), so the
/// file is not read again as if it had been edited.
fn editor_ran(
    editor: &str,
    status: std::io::Result<std::process::ExitStatus>,
) -> Result<bool, String> {
    match status {
        Ok(status) if matches!(status.code(), Some(126 | 127)) => Err(format!(
            "{editor} did not start (sh exit {}): set $VISUAL or $EDITOR to an editor that is \
             installed",
            status.code().unwrap_or_default()
        )),
        Ok(status) => Ok(status.success()),
        Err(e) => Err(format!("cannot run {editor}: {e}")),
    }
}

/// Leave the TUI for the editor [`editor_command`] names, on `path`, and
/// come back to it. The command may carry arguments (`code -w`), so it runs
/// through `sh`. The inner `Err` is an editor that did not start, or none
/// found, which never leaves the screen; the outer one a terminal that
/// could not be taken back. Whole files are reloaded on any editor exit,
/// but only a successful exit accepts a scratch value.
fn suspend_for_editor(
    terminal: &mut ratatui::DefaultTerminal,
    env: &Env,
    path: &Path,
) -> anyhow::Result<Result<bool, String>> {
    let Some(editor) = editor_command(env) else {
        return Ok(Err("no editor found: set $VISUAL or $EDITOR".to_string()));
    };
    // A device listing may have stderr on /dev/null: the editor waits
    // until it is back, so it never gets /dev/null as its stderr.
    let status = {
        let _stderr = worker::stderr_lock();
        let _real = worker::speaking();
        ratatui::restore();
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(path)
            .status()
    };
    reclaim(terminal)?;
    Ok(editor_ran(&editor, status))
}

/// Take the terminal back after it was given away (to `$EDITOR`, or by the
/// panic hook), without `ratatui::init` again: that would stack a second
/// panic hook.
fn reclaim(terminal: &mut ratatui::DefaultTerminal) -> anyhow::Result<()> {
    enable_raw_mode().context("cannot reopen the terminal")?;
    execute!(std::io::stdout(), EnterAlternateScreen).context("cannot reopen the terminal")?;
    terminal.clear()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error inside the TUI, the early-input drain's first, still
    /// restores the terminal.
    #[test]
    fn an_error_in_the_tui_restores_the_terminal() {
        let mut restored = false;
        let result: anyhow::Result<()> = restoring(
            || restored = true,
            || Err(std::io::Error::other("cannot read the terminal").into()),
        );
        assert!(result.is_err());
        assert!(restored);
    }

    /// A fake `PATH`: a folder holding executables named `names`.
    fn path_with(names: &[&str]) -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            let bin = dir.path().join(name);
            std::fs::write(&bin, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Not executable: not an editor.
        std::fs::write(dir.path().join("nano"), "").unwrap();
        dir
    }

    #[test]
    fn the_editor_is_visual_then_editor_then_the_first_on_path() {
        let bin = path_with(&["vim", "vi"]);
        let path = bin.path().to_str().unwrap();
        let env = |pairs: &[(&str, &str)]| {
            let mut all = vec![("PATH", path)];
            all.extend_from_slice(pairs);
            Env::from_pairs(&all)
        };
        assert_eq!(
            editor_command(&env(&[("VISUAL", "code -w"), ("EDITOR", "nvim")])).as_deref(),
            Some("code -w")
        );
        assert_eq!(
            editor_command(&env(&[("VISUAL", " "), ("EDITOR", "hx")])).as_deref(),
            Some("hx")
        );
        // No nvim here: vim comes next.
        assert_eq!(editor_command(&env(&[])).as_deref(), Some("vim"));
        let bare = path_with(&[]);
        let none = Env::from_pairs(&[("PATH", bare.path().to_str().unwrap())]);
        assert_eq!(editor_command(&none), None);
        assert_eq!(editor_command(&Env::default()), None);
    }

    /// `sh` exits 126 or 127 when the editor never started: that is a
    /// failure naming it, not an edit to read back.
    #[test]
    fn an_editor_that_did_not_start_is_a_failure() {
        use std::os::unix::process::ExitStatusExt;
        let exit = |code: i32| Ok(std::process::ExitStatus::from_raw(code << 8));
        assert_eq!(editor_ran("nvim", exit(0)), Ok(true));
        assert_eq!(editor_ran("nvim", exit(1)), Ok(false));
        for code in [126, 127] {
            let why = editor_ran("vi", exit(code)).unwrap_err();
            assert!(why.starts_with("vi did not start"), "{why}");
        }
        assert!(editor_ran("vi", Err(std::io::Error::other("no sh")))
            .unwrap_err()
            .contains("cannot run vi"));
    }

    /// A good bind says nothing and serves the tree; a failed one says one
    /// line, and the layer is inert.
    #[test]
    fn a_failed_bind_says_one_line_and_a_good_one_nothing() {
        // A folder of its own, which taria makes 0700 and vets.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("taria").join("w.sock");
        let mut layer = TariaLayer::bind_or_disabled_at("whisrs", path);
        assert!(layer.is_enabled(), "{:?}", layer.bind_error());
        assert_eq!(bind_warning(&layer), None);
        let fixture = testing::mockup();
        layer.publish(tree::build(&fixture.app));
        assert!(layer_report(&layer.stats()).is_empty());
        drop(layer);

        // A label that is not a file name binds nothing, and touches nothing.
        let layer = TariaLayer::bind_or_disabled("not/a/name");
        assert!(!layer.is_enabled());
        let line = bind_warning(&layer).unwrap();
        assert!(
            line.starts_with("whisrs: agent access (taria) is off: "),
            "{line}"
        );
        assert!(!line.contains('\n'));
    }

    /// Each count the layer kept, when not zero, is one line; none is
    /// nothing.
    #[test]
    fn the_layer_report_says_only_what_is_not_zero() {
        let mut stats = LayerStats::default();
        assert!(layer_report(&stats).is_empty());
        stats.dropped_inputs = 2;
        stats.oversized_snapshots = 1;
        assert_eq!(
            layer_report(&stats),
            [
                "whisrs: 2 agent input(s) dropped, sent faster than the TUI took them",
                "whisrs: 1 agent tree(s) trimmed to fit one line",
            ]
        );
    }

    #[test]
    fn a_session_off_a_terminal_is_refused_with_the_path() {
        let env = Env::from_pairs(&[("HOME", "/home/ada"), ("TERM", "xterm-kitty")]);
        let config = Path::new("/home/ada/.config/whisrs/config.toml");
        assert_eq!(terminal_refusal(Entry::Config, &env, true, config), None);
        assert_eq!(
            terminal_refusal(Entry::Config, &env, false, config).as_deref(),
            Some(
                "whisrs config needs an interactive terminal. Edit \
                 ~/.config/whisrs/config.toml (reference: docs/config-reference.md), then run \
                 whisrs restart."
            )
        );
        assert!(terminal_refusal(Entry::Setup, &env, false, config)
            .unwrap()
            .starts_with("whisrs setup needs an interactive terminal."));
        let dumb = Env::from_pairs(&[("TERM", "dumb")]);
        let refusal = terminal_refusal(Entry::Config, &dumb, true, config).unwrap();
        assert!(
            refusal.contains("/home/ada/.config/whisrs/config.toml"),
            "{refusal}"
        );
    }
}
