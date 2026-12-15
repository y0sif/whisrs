//! [`LocalTranscribeBackend`]: dictation and recordings on a transcribe-cpp
//! model, run by the `whisrs-engine` worker ([`Engine`]).
//!
//! - Streaming dictation cuts the audio into phrases at pauses, as local
//!   whisper does ([`PhraseSplitter`], the close profile), and runs each
//!   phrase once, live, typing its text as it comes. A phrase that starts
//!   at a forced cut is lowercased: it continues a sentence. A run that fails
//!   is logged and the stream goes on; an engine that is down (missing,
//!   crashed, no model) ends the stream with the error, so the daemon
//!   reports it.
//! - A batch call is one run when it fits ([`fits_one_run`]), else windows
//!   of phrases of at most 28 s, joined into one text.
//! - A recording chunk is cut into phrases with the open profile, grouped
//!   into windows ([`decode_windows`]), and each window run in the
//!   background queue asking for the model's finest timestamps; its words
//!   are placed on the chunk and cut into sentences ([`place_on_timeline`]).
//!   A model without timestamps runs each phrase alone instead, one line per
//!   phrase.
//! - Every run is padded to at least a second of audio.
//! - A run asks for `[general] language` by its primary subtag, lowercased
//!   (`pt-BR` is `pt`; [`transcribe_language`]): the engine compares codes
//!   exactly. `auto` asks for none.
//! - A stream readies the engine as it starts ([`Engine::warm`]): the model
//!   loads while the user speaks, and a worker that died since the last
//!   job is replaced then, not at the first phrase.
//! - `[general] vocabulary` goes to a model that takes vocabulary, the
//!   prompt only to one that takes a context prompt
//!   ([`Capabilities::context_prompt`]); [`sends_prompt`] answers from the
//!   same test.
//! - A run stopped at its length limit or in a repetition loop keeps the
//!   text decoded so far, with a warning.
//!
//! [`sends_prompt`]: TranscriptionBackend::sends_prompt

use std::path::PathBuf;

use async_trait::async_trait;
use audio_silence_gate::VadConfig;
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::engine::{Engine, EngineError, Priority};
use super::protocol::{self, Capabilities, Device, FailKind, Run, Timestamps};
use crate::audio::AudioChunk;
use crate::config::catalog::transcribe_language;
use crate::config::types::{TranscribeDevice, TranscribeModelFile};
use crate::transcription::phrase_split::{
    batch_windows, capped_phrases, decapitalize_first, decode_windows, i16_to_f32,
    join_window_texts, DecodeWindow, Phrase, PhraseSplitter, MAX_DECODE_WINDOW_SECS,
};
use crate::transcription::verbose_json::split_sentences;
use crate::transcription::{
    decode_wav_samples, samples_to_ms, Segment, StreamText, Transcript, TranscriptionBackend,
    TranscriptionConfig, Word, LOCAL_CHUNK_SECS, RECORDING_PHRASE_SILENCE_MAX_MS,
};

const SAMPLE_RATE: usize = 16_000;

/// The shortest audio a run gets: shorter is padded with silence.
const MIN_RUN_SAMPLES: usize = SAMPLE_RATE;

/// The `local-transcribe` backend.
pub struct LocalTranscribeBackend {
    /// `None` when `[local-transcribe] model` is unset and no catalog model
    /// takes `[general] language`.
    engine: Option<Engine>,
    /// The pause that ends a dictation phrase.
    phrase_silence_ms: u64,
}

impl LocalTranscribeBackend {
    /// The backend for the model file `model` on `device`, run by the
    /// engine at `program` (`None`: found when it starts,
    /// [`super::locate_engine`]). Starts nothing: see [`Self::warm`].
    pub fn new(
        model: Option<TranscribeModelFile>,
        device: TranscribeDevice,
        program: Option<PathBuf>,
    ) -> Self {
        let device = match device {
            TranscribeDevice::Auto => Device::Auto,
            TranscribeDevice::Cpu => Device::Cpu,
            TranscribeDevice::Gpu => Device::Gpu,
        };
        Self {
            engine: model.map(|file| Engine::new(program, file.path, device)),
            phrase_silence_ms: crate::default_phrase_silence_ms(),
        }
    }

