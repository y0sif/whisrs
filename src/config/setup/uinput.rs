//! Access to `/dev/uinput`, which the uinput typing backend writes keys to,
//! and how to grant it through system configuration or sudo.
//!
//! The TUI runs the returned commands in the plain terminal,
//! where sudo can ask for a password. None of them restarts systemd-udevd.

use std::io::ErrorKind;
use std::path::Path;

/// What opening `/dev/uinput` for writing found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Uinput {
    Ok,
    /// Permission denied. See [`declarative_fix`] or [`fix_commands`].
    Denied,
    /// Anything else (no such device, the module not loaded), and why.
    Other(String),
}

/// Whether `/dev/uinput` can be opened for writing.
pub fn check() -> Uinput {
    check_at(Path::new("/dev/uinput"))
}

/// [`check`] on `path`.
pub fn check_at(path: &Path) -> Uinput {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => Uinput::Ok,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Uinput::Denied,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Uinput::Other(format!("missing {}", path.display()))
        }
        Err(e) => Uinput::Other(format!("cannot open {}: {e}", path.display())),
    }
}

/// NixOS owns device rules and group membership through its configuration.
pub fn is_nixos() -> bool {
    is_nixos_at(Path::new("/etc/NIXOS"))
}

/// Probe a supplied marker so tests do not depend on the host distribution.
pub fn is_nixos_at(marker: &Path) -> bool {
    marker.exists()
}

/// Declarative repair shown for both missing and inaccessible devices on NixOS.
pub const NIXOS_FIX: &str = "On NixOS, set hardware.uinput.enable = true; \
    and users.users.<name>.extraGroups = [ \"uinput\" ]; (use your login for <name>). \
    Run sudo nixos-rebuild switch, then log out and back in.";

/// Guix System manages udev rules and user groups together.
pub const GUIX_FIX: &str = "On Guix, use udev-rules-service. Add \"uinput\" to \
    supplementary-groups. Run sudo guix system reconfigure FILE, then log out and back in. \
    https://github.com/y0sif/whisrs/blob/main/docs/troubleshooting.md";

/// Instructions for systems that manage udev rules declaratively.
pub fn declarative_fix() -> Option<&'static str> {
    declarative_fix_at(is_nixos(), Path::new("/etc/os-release"))
}

fn declarative_fix_at(nixos: bool, os_release: &Path) -> Option<&'static str> {
    if nixos {
        return Some(NIXOS_FIX);
    }
    // Guix can also be installed as a package manager on other distributions.
    std::fs::read_to_string(os_release)
        .ok()?
        .lines()
        .any(|line| matches!(line.trim(), "ID=guix" | "ID=\"guix\"" | "ID='guix'"))
        .then_some(GUIX_FIX)
}

/// The udev rule written when `contrib/70-whisrs.rules` is not on disk
/// (`cargo install`): its two rules, without the comments.
pub const UDEV_RULE: &str = "KERNEL==\"uinput\", SUBSYSTEM==\"misc\", MODE=\"0660\", GROUP=\"input\", TAG+=\"uaccess\", OPTIONS+=\"static_node=uinput\"\nKERNEL==\"uinput\", SUBSYSTEM==\"misc\", TEST==\"/usr/bin/setfacl\", RUN+=\"/usr/bin/setfacl -m g:input:rw /dev/$name\"";

/// The commands that grant `user` access to `/dev/uinput`, each a program
/// and its arguments: install the udev rule (`rule` is the shipped file, or
/// `None` to write [`UDEV_RULE`]), reload the rules and apply them, then add
/// `user` to the input group, which takes effect at the next login.
/// Installing the rule creates `/etc/udev/rules.d`, which some distributions
/// do not ship. Returns no commands when [`declarative_fix`] applies.
pub fn fix_commands(rule: Option<&Path>, user: &str) -> Vec<Vec<String>> {
    fix_commands_for_platform(rule, user, declarative_fix().is_some())
}

