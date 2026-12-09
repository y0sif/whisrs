//! Umbriel window tracking through the compositor's `umbriel` CLI.

use std::process::Command;

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::debug;

use super::WindowTracker;

pub struct UmbrielTracker;

#[derive(Deserialize)]
struct FocusedWindow {
    id: String,
    app_id: Option<String>,
}

impl WindowTracker for UmbrielTracker {
    fn get_focused_window(&self) -> Result<String> {
        Ok(query_focused_window()?.id)
    }

    fn focus_window(&self, id: &str) -> Result<()> {
        run_umbriel(&["msg", "window-focus", id])?;
        Ok(())
    }

    fn get_focused_window_class(&self) -> Option<String> {
        match query_focused_window() {
            Ok(window) => window.app_id.filter(|app_id| !app_id.is_empty()),
            Err(err) => {
                debug!("Umbriel focused window class: query failed: {err:#}");
                None
            }
        }
    }
}

fn query_focused_window() -> Result<FocusedWindow> {
    let stdout = run_umbriel(&["focused-window", "--json"])?;
    parse_focused_window(&stdout)
}

fn parse_focused_window(stdout: &[u8]) -> Result<FocusedWindow> {
    // `focused` is workspace-local remembered focus. The query has already
    // selected the window, so that flag can be false even for the active one.
    let window: FocusedWindow =
        serde_json::from_slice(stdout).context("invalid Umbriel focused-window JSON")?;
    anyhow::ensure!(!window.id.is_empty(), "Umbriel returned an empty window ID");
    Ok(window)
}

fn run_umbriel(args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("umbriel")
        .args(args)
        .output()
        .with_context(|| format!("failed to run umbriel {}", args.join(" ")))?;
    anyhow::ensure!(
        output.status.success(),
        "umbriel {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim(),
    );
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_window_even_when_workspace_local_focus_is_false() {
        let window = parse_focused_window(
            br#"{"id":"2005f7a1245068c73243aaa48405dfc5","app_id":"kitty","focused":false}"#,
        )
        .unwrap();

        assert_eq!(window.id, "2005f7a1245068c73243aaa48405dfc5");
        assert_eq!(window.app_id.as_deref(), Some("kitty"));
    }

    #[test]
    fn distinguishes_missing_app_id_from_missing_window() {
        assert!(parse_focused_window(br#"{"id":"abc","app_id":null}"#)
            .unwrap()
            .app_id
            .is_none());
        assert!(parse_focused_window(br#"{"err":"no focused window"}"#).is_err());
        assert!(parse_focused_window(br#"{"id":""}"#).is_err());
    }
}