    /// Start the engine and load the model in the background, so the first
    /// dictation does not wait for it.
    pub fn warm(&self) {
        if let Some(engine) = &self.engine {
            engine.warm();
        }
    }

    /// The engine handle, for a check of the worker itself.
    pub fn engine(&self) -> Option<&Engine> {
        self.engine.as_ref()
    }

    fn engine_for(&self, config: &TranscriptionConfig) -> anyhow::Result<&Engine> {
        self.engine.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "no local-transcribe model for language {:?}: set [local-transcribe] model to a \
                 catalog model or the full path of a .gguf file, or use local-whisper",
                config.language
            )
        })
    }

    /// Run one phrase of a stream and send its text.
    async fn stream_phrase(
        &self,
        engine: &Engine,
        phrase: Phrase,
        config: &TranscriptionConfig,
        text_tx: &mpsc::Sender<String>,
    ) -> anyhow::Result<()> {
        debug!(
            "local-transcribe: phrase of {:.2}s",
            phrase.samples.len() as f64 / SAMPLE_RATE as f64
        );
        let result = async {
            let caps = engine.capabilities(Priority::Live).await?;
            let run = run_for(config, &caps, Timestamps::None);
            salvage(
                engine
                    .transcribe(Priority::Live, run_samples(&phrase.samples), run)
                    .await,
            )
        }
        .await;
        match result {
            Ok(transcript) => {
                let text = transcript.text.trim();
                if !text.is_empty() {
                    let text = if phrase.continuation {
                        decapitalize_first(text)
                    } else {
                        text.to_string()
                    };
                    debug!("phrase produced: {text:?}");
                    text_tx.send(text).await.ok();
                }
                Ok(())
            }
            Err(e) if e.is_engine_down() => Err(e.into()),
            Err(e) => {
                warn!("local-transcribe phrase failed: {e}");
                Ok(())
            }
        }
    }
}

/// Whether a batch call of `samples` samples goes to the engine as one run:
/// its PCM fits one frame, and the model takes long audio in one run or the
/// audio is no longer than its cap and one decode window (28 s). Otherwise
/// it is cut into windows.
fn fits_one_run(samples: usize, caps: &Capabilities) -> bool {
    let fits_frame = samples.saturating_mul(4) <= protocol::MAX_PCM_FRAME;
    let window_ms = (MAX_DECODE_WINDOW_SECS * 1000) as u64;
    fits_frame
        && (caps.long_form || samples_to_ms(samples as u64) <= caps.max_audio_ms.min(window_ms))
}

/// The run a request asks for, with `timestamps`: the language as
/// [`transcribe_language`] reads it (none for `auto` or unset), the
/// vocabulary to a model that takes it, the prompt to one that takes a
/// context prompt.
fn run_for(config: &TranscriptionConfig, caps: &Capabilities, timestamps: Timestamps) -> Run {
    let vocabulary = if caps.vocabulary {
        config
            .keyterms
            .iter()
            .map(|term| term.trim())
            .filter(|term| !term.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    Run {
        language: transcribe_language(&config.language),
        timestamps,
        vocabulary,
        prompt: prompt_sent(config, caps).map(str::to_string),
        whisper: None,
    }
}

/// The prompt a run carries: the request's, to a model that takes a
/// context prompt.
fn prompt_sent<'a>(config: &'a TranscriptionConfig, caps: &Capabilities) -> Option<&'a str> {
    if !caps.context_prompt {
        return None;
    }
    config
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
}

/// `samples` as a run takes them: f32, at least [`MIN_RUN_SAMPLES`] long.
fn run_samples(samples: &[i16]) -> Vec<f32> {
    let mut out = i16_to_f32(samples);
    if out.len() < MIN_RUN_SAMPLES {
        out.resize(MIN_RUN_SAMPLES, 0.0);
    }
    out
}

/// A run's transcript, or the part decoded before a length or repetition
/// stop, with a warning.
fn salvage(
    result: Result<protocol::Transcript, EngineError>,
) -> Result<protocol::Transcript, EngineError> {
    match result {
        Err(EngineError::Failed {
            kind: kind @ (FailKind::Truncated | FailKind::Repetition),
            message,
            partial: Some(partial),
        }) => {
            warn!("local-transcribe kept the text before a {kind:?} stop: {message}");
            Ok(*partial)
        }
        other => other,
    }
}

