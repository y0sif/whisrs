//! Deepgram transcription backend (REST + streaming WebSocket).
//!
//! Supports two modes:
//! - **REST**: POST WAV audio (FLAC for recording chunks) to `/v1/listen`
//!   (non-streaming, simple).
//! - **Streaming**: WebSocket to `wss://api.deepgram.com/v1/listen` with raw
//!   PCM binary frames and real-time transcription results.

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tracing::{debug, error, info, warn};

use crate::audio::AudioChunk;

use super::flac::recording_upload;
use super::upload::{BatchUpload, UploadFormat};
use super::{
    secs_to_ms, DraftStream, Segment, StreamEvent, StreamOutput, StreamText, Transcript,
    TranscriptionBackend, TranscriptionConfig, Word,
};

/// Deepgram REST API endpoint for pre-recorded audio.
const DEEPGRAM_REST_URL: &str = "https://api.deepgram.com/v1/listen";

/// Deepgram WebSocket endpoint for live streaming.
const DEEPGRAM_WS_URL: &str = "wss://api.deepgram.com/v1/listen";

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Resolve the API key from the struct field or `WHISRS_DEEPGRAM_API_KEY`.
fn resolve_api_key(api_key: &str) -> anyhow::Result<String> {
    if !api_key.is_empty() {
        return Ok(api_key.to_string());
    }
    std::env::var("WHISRS_DEEPGRAM_API_KEY").map_err(|_| {
        anyhow::anyhow!(
            "no Deepgram API key configured — set WHISRS_DEEPGRAM_API_KEY or add [deepgram] to config.toml"
        )
    })
}

/// Map whisrs language codes to Deepgram's `language` query parameter.
/// "auto" maps to "multi" (Deepgram's auto-detect / code-switching mode).
fn map_language(language: &str) -> &str {
    if language == "auto" {
        "multi"
    } else {
        language
    }
}

/// Percent-encode one query-string value.
///
/// The streaming URL below is assembled by hand and there is no encoder in the
/// dependency tree, so this has to exist: Deepgram rejects the handshake with a
/// bare 400 when a multi-word keyterm leaves a raw space in the URI.
fn percent_encode(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Assemble a query string from `params`, percent-encoding every value.
///
/// Extracted from `transcribe_stream` so the encoding is testable: reqwest does
/// this for the REST path, but the WebSocket URI is built by hand and a raw
/// space in a multi-word keyterm makes it invalid.
fn build_query_string(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={}", percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Byte budget for the `keyterm` portion of a Deepgram request.
///
/// Every parameter rides in the URI — the request line for REST, the handshake
/// target for the WebSocket — and proxies and Deepgram's own edge typically cap
/// a request line around 8KB. Past that the edge answers a bare `400` that
/// never mentions the vocabulary, so streaming dictation just stops working.
/// 4096 leaves ample room for the endpoint, the fixed parameters and any
/// forward proxy's own additions.
///
/// This bounds **bytes and nothing else**. It does not imply a bound on the
/// number of terms, and it does not imply a bound on tokens: `"ab cd ef"` × 400
/// stops here at 195 terms / 4095 bytes while carrying at least 585
/// whitespace-delimited words. [`KEYTERM_MAX_TERMS`] and [`KEYTERM_MAX_WORDS`]
/// are what bound those.
pub(crate) const KEYTERM_QUERY_BUDGET_BYTES: usize = 4096;

/// Ceiling on how many `keyterm` params ride in one request.
///
/// This bounds **the parameter count and nothing else**: it keeps a vocabulary
/// of very short terms from turning one request into thousands of query params,
/// which the byte budget alone permits (single-char terms cost 10 bytes each,
/// so 4096 bytes is ~409 params). It is not a token bound: the byte budget
/// cuts `"ab cd ef"` × 400 off at 195 terms, below this cap, with ≥585 words
/// on the wire. [`KEYTERM_MAX_WORDS`] is the token bound.
pub(crate) const KEYTERM_MAX_TERMS: usize = 200;

/// Ceiling on the total whitespace-delimited word count across all `keyterm`s.
///
/// Deepgram caps the keyterm set at 500 **tokens** per request, not 500 terms,
/// and whisrs cannot tokenize client-side. Neither limit above bounds tokens.
/// Measured against the two gates above: `"ab cd ef"` × 400 → 195 terms
/// at 4095 bytes and ≥585 words; `"a b c d e"` × 400 → 157 terms at 4082 bytes
/// and ≥785 words. So a ~136-term two-word domain glossary ("atrial
/// fibrillation") passes both, lands at roughly 550-800 tokens, and earns
/// exactly the opaque `400` these limits exist to prevent — after
/// `Config::validate` has already told the user how many terms reach Deepgram,
/// when in fact none do, because the whole request is rejected.
///
/// A tokenizer never emits fewer tokens than there are whitespace-delimited
/// words, so a word count is a lower bound on tokens and capping it at 300
/// keeps the request conservatively inside the 500-token cap.
pub(crate) const KEYTERM_MAX_WORDS: usize = 300;

/// `&keyterm=` — the separator and key that precede every term on the wire.
const KEYTERM_PARAM_OVERHEAD: usize = 9;

/// Worst-case encoded byte length of one `keyterm` value.
///
/// Deliberately the worst case of the two encoders, because the two Deepgram
/// paths do not encode alike: the REST path hands params to `reqwest.query()`,
/// which **form**-encodes (space → `+`, `~` → `%7E`), while the streaming URI is
/// assembled by hand with [`percent_encode`] (RFC 3986: `~` stays raw, space →
/// `%20`). Measuring with either one alone under-counts the other — a
/// `~`-heavy vocabulary costed with `percent_encode` came out at half what the
/// REST request line actually carried, which put the request right back on the
/// ~8KB ceiling this budget exists to stay clear of. So: 3 bytes for any byte
/// *either* encoder escapes (`~` included, and space as `%20` rather than the
/// shorter `+`), 1 byte only for `A-Za-z0-9-_.`, which both leave alone.
fn keyterm_encoded_cost(value: &str) -> usize {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => 1,
            _ => 3,
        })
        .sum()
}

/// The vocabulary entries that are terms at all: trimmed, blanks dropped.
///
/// A hand-edited `config.toml` can hold blank entries and a bare `keyterm=` is
/// not a term. Kept separate from [`effective_keyterms`] only so callers can
/// report how many terms the *limits* dropped without counting blank config
/// entries as drops.
pub(crate) fn usable_keyterms(keyterms: &[String]) -> impl Iterator<Item = &str> {
    keyterms.iter().map(|t| t.trim()).filter(|t| !t.is_empty())
}

/// The `keyterm` values a Deepgram request actually carries, in order.
///
/// The single place the effective list is decided — `Config::validate` and
/// [`build_query_params`] both call this, so the count warned about at load is
/// by construction the count that goes on the wire. Normalization happens
/// first: entries are trimmed and blanks dropped *before* anything is charged,
/// then the remainder is charged against all three of
/// [`KEYTERM_QUERY_BUDGET_BYTES`], [`KEYTERM_MAX_TERMS`] and
/// [`KEYTERM_MAX_WORDS`]. Each bounds a different thing and none implies
/// another — see their own docs.
///
/// Ordering matters. Counting the budget over the raw list and filtering the
/// blanks afterwards would let blank entries burn budget they never spend, and
/// `validate` would advertise more terms than the request carries.
///
/// A term that does not fit is **skipped, not fatal**: iteration continues and
/// later, smaller terms can still make it. Stopping at the first misfit would
/// let one pathological entry discard everything behind it
/// (`["x" × 5000, "whisrs", "Hyprland"]` would put zero terms on the wire). So
/// the result is not a prefix of the input, and callers must report "N of M",
/// never "the first N".
pub(crate) fn effective_keyterms(keyterms: &[String]) -> Vec<&str> {
    let mut used_bytes = 0usize;
    let mut used_words = 0usize;
    let mut effective = Vec::new();
    for term in usable_keyterms(keyterms) {
        if effective.len() >= KEYTERM_MAX_TERMS {
            break;
        }
        let cost = KEYTERM_PARAM_OVERHEAD + keyterm_encoded_cost(term);
        let words = term.split_whitespace().count();
        if used_bytes + cost > KEYTERM_QUERY_BUDGET_BYTES || used_words + words > KEYTERM_MAX_WORDS
        {
            continue;
        }
        used_bytes += cost;
        used_words += words;
        effective.push(term);
    }
    effective
}

