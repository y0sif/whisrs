//! The wire between whisrsd and its `whisrs-engine` worker.
//!
//! Compiled twice: as a module of the whisrs lib, and into the engine binary
//! through `#[path = "../transcription/local_transcribe/protocol.rs"]`. So
//! it uses std, serde and serde_json only, never `crate::` items: the engine
//! must not link the lib, which links whisper-rs, and two static ggml copies
//! cannot share a process.
//!
//! # Framing
//!
//! whisrsd writes [`Request`]s to the engine's stdin and reads [`Reply`]s
//! from its stdout; the engine's stderr carries its log lines. Every frame is
//! a 4-byte big-endian length, then that many bytes, as on the daemon's
//! socket (`src/ipc.rs`).
//!
//! - A JSON frame holds one message, at most [`MAX_JSON_FRAME`] bytes.
//! - Each [`Request::Transcribe`] frame is followed by one PCM frame: its
//!   `samples` as f32 little-endian, 16 kHz mono, at most [`MAX_PCM_FRAME`]
//!   bytes (600 s is 38.4 MB).
//!
//! A frame whose length is over its cap is refused before its body is read,
//! so the stream is out of step after that error: the reader ends the
//! connection. A body that is read but does not parse leaves the stream at
//! the next frame.
//!
//! # Version
//!
//! The engine sends [`Reply::Hello`] first, unprompted. whisrsd reads that
//! frame with [`read_json_value`] and checks [`protocol_of`] against
//! [`PROTOCOL_VERSION`] before it parses anything else, so an engine from
//! another build is refused with a clear message instead of a parse error.
//! The `protocol` field of the first frame is frozen forever: its name, its
//! type and its place in `Hello`. Any other change to a message bumps
//! [`PROTOCOL_VERSION`].

use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The protocol this build speaks. Bumped by any change to a message.
pub const PROTOCOL_VERSION: u32 = 1;

/// The largest JSON frame either side reads or writes, in bytes.
pub const MAX_JSON_FRAME: usize = 1024 * 1024;

/// The largest PCM frame either side reads or writes, in bytes.
pub const MAX_PCM_FRAME: usize = 64 * 1024 * 1024;

/// What whisrsd asks the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Load the model at `model`, replacing the one loaded. Answered by
    /// [`Reply::Loaded`] or [`Reply::Failed`] with no `id`.
    Load {
        model: PathBuf,
        device: Device,
        /// CPU threads for the run.
        threads: u32,
    },
    /// Transcribe the PCM frame that follows: `samples` samples. Answered
    /// by [`Reply::Done`] or [`Reply::Failed`] with the same `id`.
    Transcribe { id: u64, samples: u32, run: Run },
    /// Exit. Closing the engine's stdin does the same.
    Shutdown,
}

/// Where the model runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Device {
    /// The GPU when the engine has one, else the CPU.
    #[default]
    Auto,
    Cpu,
    Gpu,
}

/// How one [`Request::Transcribe`] runs. Every field has a default, so a
/// sender may leave any out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    /// A language code; `None` detects it.
    pub language: Option<String>,
    pub timestamps: Timestamps,
    /// Terms to bias toward, for a model whose [`Capabilities::vocabulary`]
    /// is true.
    pub vocabulary: Vec<String>,
    /// Text that came before, for a model whose
    /// [`Capabilities::context_prompt`] is true.
    pub prompt: Option<String>,
    /// Whisper's decode settings; `None` for every other model.
    pub whisper: Option<WhisperRun>,
}

/// Decode settings only a Whisper model reads. Empty while no Whisper model
/// runs on the engine; a field added later is optional, so the message
/// keeps its shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhisperRun {}

/// Which timestamps a run asks for, or a model gives.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Timestamps {
    #[default]
    None,
    Segment,
    Word,
}

/// What the engine tells whisrsd.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Reply {
    /// The first frame, sent unprompted. `protocol` is frozen: see the
    /// module doc.
    Hello {
        protocol: u32,
        /// The engine's own version.
        engine: String,
        /// The transcribe-cpp version it was built with.
        transcribe_cpp: String,
        /// The GPU devices it can run on; empty for a CPU-only build.
        gpu: Vec<String>,
    },
    /// The model loaded, on `device` (the one picked, not `auto`).
    Loaded { caps: Capabilities, device: String },
    /// A transcription finished.
    Done { id: u64, transcript: Transcript },
    /// A request failed: `id` names the transcription, `None` a load or a
    /// request that could not be read. `partial` is the text decoded before
    /// a [`FailKind::Truncated`] or [`FailKind::Repetition`] stop.
    Failed {
        id: Option<u64>,
        kind: FailKind,
        message: String,
        partial: Option<Transcript>,
    },
}

