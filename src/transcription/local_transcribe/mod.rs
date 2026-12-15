//! `local-transcribe`: transcribe-cpp models (Parakeet, Cohere Transcribe)
//! on this machine, run by the `whisrs-engine` worker.
//!
//! The models run in a process of their own because whisrsd links
//! whisper-rs for `local-whisper`, and transcribe-cpp bundles a second
//! static ggml: two copies in one process collide. The engine is a binary of
//! this package that never uses this lib; the two share only [`protocol`],
//! one file compiled into both.
//!
//! [`protocol`] and [`locate_engine`] are in every build, the
//! `local-transcribe` feature or not: they need nothing but std and serde,
//! and `whisrs setup` checks an engine with them.

use std::path::{Path, PathBuf};

pub mod protocol;

/// The engine binary's file name.
pub const ENGINE_BINARY: &str = "whisrs-engine";

/// The `whisrs-engine` to run: the one beside the running executable, so a
/// whisrsd runs the engine of its own build, else the first on `PATH`.
/// `None` when neither has one.
pub fn locate_engine() -> Option<PathBuf> {
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH").unwrap_or_default();
    beside
        .into_iter()
        .chain(std::env::split_paths(&path))
        .map(|dir| dir.join(ENGINE_BINARY))
        .find(|candidate| is_executable(candidate))
}

/// A file someone may execute.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