/// One run's transcript placed on the chunk, for the stretch of it `unit`
/// covers: its words (or, from a model that times segments only, its
/// segments; from one that times nothing, its text over the whole unit),
/// moved by the unit's start and clamped into it (the run's audio may have
/// been padded). Words become one segment, cut into sentences by
/// [`split_sentences`]. In a unit that starts at a forced cut the first
/// text is lowercased, since it continues a sentence.
fn place_on_timeline(transcript: protocol::Transcript, unit: &DecodeWindow) -> Vec<Segment> {
    let text = transcript.text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    let start = samples_to_ms(unit.range.start as u64);
    let len = samples_to_ms(unit.range.len() as u64);
    let span = |from: u64, to: u64| {
        let from = start + from.min(len);
        (from, (start + to.min(len)).max(from))
    };
    let lead = |text: &str, first: bool| {
        if first && unit.continuation {
            decapitalize_first(text)
        } else {
            text.to_string()
        }
    };
    if !transcript.words.is_empty() {
        let words: Vec<Word> = transcript
            .words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let (start_ms, end_ms) = span(w.start_ms, w.end_ms);
                Word {
                    start_ms,
                    end_ms,
                    text: lead(&w.text, i == 0),
                    speaker: None,
                }
            })
            .collect();
        return split_sentences(Segment {
            start_ms: words[0].start_ms,
            end_ms: words[words.len() - 1].end_ms,
            text: lead(text, true),
            speaker: None,
            words: Some(words),
        });
    }
    if !transcript.segments.is_empty() {
        return transcript
            .segments
            .iter()
            .filter(|s| !s.text.trim().is_empty())
            .enumerate()
            .map(|(i, s)| {
                let (start_ms, end_ms) = span(s.start_ms, s.end_ms);
                Segment {
                    start_ms,
                    end_ms,
                    text: lead(s.text.trim(), i == 0),
                    speaker: None,
                    words: None,
                }
            })
            .collect();
    }
    vec![Segment {
        start_ms: start,
        end_ms: start + len,
        text: lead(text, true),
        speaker: None,
        words: None,
    }]
}

