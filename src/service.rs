//! Init-system abstraction for whisrs and its profiles' user services.
//!
//! whisrs is a per-session daemon, so it is managed by whatever runs the
//! user's *session* services: systemd or OpenRC, both supported.
//!
//! Everything init-specific lives here: detection, the control commands, and
//! the command strings shown in help text. Callers ask the detected
//! [`ServiceManager`] what to do rather than hardcoding a command. The daemon
//! restarts itself (a profile switch, the tray's Restart Daemon) only through
//! [`restart_self`]: its service manager when it runs under its service, else
//! a re-exec of its own binary.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use futures_util::{stream, StreamExt};

use crate::config::{profile, Config};

/// systemd unit name, as installed under `~/.config/systemd/user`.
pub const SYSTEMD_UNIT: &str = "whisrs.service";

/// OpenRC service name, as installed under `~/.config/rc/init.d`.
pub const OPENRC_SERVICE: &str = "whisrs";

/// Which init system manages the user's session services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceManager {
    /// systemd user manager, driven by `systemctl --user`.
    Systemd,
    /// OpenRC in user mode, driven by `rc-service --user` (OpenRC >= 0.55).
    OpenRc,
    /// Neither detected — the daemon has to be started by hand.
    None,
}

/// Outcome of an attempt to restart the daemon through the service manager.
///
/// The CLI and `whisrs config` both nudge the daemon after writing a new
/// `config.toml`. They share this detection logic but format output
/// differently (e.g. ANSI colors only when stdout is a TTY), so this is a
/// structured outcome rather than something printed directly.
#[derive(Debug, PartialEq, Eq)]
pub enum RestartOutcome {
    /// The restart command succeeded.
    Restarted,
    /// No whisrs service is installed — the caller should show fallback hints.
    NoService,
    /// A service manager is present but the restart command failed.
    Failed,
}

impl ServiceManager {
    /// Detect the init system managing this session.
    ///
    /// Both systemd and OpenRC advertise themselves with a runtime directory,
    /// which is more reliable than looking for the client binaries on `$PATH`:
    /// `systemctl` is often installed on non-systemd machines as a dependency
    /// of some other package, and would otherwise produce a false positive.
    pub fn detect() -> Self {
        Self::detect_in(Path::new("/run"))
    }

    /// [`Self::detect`] against an arbitrary `/run`, so tests can fake it.
    fn detect_in(run_dir: &Path) -> Self {
        // sd_booted(3): this directory exists if and only if the system was
        // booted with systemd.
        if run_dir.join("systemd/system").is_dir() {
            Self::Systemd
        } else if run_dir.join("openrc").is_dir() {
            Self::OpenRc
        } else {
            Self::None
        }
    }

