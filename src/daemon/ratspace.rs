//! A Ratspace terminal and the GUI apps it hosts share a pane. Only one has
//! keyboard focus. Pin that destination to its session for this dictation.
//! Delivery runs on the keyboard's blocking worker. Each request there uses
//! the daemon runtime for one deadline covering connect, write and reply.

use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Deserialize)]
struct Session {
    pid: i32,
    socket: PathBuf,
    wayland_display: PathBuf,
    attached: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct App {
    id: String,
    app_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Target {
    session: Session,
    pane: String,
    app: Option<App>,
}

pub(crate) fn is_ratspace() -> bool {
    env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
        desktop
            .split(':')
            .any(|d| d.eq_ignore_ascii_case("ratspace"))
    }) || env::var("WAYLAND_DISPLAY")
        .is_ok_and(|display| display.split('/').any(|part| part.starts_with("ratspace.")))
}

/// A user service may have no RATSPACE_SOCKET, or inherit a pane ID that
/// has long since lost focus. Resolve the desktop by display instead.
pub(crate) async fn capture() -> Result<Option<Target>> {
    if !is_ratspace() {
        return Ok(None);
    }
    let display = env::var_os("WAYLAND_DISPLAY").context("missing Ratspace display")?;
    let output = timeout(
        DEADLINE,
        tokio::process::Command::new("ratspace")
            .args(["session", "list", "--json"])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Ratspace session lookup timed out")?
    .context("could not run ratspace session list")?;
    ensure!(output.status.success(), "Ratspace session lookup failed");
    let session = select_session(&output.stdout, Path::new(&display))?;
    let snapshot = session.request("workspace.snapshot", json!({})).await?;
    Ok(Some(session.focused_target(&snapshot)?))
}

fn select_session(bytes: &[u8], display: &Path) -> Result<Session> {
    let sessions = serde_json::from_slice::<Vec<Session>>(bytes)?;
    let mut matches = sessions
        .into_iter()
        .filter(|s| s.attached && s.wayland_display == display);
    let session = matches
        .next()
        .context("no attached Ratspace session on this display")?;
    ensure!(matches.next().is_none(), "ambiguous Ratspace display");
    ensure!(
        !display.as_os_str().is_empty() && session.socket.is_absolute() && session.pid > 0,
        "invalid Ratspace session"
    );
    Ok(session)
}

impl Session {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut request = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params
        }))?;
        request.push(b'\n');
        ensure!(request.len() <= 65536, "Ratspace request exceeds 64 KiB");
        timeout(DEADLINE, async {
            let mut stream = UnixStream::connect(&self.socket).await?;
            // A restarted desktop can reuse the same pane and app numbers.
            ensure!(
                stream.peer_cred()?.pid() == Some(self.pid),
                "Ratspace session changed"
            );
            stream.write_all(&request).await?;
            let mut line = Vec::new();
            BufReader::new(stream.take(4 * 1024 * 1024))
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(line.ends_with(b"\n"), "incomplete Ratspace reply");
            let mut reply: Value = serde_json::from_slice(&line)?;
            // Never surface a compositor error that could echo dictated text.
            ensure!(
                reply["jsonrpc"] == "2.0"
                    && reply["id"] == 1
                    && reply.get("error").is_none()
                    && reply["result"].is_object(),
                "Ratspace rejected {method}"
            );
            Ok(reply["result"].take())
        })
        .await
        .context("Ratspace request timed out")?
    }

    fn focused_target(self, snapshot: &Value) -> Result<Target> {
        ensure!(
            snapshot["output"]["attached"] == true,
            "Ratspace desktop detached"
        );
        let panes = snapshot["panes"]
            .as_array()
            .context("missing Ratspace panes")?;
        let apps = snapshot["apps"]
            .as_array()
            .context("missing Ratspace apps")?;
        // An active pane can be the shell behind the focused app.
        let mut panes = panes.iter().filter(|p| p["focused"] == true);
        let mut apps = apps.iter().filter(|a| a["focused"] == true);
        let (pane, app) = match (panes.next(), apps.next()) {
            (Some(p), None) if local_terminal(p) => (&p["id"], None),
            (None, Some(a)) => {
                let app: App = serde_json::from_value(a.clone())?;
                ensure!(numbered_id(&app.id, "app-"), "invalid Ratspace app");
                (&a["pane"], Some(app))
            }
            _ => anyhow::bail!("no unique local Ratspace keyboard target"),
        };
        ensure!(
            panes.next().is_none() && apps.next().is_none(),
            "ambiguous Ratspace keyboard focus"
        );
        let pane = pane
            .as_str()
            .filter(|id| numbered_id(id, "pane-"))
            .context("invalid Ratspace pane")?;
        Ok(Target {
            session: self,
            pane: pane.to_owned(),
            app,
        })
    }
}

fn local_terminal(pane: &Value) -> bool {
    pane["open"] == true
        && pane.get("component") == Some(&Value::Null)
        && pane.get("remote").is_none()
}

fn numbered_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|n| n.parse::<u64>().is_ok())
}

impl Target {
    pub(crate) fn is_pane(&self) -> bool {
        self.app.is_none()
    }