/// Whether `model` accepts the `keyterm` parameter.
///
/// Deepgram answers `400 INVALID_QUERY_PARAMETER` — "`keyterm` is only
/// supported for Nova-3 and Flux" — on anything else, so a user who sets
/// `vocabulary` while pinning an older model must not have every request
/// rejected because of it. Pre-Nova-3 models bias through a different
/// parameter (`keywords`, with its own weighting syntax and its own
/// deprecation story); not wiring that up is deliberate scope for this
/// change, not an oversight.
pub(crate) fn supports_keyterm(model: &str) -> bool {
    model.starts_with("nova-3") || model.starts_with("flux")
}

/// Whether `model` can tell speakers apart. Deepgram diarizes with every
/// Nova batch model (Nova-1, 2 and 3) and with enhanced and base, but not
/// with the Whisper models it hosts.
pub fn supports_diarization(model: &str) -> bool {
    !model.starts_with("whisper")
}

/// Whether `err` is Deepgram refusing a request for its speakers: a 400
/// whose message is about diarization (an account or model that cannot
/// have it). The same audio goes through without them.
pub fn refused_diarization(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let text = cause.to_string();
        text.starts_with("Deepgram API error (400") && text.to_lowercase().contains("diariz")
    })
}

/// The diarization model a recording asks for (`diarize_model`): the newest
/// batch diarizer (v2 since 2026-05-13).
pub const DIARIZE_MODEL: &str = "latest";

/// What `recording.json` records as `diarization` for Deepgram.
pub const DIARIZATION_LABEL: &str = "deepgram:latest";

/// The `[deepgram]` formatting flags one request carries. [`Default`] is
/// what the config keys default to: `smart_format` on, the other two off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeepgramFormat {
    /// `smart_format`: punctuation, capitals and formatted numbers.
    pub smart_format: bool,
    /// `numerals`: numbers as digits, ordinals and small ones too.
    pub numerals: bool,
    /// `paragraphs`: dictation typed broken into paragraphs.
    pub paragraphs: bool,
}

impl Default for DeepgramFormat {
    fn default() -> Self {
        Self {
            smart_format: true,
            numerals: false,
            paragraphs: false,
        }
    }
}

/// What to log when the configured model cannot take the vocabulary at all, or
/// `None` when there is nothing to report.
///
/// A function rather than an inline condition so the emptiness test is
/// testable. It goes through [`usable_keyterms`] like every other count in
/// this file, so a vocabulary of nothing but blank entries logs nothing.
fn unsupported_model_keyterm_notice(model: &str, keyterms: &[String]) -> Option<String> {
    let ignored = usable_keyterms(keyterms).count();
    if ignored == 0 {
        return None;
    }
    Some(format!(
        "model {model} does not support keyterm prompting — ignoring {ignored} vocabulary term(s)"
    ))
}

/// Build common query parameters for Deepgram requests.
fn build_query_params<'a>(
    config: &'a TranscriptionConfig,
    format: &DeepgramFormat,
    extra: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut params = vec![
        ("model", config.model.as_str()),
        ("language", map_language(&config.language)),
        (
            "smart_format",
            if format.smart_format { "true" } else { "false" },
        ),
    ];
    // Off is left out: Deepgram's own default. `paragraphs` goes as an extra
    // of the dictation request only.
    if format.numerals {
        params.push(("numerals", "true"));
    }
    // Deepgram drops filler words by default, and outside English that takes
    // real words with them (German "um"): ask to keep them there.
    if crate::config::catalog::transcribe_language(&config.language).as_deref() != Some("en") {
        params.push(("filler_words", "true"));
    }
    // Keyterm prompting: one repeated `keyterm` per term. Deepgram rejects
    // weights/intensifiers and comma- or semicolon-separated lists, and caps the
    // set at 500 tokens per request (see `KEYTERM_MAX_WORDS`).
    if supports_keyterm(&config.model) {
        let effective = effective_keyterms(&config.keyterms);
        let usable = usable_keyterms(&config.keyterms).count();
        if effective.len() < usable {
            // "N of M", never "the first N": `effective_keyterms` skips a term
            // that does not fit rather than stopping there, so the terms that
            // survive are not a prefix of the vocabulary.
            debug!(
                "vocabulary exceeds the Deepgram keyterm limits ({} bytes / {} terms / \
                 {} words) — sending {} of {} term(s)",
                KEYTERM_QUERY_BUDGET_BYTES,
                KEYTERM_MAX_TERMS,
                KEYTERM_MAX_WORDS,
                effective.len(),
                usable
            );
        }
        params.extend(effective.into_iter().map(|t| ("keyterm", t)));
    } else if let Some(notice) = unsupported_model_keyterm_notice(&config.model, &config.keyterms) {
        debug!("{notice}");
    }
    params.extend_from_slice(extra);
    params
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

/// Top-level response from Deepgram's pre-recorded API.
#[derive(Debug, Deserialize)]
struct DeepgramResponse {
    results: DeepgramResults,
}

#[derive(Debug, Deserialize)]
struct DeepgramResults {
    channels: Vec<DeepgramChannel>,
}

#[derive(Debug, Deserialize)]
struct DeepgramChannel {
    alternatives: Vec<DeepgramAlternative>,
}

#[derive(Debug, Deserialize)]
struct DeepgramAlternative {
    transcript: String,
    /// The same words broken into paragraphs, with a leading line break.
    /// Deepgram sends it whenever `smart_format` or `paragraphs` is on.
    #[serde(default)]
    paragraphs: Option<DeepgramParagraphs>,
}

impl DeepgramAlternative {
    /// The transcript to type: the paragraph-broken one when `paragraphs` is
    /// on and it came back with text, the flat one otherwise. Smart formatting alone
    /// brings the paragraphs back too, so the flag decides, not the response.
    fn text(&self, paragraphs: bool) -> &str {
        if !paragraphs {
            return &self.transcript;
        }
        self.paragraphs
            .as_ref()
            .map(|p| p.transcript.as_str())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&self.transcript)
    }
}

#[derive(Debug, Deserialize)]
struct DeepgramParagraphs {
    #[serde(default)]
    transcript: String,
}

/// Error response from the Deepgram API.
#[derive(Debug, Deserialize)]
struct DeepgramErrorResponse {
    #[serde(default)]
    err_msg: String,
    #[serde(default)]
    err_code: String,
}

/// A streaming result message from the Deepgram WebSocket.
#[derive(Debug, Deserialize)]
struct StreamingResult {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    is_final: bool,
    start: Option<f64>,
    duration: Option<f64>,
    #[serde(default)]
    channel: Option<StreamingChannel>,
}

impl StreamingResult {
    fn event(self, drafts: bool, final_end: &mut u64) -> Option<StreamEvent> {
        if !drafts && !self.is_final {
            return None;
        }
        // A mono stream advances in audio order. Ignore replays of a
        // finalized span, even if a newer preview is already visible.
        if drafts {
            if let Some((start, duration)) = self.start.zip(self.duration) {
                let end = secs_to_ms(start + duration);
                if duration > 0.0 && end <= *final_end {
                    return None;
                }
                if self.is_final && duration > 0.0 {
                    *final_end = end;
                }
            }
        }
        let text = self
            .channel
            .and_then(|channel| channel.alternatives.into_iter().next())
            .map(|alt| alt.transcript.trim().to_owned())
            .unwrap_or_default();
        if self.is_final && !text.is_empty() {
            debug!("deepgram final: {text}");
            Some(StreamEvent::Final(text))
        } else {
            drafts.then_some(StreamEvent::Draft(text))
        }
    }
}

#[derive(Debug, Deserialize)]
struct StreamingChannel {
    alternatives: Vec<DeepgramAlternative>,
}

// ===========================================================================
// REST backend (non-streaming)
// ===========================================================================

/// Deepgram REST transcription backend.
///
/// Sends the full WAV file (FLAC for a recording chunk) to `/v1/listen` and
/// returns the complete transcript.
pub struct DeepgramRestBackend {
    client: reqwest::Client,
    api_key: String,
    /// `[deepgram]` formatting flags, resolved once by the factory.
    format: DeepgramFormat,
    /// [`DEEPGRAM_REST_URL`]; tests point it at a local server.
    url: String,
}

impl DeepgramRestBackend {
    pub fn new(api_key: String, format: DeepgramFormat) -> Self {
        Self {
            client: super::cloud_client(),
            api_key,
            format,
            url: rest_url(),
        }
    }

    /// A backend that posts to `url` instead of Deepgram: a local stand-in
    /// for tests.
    #[cfg(test)]
    pub(crate) fn with_url(api_key: String, url: String) -> Self {
        Self {
            url,
            ..Self::new(api_key, DeepgramFormat::default())
        }
    }

