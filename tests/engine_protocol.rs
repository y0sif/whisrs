//! The worker protocol between whisrsd and `whisrs-engine`: the exact JSON of
//! every message, and how the engine answers what needs no model.
#![cfg(feature = "local-transcribe")]

// The engine and whisrsd each use part of it.
#[allow(dead_code)]
#[path = "../src/transcription/local_transcribe/protocol.rs"]
mod protocol;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use protocol::{
    Capabilities, Device, FailKind, Reply, Request, Run, Seg, TimedWord, Timestamps, Transcript,
    WhisperRun, PROTOCOL_VERSION,
};

/// How long the engine gets for a reply, or to exit.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a row sends the engine.
enum Frame {
    Request(Request),
    Pcm(Vec<f32>),
    /// A frame whose body is not a request.
    Raw(&'static [u8]),
}

/// How a row ends.
enum End {
    /// The engine exits 0 on its own.
    Exits,
    /// The engine keeps serving until its stdin closes, then exits 0.
    Serves,
}

/// What the engine is sent, the failures it answers with (`id`, kind), and
/// how it ends.
struct Row {
    name: &'static str,
    send: Vec<Frame>,
    replies: Vec<(Option<u64>, FailKind)>,
    end: End,
}

#[test]
fn the_engine_speaks_the_worker_protocol() {
    let transcript = Transcript {
        text: "Hello there.".into(),
        language: Some("en".into()),
        segments: vec![Seg {
            start_ms: 0,
            end_ms: 1200,
            text: "Hello there.".into(),
            avg_logprob: Some(-0.25),
        }],
        words: vec![TimedWord {
            start_ms: 80,
            end_ms: 420,
            text: "Hello".into(),
        }],
    };
    let golden: Vec<(&str, String, &str)> = vec![
        (
            "load",
            json(&Request::Load {
                model: "/models/m.gguf".into(),
                device: Device::Gpu,
                threads: 4,
            }),
            r#"{"op":"load","model":"/models/m.gguf","device":"gpu","threads":4}"#,
        ),
        (
            "transcribe",
            json(&Request::Transcribe {
                id: 3,
                samples: 16000,
                run: Run {
                    language: Some("en".into()),
                    timestamps: Timestamps::Word,
                    vocabulary: vec!["whisrs".into()],
                    prompt: Some("Before.".into()),
                    whisper: Some(WhisperRun {}),
                },
            }),
            r#"{"op":"transcribe","id":3,"samples":16000,"run":{"language":"en","timestamps":"word","vocabulary":["whisrs"],"prompt":"Before.","whisper":{}}}"#,
        ),
        ("shutdown", json(&Request::Shutdown), r#"{"op":"shutdown"}"#),
        (
            "hello",
            json(&Reply::Hello {
                protocol: 1,
                engine: "0.3.0".into(),
                transcribe_cpp: "0.6.0".into(),
                gpu: vec!["Intel(R) Arc(TM) Graphics".into()],
            }),
            r#"{"event":"hello","protocol":1,"engine":"0.3.0","transcribe_cpp":"0.6.0","gpu":["Intel(R) Arc(TM) Graphics"]}"#,
        ),
        (
            "loaded",
            json(&Reply::Loaded {
                caps: Capabilities {
                    arch: "parakeet".into(),
                    languages: vec!["en".into()],
                    timestamps: Timestamps::Segment,
                    vocabulary: true,
                    context_prompt: false,
                    initial_prompt: false,
                    long_form: true,
                    language_detect: true,
                    max_audio_ms: 400000,
                },
                device: "cpu".into(),
            }),
            r#"{"event":"loaded","caps":{"arch":"parakeet","languages":["en"],"timestamps":"segment","vocabulary":true,"context_prompt":false,"initial_prompt":false,"long_form":true,"language_detect":true,"max_audio_ms":400000},"device":"cpu"}"#,
        ),
        (
            "done",
            json(&Reply::Done {
                id: 3,
                transcript: transcript.clone(),
            }),
            r#"{"event":"done","id":3,"transcript":{"text":"Hello there.","language":"en","segments":[{"start_ms":0,"end_ms":1200,"text":"Hello there.","avg_logprob":-0.25}],"words":[{"start_ms":80,"end_ms":420,"text":"Hello"}]}}"#,
        ),
        (
            "failed",
            json(&Reply::Failed {
                id: Some(3),
                kind: FailKind::Repetition,
                message: "looped".into(),
                partial: Some(Transcript {
                    language: None,
                    ..transcript
                }),
            }),
            r#"{"event":"failed","id":3,"kind":"repetition","message":"looped","partial":{"text":"Hello there.","language":null,"segments":[{"start_ms":0,"end_ms":1200,"text":"Hello there.","avg_logprob":-0.25}],"words":[{"start_ms":80,"end_ms":420,"text":"Hello"}]}}"#,
        ),
    ];
    for (row, got, want) in golden {
        assert_eq!(got, want, "{row}: the wire changed");
    }

    let missing = PathBuf::from("/nonexistent/whisrs-engine-test/model.gguf");
    let transcribe = |id, samples| {
        Frame::Request(Request::Transcribe {
            id,
            samples,
            run: Run::default(),
        })
    };
    let rows = [
        Row {
            name: "hello, then a closed stdin",
            send: vec![],
            replies: vec![],
            end: End::Serves,
        },
        Row {
            name: "shutdown",
            send: vec![Frame::Request(Request::Shutdown)],
            replies: vec![],
            end: End::Exits,
        },
        Row {
            name: "load of a missing file",
            send: vec![Frame::Request(Request::Load {
                model: missing,
                device: Device::Cpu,
                threads: 0,
            })],
            replies: vec![(None, FailKind::ModelNotFound)],
            end: End::Serves,
        },
        Row {
            name: "transcribe before load",
            send: vec![transcribe(7, 2), Frame::Pcm(vec![0.0; 2])],
            replies: vec![(Some(7), FailKind::NotLoaded)],
            end: End::Serves,
        },
        Row {
            name: "PCM shorter than announced, then the next request",
            send: vec![
                transcribe(8, 3),
                Frame::Pcm(vec![0.0; 2]),
                transcribe(9, 1),
                Frame::Pcm(vec![0.0]),
            ],
            replies: vec![
                (Some(8), FailKind::BadRequest),
                (Some(9), FailKind::NotLoaded),
            ],
            end: End::Serves,
        },
        Row {
            name: "a request that does not parse, then the next one",
            send: vec![
                Frame::Raw(br#"{"op":"fly"}"#),
                transcribe(10, 1),
                Frame::Pcm(vec![0.0]),
            ],
            replies: vec![
                (None, FailKind::BadRequest),
                (Some(10), FailKind::NotLoaded),
            ],
            end: End::Serves,
        },
    ];
    for Row {
        name: row,
        send: frames,
        replies,
        end,
    } in rows
    {
        let (mut engine, mut stdin, frames_out) = spawn(row);
        for frame in frames {
            match frame {
                Frame::Request(request) => protocol::write_json(&mut stdin, &request),
                Frame::Pcm(samples) => protocol::write_pcm(&mut stdin, &samples),
                Frame::Raw(body) => stdin
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .and_then(|()| stdin.write_all(body)),
            }
            .unwrap_or_else(|e| panic!("{row}: write: {e}"));
        }
        for (i, (id, kind)) in replies.into_iter().enumerate() {
            let reply = frames_out
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|e| panic!("{row}: reply {i}: {e}"));
            match serde_json::from_value(reply.clone()) {
                Ok(Reply::Failed {
                    id: got_id,
                    kind: got_kind,
                    partial: None,
                    ..
                }) => assert_eq!((got_id, got_kind), (id, kind), "{row}: reply {i}"),
                _ => panic!("{row}: reply {i}: want a failure, got {reply}"),
            }
        }
        match end {
            End::Exits => {}
            End::Serves => {
                let status = engine.try_wait().unwrap();
                assert!(status.is_none(), "{row}: the engine stopped: {status:?}");
                drop(stdin);
            }
        }
        let status = wait(&mut engine, row);
        assert_eq!(status.code(), Some(0), "{row}: exit status");
        // The reader thread ends at the closed stdout, after the last frame.
        let extra: Vec<_> = frames_out.iter().collect();
        assert!(
            extra.is_empty(),
            "{row}: replies nothing asked for: {extra:?}"
        );
    }
}

fn json(message: &impl serde::Serialize) -> String {
    serde_json::to_string(message).unwrap()
}

/// Start the engine and check its hello. Its frames come out of the
/// receiver; anything on stdout that is not a frame fails the row there.
fn spawn(row: &str) -> (Child, ChildStdin, Receiver<serde_json::Value>) {
    let mut engine = Command::new(env!("CARGO_BIN_EXE_whisrs-engine"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("{row}: spawn: {e}"));
    let stdin = engine.stdin.take().unwrap();
    let mut stdout = engine.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || loop {
        match protocol::read_json_value(&mut stdout) {
            Ok(frame) => {
                if tx.send(frame).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return,
            Err(e) => {
                let _ = tx.send(serde_json::json!({ "not a frame": e.to_string() }));
                return;
            }
        }
    });
    let hello = rx
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|e| panic!("{row}: hello: {e}"));
    assert_eq!(
        protocol::protocol_of(&hello),
        Some(u64::from(PROTOCOL_VERSION)),
        "{row}: hello {hello}"
    );
    match serde_json::from_value(hello.clone()) {
        Ok(Reply::Hello {
            engine: version, ..
        }) => {
            assert_eq!(version, env!("CARGO_PKG_VERSION"), "{row}: hello {hello}")
        }
        _ => panic!("{row}: want a hello first, got {hello}"),
    }
    (engine, stdin, rx)
}

/// Wait for the engine to exit; a hung engine fails the row.
fn wait(engine: &mut Child, row: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = engine.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = engine.kill();
            panic!("{row}: the engine did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