fn fix_commands_for_platform(
    rule: Option<&Path>,
    user: &str,
    declarative: bool,
) -> Vec<Vec<String>> {
    if declarative {
        return Vec::new();
    }
    let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let install = match rule {
        Some(src) => vec![
            "sudo".to_string(),
            "install".to_string(),
            "-Dm644".to_string(),
            src.to_string_lossy().into_owned(),
            "/etc/udev/rules.d/70-whisrs.rules".to_string(),
        ],
        None => vec![
            "sudo".to_string(),
            "bash".to_string(),
            "-c".to_string(),
            format!(
                "mkdir -p /etc/udev/rules.d && echo '{UDEV_RULE}' > /etc/udev/rules.d/70-whisrs.rules"
            ),
        ],
    };
    vec![
        install,
        words(&["sudo", "udevadm", "control", "--reload-rules"]),
        words(&["sudo", "udevadm", "trigger"]),
        words(&["sudo", "usermod", "-aG", "input", user]),
    ]
}

/// The same fix, for someone who runs it by hand.
pub const MANUAL_FIX: &[&str] = &[
    "sudo install -Dm644 contrib/70-whisrs.rules /etc/udev/rules.d/70-whisrs.rules",
    "sudo udevadm control --reload-rules",
    "sudo udevadm trigger",
    "sudo usermod -aG input $USER",
];

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn declarative_systems_skip_the_sudo_repair() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("NIXOS");
        let release = dir.path().join("os-release");
        assert!(!is_nixos_at(&marker));
        assert!(declarative_fix_at(false, &release).is_none());
        for (os, expected) in [
            ("NAME=\"Guix System\"\nID=guix\n", Some(GUIX_FIX)),
            ("ID=\"guix\"", Some(GUIX_FIX)),
            ("ID='guix'", Some(GUIX_FIX)),
            ("ID=arch\nID_LIKE=guix\n# ID=guix", None),
            ("ID=guix-example", None),
        ] {
            std::fs::write(&release, os).unwrap();
            assert_eq!(declarative_fix_at(false, &release), expected, "{os}");
        }
        std::fs::write(&marker, "").unwrap();
        assert_eq!(
            declarative_fix_at(is_nixos_at(&marker), &release),
            Some(NIXOS_FIX)
        );
        assert!(fix_commands_for_platform(None, "ada", true).is_empty());
        assert!(fix_commands_for_platform(Some(Path::new("rule")), "ada", true).is_empty());
    }

    #[test]
    fn a_writable_file_is_ok_and_a_read_only_one_denied() {
        let dir = tempfile::tempdir().unwrap();
        let open = dir.path().join("open");
        std::fs::write(&open, "").unwrap();
        assert_eq!(check_at(&open), Uinput::Ok);
        let shut = dir.path().join("shut");
        std::fs::write(&shut, "").unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o400)).unwrap();
        // Root opens anything: only check where the mode bits count.
        if std::fs::OpenOptions::new().write(true).open(&shut).is_err() {
            assert_eq!(check_at(&shut), Uinput::Denied);
        }
        match check_at(&dir.path().join("missing")) {
            Uinput::Other(why) => assert!(why.contains("missing"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    /// The shipped rule is installed; without it the inline one is written.
    /// Both create `/etc/udev/rules.d` first. Nothing restarts systemd-udevd.
    #[test]
    fn the_fix_installs_the_rule_and_joins_the_group() {
        let shipped = fix_commands_for_platform(
            Some(Path::new("/src/contrib/70-whisrs.rules")),
            "ada",
            false,
        );
        assert_eq!(
            shipped[0],
            [
                "sudo",
                "install",
                "-Dm644",
                "/src/contrib/70-whisrs.rules",
                "/etc/udev/rules.d/70-whisrs.rules"
            ]
        );
        assert_eq!(shipped[3], ["sudo", "usermod", "-aG", "input", "ada"]);
        let inline = fix_commands_for_platform(None, "ada", false);
        assert!(inline[0][3].starts_with("mkdir -p /etc/udev/rules.d && "));
        assert!(inline[0][3].contains("static_node=uinput"));
        assert!(inline[0][3].ends_with("> /etc/udev/rules.d/70-whisrs.rules"));
        for command in shipped.iter().chain(&inline) {
            let line = command.join(" ");
            assert!(!line.contains("systemd-udevd"), "{line}");
            assert!(!line.contains("restart"), "{line}");
        }
    }

    /// The inline rule is the shipped one, comments off.
    #[test]
    fn the_inline_rule_matches_the_shipped_file() {
        let src = crate::config::setup::find_contrib_file("70-whisrs.rules")
            .expect("contrib/70-whisrs.rules is on disk");
        let shipped = std::fs::read_to_string(src).unwrap();
        let rules: Vec<&str> = shipped
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .collect();
        assert_eq!(rules.join("\n"), UDEV_RULE);
    }
}