    /// POST `audio`, in `format`, to `/v1/listen` with the common params plus
    /// `extra`, and return the raw success body.
    async fn post(
        &self,
        audio: &[u8],
        format: UploadFormat,
        config: &TranscriptionConfig,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<String> {
        let api_key = resolve_api_key(&self.api_key)?;
        let params = build_query_params(config, &self.format, extra);

        let response = self
            .client
            .post(&self.url)
            .header("Authorization", format!("Token {api_key}"))
            .header("Content-Type", format.mime)
            .query(&params)
            .body(audio.to_vec())
            .send()
            .await?;

        let status = response.status();
        let retry_after = super::retry_after_header(response.headers());
        let body = response.text().await?;

        if !status.is_success() {
            let code = status.as_u16();
            let message = match serde_json::from_str::<DeepgramErrorResponse>(&body) {
                Ok(err_resp) => match code {
                    401 | 403 => format!("Deepgram API: invalid API key: {}", err_resp.err_msg),
                    429 => format!("Deepgram API: rate limited: {}", err_resp.err_msg),
                    _ => format!(
                        "Deepgram API error ({code} {}): {}",
                        err_resp.err_code, err_resp.err_msg
                    ),
                },
                Err(_) => format!("Deepgram API error ({code}): {body}"),
            };
            return Err(super::http_error(code, retry_after, message));
        }
        Ok(body)
    }
}

/// [`DEEPGRAM_REST_URL`], or in a debug build `WHISRS_DEBUG_DEEPGRAM_URL`
/// when it is set: a local stand-in for end-to-end tests of a daemon built
/// from source. A release build never reads it.
fn rest_url() -> String {
    #[cfg(debug_assertions)]
    if let Some(url) = std::env::var("WHISRS_DEBUG_DEEPGRAM_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
    {
        warn!("posting Deepgram requests to {url} (WHISRS_DEBUG_DEEPGRAM_URL)");
        return url;
    }
    DEEPGRAM_REST_URL.to_string()
}

/// Extra query params for a recording request: `utterances=true` makes Deepgram
/// group words into timed utterances at pauses.
const SEGMENT_QUERY_EXTRA: &[(&str, &str)] = &[("utterances", "true")];

/// Extra query params for a dictation with `[deepgram] paragraphs` on.
const PARAGRAPH_QUERY_EXTRA: &[(&str, &str)] = &[("paragraphs", "true")];

/// [`SEGMENT_QUERY_EXTRA`] for a track whose voices Deepgram tells apart:
/// `diarize_model` both turns diarization on and picks the model, and every
/// word and utterance comes back with a `speaker`. Never `diarize=true`
/// beside it: Deepgram rejects a request with both.
const SEGMENT_QUERY_DIARIZED: &[(&str, &str)] =
    &[("utterances", "true"), ("diarize_model", DIARIZE_MODEL)];

/// The extra query params of a recording request: with speakers when the
/// request asks for them ([`TranscriptionConfig::diarize`]) and the model
/// can tell them apart.
fn segment_query_extra(config: &TranscriptionConfig) -> &'static [(&'static str, &'static str)] {
    if config.diarize && supports_diarization(&config.model) {
        SEGMENT_QUERY_DIARIZED
    } else {
        SEGMENT_QUERY_EXTRA
    }
}

/// Longest chunk sent to Deepgram in one request. Pre-recorded audio has no
/// small upload cap, so an hour (~115 MB of WAV) keeps requests few while
/// bounding how much one failed request costs.
const DEEPGRAM_CHUNK_SECS: u32 = 3600;

#[derive(Debug, Deserialize)]
struct UtteranceResponse {
    results: UtteranceResults,
}

#[derive(Debug, Deserialize)]
struct UtteranceResults {
    #[serde(default)]
    utterances: Option<Vec<Utterance>>,
    #[serde(default)]
    channels: Vec<UtteranceChannel>,
}

#[derive(Debug, Deserialize)]
struct UtteranceChannel {
    #[serde(default)]
    alternatives: Vec<UtteranceAlternative>,
}

#[derive(Debug, Deserialize)]
struct UtteranceAlternative {
    #[serde(default)]
    transcript: String,
    #[serde(default)]
    words: Vec<UtteranceWord>,
}

#[derive(Debug, Deserialize)]
struct Utterance {
    start: f64,
    end: f64,
    #[serde(default)]
    transcript: String,
    #[serde(default)]
    speaker: Option<u32>,
    #[serde(default)]
    words: Vec<UtteranceWord>,
}

#[derive(Debug, Deserialize)]
struct UtteranceWord {
    word: String,
    #[serde(default)]
    punctuated_word: Option<String>,
    start: f64,
    end: f64,
    #[serde(default)]
    speaker: Option<u32>,
}

impl UtteranceWord {
    fn to_word(&self) -> Word {
        Word {
            start_ms: secs_to_ms(self.start),
            end_ms: secs_to_ms(self.end),
            text: self
                .punctuated_word
                .clone()
                .unwrap_or_else(|| self.word.clone()),
            speaker: self.speaker.map(|s| s.to_string()),
        }
    }
}

/// Parse a `/v1/listen?utterances=true` body into timed segments.
///
/// One segment per utterance with its words. Without an `utterances` array
/// (a request that did not ask for them), the first channel's transcript
/// becomes one segment spanning its words. With diarization every word and
/// utterance carries Deepgram's `speaker` number (per request), kept as its
/// decimal string.
pub fn parse_utterances(body: &str) -> anyhow::Result<Transcript> {
    let parsed: UtteranceResponse = serde_json::from_str(body)?;
    let words_of = |words: &[UtteranceWord]| -> Option<Vec<Word>> {
        (!words.is_empty()).then(|| words.iter().map(UtteranceWord::to_word).collect())
    };

    let segments = match parsed.results.utterances {
        Some(utterances) => utterances
            .iter()
            .filter(|u| !u.transcript.trim().is_empty())
            .map(|u| {
                let start_ms = secs_to_ms(u.start);
                Segment {
                    start_ms,
                    end_ms: secs_to_ms(u.end).max(start_ms),
                    text: u.transcript.trim().to_string(),
                    speaker: u.speaker.map(|s| s.to_string()),
                    words: words_of(&u.words),
                }
            })
            .collect(),
        None => parsed
            .results
            .channels
            .first()
            .and_then(|ch| ch.alternatives.first())
            .filter(|alt| !alt.transcript.trim().is_empty())
            .map(|alt| {
                let start_ms = alt.words.first().map_or(0, |w| secs_to_ms(w.start));
                let end_ms = alt.words.last().map_or(start_ms, |w| secs_to_ms(w.end));
                vec![Segment {
                    start_ms,
                    end_ms,
                    text: alt.transcript.trim().to_string(),
                    speaker: None,
                    words: words_of(&alt.words),
                }]
            })
            .unwrap_or_default(),
    };
    Ok(Transcript { segments })
}

#[async_trait]
impl TranscriptionBackend for DeepgramRestBackend {
    async fn transcribe(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<String> {
        if audio.is_empty() {
            anyhow::bail!("cannot transcribe empty audio");
        }

        let prepared = BatchUpload::prepare(audio, config).await;
        let upload = &prepared.upload;
        debug!(
            "sending {} bytes ({}) to Deepgram REST API (model={}, language={})",
            upload.bytes.len(),
            upload.format.mime,
            config.model,
            config.language
        );

        let extra = if self.format.paragraphs {
            PARAGRAPH_QUERY_EXTRA
        } else {
            &[]
        };
        let started = std::time::Instant::now();
        let result = self.post(&upload.bytes, upload.format, config, extra).await;
        prepared.log_request(started.elapsed(), result.is_ok());
        let body = result?;

        let parsed: DeepgramResponse = serde_json::from_str(&body)?;
        let text = parsed
            .results
            .channels
            .first()
            .and_then(|ch| ch.alternatives.first())
            .map(|alt| alt.text(self.format.paragraphs).trim().to_string())
            .unwrap_or_default();

        if text.is_empty() {
            warn!("Deepgram returned empty transcription");
        }

        Ok(text)
    }

    // Uses the default transcribe_stream (collect + transcribe) since this
    // backend does not support streaming.

    // Deepgram has no prompt field; vocabulary rides as `keyterm` params.
    fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
        false
    }

    fn stream_text(&self) -> StreamText {
        StreamText::Phrases
    }

