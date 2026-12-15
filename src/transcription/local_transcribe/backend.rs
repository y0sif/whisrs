//! [`LocalTranscribeBackend`]: dictation and recordings on a transcribe-cpp
//! model, run by the `whisrs-engine` worker ([`Engine`]).
//!
//! - Streaming dictation cuts the audio into phrases at pauses, as local
//!   whisper does ([`PhraseSplitter`], the close profile), and runs each
//!   phrase once, live, typing its text as it comes. A phrase that starts
//!   at a forced cut is lowercased: it continues a sentence. A run that fails
//!   is logged and the stream goes on. An engine that is down (missing,
//!   crashed, no model), or a run the model refuses outright (a language or
//!   a request it does not take, which every later phrase would repeat),
//!   ends the stream with the error, so the daemon reports it
//!   ([`ends_the_stream`]).
//! - A dictation, batch call or recording chunk in a language the model
//!   does not list fails before any run, naming the catalog models that take
//!   it ([`language_refusal`]): the language can come from the toggle (`-l`)
//!   or the recording, which config validation never sees.
//! - A phrase that starts in the first 800 ms of a dictation runs only once
//!   the dictation holds speech by the rule that arms auto-stop and passes
//!   the batch path's speech gate (160 ms of it, [`DictationPhrases`]).
//!   These models have no notion of silence: they type a word ("Yeah.") for
//!   any sound, and the mic picks up the start cue from the speakers there.
//!   A later phrase runs as the splitter cuts it.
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

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use audio_silence_gate::{AutoStopDetector, Vad, VadConfig};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::engine::{Engine, EngineError, Priority};
use super::protocol::{self, Capabilities, Device, FailKind, Run, Timestamps};
use crate::audio::AudioChunk;
use crate::config::catalog::{transcribe_language, TranscribeModel};
use crate::config::types::{transcribe_language_way_out, TranscribeDevice, TranscribeModelFile};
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
    /// The catalog entry of the model, `None` for a path: its languages are
    /// known before it loads.
    entry: Option<&'static TranscribeModel>,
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
        let entry = model.as_ref().and_then(|file| file.entry);
        Self {
            engine: model.map(|file| Engine::new(program, file.path, device)),
            entry,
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

    /// The engine to run `config` on, or why it cannot: no model, or one
    /// that does not take the request's language ([`language_refusal`]).
    fn engine_for(&self, config: &TranscriptionConfig) -> anyhow::Result<&Engine> {
        let engine = self.engine.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "no local-transcribe model for language {:?}: set [local-transcribe] model to a \
                 catalog model or the full path of a .gguf file, or use local-whisper",
                config.language
            )
        })?;
        let caps = engine.loaded_caps();
        match language_refusal(self.entry, caps.as_ref(), engine.model(), &config.language) {
            Some(why) => Err(anyhow::anyhow!(why)),
            None => Ok(engine),
        }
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
            Err(e) if ends_the_stream(&e) => Err(e.into()),
            Err(e) => {
                warn!("local-transcribe phrase failed: {e}");
                Ok(())
            }
        }
    }
}

/// Why `model` cannot run a request in `language`: the model lists its
/// languages and not that one, compared by primary subtag
/// ([`transcribe_language`]; `auto` and unset ask for none). The list is the
/// catalog entry's, else the loaded model's; a path model that has not
/// loaded yet is not refused here, and the engine refuses its runs instead
/// ([`ends_the_stream`]).
fn language_refusal(
    entry: Option<&TranscribeModel>,
    caps: Option<&Capabilities>,
    model: &Path,
    language: &str,
) -> Option<String> {
    let code = transcribe_language(language)?;
    let (name, takes) = match (entry, caps) {
        (Some(entry), _) => (entry.id.to_string(), entry.lists_language(language)),
        (None, Some(caps)) if !caps.languages.is_empty() => {
            (model.display().to_string(), caps.languages.contains(&code))
        }
        _ => return None,
    };
    (!takes).then(|| {
        format!(
            "[local-transcribe] model = \"{name}\" does not take language \"{}\". {}",
            language.trim(),
            transcribe_language_way_out(language)
        )
    })
}

/// Whether a phrase that failed with `e` ends the stream: the engine is
/// down, or the model refused the run itself (a language or a request it
/// does not take, or no model loaded), which every later phrase would
/// repeat. Any other failure is that phrase's alone, and the stream goes on:
/// a phrase too short or too long for the model, a compute error, memory.
fn ends_the_stream(e: &EngineError) -> bool {
    e.is_engine_down()
        || matches!(
            e,
            EngineError::Failed {
                kind: FailKind::Unsupported | FailKind::BadRequest | FailKind::NotLoaded,
                ..
            }
        )
}

