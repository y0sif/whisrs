//! The model: loading it, running it, and the mapping between
//! transcribe-cpp's types and the protocol's.
//!
//! Timestamps: a run asks for no finer timestamps than the model gives
//! (transcribe-cpp refuses a finer request). transcribe-cpp groups a
//! token-timed model's tokens (Parakeet) into words itself, so a model with
//! token timestamps answers a word request with words, like one with word
//! timestamps (Cohere).

use std::num::NonZero;
use std::path::Path;
use std::time::Instant;

use transcribe_cpp::{
    Backend, DeviceType, Error, Feature, Model, ModelOptions, RunOptions, Session, SessionOptions,
    TimestampKind,
};

use crate::log;
use crate::protocol::{
    Capabilities, Device, FailKind, Reply, Run, Seg, TimedWord, Timestamps, Transcript,
    PROTOCOL_VERSION,
};

/// The GPU backend this build links, if any.
const GPU_BACKEND: Option<Backend> = if cfg!(feature = "vulkan") {
    Some(Backend::Vulkan)
} else if cfg!(feature = "cuda") {
    Some(Backend::Cuda)
} else if cfg!(feature = "hipblas") {
    Some(Backend::Rocm)
} else {
    None
};

/// The most CPU threads the engine picks by itself.
const MAX_AUTO_THREADS: usize = 8;

/// The first frame: versions, and the GPUs a model can load on.
pub fn hello() -> Reply {
    let gpu = transcribe_cpp::devices()
        .into_iter()
        .filter(|d| matches!(d.device_type, DeviceType::Gpu | DeviceType::Igpu))
        .map(|d| {
            if d.description.is_empty() {
                d.name
            } else {
                d.description
            }
        })
        .collect();
    Reply::Hello {
        protocol: PROTOCOL_VERSION,
        engine: env!("CARGO_PKG_VERSION").to_string(),
        transcribe_cpp: transcribe_cpp::version(),
        gpu,
    }
}

/// A loaded model, ready to run.
pub struct Loaded {
    session: Session,
    pub caps: Capabilities,
    /// The device it runs on, e.g. "cpu (Intel(R) Core(TM) Ultra 9 185H)".
    pub device: String,
}

/// Why a request failed, as the protocol says it.
pub struct Failure {
    kind: FailKind,
    message: String,
    partial: Option<Box<Transcript>>,
}

impl Failure {
    pub fn new(kind: FailKind, message: impl Into<String>) -> Failure {
        Failure {
            kind,
            message: message.into(),
            partial: None,
        }
    }

    pub fn reply(self, id: Option<u64>) -> Reply {
        Reply::Failed {
            id,
            kind: self.kind,
            message: self.message,
            partial: self.partial.map(|t| *t),
        }
    }
}

impl From<&Error> for Failure {
    fn from(e: &Error) -> Failure {
        let kind = match e {
            Error::ModelFileNotFound(_) => FailKind::ModelNotFound,
            Error::ModelLoad(_) => FailKind::ModelLoad,
            Error::OutOfMemory(_) => FailKind::OutOfMemory,
            Error::Backend(_) => FailKind::Backend,
            Error::Unsupported(_) | Error::NotImplemented(_) | Error::UnsupportedRole(_) => {
                FailKind::Unsupported
            }
            Error::InputTooLong(_) => FailKind::InputTooLong,
            Error::InputTooShort(_) => FailKind::InputTooShort,
            Error::OutputTruncated { .. } => FailKind::Truncated,
            Error::OutputRepetition { .. } => FailKind::Repetition,
            Error::InvalidArgument(_) | Error::Nul(_) => FailKind::BadRequest,
            // Aborted (the engine never aborts a run), Busy (it holds one
            // session), a library or ABI mismatch, and whatever comes later.
            _ => FailKind::Other,
        };
        Failure::new(kind, e.to_string())
    }
}

/// Load the model at `path` on `device`. `threads` 0 lets the engine pick.
pub fn load(path: &Path, device: Device, threads: u32) -> Result<Loaded, Failure> {
    if !path.exists() {
        return Err(Failure::new(
            FailKind::ModelNotFound,
            format!("no model file at {}", path.display()),
        ));
    }
    let backend = match device {
        Device::Auto => Backend::Auto,
        Device::Cpu => Backend::Cpu,
        Device::Gpu => GPU_BACKEND.ok_or_else(|| {
            Failure::new(
                FailKind::Unsupported,
                "this whisrs-engine was built without a GPU backend",
            )
        })?,
    };
    let started = Instant::now();
    let options = ModelOptions {
        backend,
        ..Default::default()
    };
    let model = Model::load_with(path, &options).map_err(|e| Failure::from(&e))?;
    let session = model
        .session_with(&SessionOptions {
            n_threads: thread_count(threads),
            ..Default::default()
        })
        .map_err(|e| Failure::from(&e))?;
    let model_caps = model.capabilities().map_err(|e| Failure::from(&e))?;
    let max_audio_ms = session
        .limits()
        .map_or(model_caps.max_audio_ms, |l| l.effective_max_audio_ms);
    let caps = Capabilities {
        arch: model.arch(),
        languages: model_caps.languages,
        timestamps: finest(model_caps.max_timestamp_kind),
        vocabulary: model.supports(Feature::Vocabulary),
        context_prompt: model.supports(Feature::ContextPrompt),
        initial_prompt: model.supports(Feature::InitialPrompt),
        long_form: model.supports(Feature::LongForm),
        language_detect: model_caps.supports_language_detect,
        // transcribe-cpp says 0 for a model with no cap.
        max_audio_ms: u64::try_from(max_audio_ms)
            .ok()
            .filter(|&ms| ms > 0)
            .unwrap_or(u64::MAX),
    };
    let device = match model.device() {
        Ok(d) => format!("{} ({})", d.kind, d.description),
        Err(_) => model.backend(),
    };
    log::info(format!(
        "loaded {} from {} on {device} in {:.2} s",
        caps.arch,
        path.display(),
        started.elapsed().as_secs_f64()
    ));
    Ok(Loaded {
        session,
        caps,
        device,
    })
}