    // Native timestamps via `utterances=true`, and speakers via
    // `diarize_model` when the request asks for them. The chunk goes up as
    // FLAC.
    async fn transcribe_segments(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<Transcript> {
        if audio.is_empty() {
            anyhow::bail!("cannot transcribe empty audio");
        }
        let upload = recording_upload(audio).await;
        let extra = segment_query_extra(config);
        debug!(
            "sending {} bytes ({}, WAV was {}) to Deepgram REST API for utterances \
             (model={}, speakers={})",
            upload.bytes.len(),
            upload.format.mime,
            audio.len(),
            config.model,
            extra == SEGMENT_QUERY_DIARIZED
        );
        let body = self
            .post(&upload.bytes, upload.format, config, extra)
            .await?;
        parse_utterances(&body)
    }

    fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
        Some(DEEPGRAM_CHUNK_SECS)
    }
}

// ===========================================================================
// Streaming backend (WebSocket)
// ===========================================================================

/// Deepgram streaming transcription backend.
///
/// Opens a WebSocket to Deepgram, sends raw PCM audio as binary frames,
/// and receives incremental transcription results. Only a [`DraftStream`]
/// requests interim results.
pub struct DeepgramStreamingBackend {
    api_key: String,
    /// [`DEEPGRAM_WS_URL`]; tests point it at a local server.
    url: String,
    /// `[deepgram]` formatting flags. The socket gets no `paragraphs`: the
    /// live endpoint returns none, and the config warns about it at load.
    format: DeepgramFormat,
}

impl DeepgramStreamingBackend {
    pub fn new(api_key: String, format: DeepgramFormat) -> Self {
        Self {
            api_key,
            format,
            url: DEEPGRAM_WS_URL.to_owned(),
        }
    }
}

#[async_trait]
impl DraftStream for DeepgramStreamingBackend {
    async fn transcribe_drafts(
        &self,
        audio_rx: mpsc::Receiver<AudioChunk>,
        events: mpsc::Sender<StreamEvent>,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        self.stream(audio_rx, StreamOutput::Drafts(events), config)
            .await
    }
}

#[async_trait]
impl TranscriptionBackend for DeepgramStreamingBackend {
    fn draft_stream(&self) -> Option<&dyn DraftStream> {
        Some(self)
    }

    async fn transcribe(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<String> {
        // For non-streaming use, set up the full WebSocket pipeline with a
        // single audio chunk, then collect the result.
        let (audio_tx, audio_rx) = mpsc::channel::<AudioChunk>(16);
        let (text_tx, mut text_rx) = mpsc::channel::<String>(16);

        // Decode WAV to get raw samples.
        let cursor = std::io::Cursor::new(audio);
        let reader = hound::WavReader::new(cursor)?;
        let samples: Vec<i16> = reader.into_samples::<i16>().collect::<Result<_, _>>()?;

        // Send all audio as one chunk, then close.
        audio_tx.send(samples).await.ok();
        drop(audio_tx);

        let config_clone = config.clone();
        let stream_result = self.transcribe_stream(audio_rx, text_tx, &config_clone);

        let collector = async {
            let mut full_text = String::new();
            while let Some(text) = text_rx.recv().await {
                if !full_text.is_empty() {
                    full_text.push(' ');
                }
                full_text.push_str(&text);
            }
            full_text
        };

        let (stream_res, text) = tokio::join!(stream_result, collector);
        stream_res?;

        Ok(text)
    }

    async fn transcribe_stream(
        &self,
        audio_rx: mpsc::Receiver<AudioChunk>,
        text_tx: mpsc::Sender<String>,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        self.stream(audio_rx, StreamOutput::Text(text_tx), config)
            .await
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    // Same as the REST backend: no prompt field on the wire, vocabulary rides
    // as `keyterm` query params.
    fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
        false
    }

    // Trimmed final results, one per utterance.
    fn stream_text(&self) -> StreamText {
        StreamText::Phrases
    }

    // A recording has no use for the live socket: same key and model,
    // sent to the REST endpoint.
    async fn transcribe_segments(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<Transcript> {
        DeepgramRestBackend::new(self.api_key.clone(), self.format)
            .transcribe_segments(audio, config)
            .await
    }

    fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
        Some(DEEPGRAM_CHUNK_SECS)
    }
}

impl DeepgramStreamingBackend {
    fn streaming_url(&self, config: &TranscriptionConfig, drafts: bool) -> String {
        let params = build_query_params(
            config,
            &self.format,
            &[
                ("encoding", "linear16"),
                ("sample_rate", "16000"),
                ("channels", "1"),
                ("interim_results", if drafts { "true" } else { "false" }),
            ],
        );

        format!("{}?{}", self.url, build_query_string(&params))
    }

    async fn stream(
        &self,
        mut audio_rx: mpsc::Receiver<AudioChunk>,
        output: StreamOutput,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        let api_key = resolve_api_key(&self.api_key)?;
        let drafts = matches!(output, StreamOutput::Drafts(_));
        let url = self.streaming_url(config, drafts);
        info!("connecting to Deepgram streaming API");

        let request = tungstenite::http::Request::builder()
            .uri(&url)
            .header("Authorization", format!("Token {api_key}"))
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            )
            .header("Sec-WebSocket-Version", "13")
            .header("Host", "api.deepgram.com")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .body(())?;

        let (ws_stream, _response) = tokio_tungstenite::connect_async(request).await?;
        let (mut ws_sink, mut ws_source) = ws_stream.split();

        info!("connected to Deepgram streaming API");

        // Drop the sender with the receiver on draft failure. Waiting for the
        // mic to close would leave a stale preview on screen until stop.
        let send_audio = async move {
            while let Some(chunk) = audio_rx.recv().await {
                let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                ws_sink
                    .send(tungstenite::Message::Binary(bytes.into()))
                    .await?;
            }
            debug!("sending CloseStream to Deepgram");
            let close_msg = r#"{"type":"CloseStream"}"#;
            ws_sink
                .send(tungstenite::Message::Text(close_msg.into()))
                .await
        };
        tokio::pin!(send_audio);
        let mut sent = false;
        let mut final_end = 0;
        let timeout_duration = std::time::Duration::from_secs(15);
        loop {
            let msg_result = tokio::select! {
                result = &mut send_audio, if !sent => {
                    sent = true;
                    if let Err(err) = result {
                        if drafts {
                            return Err(err.into());
                        }
                        error!("Deepgram WebSocket send failed: {err}");
                    }
                    continue;
                }
                msg = tokio::time::timeout(timeout_duration, ws_source.next()) => match msg {
                    Ok(Some(message)) => message,
                    Err(_) if drafts => anyhow::bail!("timed out waiting for Deepgram streaming results"),
                    _ => break,
                },
            };
            match msg_result {
                Ok(tungstenite::Message::Text(text)) => {
                    match serde_json::from_str::<StreamingResult>(&text) {
                        Ok(result) => match result.msg_type.as_str() {
                            "Results" => {
                                if let Some(event) = result.event(drafts, &mut final_end) {
                                    output.send(event).await;
                                }
                            }
                            "Metadata" => {
                                debug!("deepgram metadata received");
                            }
                            "SpeechStarted" => {
                                debug!("deepgram speech started");
                            }
                            "UtteranceEnd" => {
                                debug!("deepgram utterance end");
                            }
                            other => {
                                debug!("unhandled Deepgram message type: {other}");
                            }
                        },
                        Err(e) => {
                            debug!("failed to parse Deepgram message: {e}");
                            debug!("raw message: {text}");
                        }
                    }
                }
                Ok(tungstenite::Message::Close(_)) => {
                    info!("Deepgram WebSocket closed by server");
                    break;
                }
                Err(e) => {
                    if drafts {
                        return Err(e.into());
                    }
                    error!("Deepgram WebSocket receive error: {e}");
                    break;
                }
                _ => {}
            }
        }

        if !sent {
            if drafts {
                anyhow::bail!("Deepgram closed while audio was still streaming");
            }
            let _ = send_audio.await;
        }
        info!("Deepgram stream finished");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcription::retry::{retry_transient, RATE_LIMIT_BUDGET};
    use crate::transcription::test_server::{serve_once, serve_responses};