    /// Human-readable name, for log lines and prompts.
    pub fn name(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::OpenRc => "OpenRC",
            Self::None => "no service manager",
        }
    }

    /// Apply the base config's service assignments to the profile that loaded.
    /// A failed start leaves the previous profile's service running.
    pub async fn apply_profile_services(
        self,
        config: &Config,
        active: Option<&str>,
    ) -> Result<(), String> {
        self.apply_services_with(config, active, user_command).await
    }

    async fn apply_services_with(
        self,
        config: &Config,
        active: Option<&str>,
        run: impl AsyncFn(&str, &[&str]) -> Result<String, String>,
    ) -> Result<(), String> {
        let (program, llama) = match self {
            Self::Systemd => ("systemctl", "llama-server.service"),
            Self::OpenRc => ("rc-service", "llama-server"),
            Self::None => return Ok(()),
        };
        let services = &config.profile_services;
        profile::validate_services(services, self)?;
        let mut unused: BTreeSet<_> = services.values().cloned().collect();
        let mut needed = services
            .get(active.unwrap_or(profile::BASE))
            .map(String::as_str);
        // An explicit assignment wins for its own profile. Other profiles
        // can still share that unit through their effective llama.cpp URL.
        if config.general.manage_llama_server == Some(true) {
            unused.insert(llama.to_string());
            if needed.is_none()
                && config
                    .llm
                    .as_ref()
                    .is_some_and(|llm| crate::llm::is_llama_cpp_url(&llm.api_url))
            {
                needed = Some(llama);
            }
        }
        if let Some(unit) = needed {
            // start leaves a running unit alone. Wait for success before
            // stopping anything the previous profile might still need.
            let args = if self == Self::OpenRc {
                ["--ifnotstarted", unit, "start"]
            } else {
                ["start", "--", unit]
            };
            run(program, &args)
                .await
                .map_err(|why| format!("cannot start {unit}: {why}"))?;
            unused.remove(unit);
        }
        // A missing unit can reject a whole batch. OpenRC waits for each stop,
        // so let other stops proceed while one service shuts down.
        let run = &run;
        let mut stops = stream::iter(unused)
            .map(|unit| async move {
                let args: &[&str] = if self == Self::OpenRc {
                    &["--ifstarted", &unit, "stop"]
                } else {
                    &["stop", "--no-block", "--", &unit]
                };
                run(program, args)
                    .await
                    .map_err(|why| format!("cannot stop {unit}: {why}"))
            })
            .buffer_unordered(4);
        tokio::time::timeout(SERVICE_TIMEOUT, async {
            let mut failures = Vec::new();
            while let Some(result) = stops.next().await {
                if let Err(why) = result {
                    failures.push(why);
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join(", "))
            }
        })
        .await
        .map_err(|_| "timed out stopping profile services".to_string())?
    }

    /// Whether a whisrs service is installed for this manager.
    pub fn service_installed(self) -> bool {
        match self {
            // `is-enabled` exits 0 for enabled/static/linked units and
            // non-zero when the unit isn't loaded. Fall back to
            // `list-unit-files` for distros where `is-enabled` exits non-zero
            // on static or linked units.
            Self::Systemd => {
                if run_ok("systemctl", &["--user", "is-enabled", SYSTEMD_UNIT]) {
                    return true;
                }
                match capture_ok("systemctl", &["--user", "list-unit-files", SYSTEMD_UNIT]) {
                    Some(out) => out.contains(SYSTEMD_UNIT),
                    None => false,
                }
            }
            // `rc-service --user -e <svc>` exits 0 when the init script
            // exists, 1 when it does not.
            Self::OpenRc => run_ok("rc-service", &["--user", "-e", OPENRC_SERVICE]),
            Self::None => false,
        }
    }

    /// Whether the daemon is currently running under this manager.
    ///
    /// Only distinguishes active from not — callers use this to decide
    /// whether a restart is meaningful, not to report failure detail.
    pub fn is_active(self) -> bool {
        match self {
            Self::Systemd => {
                matches!(
                    capture("systemctl", &["--user", "is-active", SYSTEMD_UNIT]).as_deref(),
                    Some(out) if out.trim() == "active"
                )
            }
            // `status` exits 0 when started and 3 when stopped.
            Self::OpenRc => run_ok("rc-service", &["--user", OPENRC_SERVICE, "status"]),
            Self::None => false,
        }
    }

    /// Restart the daemon, if a service is installed for this manager.
    ///
    /// Returns [`RestartOutcome::NoService`] without running anything when no
    /// service is installed, so callers can print manual instructions instead.
    pub fn restart(self) -> RestartOutcome {
        if !self.service_installed() {
            return RestartOutcome::NoService;
        }
        let ok = match self {
            Self::Systemd => run_ok("systemctl", &["--user", "restart", SYSTEMD_UNIT]),
            Self::OpenRc => run_ok("rc-service", &["--user", OPENRC_SERVICE, "restart"]),
            Self::None => return RestartOutcome::NoService,
        };
        if ok {
            RestartOutcome::Restarted
        } else {
            RestartOutcome::Failed
        }
    }

    /// [`Self::restart`] from inside the service it restarts
    /// ([`restart_self`]): the restart is queued, not waited for. Waiting
    /// races this process's own stop, which ends the waiting command too
    /// (`systemctl` exits 143) and reads as a failure. systemd queues the
    /// job (`--no-block`), and even then the stop it queued can reach
    /// `systemctl` before it has exited, so that is a restart too. OpenRC
    /// has no such flag, so `rc-service` is started in a process group of
    /// its own and not waited for.
    pub fn restart_queued(self) -> RestartOutcome {
        if !self.service_installed() {
            return RestartOutcome::NoService;
        }
        let Some((program, args)) = self.queued_restart() else {
            return RestartOutcome::NoService;
        };
        let ok = match self {
            Self::OpenRc => spawn_detached(program, args),
            _ => run_status(program, args).is_some_and(queued),
        };
        if ok {
            RestartOutcome::Restarted
        } else {
            RestartOutcome::Failed
        }
    }

    /// The command [`Self::restart_queued`] runs.
    fn queued_restart(self) -> Option<(&'static str, &'static [&'static str])> {
        match self {
            Self::Systemd => Some((
                "systemctl",
                &["--user", "restart", "--no-block", SYSTEMD_UNIT],
            )),
            Self::OpenRc => Some(("rc-service", &["--user", OPENRC_SERVICE, "restart"])),
            Self::None => None,
        }
    }

    /// Command that enables the service to start at login, and starts it now.
    ///
    /// `None` when no service manager was detected, in which case callers
    /// should fall back to [`Self::manual_start_hint`].
    pub fn enable_hint(self) -> Option<&'static str> {
        match self {
            Self::Systemd => Some("systemctl --user enable --now whisrs.service"),
            Self::OpenRc => {
                Some("rc-update --user add whisrs default && rc-service --user whisrs start")
            }
            Self::None => None,
        }
    }

    /// Command that restarts the running daemon.
    pub fn restart_hint(self) -> Option<&'static str> {
        match self {
            Self::Systemd => Some("systemctl --user restart whisrs.service"),
            Self::OpenRc => Some("rc-service --user whisrs restart"),
            Self::None => None,
        }
    }

    /// Command that reports service status.
    pub fn status_hint(self) -> Option<&'static str> {
        match self {
            Self::Systemd => Some("systemctl --user status whisrs.service"),
            Self::OpenRc => Some("rc-service --user whisrs status"),
            Self::None => None,
        }
    }

    /// Fallback for when there is no service manager to delegate to.
    pub fn manual_start_hint(self) -> &'static str {
        "whisrsd &"
    }

    /// Directory the service definition is installed into.
    pub fn unit_dir(self) -> Option<PathBuf> {
        let config = dirs::config_dir()?;
        match self {
            Self::Systemd => Some(config.join("systemd/user")),
            Self::OpenRc => Some(config.join("rc/init.d")),
            Self::None => None,
        }
    }
}