/// How far into a dictation a phrase can start and still be the start cue
/// (800 ms). The cue is a 150 ms sweep (`audio::feedback::play_start`),
/// played once the capture is open; opening the output device delays it,
/// and the mic heard it 0.18 to 0.42 s in, for 130 to 200 ms with the
/// room's echo. A phrase starts 100 to 200 ms before its sound (the
/// splitter's padding), so 800 ms takes a cue heard up to 0.9 s in, about
/// twice the latest measured, for a slower output device. Longer would drop
/// more of the short words said right after the key press.
const CUE_WINDOW_MS: u64 = 800;

/// A dictation cut into the phrases its model runs: the splitter's (the
/// close profile, one user near the mic, so a TV under them is not typed).
/// A phrase that starts in the start cue's window ([`CUE_WINDOW_MS`]) is
/// kept only once the dictation holds speech by the rule that arms
/// auto-stop and passes the batch path's speech gate: one that ends before
/// then is the cue the mic picked up, or a click. Every later phrase is
/// kept, so a short word after a pause is typed, as the batch path types
/// it. Holding an early phrase until the rule arms would type the cue as
/// soon as the words came. With `[audio] vad = "rms"` every phrase holds
/// speech by that rule, so it changes nothing.
struct DictationPhrases {
    splitter: PhraseSplitter,
    /// Never stops anything (a timeout of 0): it only says when the
    /// dictation first held speech.
    speech: AutoStopDetector,
}

impl DictationPhrases {
    fn new(vad: Vad, phrase_silence_ms: u64) -> Self {
        let close = VadConfig::close(vad);
        Self {
            splitter: PhraseSplitter::new(SAMPLE_RATE, close, phrase_silence_ms),
            speech: AutoStopDetector::with_vad(close, 0, SAMPLE_RATE as u32),
        }
    }

    /// The phrases `chunk` completes that are kept.
    fn feed(&mut self, chunk: &[i16]) -> Vec<Phrase> {
        self.speech.feed(chunk);
        let phrases = self.splitter.feed(chunk);
        phrases.into_iter().filter(|p| self.keeps(p)).collect()
    }

    /// The phrase in progress at the end of the stream, if it is kept.
    fn flush(&mut self) -> Option<Phrase> {
        self.splitter.flush().filter(|p| self.keeps(p))
    }

    fn keeps(&self, phrase: &Phrase) -> bool {
        let keep = samples_to_ms(phrase.start_sample) >= CUE_WINDOW_MS || self.speech.has_speech();
        if !keep {
            debug!(
                "local-transcribe: skipped a {:.2}s phrase in the start cue's window: no speech \
                 in the dictation yet",
                phrase.samples.len() as f64 / SAMPLE_RATE as f64
            );
        }
        keep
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
        let mut phrases = DictationPhrases::new(config.vad, self.phrase_silence_ms);
        while let Some(chunk) = audio_rx.recv().await {
            for phrase in phrases.feed(&chunk) {
                self.stream_phrase(engine, phrase, config, &text_tx).await?;
            }
        }
        if let Some(phrase) = phrases.flush() {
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

    /// `secs` of a quiet room: seeded noise at -73 dBFS RMS, one-pole
    /// low-passed so most of its energy sits low, as a room's does.
    fn room(secs: f64) -> Vec<f64> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut low = 0.0;
        let raw: Vec<f64> = (0..(secs * SAMPLE_RATE as f64) as usize)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let white = (state >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
                low = 0.9 * low + 0.1 * white;
                low
            })
            .collect();
        let rms = (raw.iter().map(|x| x * x).sum::<f64>() / raw.len() as f64).sqrt();
        let gain = 10f64.powf(-73.0 / 20.0) / rms;
        raw.iter().map(|x| x * gain).collect()
    }

    /// The start cue as `audio::feedback::play_start` plays it (an 800 to
    /// 1200 Hz sweep, 150 ms, 20 ms fades), reaching the mic at a -25 dBFS
    /// peak.
    fn start_cue() -> Vec<f64> {
        let n = SAMPLE_RATE * 15 / 100;
        let fade = SAMPLE_RATE / 50;
        let peak = 10f64.powf(-25.0 / 20.0);
        (0..n)
            .map(|i| {
                let t = i as f64 / SAMPLE_RATE as f64;
                let freq = 800.0 + 400.0 * i as f64 / n as f64;
                let envelope = (i.min(n - i) as f64 / fade as f64).min(1.0);
                peak * envelope * (2.0 * std::f64::consts::PI * freq * t).sin()
            })
            .collect()
    }

