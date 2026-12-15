//! `local-transcribe`: transcribe-cpp models (Parakeet, Cohere Transcribe)
//! on this machine, run by the `whisrs-engine` worker.
//!
//! The models run in a process of their own because whisrsd links
//! whisper-rs for `local-whisper`, and transcribe-cpp bundles a second
//! static ggml: two copies in one process collide. The engine is a binary of
//! this package that never uses this lib; the two share only [`protocol`],
//! one file compiled into both.
//!
//! - [`engine::Engine`] supervises one worker and queues its jobs;
//!   [`LocalTranscribeBackend`] is the [`TranscriptionBackend`] on top of
//!   it. Both are in the builds with the `local-transcribe` feature; without
//!   it the backend is a stub that says so.
//! - [`protocol`], [`locate_engine`] and [`probe_engine`] are in every
//!   build: they need nothing but std and serde, and `whisrs setup` checks
//!   an engine with them.
//!
//! [`TranscriptionBackend`]: super::TranscriptionBackend

use std::path::{Path, PathBuf};

#[cfg(feature = "local-transcribe")]
mod backend;
#[cfg(feature = "local-transcribe")]
pub mod engine;
pub mod protocol;
mod worker;

#[cfg(feature = "local-transcribe")]
pub use backend::LocalTranscribeBackend;
#[cfg(not(feature = "local-transcribe"))]
pub use stub::LocalTranscribeBackend;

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

/// What to tell someone whose [`locate_engine`] came back empty.
pub fn engine_not_found() -> String {
    "whisrs-engine was not found beside this program or on PATH. It comes with whisrs: \
     reinstall from a release, or with `cargo install --locked whisrs`, so that it sits \
     beside whisrsd"
        .to_string()
}

/// A file someone may execute.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// What an engine said in its hello.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineHello {
    /// The binary that said it.
    pub path: PathBuf,
    /// Always [`protocol::PROTOCOL_VERSION`]: another is refused.
    pub protocol: u32,
    /// The engine's own version.
    pub engine: String,
    /// The transcribe-cpp version it was built with.
    pub transcribe_cpp: String,
    /// The GPUs it can run a model on; empty for a CPU-only build.
    pub gpu: Vec<String>,
}

/// Start the engine at `path`, read its hello, check that it speaks this
/// build's protocol, and stop it. The error is the message to show: it
/// would not start, said no hello, or speaks another protocol ("whisrs-engine
/// at {path} speaks protocol {n}, this whisrsd needs {m}: reinstall so both
/// come from one build"). Blocks until the engine is gone; no model is
/// loaded.
pub fn probe_engine(path: &Path) -> Result<EngineHello, String> {
    let worker = worker::Worker::spawn(path)?;
    let hello = worker.hello.clone();
    worker.close();
    Ok(hello)
}

/// The backend in a build without the `local-transcribe` feature.
#[cfg(not(feature = "local-transcribe"))]
mod stub {
    use std::path::PathBuf;

    use crate::config::types::{TranscribeDevice, TranscribeModelFile};
    use crate::transcription::{
        StreamText, Transcript, TranscriptionBackend, TranscriptionConfig, LOCAL_CHUNK_SECS,
    };

    const NOT_BUILT: &str = "this whisrs was built without the local-transcribe feature; \
                             rebuild with: cargo build --features local-transcribe";

    /// Stands in for the real backend: every call fails with [`NOT_BUILT`].
    pub struct LocalTranscribeBackend;

    impl LocalTranscribeBackend {
        pub fn new(
            _model: Option<TranscribeModelFile>,
            _device: TranscribeDevice,
            _program: Option<PathBuf>,
        ) -> Self {
            Self
        }

        pub fn warm(&self) {}
    }

    #[async_trait::async_trait]
    impl TranscriptionBackend for LocalTranscribeBackend {
        async fn transcribe(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<String> {
            anyhow::bail!(NOT_BUILT)
        }

        // Nothing is ever sent, and `false` is the safe direction: a stale
        // `true` lets the prompt-echo filter discard real speech.
        fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
            false
        }

        fn stream_text(&self) -> StreamText {
            StreamText::Phrases
        }

        async fn transcribe_segments(
            &self,
            _audio: &[u8],
            _config: &TranscriptionConfig,
        ) -> anyhow::Result<Transcript> {
            anyhow::bail!(NOT_BUILT)
        }

        // Matches the real backend so chunking does not depend on the build.
        fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
            Some(LOCAL_CHUNK_SECS)
        }
    }
}
