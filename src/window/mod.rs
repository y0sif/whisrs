//! Window tracking: detect focused window and restore focus.
//!
//! Auto-detects the compositor at runtime and provides the appropriate backend.

pub mod dbus;
pub mod hyprland;
mod kwin;
pub mod niri;
pub mod sway;
pub mod umbriel;
pub mod x11;

use tracing::{info, warn};

/// Trait for tracking and restoring window focus.
pub trait WindowTracker: Send + Sync {
    /// Get the identifier of the currently focused window.
    fn get_focused_window(&self) -> anyhow::Result<String>;

    /// Focus the window with the given identifier.
    fn focus_window(&self, id: &str) -> anyhow::Result<()>;

    /// Get the window class of the currently focused window (e.g. "Alacritty", "firefox").
    /// Returns `None` if the compositor does not support this query.
    ///
    /// Required so each backend has to opt in or explicitly give up terminal
    /// detection. A default `None` would silently disable the line-break guards.
    fn get_focused_window_class(&self) -> Option<String>;
}

/// A no-op tracker that always succeeds without doing anything.
///
/// Used as a graceful fallback when compositor detection fails.
pub struct NoopTracker;

impl WindowTracker for NoopTracker {
    fn get_focused_window(&self) -> anyhow::Result<String> {
        Ok("noop".to_string())
    }

    fn focus_window(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// No compositor was detected, so there is no focused window to report.
    fn get_focused_window_class(&self) -> Option<String> {
        None
    }
}

/// Auto-detect the compositor and return the appropriate `WindowTracker`.
///
/// Detection order:
/// 1. `$HYPRLAND_INSTANCE_SIGNATURE` → Hyprland
/// 2. `$NIRI_SOCKET` → Niri
/// 3. `$SWAYSOCK` → Sway
/// 4. `$UMBRIEL_SOCKET` → Umbriel
/// 5. `$XDG_SESSION_TYPE == x11` → X11
/// 6. KDE on Wayland → KWin
/// 7. GNOME → DbusTracker
/// 8. Fallback → NoopTracker
pub fn detect_tracker() -> Box<dyn WindowTracker> {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
        info!("detected Hyprland compositor for window tracking");
        return Box::new(hyprland::HyprlandTracker::new());
    }

    if std::env::var("NIRI_SOCKET").is_ok() {
        info!("detected Niri compositor for window tracking");
        return Box::new(niri::NiriTracker::new());
    }

    if std::env::var("SWAYSOCK").is_ok() {
        info!("detected Sway compositor for window tracking");
        return Box::new(sway::SwayTracker::new());
    }

    if std::env::var_os("UMBRIEL_SOCKET").is_some_and(|path| !path.is_empty()) {
        info!("detected Umbriel compositor for window tracking");
        return Box::new(umbriel::UmbrielTracker);
    }

    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    if session == "x11" {
        info!("detected X11 session for window tracking");
        match x11::X11Tracker::new() {
            Ok(tracker) => return Box::new(tracker),
            Err(e) => {
                warn!("failed to initialize X11 tracker: {e}; falling back to noop");
            }
        }
    }

    if let Ok(desktop) = std::env::var("XDG_CURRENT_DESKTOP") {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if kwin::is_kde_wayland(&desktop, &session, wayland) {
            info!("detected KDE Wayland session for window tracking");
            return Box::new(kwin::KWinTracker);
        }
        if desktop.to_lowercase().contains("gnome") {
            info!("detected {desktop} desktop — window tracking is limited; using D-Bus stub");
            return Box::new(dbus::DbusTracker::new(&desktop));
        }
    }

    warn!("could not detect compositor — window tracking disabled (using noop)");
    Box::new(NoopTracker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_tracker_always_succeeds() {
        let tracker = NoopTracker;
        let id = tracker.get_focused_window().unwrap();
        assert_eq!(id, "noop");
        tracker.focus_window("anything").unwrap();
    }

    #[test]
    fn detect_tracker_returns_something() {
        // In a test environment, we may not have any compositor running,
        // but detect_tracker should never panic — it should return NoopTracker.
        let tracker = detect_tracker();
        // Just verify it doesn't panic on use.
        let _ = tracker.get_focused_window();
    }
}