    /// `secs` of a voice: a 120 Hz pulse train through the formants of two
    /// vowels in turn, 0.2 s syllables, at a -40 dBFS RMS.
    fn voice(secs: f64) -> Vec<f64> {
        use std::f64::consts::PI;
        let rate = SAMPLE_RATE as f64;
        let vowels = [[700.0, 1220.0, 2600.0], [300.0, 2300.0, 3000.0]];
        let bandwidths = [80.0, 100.0, 150.0];
        let mut phase = 0.0;
        let mut past = [[0.0f64; 2]; 3];
        let raw: Vec<f64> = (0..(secs * rate) as usize)
            .map(|i| {
                let t = i as f64 / rate;
                phase += 120.0 / rate;
                let mut y = if phase >= 1.0 {
                    phase -= 1.0;
                    1.0
                } else {
                    0.0
                };
                for ((past, f), bandwidth) in past
                    .iter_mut()
                    .zip(vowels[(t / 0.2) as usize % 2])
                    .zip(bandwidths)
                {
                    let r: f64 = (-PI * bandwidth / rate).exp();
                    let v = y + 2.0 * r * (2.0 * PI * f / rate).cos() * past[0] - r * r * past[1];
                    *past = [v, past[0]];
                    y = v;
                }
                y
            })
            .collect();
        let rms = (raw.iter().map(|x| x * x).sum::<f64>() / raw.len() as f64).sqrt();
        let gain = 10f64.powf(-40.0 / 20.0) / rms;
        raw.iter().map(|x| x * gain).collect()
    }

    /// `secs` of the room with each `(at, sound)` added from `at` seconds.
    fn take(secs: f64, sounds: &[(f64, Vec<f64>)]) -> Vec<i16> {
        let mut audio = room(secs);
        for (at, sound) in sounds {
            let start = (at * SAMPLE_RATE as f64) as usize;
            for (out, s) in audio[start..].iter_mut().zip(sound) {
                *out += s;
            }
        }
        audio
            .iter()
            .map(|x| (x * f64::from(i16::MAX)).round() as i16)
            .collect()
    }