/// What the loaded model can do.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    /// The model's architecture, as transcribe-cpp names it.
    pub arch: String,
    /// The language codes it transcribes.
    pub languages: Vec<String>,
    /// The finest timestamps it gives.
    pub timestamps: Timestamps,
    /// Takes [`Run::vocabulary`].
    pub vocabulary: bool,
    /// Takes [`Run::prompt`].
    pub context_prompt: bool,
    /// Takes Whisper's initial prompt.
    pub initial_prompt: bool,
    /// Transcribes audio past `max_audio_ms` in one run.
    pub long_form: bool,
    /// Detects the language when [`Run::language`] is `None`.
    pub language_detect: bool,
    /// The longest audio one run takes, in milliseconds; `u64::MAX` for a
    /// model with no cap.
    pub max_audio_ms: u64,
}

/// The text of one run, with its timing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    /// The language it was in, when the model says.
    pub language: Option<String>,
    /// Filled when the run asked for [`Timestamps::Segment`] or finer.
    pub segments: Vec<Seg>,
    /// Filled when the run asked for [`Timestamps::Word`]: whole words,
    /// also from a model that times tokens.
    pub words: Vec<TimedWord>,
}

/// A stretch of the transcript, timed from the start of the run's audio.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Seg {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    /// The mean log probability of its tokens, when the model gives one.
    pub avg_logprob: Option<f32>,
}

/// One word, timed from the start of the run's audio.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedWord {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Why a request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    /// No file at the model path.
    ModelNotFound,
    /// The file is there but did not load.
    ModelLoad,
    /// A transcription came before a model loaded.
    NotLoaded,
    OutOfMemory,
    /// The compute backend (CPU or GPU) failed.
    Backend,
    /// The model cannot do what the run asks.
    Unsupported,
    /// Longer than the model's `max_audio_ms`.
    InputTooLong,
    InputTooShort,
    /// The decode stopped at its length limit; `partial` has the text.
    Truncated,
    /// The decode stopped in a repetition loop; `partial` has the text.
    Repetition,
    /// The request did not parse, or its PCM frame did not match it.
    BadRequest,
    Other,
}

/// Write `msg` as one JSON frame and flush.
pub fn write_json<T: Serialize>(writer: &mut impl Write, msg: &T) -> io::Result<()> {
    write_body(writer, &encode_json(msg)?)
}

/// `msg` as the body of one JSON frame, for [`write_body`]. Refused, before
/// anything is written, when it does not serialize or is past
/// [`MAX_JSON_FRAME`].
pub fn encode_json<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let body = serde_json::to_vec(msg)?;
    within_cap(&body, MAX_JSON_FRAME)?;
    Ok(body)
}

/// Read one JSON frame as `T`.
pub fn read_json<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let body = read_frame(reader, MAX_JSON_FRAME)?;
    Ok(serde_json::from_slice(&body)?)
}

/// Read one JSON frame without a type: the engine's first frame, read
/// before its [`protocol_of`] is known to be this build's.
pub fn read_json_value(reader: &mut impl Read) -> io::Result<serde_json::Value> {
    read_json(reader)
}

/// The `protocol` field of a frame read by [`read_json_value`], for its
/// check against [`PROTOCOL_VERSION`]. `None` when the frame has none (it
/// is not a hello).
pub fn protocol_of(frame: &serde_json::Value) -> Option<u64> {
    frame.get("protocol")?.as_u64()
}

/// Write `samples` as one PCM frame and flush.
pub fn write_pcm(writer: &mut impl Write, samples: &[f32]) -> io::Result<()> {
    let body: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    within_cap(&body, MAX_PCM_FRAME)?;
    write_body(writer, &body)
}

/// Read one PCM frame. Whether it holds the `samples` its
/// [`Request::Transcribe`] announced is the caller's check: the frame is
/// read whole either way, so the stream stays in step.
pub fn read_pcm(reader: &mut impl Read) -> io::Result<Vec<f32>> {
    let body = read_frame(reader, MAX_PCM_FRAME)?;
    let (samples, rest) = body.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "a PCM frame of {} bytes is not whole f32 samples",
                body.len()
            ),
        ));
    }
    Ok(samples.iter().copied().map(f32::from_le_bytes).collect())
}

/// Refuse a frame body past `max`.
fn within_cap(body: &[u8], max: usize) -> io::Result<()> {
    if body.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("frame too large: {} bytes, the cap is {max}", body.len()),
        ));
    }
    Ok(())
}

/// Write the length of `body` (one [`encode_json`] gave), then `body`, then
/// flush.
pub fn write_body(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

/// Read one frame's body, refusing a length over `max` before reading it.
fn read_frame(reader: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    reader.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame too large: {len} bytes, the cap is {max}"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(body)
}