/// Restart this whisrsd from inside it: a profile switch, the tray's
/// "Restart Daemon". Returns at once; the work runs on a thread of its own.
///
/// Under its service (systemd: its cgroup is `whisrs.service`; OpenRC:
/// `RC_SVCNAME=whisrs`) the service manager restarts it. Otherwise, or with
/// no service installed, it re-execs itself (`/proc/self/exe`, the same
/// arguments): with a unit installed but the daemon started by hand,
/// [`ServiceManager::restart`] would start a second daemon that exits on the
/// socket this one holds, and `Restart=on-failure` would retry it for good.
///
/// The service's restart is queued ([`ServiceManager::restart_queued`]); its
/// stop sends SIGTERM, whose handler shuts the daemon down. A re-exec runs
/// `prepare` first instead, the same shutdown, and starts the binary the
/// daemon's path names now, so an upgrade takes effect.
///
/// When nothing restarted, `on_failure` gets why. Before `prepare` the daemon
/// keeps running and keeps its socket; after it (a failed exec) the daemon
/// is shut down, so the process exits once `on_failure` has run.
pub fn restart_self(
    socket: PathBuf,
    prepare: impl FnOnce() + Send + 'static,
    on_failure: impl FnOnce(String) + Send + 'static,
) {
    std::thread::spawn(move || {
        let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok();
        let rc_svcname = std::env::var("RC_SVCNAME").ok();
        if let Some(manager) = running_service(cgroup.as_deref(), rc_svcname.as_deref()) {
            match manager.restart_queued() {
                // Queued: the manager stops this process next.
                RestartOutcome::Restarted => return,
                RestartOutcome::Failed => {
                    let (program, args) = manager.queued_restart().unwrap_or_default();
                    on_failure(format!("`{program} {}` failed", args.join(" ")));
                    return;
                }
                RestartOutcome::NoService => {}
            }
        }
        let failed = reexec(&socket, prepare);
        let prepared = failed.prepared;
        on_failure(failed.why);
        if prepared {
            // Shut down already: end as a stop does, once the notification
            // `on_failure` sent has had a moment to go out.
            std::thread::sleep(std::time::Duration::from_secs(1));
            let _ = std::fs::remove_file(&socket);
            std::process::exit(1);
        }
    });
}