    pub(crate) fn app_id(&self) -> Option<&str> {
        self.app.as_ref()?.app_id.as_deref()
    }

    // A detached desktop can remember focus. Check the attachment and the
    // destination together, restricting the response to the original pane.
    fn snapshot(&self) -> Result<Value> {
        let snapshot = Handle::current().block_on(
            self.session
                .request("workspace.snapshot", json!({"id": self.pane})),
        )?;
        ensure!(
            snapshot["output"]["attached"] == true,
            "Ratspace desktop detached"
        );
        Ok(snapshot)
    }

    pub(crate) fn verify_pane(&self) -> Result<()> {
        // The original shell need not have focus. The visible flag on
        // pane.send additionally rejects a shell covered by a GUI app.
        let workspace = self.snapshot()?;
        ensure!(
            workspace["panes"].as_array().is_some_and(|panes| {
                matches!(panes.as_slice(), [p] if p["id"] == self.pane && local_terminal(p))
            }),
            "Ratspace terminal unavailable"
        );
        Ok(())
    }

    pub(crate) fn send(&self, text: &str, paste: bool) -> Result<()> {
        ensure!(
            self.is_pane() && !text.chars().any(char::is_control),
            "invalid Ratspace terminal input"
        );
        let result = Handle::current().block_on(self.session.request(
            "pane.send",
            json!({
                "id": self.pane, "visible": true, "text": text, "paste": paste
            }),
        ))?;
        ensure!(
            result["id"] == self.pane && result["sent"] == true,
            "Ratspace terminal input rejected"
        );
        Ok(())
    }

    pub(crate) fn focus_app(&self) -> Result<()> {
        let app = self.app.as_ref().context("no Ratspace app")?;
        let result =
            Handle::current().block_on(self.session.request("app.focus", json!({"id": app.id})))?;
        ensure!(
            result["focused"] == true,
            "Ratspace could not focus the app"
        );
        self.verify_app()
    }

    pub(crate) fn verify_app(&self) -> Result<()> {
        let app = self.app.as_ref().context("no Ratspace app")?;
        let snapshot = self.snapshot()?;
        let apps = snapshot["apps"]
            .as_array()
            .context("missing Ratspace apps")?;
        let mut focused = apps.iter().filter(|a| a["focused"] == true);
        let current = focused.next().context("no focused Ratspace app")?;
        ensure!(
            focused.next().is_none() && current["id"] == app.id && current["pane"] == self.pane,
            "Ratspace app lost focus"
        );
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn test_pane(socket: &Path) -> Target {
    Target {
        session: Session {
            pid: std::process::id() as i32,
            socket: socket.to_owned(),
            wayland_display: "wayland-1".into(),
            attached: true,
        },
        pane: "pane-1".into(),
        app: None,
    }
}

#[cfg(test)]
pub(crate) fn test_app(socket: &Path) -> Target {
    Target {
        app: Some(App {
            id: "app-2".into(),
            app_id: Some("firefox".into()),
        }),
        ..test_pane(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_attached_session_can_match_the_daemon_display() {
        let session =
            json!({"pid":42, "socket":"/session", "wayland_display":"wayland-1", "attached":true});
        let mut detached = session.clone();
        detached["attached"] = json!(false);
        for (row, sessions, display, accepted) in [
            ("one match", json!([session, detached]), "wayland-1", true),
            ("other desktop", json!([session]), "wayland-2", false),
            ("detached", json!([detached]), "wayland-1", false),
            ("ambiguous", json!([session, session]), "wayland-1", false),
        ] {
            let result = select_session(sessions.to_string().as_bytes(), Path::new(display));
            assert_eq!(result.is_ok(), accepted, "{row}: {result:?}");
        }
    }

    #[test]
    fn captures_keyboard_focus_even_when_an_app_owns_the_active_pane() {
        let session = test_pane(Path::new("/session")).session;
        let pane = json!({"id":"pane-5","active":true,"open":true,"component":null,"focused":true});
        let app = json!({"id":"app-7","pane":"pane-5","app_id":"firefox","focused":true});
        let mut behind = pane.clone();
        behind["focused"] = json!(false);
        for (row, panes, apps, expected) in [
            ("terminal", json!([pane]), json!([]), Some(("pane-5", None))),
            (
                "browser",
                json!([behind]),
                json!([app]),
                Some(("pane-5", Some("app-7"))),
            ),
            ("active only", json!([behind]), json!([]), None),
            ("ambiguous", json!([pane]), json!([app]), None),
            (
                "closed",
                json!([{"id":"pane-5","focused":true,"open":false,"component":null}]),
                json!([]),
                None,
            ),
            (
                "component",
                json!([{"id":"pane-5","focused":true,"open":true,"component":"git"}]),
                json!([]),
                None,
            ),
        ] {
            let snapshot = json!({"output":{"attached":true},"panes":panes,"apps":apps});
            let result = session.clone().focused_target(&snapshot).ok();
            assert_eq!(
                result
                    .as_ref()
                    .map(|t| (t.pane.as_str(), t.app.as_ref().map(|a| a.id.as_str()))),
                expected,
                "{row}"
            );
        }
    }
}