#[async_trait]
impl TranscriptionBackend for LocalTranscribeBackend {
    async fn transcribe(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<String> {
        let engine = self.engine_for(config)?;
        let samples = decode_wav_samples(audio)?;
        if samples.is_empty() {
            return Ok(String::new());
        }
        let caps = engine.capabilities(Priority::Live).await?;
        if fits_one_run(samples.len(), &caps) {
            let run = run_for(config, &caps, Timestamps::None);
            let transcript = salvage(
                engine
                    .transcribe(Priority::Live, run_samples(&samples), run)
                    .await,
            )?;
            return Ok(transcript.text.trim().to_string());
        }
        let phrase_silence_ms = self.phrase_silence_ms;
        let windows = crate::audio::block_off_runtime(|| {
            batch_windows(&samples, phrase_silence_ms, config.vad)
        });
        let mut texts = Vec::with_capacity(windows.len());
        for window in &windows {
            let run = run_for(config, &caps, Timestamps::None);
            let buf = run_samples(&samples[window.range.clone()]);
            texts.push(salvage(engine.transcribe(Priority::Live, buf, run).await)?.text);
        }
        Ok(join_window_texts(
            &windows,
            texts,
            prompt_sent(config, &caps),
        ))
    }

    async fn transcribe_stream(
        &self,
        mut audio_rx: mpsc::Receiver<AudioChunk>,
        text_tx: mpsc::Sender<String>,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        let engine = self.engine_for(config)?;
        // Ready the engine while the user speaks: nothing to do when its
        // worker runs with the model loaded.
        engine.warm();
        // The close profile: one user near the mic, so a TV under them is
        // not typed.
        let mut splitter = PhraseSplitter::new(
            SAMPLE_RATE,
            VadConfig::close(config.vad),
            self.phrase_silence_ms,
        );
        while let Some(chunk) = audio_rx.recv().await {
            for phrase in splitter.feed(&chunk) {
                self.stream_phrase(engine, phrase, config, &text_tx).await?;
            }
        }
        if let Some(phrase) = splitter.flush() {
            self.stream_phrase(engine, phrase, config, &text_tx).await?;
        }
        Ok(())
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    // `run_for` puts the prompt in the run only for a model whose loaded
    // capabilities take a context prompt. Before the model loads nothing
    // has been sent, and no catalog model takes one.
    fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
        self.engine
            .as_ref()
            .and_then(Engine::loaded_caps)
            .is_some_and(|caps| caps.context_prompt)
    }

    // One trimmed phrase per send.
    fn stream_text(&self) -> StreamText {
        StreamText::Phrases
    }

    async fn transcribe_segments(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<Transcript> {
        let engine = self.engine_for(config)?;
        let samples = decode_wav_samples(audio)?;
        let caps = engine.capabilities(Priority::Background).await?;
        // Minutes of audio per chunk: run the detector off the async worker.
        let phrases = crate::audio::block_off_runtime(|| {
            capped_phrases(
                &samples,
                RECORDING_PHRASE_SILENCE_MAX_MS,
                Some(SAMPLE_RATE),
                config.open_vad(),
            )
        });
        let units: Vec<DecodeWindow> = if caps.timestamps == Timestamps::None {
            phrases
                .iter()
                .map(|p| DecodeWindow {
                    range: p.start_sample as usize..p.start_sample as usize + p.samples.len(),
                    continuation: p.continuation,
                    phrases: 1,
                })
                .collect()
        } else {
            decode_windows(&samples, &phrases, SAMPLE_RATE)
        };
        debug!(
            "local-transcribe: {} phrase(s) in {} run(s) for a {:.1}s recording chunk",
            phrases.len(),
            units.len(),
            samples.len() as f64 / SAMPLE_RATE as f64
        );
        drop(phrases);

        let mut segments = Vec::new();
        let mut last_error = None;
        let mut failures = 0usize;
        for unit in &units {
            let run = run_for(config, &caps, caps.timestamps);
            let buf = run_samples(&samples[unit.range.clone()]);
            match salvage(engine.transcribe(Priority::Background, buf, run).await) {
                Ok(transcript) => segments.extend(place_on_timeline(transcript, unit)),
                Err(e) => {
                    warn!(
                        "local-transcribe recording window at {} ms failed: {e}",
                        samples_to_ms(unit.range.start as u64)
                    );
                    failures += 1;
                    last_error = Some(e);
                }
            }
        }
        if failures > 0 && failures == units.len() {
            if let Some(e) = last_error {
                return Err(anyhow::Error::new(e)
                    .context("whisrs-engine failed to transcribe every window of the chunk"));
            }
        }
        Ok(Transcript { segments })
    }

    fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
        Some(LOCAL_CHUNK_SECS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::local_transcribe::protocol::{Seg, TimedWord};

    fn word(start_ms: u64, end_ms: u64, text: &str) -> TimedWord {
        TimedWord {
            start_ms,
            end_ms,
            text: text.to_string(),
        }
    }

    fn line(start_ms: u64, end_ms: u64, text: &str) -> (u64, u64, String) {
        (start_ms, end_ms, text.to_string())
    }

    /// A run's words, segments or bare text land on the chunk: moved by the
    /// unit's start, clamped into it, words cut into sentences, and the
    /// first text of a forced-cut unit lowercased.
    #[test]
    fn a_runs_text_lands_on_the_chunk_timeline() {
        // A 10 s unit starting 20 s into the chunk.
        let unit = |continuation: bool| DecodeWindow {
            range: 20 * SAMPLE_RATE..30 * SAMPLE_RATE,
            continuation,
            phrases: 2,
        };
        let words = vec![
            word(280, 800, "Well,"),
            word(1020, 1360, "let's"),
            word(1360, 1900, "go."),
            word(2100, 2500, "Then"),
            word(2500, 3000, "stop."),
            // Runs into the padding past the unit.
            word(9_800, 12_000, "Bye."),
        ];
        let transcript =
            |text: &str, words: Vec<TimedWord>, segments: Vec<Seg>| protocol::Transcript {
                text: text.to_string(),
                language: None,
                segments,
                words,
            };
        let seg = |start_ms, end_ms, text: &str| Seg {
            start_ms,
            end_ms,
            text: text.to_string(),
            avg_logprob: None,
        };
        // (row, transcript, continuation, the lines placed)
        let rows = vec![
            (
                "words, cut into sentences",
                transcript("Well, let's go. Then stop. Bye.", words.clone(), vec![]),
                false,
                vec![
                    line(20_280, 21_900, "Well, let's go."),
                    line(22_100, 23_000, "Then stop."),
                    line(29_800, 30_000, "Bye."),
                ],
            ),
            (
                "words after a forced cut",
                transcript("Well, let's go. Then stop. Bye.", words, vec![]),
                true,
                vec![
                    line(20_280, 21_900, "well, let's go."),
                    line(22_100, 23_000, "Then stop."),
                    line(29_800, 30_000, "Bye."),
                ],
            ),
            (
                "segments only, blank ones dropped",
                transcript(
                    "Open it. Save it.",
                    vec![],
                    vec![
                        seg(0, 1_500, " Open it."),
                        seg(1_500, 1_600, " "),
                        seg(2_000, 14_000, "Save it."),
                    ],
                ),
                true,
                vec![
                    line(20_000, 21_500, "open it."),
                    line(22_000, 30_000, "Save it."),
                ],
            ),
            (
                "no timing: the text over the whole unit",
                transcript(" Yes. ", vec![], vec![]),
                false,
                vec![line(20_000, 30_000, "Yes.")],
            ),
            (
                "nothing said",
                transcript("  ", vec![], vec![seg(0, 900, "")]),
                false,
                vec![],
            ),
        ];
        for (row, transcript, continuation, want) in rows {
            let placed: Vec<(u64, u64, String)> =
                place_on_timeline(transcript, &unit(continuation))
                    .into_iter()
                    .map(|s| (s.start_ms, s.end_ms, s.text))
                    .collect();
            assert_eq!(placed, want, "{row}");
        }
    }

    /// A run carries what the model takes: the language's primary subtag
    /// unless it is auto or unset, the vocabulary to a model that takes it,
    /// the prompt to one that takes a context prompt. What comes back keeps
    /// the text decoded before a length or repetition stop, and fails on
    /// anything else.
    #[test]
    fn a_run_carries_what_the_model_takes_and_keeps_a_stopped_decode() {
        let config = |language: &str| TranscriptionConfig {
            language: language.to_string(),
            model: String::new(),
            prompt: Some(" Earlier text. ".to_string()),
            keyterms: ["whisrs", "  ", " Hyprland "].map(String::from).into(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload: None,
        };
        // (row, language, the model takes vocabulary, a context prompt; the
        // run's language)
        let rows = [
            ("a language", "de", false, false, Some("de")),
            ("a region tag", "pt-BR", false, false, Some("pt")),
            ("a tag in any case", "PT_br", false, false, Some("pt")),
            ("auto", "AUTO", true, false, None),
            ("unset", " ", false, true, None),
            ("both taken", "en", true, true, Some("en")),
        ];
        for (row, language, vocabulary, context_prompt, want_language) in rows {
            let caps = Capabilities {
                vocabulary,
                context_prompt,
                ..Capabilities::default()
            };
            let run = run_for(&config(language), &caps, Timestamps::Word);
            assert_eq!(run.language.as_deref(), want_language, "{row}");
            let terms: &[&str] = if vocabulary {
                &["whisrs", "Hyprland"]
            } else {
                &[]
            };
            assert_eq!(run.vocabulary, terms, "{row}");
            let prompt = context_prompt.then_some("Earlier text.");
            assert_eq!(run.prompt.as_deref(), prompt, "{row}");
            assert_eq!(run.timestamps, Timestamps::Word, "{row}");
        }

        // (row, how the run failed, whether text was decoded, whether it
        // is kept)
        let rows = [
            ("truncated", FailKind::Truncated, true, true),
            ("repetition", FailKind::Repetition, true, true),
            ("nothing decoded", FailKind::Truncated, false, false),
            ("another failure", FailKind::Backend, true, false),
        ];
        for (row, kind, decoded, kept) in rows {
            let partial = decoded.then(|| {
                Box::new(protocol::Transcript {
                    text: "so far".to_string(),
                    ..protocol::Transcript::default()
                })
            });
            let salvaged = salvage(Err(EngineError::Failed {
                kind,
                message: "stopped".to_string(),
                partial,
            }));
            let text = salvaged.ok().map(|t| t.text);
            assert_eq!(text.as_deref(), kept.then_some("so far"), "{row}");
        }
    }
}