    /// The type, finality (absent on metadata) and transcript under `channel`.
    #[test]
    fn streaming_messages_read_type_finality_and_transcript() {
        for (name, body, want_type, want_final, want_transcript) in [
            (
                "final result",
                r#"{
                    "type": "Results",
                    "channel_index": [0, 1],
                    "duration": 1.5,
                    "start": 0.0,
                    "is_final": true,
                    "speech_final": true,
                    "channel": {
                        "alternatives": [{
                            "transcript": "Hello world.",
                            "confidence": 0.98
                        }]
                    }
                }"#,
                "Results",
                true,
                Some("Hello world."),
            ),
            (
                "interim result",
                r#"{
                    "type": "Results",
                    "is_final": false,
                    "channel": {
                        "alternatives": [{"transcript": "Hel", "confidence": 0.5}]
                    }
                }"#,
                "Results",
                false,
                Some("Hel"),
            ),
            (
                "metadata",
                r#"{"type": "Metadata", "request_id": "abc123"}"#,
                "Metadata",
                false,
                None,
            ),
        ] {
            let parsed: StreamingResult =
                serde_json::from_str(body).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(parsed.msg_type, want_type, "{name}");
            assert_eq!(parsed.is_final, want_final, "{name}");
            let transcript = parsed
                .channel
                .and_then(|c| c.alternatives.into_iter().next())
                .map(|a| a.transcript);
            assert_eq!(transcript.as_deref(), want_transcript, "{name}");
        }
    }

    /// Deepgram's REST error body, a third-party wire format: the code and
    /// the message the backend's error is built from.
    #[test]
    fn parse_error_response() {
        let body = r#"{"err_msg": "Invalid credentials", "err_code": "INVALID_AUTH"}"#;
        let parsed: DeepgramErrorResponse = serde_json::from_str(body).unwrap();
        assert_eq!(parsed.err_msg, "Invalid credentials");
        assert_eq!(parsed.err_code, "INVALID_AUTH");
    }