/// The service this process runs as, if it runs as one: its cgroup (the
/// text of `/proc/self/cgroup`) ends in `/whisrs.service`, or OpenRC set
/// `RC_SVCNAME` to `whisrs`.
fn running_service(cgroup: Option<&str>, rc_svcname: Option<&str>) -> Option<ServiceManager> {
    let unit = format!("/{SYSTEMD_UNIT}");
    if cgroup.is_some_and(|text| text.lines().any(|line| line.trim_end().ends_with(&unit))) {
        Some(ServiceManager::Systemd)
    } else if rc_svcname == Some(OPENRC_SERVICE) {
        Some(ServiceManager::OpenRc)
    } else {
        None
    }
}

/// Where the socket waits while this daemon re-execs: put back if the exec
/// fails, so the daemon stays reachable. The new daemon removes it.
pub fn socket_aside(socket: &Path) -> PathBuf {
    let mut aside = socket.as_os_str().to_owned();
    aside.push(".restart");
    PathBuf::from(aside)
}

/// A re-exec that did not happen.
struct ExecFailed {
    why: String,
    /// `prepare` ran: the daemon is shut down.
    prepared: bool,
}

/// Replace this process with a fresh start of itself ([`exec_target`]), the
/// same arguments. `prepare` runs once the binary is found, just before.
/// Returns only when the exec did not happen.
fn reexec(socket: &Path, prepare: impl FnOnce()) -> ExecFailed {
    use std::os::unix::process::CommandExt;

    let link = std::fs::read_link("/proc/self/exe").ok();
    let target = exec_target(link.as_deref(), Path::is_file);
    if let Err(e) = std::fs::metadata(&target) {
        return ExecFailed {
            why: format!("could not restart whisrsd: {}: {e}", target.display()),
            prepared: false,
        };
    }
    prepare();
    let aside = socket_aside(socket);
    let moved = std::fs::rename(socket, &aside).is_ok();
    let mut args = std::env::args_os();
    let arg0 = args.next().unwrap_or_else(|| "whisrsd".into());
    let error = Command::new(&target).arg0(arg0).args(args).exec();
    if moved {
        let _ = std::fs::rename(&aside, socket);
    }
    ExecFailed {
        why: format!("could not restart whisrsd ({error}), so it stopped: start it again"),
        prepared: true,
    }
}

/// What a re-exec runs: the path `/proc/self/exe` links to, a trailing
/// ` (deleted)` cut off, when a file is there (an upgrade put the new binary
/// in place of this one), else `/proc/self/exe`, this process's own binary
/// even when deleted.
fn exec_target(link: Option<&Path>, exists: impl Fn(&Path) -> bool) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;

    const THIS: &str = "/proc/self/exe";
    let Some(link) = link else {
        return PathBuf::from(THIS);
    };
    let bytes = link.as_os_str().as_bytes();
    let path = Path::new(std::ffi::OsStr::from_bytes(
        bytes.strip_suffix(b" (deleted)").unwrap_or(bytes),
    ));
    if exists(path) {
        path.to_path_buf()
    } else {
        PathBuf::from(THIS)
    }
}

/// Start a command in a process group of its own, and leave it: it is
/// reaped on a thread, its outcome unread. Whether it started.
fn spawn_detached(program: &str, args: &[&str]) -> bool {
    use std::os::unix::process::CommandExt;

    let child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
    match child {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}

/// Whether `systemctl --no-block`, run from inside the service it restarts,
/// queued the restart: it exited 0, or the stop it queued ended it first.
/// It runs in the service's cgroup, and the stop's SIGTERM goes to every
/// process there; on a loaded machine that lands before `systemctl` has
/// exited (it dies of the signal, or exits 143). The restart is under way
/// by then. Read as a failure, it put the old profile back in the state
/// file as the daemon stopped: when that write landed first, the daemon
/// came back on the old profile and said the switch had failed.
fn queued(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    if status.success() {
        return true;
    }
    if status.signal() == Some(libc::SIGTERM) || status.code() == Some(128 + libc::SIGTERM) {
        tracing::info!("systemctl was stopped with this service: the restart is under way");
        return true;
    }
    tracing::warn!("systemctl: {status}");
    false
}

/// How long a user service command may take.
const SERVICE_TIMEOUT: Duration = Duration::from_secs(5);

/// Run `systemctl --user args`: its stdout, or why it gave none.
pub(crate) async fn systemctl(args: &[&str]) -> Result<String, String> {
    user_command("systemctl", args).await
}

async fn user_command(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| format!("{program}: {e}"))?;
    match tokio::time::timeout(SERVICE_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into()),
        Ok(Ok(out)) => {
            let detail = String::from_utf8_lossy(&out.stderr);
            Err(match detail.trim() {
                "" => format!("{program}: {}", out.status),
                message => message.to_string(),
            })
        }
        Ok(Err(e)) => Err(format!("{program}: {e}")),
        Err(_) => Err(format!(
            "{program} --user {} did not answer in {} seconds",
            args.first().copied().unwrap_or(""),
            SERVICE_TIMEOUT.as_secs()
        )),
    }
}

