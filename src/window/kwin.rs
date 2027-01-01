//! KWin 6 on Wayland. Run a short script for each lookup or restore. A
//! cached activation event can be stale when we choose the paste keys or
//! decide whether a line break would submit a shell command.
//!
//! Each request gets a fresh session bus connection. The script sends only
//! the active window's ID and class directly to that unique bus name. Pin
//! the other end to KWin's unique owner for the whole request, including
//! the callback and cleanup.

use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Context, Result};
use futures_util::TryStreamExt;
use tokio::time::{timeout, timeout_at, Instant};
use zbus::{fdo::DBusProxy, Connection, MatchRule, MessageStream, Proxy};

use super::WindowTracker;

const BUDGET: Duration = Duration::from_millis(250);
const SCRIPTING: &str = "org.kde.kwin.Scripting";
const PATH: &str = "/org/whisrs/Window";
const INTERFACE: &str = "org.whisrs.Window";

pub(super) fn is_kde_wayland(desktop: &str, session: &str, wayland_display: bool) -> bool {
    (session == "wayland" || (session.is_empty() && wayland_display))
        && desktop
            .split(':')
            .any(|part| part.eq_ignore_ascii_case("KDE"))
}

pub(super) struct KWinTracker;

struct Window {
    id: String,
    class: String,
}

impl WindowTracker for KWinTracker {
    fn get_focused_window(&self) -> Result<String> {
        Ok(request(None)?.id)
    }

    fn focus_window(&self, id: &str) -> Result<()> {
        ensure!(is_window_id(id), "invalid KWin window ID");
        ensure!(request(Some(id))?.id == id, "KWin did not restore focus");
        Ok(())
    }

    fn get_focused_window_class(&self) -> Option<String> {
        request(None)
            .inspect_err(|e| tracing::debug!("KWin focused window class unavailable: {e:#}"))
            .ok()
            .map(|window| window.class)
            .filter(|class| !class.is_empty())
    }
}

// The braced QUuid is the only caller-supplied value embedded in the script.
fn is_window_id(id: &str) -> bool {
    id.len() == 38
        && id.bytes().enumerate().all(|(i, b)| match i {
            0 => b == b'{',
            37 => b == b'}',
            9 | 14 | 19 | 24 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

// The synchronous trait is called both inside and outside Tokio. Drive the
// deadline on its own thread so a blocked caller cannot stop its timer.
fn request(target: Option<&str>) -> Result<Window> {
    let deadline = Instant::now() + BUDGET;
    crate::audio::block_off_runtime(|| {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?
                        .block_on(query(target, deadline))
                })?
                .join()
                .map_err(|_| anyhow::anyhow!("KWin request thread panicked"))?
        })
    })
}

async fn query(target: Option<&str>, deadline: Instant) -> Result<Window> {
    // KWin allocates script object paths from the current script count.
    static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = timeout_at(deadline, GATE.lock()).await?;
    let scripting = timeout_at(deadline, async {
        let bus = Connection::session().await?;
        let dbus = DBusProxy::new(&bus).await?;
        let owner = dbus.get_name_owner("org.kde.KWin".try_into()?).await?;
        Ok::<_, anyhow::Error>(Proxy::new(&bus, owner, "/Scripting", SCRIPTING).await?)
    })
    .await??;

    let bus = scripting.connection();
    let dir = dirs::runtime_dir().context("XDG_RUNTIME_DIR is unset")?;
    let mut script = tempfile::Builder::new()
        .prefix("whisrs-")
        .suffix(".js")
        .tempfile_in(dir)?;
    let destination = bus.unique_name().context("missing session bus name")?;
    let target = target.unwrap_or_default();
    // A timed-out run may still reach KWin. Expire the focus change there too.
    let expires = (SystemTime::now().duration_since(UNIX_EPOCH)?
        + deadline.saturating_duration_since(Instant::now()))
    .as_millis();
    write!(
        script,
        r#"
const target = "{target}";
if (target && Date.now() < {expires}) {{
    const win = workspace.windowList().find(w => String(w.internalId) === target);
    if (win && win !== workspace.activeWindow) workspace.activeWindow = win;
}}
const active = workspace.activeWindow;
callDBus("{destination}", "{PATH}", "{INTERFACE}", "Report",
         active ? String(active.internalId) : "", active ? String(active.resourceClass) : "");
"#
    )?;
    let path = script.path().to_str().context("invalid KWin script path")?;
    let args = (path, path);
    let load = scripting.call::<_, _, i32>("loadScript", &args);
    let result = match timeout_at(deadline, load).await {
        Ok(reply) => {
            let id = reply?;
            ensure!(id >= 0, "KWin rejected the script");
            timeout_at(deadline, run(bus, scripting.destination().as_str(), id)).await
        }
        Err(e) => Err(e),
    };
    // Use the unique plugin name even if loadScript never returned its ID.
    let unload = scripting.call::<_, _, bool>("unloadScript", &path);
    if !matches!(
        timeout(Duration::from_millis(50), unload).await,
        Ok(Ok(true))
    ) {
        tracing::debug!("could not unload KWin script");
    }
    result?
}