    #[tokio::test]
    async fn streaming_revises_only_the_uncommitted_audio() {
        use tokio::time::{timeout, Duration};
        use tungstenite::Message;
        use StreamEvent::{Draft, Final};

        let mut backend = DeepgramStreamingBackend::new("dummy".into(), DeepgramFormat::default());
        for (name, drafts, disconnect) in [
            ("drafts", true, false),
            ("disconnect during a draft", true, true),
            ("batch via ordinary stream", false, false),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            backend.url = format!(
                "ws://{}/v1/listen",
                listener
                    .local_addr()
                    .unwrap_or_else(|e| panic!("{name}: {e}"))
            );
            let (audio, audio_rx) = mpsc::channel(1);
            let mut audio = Some(audio);
            let (events, mut event_rx) = mpsc::channel(16);
            let config = query_config("nova-3", &[]);
            assert!(
                backend
                    .streaming_url(&config, drafts)
                    .contains(&format!("interim_results={drafts}")),
                "{name}: interim results"
            );
            let client = async {
                if drafts {
                    backend
                        .draft_stream()
                        .unwrap_or_else(|| panic!("{name}: missing drafts"))
                        .transcribe_drafts(audio_rx, events, &config)
                        .await?;
                    Ok(String::new())
                } else {
                    backend.transcribe(&tone_wav().1, &config).await
                }
            };
            let server = async {
                let (stream, _) = listener.accept().await?;
                let mut ws = tokio_tungstenite::accept_async(stream).await?;
                let result = |start: u32, is_final: bool, transcript: &str| {
                    let json = serde_json::json!({
                        "type": "Results", "start": start, "duration": 1, "is_final": is_final,
                        "speech_final": false, "channel": {"alternatives": [{"transcript": transcript}]}
                    });
                    Message::Text(json.to_string().into())
                };
                ws.send(result(0, false, "one")).await?;
                if !disconnect {
                    for msg in [
                        result(0, false, "two"),
                        result(0, false, ""),
                        result(0, true, "yes"),
                        result(1, false, "y"),
                    ] {
                        ws.send(msg).await?;
                    }
                    if drafts {
                        ws.send(result(0, true, "yes")).await?;
                        ws.send(Message::Text(
                            r#"{"type":"Results","is_final":true,"channel":{"alternatives":[]}}"#
                                .into(),
                        ))
                        .await?;
                    } else {
                        assert!(
                            matches!(ws.next().await.transpose()?, Some(Message::Binary(_))),
                            "{name}: missing audio"
                        );
                    }
                    drop(audio.take());
                    assert_eq!(
                        ws.next().await.transpose()?,
                        Some(Message::Text(r#"{"type":"CloseStream"}"#.into())),
                        "{name}"
                    );
                    ws.send(result(1, true, "yes")).await?;
                }
                ws.send(Message::Close(None)).await?;
                Ok::<_, anyhow::Error>(())
            };
            let (result, served) = timeout(Duration::from_secs(3), async {
                tokio::join!(client, server)
            })
            .await
            .unwrap_or_else(|_| panic!("{name}: hung"));
            served.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(result.is_err(), disconnect, "{name}: {result:?}");
            if drafts {
                let mut expected = vec![Draft("one".into())];
                if !disconnect {
                    expected.extend([
                        Draft("two".into()),
                        Draft(String::new()),
                        Final("yes".into()),
                        Draft("y".into()),
                        Draft(String::new()),
                        Final("yes".into()),
                    ]);
                }
                for event in expected {
                    assert_eq!(event_rx.recv().await, Some(event), "{name}");
                }
                assert_eq!(event_rx.recv().await, None, "{name}");
            } else {
                assert_eq!(
                    result.unwrap_or_else(|e| panic!("{name}: {e}")),
                    "yes yes",
                    "{name}"
                );
            }
        }
    }

    /// A [`TranscriptionConfig`] with just the fields the query builder reads.
    fn query_config(model: &str, keyterms: &[&str]) -> TranscriptionConfig {
        TranscriptionConfig {
            language: "en".to_string(),
            model: model.to_string(),
            prompt: None,
            keyterms: keyterms.iter().map(|t| t.to_string()).collect(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload: None,
        }
    }

    /// Same as [`query_config`] for a vocabulary that is already owned.
    fn owned_query_config(model: &str, keyterms: &[String]) -> TranscriptionConfig {
        TranscriptionConfig {
            language: "en".to_string(),
            model: model.to_string(),
            prompt: None,
            keyterms: keyterms.to_vec(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload: None,
        }
    }

    /// The `keyterm` values `build_query_params` put on the wire, in order.
    fn keyterm_values<'a>(params: &'a [(&'a str, &'a str)]) -> Vec<&'a str> {
        params
            .iter()
            .filter(|(k, _)| *k == "keyterm")
            .map(|(_, v)| *v)
            .collect()
    }

    #[tokio::test]
    async fn rest_rejects_empty_audio() {
        let backend = DeepgramRestBackend::new("test-key".to_string(), DeepgramFormat::default());
        let config = query_config("nova-3", &[]);
        let err = backend.transcribe(&[], &config).await.unwrap_err();
        assert!(err.to_string().contains("empty audio"));
    }

    /// Every request carries the model, the language (`auto` going as
    /// Deepgram's `multi`) and `smart_format`; `numerals` only when on,
    /// `filler_words` for every language but English, and never
    /// `paragraphs`, which only the dictation request adds.
    #[test]
    fn build_query_params_carries_model_language_and_formatting() {
        let default = DeepgramFormat::default();
        let all_flipped = DeepgramFormat {
            smart_format: false,
            numerals: true,
            paragraphs: true,
        };
        for (
            language,
            format,
            want_language,
            want_smart_format,
            want_numerals,
            want_filler_words,
        ) in [
            ("en", default, "en", "true", false, false),
            ("en-US", default, "en-US", "true", false, false),
            ("fr", default, "fr", "true", false, true),
            ("ja", default, "ja", "true", false, true),
            ("auto", default, "multi", "true", false, true),
            ("en", all_flipped, "en", "false", true, false),
        ] {
            let row = format!("{language}, {format:?}");
            let mut config = query_config("nova-3", &[]);
            config.language = language.to_string();
            let params = build_query_params(&config, &format, &[]);
            for want in [
                ("model", "nova-3"),
                ("smart_format", want_smart_format),
                ("language", want_language),
            ] {
                assert!(
                    params.contains(&want),
                    "{row}: {want:?} missing from {params:?}"
                );
            }
            for (key, want) in [
                ("numerals", want_numerals),
                ("filler_words", want_filler_words),
            ] {
                let sent = params.iter().find(|(k, _)| *k == key);
                assert_eq!(
                    sent.map(|(_, v)| *v),
                    want.then_some("true"),
                    "{row}: {key} in {params:?}"
                );
            }
            assert!(
                !params.iter().any(|(k, _)| *k == "paragraphs"),
                "{row}: paragraphs sent: {params:?}"
            );
        }
    }

    /// Dictation asks for paragraphs and types `paragraphs.transcript`
    /// (trimmed of its leading line break) only with `paragraphs` on. Smart
    /// formatting brings the paragraphs back anyway, and without the flag
    /// the flat transcript is typed.
    #[tokio::test]
    async fn dictation_types_the_paragraphs_only_when_asked() {
        let wav = crate::audio::wav::encode_wav(&[300i16; 16_000]).unwrap();
        let body = r#"{"results": {"channels": [{"alternatives": [{
            "transcript": "one two three four",
            "paragraphs": {"transcript": "\none two\n\nthree four"}
        }]}]}}"#;
        for (paragraphs, want_text) in [
            (false, "one two three four"),
            (true, "one two\n\nthree four"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend = DeepgramRestBackend {
                format: DeepgramFormat {
                    paragraphs,
                    ..DeepgramFormat::default()
                },
                ..local_backend(&listener)
            };
            let server = tokio::spawn(serve_once(listener, body));
            let text = backend
                .transcribe(&wav, &query_config("nova-3", &[]))
                .await
                .unwrap_or_else(|e| panic!("paragraphs = {paragraphs}: {e}"));
            assert_eq!(text, want_text, "paragraphs = {paragraphs}");
            let request = server.await.unwrap();
            let line = request.head.lines().next().unwrap();
            assert_eq!(
                line.contains("paragraphs=true"),
                paragraphs,
                "paragraphs = {paragraphs}: {line}"
            );
        }
    }

    /// The vocabulary goes as one trimmed `keyterm` per usable entry, and not
    /// at all on a model that rejects the parameter.
    #[test]
    fn build_query_params_sends_the_usable_vocabulary_as_keyterms() {
        let cases: [(&str, &str, &[&str], &[&str]); 5] = [
            (
                "one keyterm per entry",
                "nova-3",
                &["whisrs", "GNOME Shell"],
                &["whisrs", "GNOME Shell"],
            ),
            // nova-2 answers 400 INVALID_QUERY_PARAMETER when `keyterm` is
            // present, so a vocabulary set alongside an older model must be
            // dropped rather than break every request.
            ("model without keyterm", "nova-2", &["whisrs"], &[]),
            ("no vocabulary", "nova-3", &[], &[]),
            // `whisrs config` strips these, but a hand-edited config.toml can
            // hold them and a bare `keyterm=` is not a term.
            (
                "blank entries",
                "nova-3",
                &["whisrs", "", "  ", "\t"],
                &["whisrs"],
            ),
            ("trimmed", "nova-3", &["  GNOME Shell  "], &["GNOME Shell"]),
        ];
        for (name, model, terms, want) in cases {
            let config = query_config(model, terms);
            let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
            assert_eq!(keyterm_values(&params), want, "{name}");
        }
    }

    #[test]
    fn effective_keyterms_is_what_build_query_params_puts_on_the_wire() {
        // Blanks cost nothing: charged against the budget and filtered
        // afterwards, they would make the advertised count and the wire
        // disagree.
        let mut terms: Vec<String> = vec!["   ".to_string(); 200];
        terms.extend((0..1000).map(|i| format!("term{i:04}")));

        let config = owned_query_config("nova-3", &terms);
        let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
        let sent = keyterm_values(&params);
        let advertised = effective_keyterms(&terms);

        assert_eq!(
            sent, advertised,
            "the advertised list must be the list on the wire"
        );
        assert!(
            sent.iter().all(|t| !t.trim().is_empty()),
            "a blank entry reached the wire: {sent:?}"
        );
        assert_eq!(
            sent[0], "term0000",
            "blanks must not shift which real terms are kept"
        );
        // Blanks cost nothing, so the real terms get the whole budget: the same
        // 1000 terms with no blanks in front produce exactly the same list.
        let without_blanks: Vec<String> = (0..1000).map(|i| format!("term{i:04}")).collect();
        assert_eq!(
            advertised,
            effective_keyterms(&without_blanks),
            "blank entries still consumed budget"
        );
    }

    #[test]
    fn effective_keyterms_caps_the_word_count_before_the_byte_budget() {
        // Staying under 200 terms does not keep a byte-legal vocabulary inside
        // Deepgram's 500-token cap, and this is the counterexample. 400 copies
        // of "ab cd ef" stop at 195 terms on the byte budget alone: under the
        // term cap, at 4095 of 4096 bytes, and carrying at least 585
        // whitespace-delimited words. `KEYTERM_MAX_WORDS` is what actually
        // bounds it.
        let terms: Vec<String> = vec!["ab cd ef".to_string(); 400];

        // What the other two limits alone would have allowed.
        let cost = KEYTERM_PARAM_OVERHEAD + keyterm_encoded_cost("ab cd ef");
        let byte_bound = KEYTERM_QUERY_BUDGET_BYTES / cost;
        assert!(
            byte_bound < KEYTERM_MAX_TERMS,
            "fixture must be byte-bound below the term cap, got {byte_bound}"
        );
        assert!(
            byte_bound * 3 > 500,
            "fixture must blow the 500-token cap without the word limit: {} words",
            byte_bound * 3
        );

        let effective = effective_keyterms(&terms);
        assert_eq!(
            effective.len(),
            KEYTERM_MAX_WORDS / 3,
            "the word limit, not the byte budget, must be what bites"
        );
        let words: usize = effective.iter().map(|t| t.split_whitespace().count()).sum();
        assert!(
            words <= KEYTERM_MAX_WORDS,
            "sent {words} words, over the {KEYTERM_MAX_WORDS} cap"
        );

        // And the wire carries exactly the effective terms.
        let config = owned_query_config("nova-3", &terms);
        let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
        let sent = keyterm_values(&params);
        assert_eq!(sent.len(), effective.len());
    }

    #[test]
    fn one_oversized_term_does_not_discard_the_rest_of_the_vocabulary() {
        // A `break` on the first term that does not fit would let a single
        // pathological entry discard everything behind it. Skipping the misfit
        // and continuing is what makes the outcome independent of where the
        // long term sits.
        let long = "x".repeat(5000);
        let first = vec![long.clone(), "whisrs".to_string(), "Hyprland".to_string()];
        let last = vec!["whisrs".to_string(), "Hyprland".to_string(), long];

        assert!(
            KEYTERM_PARAM_OVERHEAD + keyterm_encoded_cost(&"x".repeat(5000))
                > KEYTERM_QUERY_BUDGET_BYTES,
            "the fixture term must not fit on its own"
        );
        assert_eq!(effective_keyterms(&first), vec!["whisrs", "Hyprland"]);
        assert_eq!(effective_keyterms(&last), vec!["whisrs", "Hyprland"]);

        let config = owned_query_config("nova-3", &first);
        let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
        assert_eq!(keyterm_values(&params), vec!["whisrs", "Hyprland"]);
    }

    #[test]
    fn unsupported_model_notice_uses_the_same_emptiness_test_as_the_rest_of_the_file() {
        // A blanks-only vocabulary has no usable terms, so there is no
        // "ignoring 0 vocabulary term(s)" notice.
        let blanks = ["".to_string(), "  ".to_string(), "\t".to_string()];
        assert_eq!(unsupported_model_keyterm_notice("nova-2", &blanks), None);
        assert_eq!(unsupported_model_keyterm_notice("nova-2", &[]), None);

        let notice =
            unsupported_model_keyterm_notice("nova-2", &["whisrs".to_string(), "   ".to_string()])
                .expect("a real term must be reported");
        assert!(
            notice.contains("ignoring 1 vocabulary term(s)"),
            "blank entries must not be counted: {notice}"
        );
        assert!(notice.contains("nova-2"), "the notice must name the model");
    }

    #[test]
    fn keyterm_cost_charges_three_bytes_for_anything_either_encoder_escapes() {
        // `~` is the trap: RFC 3986 leaves it raw (so `percent_encode` charges
        // 1) but `reqwest.query()` form-encodes it to `%7E`. Costing with
        // `percent_encode` let a `~`-heavy vocabulary put ~2x the counted bytes
        // on the REST request line, right back on the ~8KB ceiling.
        assert_eq!(keyterm_encoded_cost("~~~~~~~~"), 24);
        assert_eq!(percent_encode("~~~~~~~~").len(), 8, "RFC 3986 leaves ~ raw");
        // Space is charged as `%20`, not the shorter form-encoded `+`.
        assert_eq!(keyterm_encoded_cost("GNOME Shell"), 13);
        // The unreserved set both encoders agree on stays at one byte each.
        assert_eq!(keyterm_encoded_cost("nova-3_v.1"), 10);
    }

    #[test]
    fn keyterm_budget_is_not_overrun_by_a_tilde_heavy_vocabulary() {
        // 300 copies of `~~~~~~~~`: the whole point is that what the budget
        // counts is an upper bound on what the form-encoding REST path emits.
        let terms: Vec<String> = vec!["~~~~~~~~".to_string(); 300];
        let effective = effective_keyterms(&terms);
        let counted: usize = effective
            .iter()
            .map(|t| KEYTERM_PARAM_OVERHEAD + keyterm_encoded_cost(t))
            .sum();
        // What reqwest's form encoding actually puts on the REST request line.
        let form_encoded: usize = effective
            .iter()
            .map(|t| KEYTERM_PARAM_OVERHEAD + t.len() * "%7E".len())
            .sum();
        assert!(
            form_encoded <= counted,
            "REST carries {form_encoded} bytes but the budget only counted {counted}"
        );
        assert!(
            counted <= KEYTERM_QUERY_BUDGET_BYTES,
            "counted {counted} bytes, over the {KEYTERM_QUERY_BUDGET_BYTES} budget"
        );
    }

    #[test]
    fn effective_keyterms_caps_the_term_count_well_inside_the_byte_budget() {
        // Deepgram's real limit is 500 tokens, which the byte budget does not
        // bound. These terms are short enough that the first 200 of them use
        // barely half the byte budget, so if `KEYTERM_MAX_TERMS` were not
        // enforced the byte budget would let ~315 through instead of 200.
        let terms: Vec<String> = (0..500).map(|i| format!("t{i:03}")).collect();
        let bytes: usize = terms
            .iter()
            .take(KEYTERM_MAX_TERMS)
            .map(|t| KEYTERM_PARAM_OVERHEAD + keyterm_encoded_cost(t))
            .sum();
        assert!(
            bytes < KEYTERM_QUERY_BUDGET_BYTES,
            "fixture must be inside the byte budget so the term cap is what fires"
        );
        assert_eq!(effective_keyterms(&terms).len(), KEYTERM_MAX_TERMS);

        let config = owned_query_config("nova-3", &terms);
        let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
        let sent = keyterm_values(&params);
        assert_eq!(sent.len(), KEYTERM_MAX_TERMS);
    }

    #[test]
    fn build_query_string_percent_encodes_values() {
        // The streaming URI is assembled from these params by hand, so the
        // encoding has to survive the join, not just `percent_encode`.
        let config = query_config("nova-3", &["GNOME Shell"]);
        let params = build_query_params(&config, &DeepgramFormat::default(), &[]);
        let query = build_query_string(&params);
        assert!(
            query.contains("keyterm=GNOME%20Shell"),
            "multi-word keyterm must be percent-encoded: {query}"
        );
        assert!(
            !query.contains("GNOME Shell"),
            "raw space left in the query string: {query}"
        );
        assert!(
            query.contains("model=nova-3"),
            "the fixed params must survive encoding: {query}"
        );
    }

    /// Trimmed from a real nova-3 `/v1/listen?utterances=true&smart_format=true`
    /// response.
    const UTTERANCES_BODY: &str = r#"{
        "metadata": {"request_id": "x", "duration": 9.5, "channels": 1},
        "results": {
            "channels": [{"alternatives": [{"transcript": "Hi team. Let's start.", "confidence": 0.99,
                "words": []}]}],
            "utterances": [
                {"start": 0.32, "end": 1.1, "confidence": 0.98, "channel": 0,
                 "transcript": "Hi team.", "id": "a",
                 "words": [
                    {"word": "hi", "start": 0.32, "end": 0.6, "confidence": 0.9, "punctuated_word": "Hi"},
                    {"word": "team", "start": 0.6, "end": 1.1, "confidence": 0.9, "punctuated_word": "team."}
                 ]},
                {"start": 4.0, "end": 5.25, "confidence": 0.97, "channel": 0,
                 "transcript": "Let's start.", "id": "b", "speaker": 1,
                 "words": [
                    {"word": "let's", "start": 4.0, "end": 4.6, "confidence": 0.9, "punctuated_word": "Let's", "speaker": 1},
                    {"word": "start", "start": 4.6, "end": 5.25, "confidence": 0.9, "punctuated_word": "start.", "speaker": 1}
                 ]},
                {"start": 7.0, "end": 7.2, "confidence": 0.1, "channel": 0,
                 "transcript": "", "id": "c", "words": []}
            ]
        }
    }"#;

    #[test]
    fn parse_utterances_into_segments() {
        let t = parse_utterances(UTTERANCES_BODY).unwrap();
        assert_eq!(t.segments.len(), 2, "blank utterances are dropped");
        assert_eq!((t.segments[0].start_ms, t.segments[0].end_ms), (320, 1100));
        assert_eq!(t.segments[0].text, "Hi team.");
        let words = t.segments[0].words.as_ref().unwrap();
        assert_eq!(words[1].text, "team.", "punctuated_word wins");
        assert_eq!(t.segments[1].speaker.as_deref(), Some("1"));
        assert_eq!(t.segments[1].start_ms, 4000);
    }

    #[test]
    fn parse_utterances_without_utterances_uses_the_channel() {
        let body = r#"{"results": {"channels": [{"alternatives": [{"transcript": "hello",
            "words": [{"word": "hello", "start": 1.5, "end": 2.0}]}]}]}}"#;
        let t = parse_utterances(body).unwrap();
        assert_eq!(t.segments.len(), 1);
        assert_eq!((t.segments[0].start_ms, t.segments[0].end_ms), (1500, 2000));

        let silent = r#"{"results": {"channels": [{"alternatives": [{"transcript": ""}]}]}}"#;
        assert!(parse_utterances(silent).unwrap().segments.is_empty());
    }

    #[test]
    fn segment_query_asks_for_utterances_and_keeps_keyterms() {
        let config = query_config("nova-3", &["whisrs"]);
        let params = build_query_params(&config, &DeepgramFormat::default(), SEGMENT_QUERY_EXTRA);
        assert!(params.contains(&("utterances", "true")));
        assert!(params.contains(&("smart_format", "true")));
        assert_eq!(keyterm_values(&params), ["whisrs"]);
        // Dictation's params stay without it.
        assert!(
            !build_query_params(&config, &DeepgramFormat::default(), &[])
                .contains(&("utterances", "true"))
        );
    }

    /// A backend that posts to the local server on `listener`.
    fn local_backend(listener: &tokio::net::TcpListener) -> DeepgramRestBackend {
        DeepgramRestBackend::with_url(
            "test-key".to_string(),
            format!("http://{}/v1/listen", listener.local_addr().unwrap()),
        )
    }

    fn diarized(model: &str) -> TranscriptionConfig {
        TranscriptionConfig {
            diarize: true,
            vad: Default::default(),
            ..query_config(model, &[])
        }
    }

    /// A recording request that asks for speakers carries
    /// `diarize_model=latest` and never `diarize=true` (Deepgram rejects
    /// both together). One that does not ask, a Whisper model (Deepgram
    /// cannot diarize with it), and the params dictation and the live
    /// socket build (`build_query_params` without the recording extras)
    /// carry neither.
    #[test]
    fn only_a_recording_request_for_speakers_asks_for_them() {
        let diarize_params = |params: &[(&str, &str)]| -> Vec<(String, String)> {
            params
                .iter()
                .filter(|(k, _)| k.starts_with("diarize"))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let config = diarized("nova-3");
        let params = build_query_params(
            &config,
            &DeepgramFormat::default(),
            segment_query_extra(&config),
        );
        assert_eq!(
            diarize_params(&params),
            [("diarize_model".to_string(), "latest".to_string())]
        );
        assert!(params.contains(&("utterances", "true")));

        let plain = query_config("nova-3", &[]);
        let params = build_query_params(
            &plain,
            &DeepgramFormat::default(),
            segment_query_extra(&plain),
        );
        assert!(diarize_params(&params).is_empty());
        let whisper = diarized("whisper-large");
        assert!(diarize_params(&build_query_params(
            &whisper,
            &DeepgramFormat::default(),
            segment_query_extra(&whisper)
        ))
        .is_empty());
        // Dictation REST and the WebSocket add their own extras to these.
        assert!(diarize_params(&build_query_params(
            &config,
            &DeepgramFormat::default(),
            &[]
        ))
        .is_empty());
        assert!(supports_diarization("nova-2-meeting"));
        assert!(supports_diarization("base"));
        assert!(!supports_diarization("whisper-medium"));
    }

    /// A pre-recorded response with diarization, in the shape of
    /// Deepgram's documentation: `speaker` and `speaker_confidence` on
    /// every word, `speaker` on every utterance.
    const DIARIZED_BODY: &str = r#"{
        "metadata": {"request_id": "test", "duration": 2.6, "channels": 1},
        "results": {
            "channels": [{"alternatives": [{
                "transcript": "hello there how are you fine thanks",
                "confidence": 0.98,
                "words": [
                    {"word": "hello", "start": 0.3, "end": 0.6, "confidence": 0.99,
                     "speaker": 0, "speaker_confidence": 0.91, "punctuated_word": "Hello"},
                    {"word": "there", "start": 0.6, "end": 1.0, "confidence": 0.99,
                     "speaker": 0, "speaker_confidence": 0.9, "punctuated_word": "there."}
                ]
            }]}],
            "utterances": [
                {"start": 0.3, "end": 1.0, "confidence": 0.99, "channel": 0,
                 "transcript": "Hello there.", "speaker": 0, "id": "u1",
                 "words": [
                    {"word": "hello", "start": 0.3, "end": 0.6, "confidence": 0.99,
                     "speaker": 0, "speaker_confidence": 0.91, "punctuated_word": "Hello"},
                    {"word": "there", "start": 0.6, "end": 1.0, "confidence": 0.99,
                     "speaker": 0, "speaker_confidence": 0.9, "punctuated_word": "there."}
                 ]},
                {"start": 1.1, "end": 1.8, "confidence": 0.97, "channel": 0,
                 "transcript": "How are you?", "speaker": 1, "id": "u2",
                 "words": [
                    {"word": "how", "start": 1.1, "end": 1.3, "confidence": 0.98,
                     "speaker": 1, "speaker_confidence": 0.8, "punctuated_word": "How"},
                    {"word": "are", "start": 1.3, "end": 1.5, "confidence": 0.98,
                     "speaker": 1, "speaker_confidence": 0.8, "punctuated_word": "are"},
                    {"word": "you", "start": 1.5, "end": 1.8, "confidence": 0.98,
                     "speaker": 1, "speaker_confidence": 0.8, "punctuated_word": "you?"}
                 ]},
                {"start": 1.9, "end": 2.4, "confidence": 0.96, "channel": 0,
                 "transcript": "Fine, thanks.", "speaker": 0, "id": "u3",
                 "words": [
                    {"word": "fine", "start": 1.9, "end": 2.1, "confidence": 0.97,
                     "speaker": 0, "speaker_confidence": 0.85, "punctuated_word": "Fine,"},
                    {"word": "thanks", "start": 2.1, "end": 2.4, "confidence": 0.97,
                     "speaker": 0, "speaker_confidence": 0.85, "punctuated_word": "thanks."}
                 ]}
            ]
        }
    }"#;

    #[test]
    fn diarized_utterances_keep_their_speakers() {
        let t = parse_utterances(DIARIZED_BODY).unwrap();
        let lines: Vec<(u64, u64, &str, Option<&str>)> = t
            .segments
            .iter()
            .map(|s| (s.start_ms, s.end_ms, s.text.as_str(), s.speaker.as_deref()))
            .collect();
        assert_eq!(
            lines,
            [
                (300, 1000, "Hello there.", Some("0")),
                (1100, 1800, "How are you?", Some("1")),
                (1900, 2400, "Fine, thanks.", Some("0")),
            ]
        );
        let words: Vec<(&str, Option<&str>)> = t.segments[1]
            .words
            .as_ref()
            .unwrap()
            .iter()
            .map(|w| (w.text.as_str(), w.speaker.as_deref()))
            .collect();
        assert_eq!(
            words,
            [("How", Some("1")), ("are", Some("1")), ("you?", Some("1"))]
        );
    }

    /// On the wire: the recording request asks for speakers, dictation's
    /// request with the same config does not.
    #[tokio::test]
    async fn the_wire_asks_for_speakers_only_on_recording_requests() {
        let config = diarized("nova-3");
        let wav = crate::audio::wav::encode_wav(&[300i16; 16_000]).unwrap();
        let request_line = |request: &crate::transcription::test_server::Request| {
            request.head.lines().next().unwrap().to_string()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = local_backend(&listener);
        let server = tokio::spawn(serve_once(listener, DIARIZED_BODY));
        let t = backend.transcribe_segments(&wav, &config).await.unwrap();
        assert_eq!(t.segments[1].speaker.as_deref(), Some("1"));
        let line = request_line(&server.await.unwrap());
        assert!(line.contains("&diarize_model=latest"), "{line}");
        assert!(!line.contains("diarize=true"), "{line}");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = local_backend(&listener);
        let server = tokio::spawn(serve_once(
            listener,
            r#"{"results": {"channels": [{"alternatives": [{"transcript": "hi"}]}]}}"#,
        ));
        assert_eq!(backend.transcribe(&wav, &config).await.unwrap(), "hi");
        let line = request_line(&server.await.unwrap());
        assert!(!line.contains("diarize"), "{line}");
    }

    /// 1.25 s of a 16 kHz tone: the samples, and the WAV that holds them.
    fn tone_wav() -> (Vec<i16>, Vec<u8>) {
        let samples: Vec<i16> = (0..20_000)
            .map(|i| ((i as f64 * 0.17).sin() * 6000.0) as i16)
            .collect();
        let wav = crate::audio::wav::encode_wav(&samples).unwrap();
        (samples, wav)
    }

    // FLAC needs the encoder, which comes with the recording feature.
    #[cfg(feature = "recording")]
    #[tokio::test]
    async fn recording_chunks_upload_as_flac() {
        let config = query_config("nova-3", &[]);
        let (samples, wav) = tone_wav();

        // The streaming backend hands recordings to this REST path in one line.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = local_backend(&listener);
        let server = tokio::spawn(serve_once(
            listener,
            r#"{"results": {"utterances": [{"start": 0.0, "end": 1.0, "transcript": "hi"}]}}"#,
        ));
        let t = backend.transcribe_segments(&wav, &config).await.unwrap();
        assert_eq!(t.segments.len(), 1);
        let request = server.await.unwrap();
        assert_eq!(request.header("content-type"), Some("audio/flac"));
        assert!(request.body.starts_with(b"fLaC"));
        // Lossless: the body decodes to the samples the WAV held.
        let decoded: Vec<i16> = claxon::FlacReader::new(&request.body[..])
            .unwrap()
            .samples()
            .map(|s| s.unwrap() as i16)
            .collect();
        assert_eq!(decoded, samples);
    }

    /// Dictation goes as `[audio] upload_format` says, labelled by
    /// `Content-Type`: WAV, or Ogg Opus in a build with the encoder.
    #[tokio::test]
    async fn dictation_uploads_in_the_configured_format() {
        use crate::config::UploadCodec;

        let (_, wav) = tone_wav();
        let ogg = cfg!(feature = "opus");
        for (upload, expect_ogg) in [
            (None, false),
            (Some(UploadCodec::Wav), false),
            (Some(UploadCodec::Opus), ogg),
        ] {
            let config = TranscriptionConfig {
                upload,
                ..query_config("nova-3", &[])
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backend = local_backend(&listener);
            let server = tokio::spawn(serve_once(
                listener,
                r#"{"results": {"channels": [{"alternatives": [{"transcript": "hi"}]}]}}"#,
            ));
            assert_eq!(backend.transcribe(&wav, &config).await.unwrap(), "hi");
            let request = server.await.unwrap();
            if expect_ogg {
                assert_eq!(request.header("content-type"), Some("audio/ogg"));
                assert!(request.body.starts_with(b"OggS"));
            } else {
                assert_eq!(request.header("content-type"), Some("audio/wav"));
                assert_eq!(request.body, wav);
            }
        }
    }
    /// A Cloudflare origin timeout (524) on a recording chunk is retried on the
    /// server-error schedule, here with short stand-ins for its waits.
    #[tokio::test]
    async fn a_524_is_retried_until_the_chunk_goes_through() {
        let config = query_config("nova-3", &[]);
        let wav = crate::audio::wav::encode_wav(&[300i16; 16_000]).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend = local_backend(&listener);
        let server = tokio::spawn(serve_responses(
            listener,
            vec![
                (524, "error code: 524"),
                (
                    200,
                    r#"{"results": {"utterances": [{"start": 0.0, "end": 1.0, "transcript": "hi"}]}}"#,
                ),
            ],
        ));
        let quick = [std::time::Duration::from_millis(1); 3];
        let t = retry_transient(RATE_LIMIT_BUDGET, &quick, || {
            backend.transcribe_segments(&wav, &config)
        })
        .await
        .unwrap();
        assert_eq!(t.segments[0].text, "hi");
        assert_eq!(server.await.unwrap().len(), 2);
    }
}