/// Run a command, reporting whether it exited successfully.
///
/// A missing binary is indistinguishable from a failed run here, which is what
/// callers want: both mean "this service manager cannot do the thing".
fn run_ok(program: &str, args: &[&str]) -> bool {
    run_status(program, args).is_some_and(|s| s.success())
}

/// Run a command, output dropped: how it ended, or `None` if it could not
/// run (logged).
fn run_status(program: &str, args: &[&str]) -> Option<std::process::ExitStatus> {
    Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .inspect_err(|e| tracing::debug!("cannot run {program}: {e}"))
        .ok()
}

/// Run a command and capture stdout, or `None` if it could not run.
fn capture(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// [`capture`], but `None` unless the command also exited successfully.
///
/// Used where stdout alone is not evidence: `systemctl list-unit-files` still
/// prints a header when it finds nothing, so a substring match on failed output
/// could report a unit that does not exist.
fn capture_ok(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn services_follow_the_loaded_profile() {
        use crate::config::catalog::LLAMA_CPP_URL;
        use std::cell::RefCell;
        use ServiceManager::{OpenRc, Systemd};

        let a = "a.service";
        let stop_a = "systemctl stop --no-block -- a.service";
        let stop_b = "systemctl stop --no-block -- b.service";
        let start_b = "systemctl start -- b.service";
        let rc_start = "rc-service --ifnotstarted b start";
        let rc_stop = "rc-service --ifstarted a stop";
        let empty: Config = toml::from_str("").unwrap();
        for (manager, active, base, fail, expected) in [
            (
                Systemd,
                None,
                a,
                false,
                vec!["systemctl start -- a.service", stop_b],
            ),
            (Systemd, Some("shared"), a, false, vec![start_b, stop_a]),
            (Systemd, Some("cloud"), a, false, vec![stop_a, stop_b]),
            (Systemd, Some("cloud"), a, true, vec![stop_a, stop_b]),
            (Systemd, Some("local"), a, true, vec![start_b]),
            (Systemd, Some("local"), "*.service", false, vec![]),
            (OpenRc, Some("shared"), "a", false, vec![rc_start, rc_stop]),
            (OpenRc, Some("local"), "a", true, vec![rc_start]),
            (
                OpenRc,
                Some("cloud"),
                "a",
                false,
                vec![rc_stop, "rc-service --ifstarted b stop"],
            ),
            (ServiceManager::None, Some("local"), a, false, vec![]),
        ] {
            let b = if manager == OpenRc { "b" } else { "b.service" };
            let mut config = empty.clone();
            config.profile_services = [
                ("base".into(), base.into()),
                ("local".into(), b.into()),
                ("shared".into(), b.into()),
            ]
            .into();
            let calls = RefCell::new(Vec::new());
            let result = manager
                .apply_services_with(&config, active, async |program: &str, args: &[&str]| {
                    calls
                        .borrow_mut()
                        .push(format!("{program} {}", args.join(" ")));
                    let first = calls.borrow().len() == 1;
                    if first && manager == OpenRc && active == Some("cloud") {
                        // A slow stop must let the other stop begin.
                        tokio::task::yield_now().await;
                        assert_eq!(calls.borrow().len(), 2);
                    }
                    if fail && first {
                        Err("unit failed".into())
                    } else {
                        Ok(String::new())
                    }
                })
                .await;
            let case = format!("{manager:?} {active:?} base={base} fail={fail}");
            assert_eq!(calls.into_inner(), expected, "{case}");
            assert_eq!(result.is_err(), fail || base == "*.service", "{case}");
        }

        let start = "systemctl start -- llama-server.service";
        let stop = "systemctl stop --no-block -- llama-server.service";
        let rc_start = "rc-service --ifnotstarted llama-server start";
        let rc_stop = "rc-service --ifstarted llama-server stop";
        let local = "http://localhost:8080/v1/chat/completions/";
        let ipv6 = "http://[::1]:8080/v1/chat/completions";
        let cloud = "https://api.openai.com/v1/chat/completions";
        let other = "http://127.0.0.1:11434/v1/chat/completions";
        let models = "http://localhost:8080/v1/models";
        let explicit = "p = 'llama-server.service'";
        let shared = "q = 'llama-server.service'";
        let on = "manage_llama_server = true";
        let off = "manage_llama_server = false";
        for (manager, setting, url, assignment, expected) in [
            (Systemd, "", LLAMA_CPP_URL, "", vec![]),
            (Systemd, off, local, "", vec![]),
            (Systemd, on, LLAMA_CPP_URL, "", vec![start]),
            (Systemd, on, local, "", vec![start]),
            (Systemd, on, cloud, "", vec![stop]),
            (Systemd, on, other, "", vec![stop]),
            (Systemd, on, models, "", vec![stop]),
            (Systemd, on, "", "", vec![stop]),
            (Systemd, on, local, "p = 'b.service'", vec![start_b, stop]),
            (Systemd, on, local, shared, vec![start]),
            (Systemd, on, cloud, explicit, vec![start]),
            (OpenRc, on, ipv6, "", vec![rc_start]),
            (OpenRc, on, cloud, "", vec![rc_stop]),
            (ServiceManager::None, on, local, "", vec![]),
        ] {
            let case = format!("{manager:?} {setting} {url} {assignment}");
            let base = format!("[general]\n{setting}\n[profile_services]\n{assignment}");
            let over = format!("[llm]\napi_url = '{url}'");
            // A missing profile falls back to the base with no [llm].
            let eff = profile::effective(&base, "p", (!url.is_empty()).then_some(&over))
                .unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(eff.applied(), !url.is_empty(), "{case}: {:?}", eff.error);
            let active = eff.applied().then_some("p");
            let calls = RefCell::new(Vec::new());
            manager
                .apply_services_with(&eff.config, active, async |program: &str, args: &[&str]| {
                    calls
                        .borrow_mut()
                        .push(format!("{program} {}", args.join(" ")));
                    Ok(String::new())
                })
                .await
                .unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(calls.into_inner(), expected, "{case}");
        }
    }

    #[test]
    fn detects_systemd_from_runtime_marker() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("systemd/system")).unwrap();
        assert_eq!(
            ServiceManager::detect_in(tmp.path()),
            ServiceManager::Systemd
        );
    }

    #[test]
    fn detects_openrc_from_runtime_marker() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("openrc")).unwrap();
        assert_eq!(
            ServiceManager::detect_in(tmp.path()),
            ServiceManager::OpenRc
        );
    }

    #[test]
    fn detects_none_when_no_marker_present() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(ServiceManager::detect_in(tmp.path()), ServiceManager::None);
    }

    #[test]
    fn prefers_systemd_when_both_markers_exist() {
        // Some systemd machines ship OpenRC's runtime dir via a compat
        // package; systemd is the one actually running the session.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("systemd/system")).unwrap();
        std::fs::create_dir_all(tmp.path().join("openrc")).unwrap();
        assert_eq!(
            ServiceManager::detect_in(tmp.path()),
            ServiceManager::Systemd
        );
    }

    #[test]
    fn no_manager_reports_nothing_installed_and_no_hints() {
        let none = ServiceManager::None;
        assert!(!none.service_installed());
        assert!(!none.is_active());
        assert_eq!(none.restart(), RestartOutcome::NoService);
        assert!(none.enable_hint().is_none());
        assert!(none.restart_hint().is_none());
        assert!(none.status_hint().is_none());
    }

    /// Only the whisrs unit's own cgroup, or OpenRC's service name for it,
    /// counts as running under the service: a daemon started by hand on a
    /// machine with the unit installed re-execs itself instead.
    #[test]
    fn running_service_reads_the_cgroup_and_rc_svcname() {
        let unit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/whisrs.service\n";
        assert_eq!(
            running_service(Some(unit), None),
            Some(ServiceManager::Systemd)
        );
        let v1 =
            "12:pids:/user.slice\n1:name=systemd:/user.slice/user@1000.service/whisrs.service\n";
        assert_eq!(
            running_service(Some(v1), None),
            Some(ServiceManager::Systemd)
        );
        for by_hand in [
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-foot.scope\n",
            "0::/user.slice/user-1000.slice/session-2.scope\n",
            "0::/user.slice/user@1000.service/app.slice/my-whisrs.service.d\n",
            "",
        ] {
            assert_eq!(running_service(Some(by_hand), None), None, "{by_hand}");
        }
        assert_eq!(running_service(None, None), None);
        assert_eq!(
            running_service(None, Some("whisrs")),
            Some(ServiceManager::OpenRc)
        );
        assert_eq!(running_service(None, Some("pipewire")), None);
    }

    /// A restart from inside the service is queued, never waited for: a
    /// waiting `systemctl` dies with the unit's stop and reads as a failure.
    /// `whisrs restart` keeps waiting.
    #[test]
    fn a_restart_from_inside_is_queued() {
        assert_eq!(
            ServiceManager::Systemd.queued_restart(),
            Some((
                "systemctl",
                &["--user", "restart", "--no-block", "whisrs.service"][..]
            ))
        );
        assert_eq!(
            ServiceManager::OpenRc.queued_restart(),
            Some(("rc-service", &["--user", "whisrs", "restart"][..]))
        );
        assert_eq!(ServiceManager::None.queued_restart(), None);
        assert_eq!(
            ServiceManager::None.restart_queued(),
            RestartOutcome::NoService
        );
        assert!(ServiceManager::Systemd
            .restart_hint()
            .is_some_and(|hint| !hint.contains("--no-block")));
    }

    /// A queued restart's `systemctl` that the unit's own stop ended is a
    /// restart, not a failure; any other end of it fails.
    #[test]
    fn a_systemctl_the_stop_ended_queued_the_restart() {
        use std::os::unix::process::ExitStatusExt;
        // A wait status: an exit code in the second byte, a signal in the first.
        let exited = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let killed = std::process::ExitStatus::from_raw;
        assert!(queued(exited(0)));
        assert!(queued(killed(libc::SIGTERM)));
        assert!(queued(exited(128 + libc::SIGTERM)));
        assert!(!queued(exited(1)));
        assert!(!queued(exited(5)));
        assert!(!queued(killed(libc::SIGKILL)));
        assert!(!queued(killed(libc::SIGINT)));
    }

    /// A detached command starts and is not waited for.
    #[test]
    fn a_detached_command_is_not_waited_for() {
        let started = std::time::Instant::now();
        assert!(spawn_detached("sleep", &["5"]));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(!spawn_detached("/nonexistent/whisrs-no-such-program", &[]));
    }

    /// A re-exec runs the binary at the daemon's path when one is there (an
    /// upgrade replaced the deleted one), else this process's own.
    #[test]
    fn a_reexec_runs_the_binary_at_the_path() {
        let installed = |p: &Path| p == Path::new("/usr/bin/whisrsd");
        assert_eq!(
            exec_target(Some(Path::new("/usr/bin/whisrsd (deleted)")), installed),
            Path::new("/usr/bin/whisrsd")
        );
        assert_eq!(
            exec_target(Some(Path::new("/usr/bin/whisrsd")), installed),
            Path::new("/usr/bin/whisrsd")
        );
        let gone = |_: &Path| false;
        assert_eq!(
            exec_target(Some(Path::new("/usr/bin/whisrsd (deleted)")), gone),
            Path::new("/proc/self/exe")
        );
        assert_eq!(exec_target(None, installed), Path::new("/proc/self/exe"));
    }

    #[test]
    fn the_socket_waits_beside_itself() {
        assert_eq!(
            socket_aside(Path::new("/run/user/1000/whisrs.sock")),
            Path::new("/run/user/1000/whisrs.sock.restart")
        );
    }

    #[test]
    fn hints_name_the_right_tool_for_each_manager() {
        for (mgr, tool) in [
            (ServiceManager::Systemd, "systemctl"),
            (ServiceManager::OpenRc, "rc-service"),
        ] {
            assert!(mgr.restart_hint().unwrap().contains(tool));
            assert!(mgr.status_hint().unwrap().contains(tool));
        }
        // Enabling under OpenRC goes through rc-update, not rc-service.
        assert!(ServiceManager::OpenRc
            .enable_hint()
            .unwrap()
            .contains("rc-update"));
        assert!(ServiceManager::Systemd
            .enable_hint()
            .unwrap()
            .contains("systemctl"));
    }
}
