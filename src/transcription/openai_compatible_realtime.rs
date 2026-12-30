//! External OpenAI-compatible realtime transcription backend.
//!
//! This wrapper keeps provider-specific config validation at the repo boundary
//! while delegating the actual websocket protocol to the shared engine.

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::audio::AudioChunk;

use super::openai_realtime_protocol::{
    OpenAiRealtimeProfile, OpenAiRealtimeProtocolEngine, RealtimeEngineConfig, TurnDetectionMode,
};
use super::{
    DraftStream, StreamEvent, StreamOutput, StreamText, TranscriptionBackend, TranscriptionConfig,
};

/// External OpenAI-compatible realtime backend.
#[derive(Debug)]
pub struct OpenAiCompatibleRealtimeBackend {
    url: String,
    endpoint_display: String,
    auth_bearer: Option<String>,
    profile: OpenAiRealtimeProfile,
    turn_detection: TurnDetectionMode,
    model: String,
    final_completion_timeout: Option<std::time::Duration>,
}

impl OpenAiCompatibleRealtimeBackend {
    /// Create a new external realtime backend from validated config values.
    pub fn new(
        url: String,
        model: String,
        profile: String,
        turn_detection: String,
        api_key: Option<String>,
    ) -> anyhow::Result<Self> {
        let url = url.trim().to_string();
        if url.is_empty() {
            anyhow::bail!("openai-compatible realtime URL cannot be empty");
        }

        let parsed_url = reqwest::Url::parse(&url)
            .map_err(|e| anyhow::anyhow!("invalid openai-compatible realtime URL: {e}"))?;
        match parsed_url.scheme() {
            "ws" | "wss" => {}
            scheme => {
                anyhow::bail!(
                    "openai-compatible realtime URL must use ws:// or wss://, got {scheme}://"
                );
            }
        }

        let model = model.trim().to_string();
        if model.is_empty() {
            anyhow::bail!("openai-compatible realtime model cannot be empty");
        }

        let profile = OpenAiRealtimeProfile::parse(profile.trim())?;
        if !matches!(
            profile,
            OpenAiRealtimeProfile::Lemonade | OpenAiRealtimeProfile::LlamaCpp
        ) {
            anyhow::bail!(
                "openai-compatible realtime backend supports only the 'lemonade' and 'llamacpp' profiles"
            );
        }

        let turn_detection = TurnDetectionMode::parse(turn_detection.trim())?;
        let auth_bearer = api_key
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty());

        Ok(Self {
            endpoint_display: sanitize_endpoint_display(&parsed_url),
            url,
            auth_bearer,
            profile,
            turn_detection,
            model,
            final_completion_timeout: None,
        })
    }

    // Keep the config-owned model as a fallback so direct unit tests or future
    // callers do not have to manually duplicate it into TranscriptionConfig.
    fn request_for_call(&self, request: &TranscriptionConfig) -> TranscriptionConfig {
        let mut request = request.clone();
        if request.model.trim().is_empty() {
            request.model = self.model.clone();
        }
        request
    }

    fn engine(&self) -> OpenAiRealtimeProtocolEngine {
        OpenAiRealtimeProtocolEngine::new(RealtimeEngineConfig {
            url: self.url.clone(),
            endpoint_display: self.endpoint_display.clone(),
            auth_bearer: self.auth_bearer.clone(),
            host_header: None,
            profile: self.profile,
            turn_detection: self.turn_detection,
            languages: Vec::new(),
            final_completion_timeout: self.final_completion_timeout,
        })
    }

    #[cfg(test)]
    fn with_final_completion_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.final_completion_timeout = Some(timeout);
        self
    }
}

fn sanitize_endpoint_display(url: &reqwest::Url) -> String {
    let mut sanitized = url.clone();
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    sanitized.to_string()
}