async fn run(bus: &Connection, owner: &str, id: i32) -> Result<Window> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::MethodCall)
        .sender(owner)?
        .path(PATH)?
        .interface(INTERFACE)?
        .member("Report")?
        .build();
    let mut reports = MessageStream::for_match_rule(rule, bus, None).await?;
    let path = format!("/Scripting/Script{id}");
    bus.call_method(
        Some(owner),
        path.as_str(),
        Some("org.kde.kwin.Script"),
        "run",
        &(),
    )
    .await?;
    let report = reports.try_next().await?.context("KWin disconnected")?;
    bus.reply(&report.header(), &()).await?;
    let (id, class) = report.body().deserialize::<(String, String)>()?;
    ensure!(is_window_id(&id), "KWin has no active window");
    Ok(Window { id, class })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "{cb1e92cd-60e1-428e-b13c-6d96a78beedb}";

    #[test]
    fn only_kde_wayland_uses_kwin() {
        for (desktop, session, display, expected) in [
            ("KDE", "wayland", true, true),
            ("custom:kde", "", true, true),
            ("KDE", "x11", true, false),
            ("KDE", "", false, false),
            ("notKDE", "wayland", true, false),
            ("GNOME", "wayland", true, false),
        ] {
            assert_eq!(
                is_kde_wayland(desktop, session, display),
                expected,
                "{desktop}/{session}"
            );
        }
    }

    #[test]
    fn only_braced_window_ids_can_reach_the_script() {
        assert!(is_window_id(ID));
        for bad in [
            "",
            "dbus-stub",
            &ID[1..37],
            &ID.replace('-', "0"),
            &ID.replace('9', "\""),
        ] {
            assert!(!is_window_id(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn only_the_pinned_kwin_owner_can_report_focus() -> Result<()> {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};
        use zbus::connection::Builder;

        // Keep the synthetic windows on a private bus.
        let mut daemon = match tokio::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .await?;
        let connect = || async { Builder::address(address.trim())?.build().await };
        let (client, kwin, other) = tokio::try_join!(connect(), connect(), connect())?;
        let rule = MatchRule::builder()
            .msg_type(zbus::message::Type::MethodCall)
            .build();
        let mut calls = MessageStream::for_match_rule(rule, &kwin, None).await?;
        let serve = async {
            let request = calls.try_next().await?.context("missing run call")?;
            assert_eq!(
                request.header().path().unwrap().as_str(),
                "/Scripting/Script2"
            );
            let destination = client.unique_name().unwrap().as_str();
            let fake = zbus::Message::method_call(PATH, "Report")?
                .interface(INTERFACE)?
                .destination(destination)?
                .build(&(ID, "konsole"))?;
            other.send(&fake).await?;
            // Flush this connection before KWin replies on its own.
            DBusProxy::new(&other).await?.get_id().await?;
            kwin.reply(&request.header(), &()).await?;
            kwin.call_method(
                Some(destination),
                PATH,
                Some(INTERFACE),
                "Report",
                &(ID, "kate"),
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        };
        let read = run(&client, kwin.unique_name().unwrap().as_str(), 2);
        let (window, ()) = timeout(Duration::from_secs(3), async {
            tokio::try_join!(read, serve)
        })
        .await??;
        assert_eq!((window.id.as_str(), window.class.as_str()), (ID, "kate"));
        Ok(())
    }
}