impl Loaded {
    /// Transcribe `pcm`, 16 kHz mono.
    pub fn transcribe(&mut self, run: &Run, pcm: &[f32]) -> Result<Transcript, Failure> {
        let timestamps = coarser(run.timestamps, self.caps.timestamps);
        let mut options = RunOptions {
            language: run.language.clone(),
            timestamps: match timestamps {
                Timestamps::None => TimestampKind::None,
                Timestamps::Segment => TimestampKind::Segment,
                Timestamps::Word => TimestampKind::Word,
            },
            ..Default::default()
        };
        if !run.vocabulary.is_empty() {
            if self.caps.vocabulary {
                options.vocabulary = run.vocabulary.clone();
            } else {
                log::warn(format!(
                    "{} takes no vocabulary: {} terms dropped",
                    self.caps.arch,
                    run.vocabulary.len()
                ));
            }
        }
        if run.prompt.is_some() {
            if self.caps.context_prompt {
                options.prompt = run.prompt.clone();
            } else {
                log::warn(format!("{} takes no prompt: dropped", self.caps.arch));
            }
        }
        let started = Instant::now();
        let result = self.session.run(pcm, &options);
        log::debug(format!(
            "ran {:.1} s of audio in {:.2} s",
            pcm.len() as f64 / 16_000.0,
            started.elapsed().as_secs_f64()
        ));
        result
            .map(|t| transcript(t, timestamps))
            .map_err(|e| Failure {
                partial: e
                    .partial()
                    .map(|t| Box::new(transcript(t.clone(), timestamps))),
                ..Failure::from(&e)
            })
    }
}

/// CPU threads for a session: as asked, else half the machine's, at most
/// [`MAX_AUTO_THREADS`].
fn thread_count(asked: u32) -> i32 {
    if asked > 0 {
        return i32::try_from(asked).unwrap_or(i32::MAX);
    }
    let available = std::thread::available_parallelism().map_or(1, NonZero::get);
    (available / 2).clamp(1, MAX_AUTO_THREADS) as i32
}

/// The finest timestamps a model gives, as the protocol says them.
fn finest(kind: TimestampKind) -> Timestamps {
    match kind {
        // transcribe-cpp groups the tokens into words.
        TimestampKind::Word | TimestampKind::Token => Timestamps::Word,
        TimestampKind::Segment => Timestamps::Segment,
        TimestampKind::None | TimestampKind::Auto => Timestamps::None,
    }
}

/// The coarser of two timestamp kinds.
fn coarser(a: Timestamps, b: Timestamps) -> Timestamps {
    let rank = |t| match t {
        Timestamps::None => 0,
        Timestamps::Segment => 1,
        Timestamps::Word => 2,
    };
    if rank(a) <= rank(b) {
        a
    } else {
        b
    }
}

/// A run's result as the protocol carries it: segments when the run asked
/// for segments or words, words when it asked for words.
fn transcript(t: transcribe_cpp::Transcript, timestamps: Timestamps) -> Transcript {
    let segments = match timestamps {
        Timestamps::None => Vec::new(),
        Timestamps::Segment | Timestamps::Word => t
            .segments
            .into_iter()
            .map(|s| Seg {
                start_ms: ms(s.t0_ms),
                end_ms: ms(s.t1_ms),
                text: s.text.trim().to_string(),
                avg_logprob: None,
            })
            .collect(),
    };
    let words = match timestamps {
        Timestamps::Word => t
            .words
            .into_iter()
            .filter(|w| !w.text.trim().is_empty())
            .map(|w| TimedWord {
                start_ms: ms(w.t0_ms),
                end_ms: ms(w.t1_ms),
                text: w.text.trim().to_string(),
            })
            .collect(),
        Timestamps::None | Timestamps::Segment => Vec::new(),
    };
    Transcript {
        text: t.text.trim().to_string(),
        language: t.language,
        segments,
        words,
    }
}

fn ms(t: i64) -> u64 {
    u64::try_from(t).unwrap_or(0)
}