#[async_trait]
impl DraftStream for OpenAiCompatibleRealtimeBackend {
    async fn transcribe_drafts(
        &self,
        audio_rx: mpsc::Receiver<AudioChunk>,
        events: mpsc::Sender<StreamEvent>,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        let request = self.request_for_call(config);
        self.engine()
            .stream(audio_rx, StreamOutput::Drafts(events), &request)
            .await
    }
}

#[async_trait]
impl TranscriptionBackend for OpenAiCompatibleRealtimeBackend {
    async fn transcribe(
        &self,
        audio: &[u8],
        config: &TranscriptionConfig,
    ) -> anyhow::Result<String> {
        let request = self.request_for_call(config);
        self.engine().transcribe(audio, &request).await
    }

    async fn transcribe_stream(
        &self,
        audio_rx: mpsc::Receiver<AudioChunk>,
        text_tx: mpsc::Sender<String>,
        config: &TranscriptionConfig,
    ) -> anyhow::Result<()> {
        let request = self.request_for_call(config);
        self.engine()
            .transcribe_stream(audio_rx, text_tx, &request)
            .await
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn draft_stream(&self) -> Option<&dyn DraftStream> {
        (self.profile == OpenAiRealtimeProfile::Lemonade).then_some(self)
    }

    // Statically false for both profiles this backend accepts, exactly like
    // Deepgram. Neither wire format carries a prompt: `session_update` builds
    // `LemonadeSessionUpdate::new(model, turn_detection)` for `Lemonade`, and
    // `LlamaCppSessionUpdate::new`, which carries only the model, the turn
    // detection and the input rate, for `LlamaCpp`. The engine passes
    // `request.prompt` down, but both drop it on the floor, so a non-empty
    // `[general] vocabulary` here would otherwise get real transcripts
    // discarded as echoes of a prompt that was never sent.
    fn sends_prompt(&self, _config: &TranscriptionConfig) -> bool {
        false
    }

    // Whatever the configured profile's delta mode implies: `lemonade` sends
    // completed utterances, `llamacpp` sends append-only fragments.
    fn stream_text(&self) -> StreamText {
        self.profile.stream_text()
    }

    // Live-only: a recording needs a batch backend.
    async fn transcribe_segments(
        &self,
        _audio: &[u8],
        _config: &TranscriptionConfig,
    ) -> anyhow::Result<super::Transcript> {
        Err(super::live_only_error("openai-compatible-realtime"))
    }

    // Never chunked: `transcribe_segments` always errors.
    fn max_segment_chunk_secs(&self, _config: &TranscriptionConfig) -> Option<u32> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio::time::{sleep, timeout, Duration};
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::{error::ProtocolError, Error, Message};

    const LOCAL_URL: &str = "ws://localhost:1234/realtime";

    /// A Lemonade backend on `url` with server VAD and no key.
    fn lemonade(url: &str) -> OpenAiCompatibleRealtimeBackend {
        OpenAiCompatibleRealtimeBackend::new(
            url.to_string(),
            "Whisper-Tiny".to_string(),
            "lemonade".to_string(),
            "server-vad".to_string(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn new_rejects_an_unusable_config() {
        for (name, args, want) in [
            (
                "empty URL",
                ["", "Whisper-Tiny", "lemonade", "server-vad"],
                "URL cannot be empty",
            ),
            (
                "http URL",
                [
                    "http://localhost:1234/realtime",
                    "Whisper-Tiny",
                    "lemonade",
                    "server-vad",
                ],
                "ws:// or wss://",
            ),
            (
                "blank model",
                [LOCAL_URL, "  ", "lemonade", "server-vad"],
                "model cannot be empty",
            ),
            (
                "openai profile",
                [LOCAL_URL, "Whisper-Tiny", "openai", "server-vad"],
                "supports only the 'lemonade' and 'llamacpp' profiles",
            ),
            (
                "unknown profile",
                [LOCAL_URL, "Whisper-Tiny", "bogus", "server-vad"],
                "unsupported OpenAI-compatible realtime profile 'bogus'",
            ),
            (
                "unknown turn detection",
                [LOCAL_URL, "Whisper-Tiny", "lemonade", "bogus"],
                "unsupported turn detection",
            ),
        ] {
            let [url, model, profile, turn_detection] = args.map(str::to_string);
            let Err(err) =
                OpenAiCompatibleRealtimeBackend::new(url, model, profile, turn_detection, None)
            else {
                panic!("{name}: accepted");
            };
            assert!(err.to_string().contains(want), "{name}: {err}");
        }
    }

    /// `lemonade` forwards completed utterances, so queued ones need a space
    /// between them; `llamacpp` forwards append deltas as they arrive. Neither
    /// wire format has a prompt field, so the echo filter stays off for both.
    #[test]
    fn accepted_profiles_pick_stream_text_and_send_no_prompt() {
        for (profile, expected, stream_text) in [
            (
                "lemonade",
                OpenAiRealtimeProfile::Lemonade,
                StreamText::Phrases,
            ),
            (
                "llamacpp",
                OpenAiRealtimeProfile::LlamaCpp,
                StreamText::Fragments,
            ),
        ] {
            let backend = OpenAiCompatibleRealtimeBackend::new(
                "ws://localhost:1234/realtime".to_string(),
                "Whisper-Tiny".to_string(),
                profile.to_string(),
                "server-vad".to_string(),
                None,
            )
            .unwrap_or_else(|e| panic!("{profile}: {e}"));

            assert_eq!(backend.profile, expected, "{profile}: profile");
            assert_eq!(
                backend.draft_stream().is_some(),
                profile == "lemonade",
                "{profile}: drafts"
            );
            assert_eq!(backend.stream_text(), stream_text, "{profile}: stream text");
            assert!(
                !backend.sends_prompt(&test_request()),
                "{profile}: sends no prompt"
            );
        }
    }

    #[test]
    fn trims_optional_bearer_and_sanitizes_endpoint_display() {
        let backend = OpenAiCompatibleRealtimeBackend::new(
            "ws://user:secret@localhost:1234/realtime".to_string(),
            "Whisper-Tiny".to_string(),
            "lemonade".to_string(),
            "manual-commit".to_string(),
            Some("  test-token  ".to_string()),
        )
        .unwrap();

        assert_eq!(backend.auth_bearer.as_deref(), Some("test-token"));
        assert_eq!(
            backend.endpoint_display,
            "ws://localhost:1234/realtime".to_string()
        );
        assert_eq!(backend.turn_detection, TurnDetectionMode::ManualCommit);
    }

    #[test]
    fn falls_back_to_configured_model_when_request_model_is_blank() {
        let backend = lemonade(LOCAL_URL);

        let request = backend.request_for_call(&TranscriptionConfig {
            language: "auto".to_string(),
            model: "   ".to_string(),
            prompt: None,
            keyterms: Vec::new(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload: None,
        });

        assert_eq!(request.model, "Whisper-Tiny");
    }

    #[test]
    fn supports_streaming_is_true() {
        let backend = lemonade(LOCAL_URL);

        assert!(backend.supports_streaming());
    }

    fn test_request() -> TranscriptionConfig {
        TranscriptionConfig {
            language: "auto".to_string(),
            model: "Whisper-Tiny".to_string(),
            prompt: None,
            keyterms: Vec::new(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload: None,
        }
    }

    async fn recv_json(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ) -> Value {
        let msg = ws.next().await.unwrap().unwrap();
        let Message::Text(text) = msg else {
            panic!("expected text message, got {msg:?}");
        };
        serde_json::from_str(&text).unwrap()
    }

    fn untagged_delta(delta: &str) -> Value {
        serde_json::json!({
            "type": "conversation.item.input_audio_transcription.delta",
            "delta": delta
        })
    }

    fn delta(item_id: &str, delta: &str) -> Value {
        let mut event = untagged_delta(delta);
        event["item_id"] = item_id.into();
        event
    }

    fn untagged(transcript: &str) -> Value {
        serde_json::json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "transcript": transcript
        })
    }

    fn completed(item_id: &str, transcript: &str) -> Value {
        let mut event = untagged(transcript);
        event["item_id"] = item_id.into();
        event
    }

    fn buffer(event: &str) -> Value {
        serde_json::json!({ "type": format!("input_audio_buffer.{event}") })
    }

    enum CloseAt {
        WhileStreaming,
        AfterCommit,
    }

    #[derive(Default)]
    struct StreamCase {
        name: &'static str,
        profile: &'static str,
        /// Server events sent while the audio is still streaming.
        live: Vec<Value>,
        typed_live: &'static [&'static str],
        drafts: Option<Vec<StreamEvent>>,
        draft_tail: Vec<StreamEvent>,
        /// Server events sent in reply to the end-of-stream commit.
        after_commit: Vec<Value>,
        /// How long the server stays quiet after the first of those events.
        quiet_after_first: Duration,
        close: Option<CloseAt>,
        typed_tail: &'static [&'static str],
        session_rate: Option<u32>,
        error: Option<&'static str>,
    }

    #[tokio::test]
    async fn mock_ws_types_live_text_and_waits_for_pending_finals_after_commit() {
        use StreamEvent::{Draft, Final};
        let lemonade = || StreamCase {
            profile: "lemonade",
            ..Default::default()
        };
        let cases = [
            StreamCase {
                name: "server closes during a draft after a final",
                live: vec![completed("a", "first"), delta("b", "unfinished")],
                drafts: Some(vec![Final("first".into()), Draft("unfinished".into())]),
                close: Some(CloseAt::WhileStreaming),
                error: Some("closed while audio was still streaming"),
                ..lemonade()
            },
            StreamCase {
                name: "server closes after stop with no pending draft",
                live: vec![completed("a", "first")],
                drafts: Some(vec![Final("first".into())]),
                close: Some(CloseAt::AfterCommit),
                ..lemonade()
            },
            StreamCase {
                name: "draft and final after commit stay on one line",
                drafts: Some(vec![]),
                after_commit: vec![
                    buffer("committed"),
                    untagged_delta("team\r\n mee"),
                    untagged("team\n meeting.\n"),
                ],
                draft_tail: vec![Draft("team mee".into()), Final("team meeting.".into())],
                ..lemonade()
            },
            StreamCase {
                name: "tail revised after commit with a pending earlier turn",
                live: vec![buffer("speech_stopped"), untagged_delta("t")],
                drafts: Some(vec![Draft("t".into())]),
                after_commit: vec![
                    buffer("committed"),
                    untagged_delta("tai"),
                    untagged("first"),
                    untagged("tail"),
                ],
                draft_tail: vec![
                    Draft("tai".into()),
                    Final("first".into()),
                    Draft("tai".into()),
                    Final("tail".into()),
                ],
                ..lemonade()
            },
            StreamCase {
                name: "committed draft after a previous final gets the full wait",
                live: vec![completed("a", "first"), delta("b", "tai")],
                drafts: Some(vec![Final("first".into()), Draft("tai".into())]),
                after_commit: vec![buffer("committed"), completed("b", "tail")],
                quiet_after_first: Duration::from_millis(2500),
                draft_tail: vec![Final("tail".into())],
                ..lemonade()
            },
            StreamCase {
                name: "prior completion before commit acknowledgement preserves the draft",
                live: vec![delta("b", "tai")],
                drafts: Some(vec![Draft("tai".into())]),
                after_commit: vec![
                    completed("a", "first"),
                    buffer("committed"),
                    completed("b", "tail"),
                ],
                draft_tail: vec![
                    Final("first".into()),
                    Draft("tai".into()),
                    Final("tail".into()),
                ],
                ..lemonade()
            },
            StreamCase {
                name: "a cleared tail drops its draft and waits for the earlier final",
                live: vec![buffer("speech_stopped"), delta("b", "tai")],
                drafts: Some(vec![Draft("tai".into())]),
                after_commit: vec![buffer("cleared"), completed("a", "first")],
                draft_tail: vec![Draft(String::new()), Final("first".into())],
                ..lemonade()
            },
            StreamCase {
                name: "drafts revise, replay ignores the new draft, distinct items may repeat",
                live: vec![
                    delta("a", "one"),
                    delta("a", "two"),
                    completed("a", "yes"),
                    delta("b", "y"),
                    completed("a", "yes"),
                    delta("a", "late"),
                    completed("b", "yes"),
                    delta("c", "never"),
                    completed("c", ""),
                ],
                drafts: Some(vec![
                    Draft("one".into()),
                    Draft("two".into()),
                    Final("yes".into()),
                    Draft("y".into()),
                    Final("yes".into()),
                    Draft("never".into()),
                    Draft(String::new()),
                ]),
                after_commit: vec![buffer("cleared")],
                ..lemonade()
            },
            StreamCase {
                name: "untagged overlapping turns and a replay",
                live: vec![
                    untagged_delta("ok"),
                    buffer("speech_stopped"),
                    untagged_delta("again"),
                    untagged("ok"),
                    untagged("ok"),
                    buffer("speech_stopped"),
                    untagged("ok"),
                    untagged("ok"),
                    buffer("speech_stopped"),
                    untagged("next"),
                    untagged("ok"),
                ],
                drafts: Some(vec![
                    Draft("ok".into()),
                    Draft("again".into()),
                    Final("ok".into()),
                    Draft("again".into()),
                    Final("ok".into()),
                    Final("next".into()),
                ]),
                after_commit: vec![buffer("cleared")],
                ..lemonade()
            },
            StreamCase {
                name: "only a draft before timeout",
                live: vec![delta("a", "temp"), delta("a", ""), delta("a", "unfinished")],
                drafts: Some(vec![
                    Draft("temp".into()),
                    Draft(String::new()),
                    Draft("unfinished".into()),
                ]),
                error: Some("timed out waiting for final transcription completion"),
                ..lemonade()
            },
            // Interim deltas are never typed, completed phrases are.
            StreamCase {
                name: "only completed phrases, with line breaks folded",
                live: vec![
                    delta("item-1", "hel"),
                    completed("item-1", "hello \n\nworld\r!\n"),
                    delta("item-2", "good"),
                    completed("item-2", "good  morning"),
                ],
                typed_live: &["hello world!", "good  morning"],
                after_commit: vec![completed("item-3", "to the team\n meeting.\n")],
                typed_tail: &["to the team meeting."],
                ..lemonade()
            },
            StreamCase {
                name: "cleared with nothing pending",
                live: vec![untagged("hello there")],
                typed_live: &["hello there"],
                after_commit: vec![buffer("cleared")],
                ..lemonade()
            },
            StreamCase {
                name: "cleared before queued finals",
                live: vec![
                    buffer("speech_stopped"),
                    untagged("first"),
                    buffer("speech_stopped"),
                    buffer("speech_stopped"),
                ],
                typed_live: &["first"],
                after_commit: vec![buffer("cleared"), untagged(""), untagged("last")],
                quiet_after_first: Duration::from_millis(2500),
                typed_tail: &["last"],
                ..lemonade()
            },
            StreamCase {
                name: "queued final before commit acknowledgement",
                live: vec![buffer("speech_stopped")],
                after_commit: vec![untagged("first"), buffer("committed"), untagged("tail")],
                typed_tail: &["first", "tail"],
                ..lemonade()
            },
            StreamCase {
                name: "commit queues another final",
                live: vec![buffer("speech_stopped")],
                after_commit: vec![buffer("committed"), untagged("first"), untagged("tail")],
                typed_tail: &["first", "tail"],
                ..lemonade()
            },
            StreamCase {
                name: "timeout before any text",
                error: Some("timed out waiting for final transcription completion"),
                ..lemonade()
            },
            StreamCase {
                name: "NeMo acknowledges an empty commit without a final",
                live: vec![untagged("first")],
                typed_live: &["first"],
                after_commit: vec![buffer("committed")],
                ..lemonade()
            },
            StreamCase {
                name: "timeout with a committed tail",
                live: vec![buffer("speech_stopped"), untagged("first")],
                typed_live: &["first"],
                after_commit: vec![buffer("committed")],
                error: Some("timed out waiting for final transcription completion"),
                ..lemonade()
            },
            StreamCase {
                name: "close with a queued final",
                live: vec![untagged("first"), buffer("speech_stopped")],
                typed_live: &["first"],
                after_commit: vec![buffer("cleared")],
                close: Some(CloseAt::AfterCommit),
                error: Some("closed before final completion"),
                ..lemonade()
            },
            // Deltas are typed as they arrive. The commit is acknowledged, the
            // server goes quiet for longer than the 2 s grace (a server slower
            // than real time working through a pause in the speech), then the
            // word it still held arrives as one more delta of the same item,
            // and its completed adds nothing.
            StreamCase {
                name: "llama.cpp",
                profile: "llamacpp",
                live: vec![delta("item_1", " Hello"), delta("item_1", " there")],
                typed_live: &[" Hello", " there"],
                after_commit: vec![
                    serde_json::json!({
                        "type": "input_audio_buffer.committed",
                        "item_id": "item_1"
                    }),
                    delta("item_1", " friend"),
                    completed("item_1", " Hello there friend"),
                ],
                quiet_after_first: Duration::from_millis(2500),
                close: Some(CloseAt::AfterCommit),
                typed_tail: &[" friend"],
                session_rate: Some(16_000),
                drafts: None,
                draft_tail: vec![],
                error: None,
            },
        ];

        for case in cases {
            let name = case.name;
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap_or_else(|e| panic!("{name}: bind: {e}"));
            let addr = listener
                .local_addr()
                .unwrap_or_else(|e| panic!("{name}: address: {e}"));
            let early_close = matches!(case.close, Some(CloseAt::WhileStreaming));
            let (live, after_commit, quiet, closes) = (
                case.live,
                case.after_commit,
                case.quiet_after_first,
                case.close.is_some(),
            );
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = accept_async(stream).await.unwrap();

                let session = recv_json(&mut ws).await;
                let append = recv_json(&mut ws).await;
                assert_eq!(append["type"], "input_audio_buffer.append", "{name}");
                for event in live {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }

                if !early_close {
                    assert_eq!(
                        recv_json(&mut ws).await,
                        serde_json::json!({ "type": "input_audio_buffer.commit" }),
                        "{name}: the end-of-stream commit"
                    );
                }
                let close_is_only_reply = closes && after_commit.is_empty();
                for (i, event) in after_commit.into_iter().enumerate() {
                    ws.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                    if i == 0 {
                        sleep(quiet).await;
                    }
                }
                if closes {
                    ws.send(Message::Close(None)).await.unwrap();
                }
                match ws.next().await {
                    Some(Ok(Message::Close(_))) | None => {}
                    Some(Err(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)))
                        if close_is_only_reply || (closes && case.error.is_some()) => {}
                    other => panic!("{name}: expected the client's close, got {other:?}"),
                }
                session
            });

            let mut backend = OpenAiCompatibleRealtimeBackend::new(
                format!("ws://{addr}/realtime"),
                "Whisper-Tiny".to_string(),
                case.profile.to_string(),
                "server-vad".to_string(),
                None,
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            if case.error.is_some() {
                backend = backend.with_final_completion_timeout(Duration::from_millis(250));
            }
            let (audio_tx, audio_rx) = mpsc::channel::<AudioChunk>(8);
            let (text_tx, mut text_rx) = mpsc::channel::<String>(8);
            let (events, mut event_rx) = mpsc::channel(8);
            let drafts = case.drafts.is_some();
            let backend_task = tokio::spawn(async move {
                if drafts {
                    return backend
                        .draft_stream()
                        .unwrap_or_else(|| panic!("{name}: drafts unavailable"))
                        .transcribe_drafts(audio_rx, events, &test_request())
                        .await;
                }
                backend
                    .transcribe_stream(audio_rx, text_tx, &test_request())
                    .await
            });

            audio_tx
                .send(vec![1; 160])
                .await
                .unwrap_or_else(|e| panic!("{name}: send audio: {e}"));
            for expected in case.typed_live {
                let typed = timeout(Duration::from_secs(1), text_rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{name}: {expected:?} not typed while streaming"));
                assert_eq!(typed.as_deref(), Some(*expected), "{name}: while streaming");
            }
            for expected in case.drafts.into_iter().flatten() {
                let event = timeout(Duration::from_secs(1), event_rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{name}: missing {expected:?}"));
                assert_eq!(event, Some(expected), "{name}: while streaming");
            }

            // Keep the microphone open until the client observes the early close.
            if !early_close {
                drop(audio_tx);
            }
            let mut tail = Vec::new();
            while let Some(text) = timeout(Duration::from_secs(5), text_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("{name}: the stream did not end"))
            {
                tail.push(text);
            }
            assert_eq!(tail, case.typed_tail, "{name}: typed after the stop");
            for expected in case.draft_tail {
                assert_eq!(event_rx.recv().await, Some(expected), "{name}: after stop");
            }
            assert_eq!(
                event_rx.recv().await,
                None,
                "{name}: unexpected draft event"
            );
            let result = backend_task
                .await
                .unwrap_or_else(|e| panic!("{name}: backend: {e}"));
            match (case.error, &result) {
                (Some(expected), Err(e)) => {
                    assert!(e.to_string().contains(expected), "{name}: {e}")
                }
                (None, Ok(())) => {}
                (expected, _) => panic!("{name}: expected error {expected:?}, got {result:?}"),
            }

            let session = server
                .await
                .unwrap_or_else(|e| panic!("{name}: server: {e}"));
            assert_eq!(session["type"], "session.update", "{name}");
            assert_eq!(session["session"]["model"], "Whisper-Tiny", "{name}");
            assert_eq!(
                session["session"]["turn_detection"]["type"], "server_vad",
                "{name}"
            );
            assert_eq!(
                session["session"]["audio"]["input"]["format"].get("rate"),
                case.session_rate.map(Value::from).as_ref(),
                "{name}: session input rate"
            );
        }
    }

    #[tokio::test]
    async fn mock_ws_error_event_is_returned() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            let session = recv_json(&mut ws).await;
            assert_eq!(session["type"], "session.update");

            let append = recv_json(&mut ws).await;
            assert_eq!(append["type"], "input_audio_buffer.append");

            ws.send(Message::Text(
                serde_json::json!({
                    "type": "error",
                    "error": { "message": "bad auth" }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            sleep(Duration::from_millis(100)).await;
        });

        let backend = lemonade(&format!("ws://{addr}/realtime"));
        let (audio_tx, audio_rx) = mpsc::channel::<AudioChunk>(4);
        let (text_tx, _text_rx) = mpsc::channel::<String>(4);

        let backend_task = tokio::spawn(async move {
            backend
                .transcribe_stream(audio_rx, text_tx, &test_request())
                .await
        });
        audio_tx.send(vec![4; 160]).await.unwrap();
        drop(audio_tx);

        let err = backend_task.await.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("bad auth"),
            "unexpected error: {err}"
        );

        server.await.unwrap();
    }
}
