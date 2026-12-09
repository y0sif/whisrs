//! Hyprland window tracking via `hyprctl` commands.

use std::process::Command;

use anyhow::Context;
use serde::Deserialize;
use tracing::debug;

use super::WindowTracker;

/// Window tracker for the Hyprland compositor.
///
/// Uses `hyprctl activewindow -j` to query and `hyprctl dispatch` to restore
/// focus.
pub struct HyprlandTracker;

impl Default for HyprlandTracker {
    fn default() -> Self {
        Self
    }
}

impl HyprlandTracker {
    pub fn new() -> Self {
        Self
    }
}

/// Parsed JSON output from `hyprctl activewindow -j`.
#[derive(Debug, Deserialize)]
struct HyprctlActiveWindow {
    /// Window address (hex string like "0x5678abcd").
    address: String,
    /// Window class (e.g. "Alacritty", "firefox").
    #[serde(default)]
    class: String,
}

impl WindowTracker for HyprlandTracker {
    fn get_focused_window(&self) -> anyhow::Result<String> {
        let output = Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .output()
            .context("failed to run hyprctl — is Hyprland running?")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("hyprctl activewindow failed: {stderr}");
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed: HyprctlActiveWindow =
            serde_json::from_str(&stdout).context("failed to parse hyprctl activewindow JSON")?;

        debug!("hyprland focused window: {}", parsed.address);
        Ok(parsed.address)
    }

    fn get_focused_window_class(&self) -> Option<String> {
        let output = Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .output()
            .ok()?;

        if !output.status.success() {
            debug!("hyprland focused window class: hyprctl activewindow failed");
            return None;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed: HyprctlActiveWindow = match serde_json::from_str(&stdout) {
            Ok(parsed) => parsed,
            Err(err) => {
                debug!("hyprland focused window class: failed to parse hyprctl JSON: {err}");
                return None;
            }
        };

        if parsed.class.is_empty() {
            debug!("hyprland focused window class: empty (no class reported)");
            None
        } else {
            debug!("hyprland focused window class: {}", parsed.class);
            Some(parsed.class)
        }
    }

    fn focus_window(&self, id: &str) -> anyhow::Result<()> {
        focus_with(id, |arg| {
            let output = Command::new("hyprctl")
                .args(["dispatch", arg])
                .output()
                .context("failed to run hyprctl dispatch")?;
            // hyprctl prints its reply, errors included, on stdout. The exit
            // code says nothing about a dispatcher that ran and failed.
            let reply = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if reply.is_empty() {
                return Ok(format!("no reply ({})", output.status));
            }
            Ok(reply)
        })
    }
}

/// Focus the window at address `id`, sending each dispatch argument through
/// `dispatch` (which runs `hyprctl dispatch <arg>` and returns its stdout).
///
/// The hyprlang form (`focuswindow address:<ADDR>`) goes first: Hyprland
/// before 0.55 knows no other, and 0.55 and 0.56 take it with a
/// `hyprland.conf`. Under a Lua config (0.55 on, the only kind from 0.57)
/// `hyprctl dispatch` evaluates its argument as Lua, so the hyprlang form is a
/// syntax error and the Lua form (`hl.dsp.focus`) goes next.
fn focus_with(
    id: &str,
    mut dispatch: impl FnMut(&str) -> anyhow::Result<String>,
) -> anyhow::Result<()> {
    // The Lua form puts the address inside a string Hyprland executes.
    if !is_window_address(id) {
        anyhow::bail!("not a Hyprland window address: {id:?}");
    }
    debug!("focusing hyprland window: address:{id}");

    let reply = dispatch(&format!("focuswindow address:{id}"))?;
    if reply == "ok" {
        return Ok(());
    }
    if !reply.starts_with("error:") {
        anyhow::bail!("hyprctl dispatch focuswindow failed: {reply}");
    }

    debug!("hyprctl rejected focuswindow ({reply}); retrying with the Lua dispatcher");
    let reply = dispatch(&format!(r#"hl.dsp.focus({{ window = "address:{id}" }})"#))?;
    if reply != "ok" {
        anyhow::bail!("hyprctl dispatch hl.dsp.focus failed: {reply}");
    }
    Ok(())
}

/// Whether `id` has the form of a Hyprland window address: `0x` and hex digits.
fn is_window_address(id: &str) -> bool {
    id.strip_prefix("0x")
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LUA_SYNTAX_ERROR: &str = r#"error: 3 [string "return hl.dispatch(focuswindow address:0x..."]:1: ')' expected near 'address'"#;

    /// Run `focus_with` against canned `hyprctl dispatch` replies, returning
    /// the result and every argument dispatched.
    fn focus_against(id: &str, replies: &[&str]) -> (anyhow::Result<()>, Vec<String>) {
        let mut sent = Vec::new();
        let result = focus_with(id, |arg| {
            sent.push(arg.to_string());
            let reply = replies.get(sent.len() - 1);
            Ok(reply.map_or("unexpected dispatch", |r| *r).to_string())
        });
        (result, sent)
    }

    #[test]
    fn focus_tries_hyprlang_then_lua_dispatch() {
        let hyprlang = "focuswindow address:0x55d0c0ffee";
        let lua = r#"hl.dsp.focus({ window = "address:0x55d0c0ffee" })"#;
        // (replies, expected arguments sent, expected error text or None)
        let cases: &[(&[&str], &[&str], Option<&str>)] = &[
            // hyprland.conf, or Hyprland before 0.55
            (&["ok"], &[hyprlang], None),
            // Lua config
            (&[LUA_SYNTAX_ERROR, "ok"], &[hyprlang, lua], None),
            // Lua config, window closed: hyprctl exits 0 with a warning
            (
                &[
                    LUA_SYNTAX_ERROR,
                    "warning: =[C]:-1: hl.focus: window not found",
                ],
                &[hyprlang, lua],
                Some("hl.dsp.focus failed: warning: =[C]:-1: hl.focus: window not found"),
            ),
            // hyprlang dispatcher error: no Lua retry
            (
                &["No such window found"],
                &[hyprlang],
                Some("focuswindow failed: No such window found"),
            ),
        ];

        for (replies, expected_sent, expected_err) in cases {
            let (result, sent) = focus_against("0x55d0c0ffee", replies);
            assert_eq!(sent, *expected_sent, "replies {replies:?}");
            match (result, expected_err) {
                (Ok(()), None) => {}
                (Err(e), Some(text)) => {
                    assert!(e.to_string().contains(text), "{e} should contain {text:?}")
                }
                (result, _) => panic!("replies {replies:?}: unexpected {result:?}"),
            }
        }
    }

    #[test]
    fn focus_refuses_ids_that_are_not_window_addresses() {
        for id in [
            "",
            "0x",
            "55d0c0ffee",
            "0x55d0g",
            "0x1\" }) hl.exec_cmd(\"x\") --",
            "0x1 ",
            "noop",
        ] {
            let (result, sent) = focus_against(id, &[]);
            assert!(result.is_err(), "{id:?} should be refused");
            assert!(sent.is_empty(), "{id:?} reached hyprctl: {sent:?}");
        }
    }
}