    /// A dictation runs no phrase in the start cue's window before it holds
    /// speech, so the cue the mic picks up from the speakers types nothing,
    /// alone or before the first words, and neither does a short word said
    /// then; the words themselves run, and so does a short word said later.
    #[test]
    fn a_dictation_runs_no_phrase_before_it_holds_speech() {
        // (row, the take, the phrases run: their start in seconds)
        let rows: [(&str, Vec<i16>, &[f64]); 6] = [
            ("the start cue", take(1.9, &[(0.27, start_cue())]), &[]),
            ("a short answer", take(2.0, &[(0.6, voice(0.4))]), &[0.5]),
            (
                "the start cue, then words",
                take(3.5, &[(0.27, start_cue()), (1.2, voice(1.5))]),
                &[1.1],
            ),
            (
                "a short word after the cue's window, a pause, then words",
                take(
                    4.5,
                    &[(0.27, start_cue()), (1.5, voice(0.2)), (2.3, voice(1.5))],
                ),
                &[1.4, 2.2],
            ),
            (
                "a short word in the cue's window, a pause, then words",
                take(3.5, &[(0.4, voice(0.2)), (1.3, voice(1.5))]),
                &[1.2],
            ),
            ("a quiet room", take(3.0, &[]), &[]),
        ];
        for (row, audio, want) in rows {
            let mut phrases = DictationPhrases::new(Vad::Earshot, 400);
            let mut run: Vec<Phrase> = audio.chunks(800).flat_map(|c| phrases.feed(c)).collect();
            run.extend(phrases.flush());
            let starts: Vec<f64> = run
                .iter()
                .map(|p| p.start_sample as f64 / SAMPLE_RATE as f64)
                .collect();
            assert_eq!(starts.len(), want.len(), "{row}: {starts:?}");
            for (start, want) in starts.iter().zip(want) {
                assert!((start - want).abs() <= 0.1, "{row}: {starts:?}");
            }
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
        // is kept, whether a phrase that failed so ends the stream)
        let rows = [
            ("truncated", FailKind::Truncated, true, true, false),
            ("repetition", FailKind::Repetition, true, true, false),
            ("nothing decoded", FailKind::Truncated, false, false, false),
            ("a compute error", FailKind::Backend, true, false, false),
            ("out of memory", FailKind::OutOfMemory, false, false, false),
            ("too short", FailKind::InputTooShort, false, false, false),
            (
                "a language refused",
                FailKind::Unsupported,
                false,
                false,
                true,
            ),
            ("a bad request", FailKind::BadRequest, false, false, true),
            ("no model loaded", FailKind::NotLoaded, false, false, true),
        ];
        for (row, kind, decoded, kept, ends) in rows {
            let partial = decoded.then(|| {
                Box::new(protocol::Transcript {
                    text: "so far".to_string(),
                    ..protocol::Transcript::default()
                })
            });
            let failed = EngineError::Failed {
                kind,
                message: "stopped".to_string(),
                partial,
            };
            assert_eq!(ends_the_stream(&failed), ends, "{row}");
            let text = salvage(Err(failed)).ok().map(|t| t.text);
            assert_eq!(text.as_deref(), kept.then_some("so far"), "{row}");
        }
        // An engine that is down ends it too.
        assert!(ends_the_stream(&EngineError::Crashed {
            status: "killed".to_string(),
            stderr: Vec::new(),
        }));
    }

    /// A dictation, batch call or recording chunk in a language the model
    /// does not list fails before any run, saying which catalog models take
    /// it: by the catalog entry, else by the loaded model's list.
    #[tokio::test]
    async fn a_language_the_model_does_not_take_fails_before_a_run() {
        use crate::config::catalog::find_transcribe_model;
        let parakeet = find_transcribe_model("parakeet-unified-en");
        let caps = |languages: &[&str]| Capabilities {
            languages: languages.iter().map(|l| l.to_string()).collect(),
            ..Capabilities::default()
        };
        let model = Path::new("/models/own.gguf");
        // What the refusal says; `None`: no refusal.
        type Says = Option<&'static [&'static str]>;
        // (row, entry, loaded caps, language, what the refusal says)
        let rows: [(&str, _, Option<Capabilities>, &str, Says); 7] = [
            (
                "a catalog model",
                parakeet,
                None,
                "de",
                Some(&[
                    "model = \"parakeet-unified-en\" does not take language \"de\"",
                    "cohere-2-nano, parakeet-v3 or cohere-2, which take it",
                ]),
            ),
            ("a region tag it takes", parakeet, None, "en-US", None),
            ("auto", parakeet, None, "auto", None),
            ("unset", parakeet, None, " ", None),
            (
                "a loaded path model",
                None,
                Some(caps(&["en"])),
                "de",
                Some(&["model = \"/models/own.gguf\" does not take language \"de\""]),
            ),
            ("a path model not loaded yet", None, None, "de", None),
            (
                "a path model that lists none",
                None,
                Some(caps(&[])),
                "de",
                None,
            ),
        ];
        for (row, entry, caps, language, want) in rows {
            let refusal = language_refusal(entry, caps.as_ref(), model, language);
            match (refusal, want) {
                (None, None) => {}
                (Some(why), Some(parts)) => {
                    for part in parts {
                        assert!(why.contains(part), "{row}: {why}");
                    }
                }
                (got, _) => panic!("{row}: {got:?}"),
            }
        }

        // Each way in refuses before it starts the engine (there is none at
        // this path), and one the model takes gets as far as the engine.
        let backend = LocalTranscribeBackend::new(
            Some(TranscribeModelFile {
                path: model.to_path_buf(),
                entry: parakeet,
            }),
            TranscribeDevice::Cpu,
            Some("/nonexistent/whisrs-engine".into()),
        );
        let config = |language: &str| TranscriptionConfig {
            language: language.to_string(),
            model: String::new(),
            prompt: None,
            keyterms: Vec::new(),
            diarize: false,
            vad: Vad::Earshot,
            soft_voices: true,
            upload: None,
        };
        let wav = crate::audio::wav::encode_wav(&vec![0i16; SAMPLE_RATE]).unwrap();
        for language in ["de", "en"] {
            let config = config(language);
            let (audio_tx, audio_rx) = mpsc::channel(1);
            let (text_tx, _text_rx) = mpsc::channel(1);
            drop(audio_tx);
            let errors = [
                backend
                    .transcribe_stream(audio_rx, text_tx, &config)
                    .await
                    .err(),
                backend.transcribe(&wav, &config).await.err(),
                backend.transcribe_segments(&wav, &config).await.err(),
            ];
            for (way, error) in ["stream", "batch", "recording"].iter().zip(errors) {
                let error = error.map(|e| format!("{e:#}")).unwrap_or_default();
                assert_eq!(
                    error.contains("does not take language"),
                    language == "de",
                    "{way}, {language}: {error}"
                );
            }
        }
    }
}
