//! `whisrs-engine`: the worker that runs `local-transcribe` models
//! (transcribe-cpp) for whisrsd.
//!
//! whisrsd spawns it and speaks the worker protocol
//! (`src/transcription/local_transcribe/protocol.rs`) over its stdin and
//! stdout. `main` sets up the pipes and serves requests one at a time, in
//! order; [`wire`] owns the pipes, [`asr`] the model, [`log`] the stderr
//! lines.
//!
//! # Invariants
//!
//! - The engine never uses the whisrs lib: the lib links whisper-rs, and two
//!   static ggml copies cannot share a process. The protocol is the one file
//!   both compile; it comes in here by `#[path]`.
//! - stdout carries frames only. At startup fd 1 is copied to a private fd
//!   the protocol writes to, and fd 1 is pointed at stderr, so a stray
//!   `printf` in native code lands in the log instead of inside a frame.
//! - stderr carries `LEVEL message` lines ([`log`]), the native library's
//!   own messages included. whisrsd re-emits them.
//! - [`Reply::Hello`] goes out first, unprompted.
//! - Every request gets exactly one reply, a refused one too.
//! - When stdin closes, whisrsd is gone: the reader thread ends the process
//!   at once, even in the middle of a run. [`protocol::Request::Shutdown`]
//!   ends it too.
//!
//! `whisrs-engine --version` prints the version; no other argument is taken.

// whisrsd's half of the protocol (writing PCM, the version check) goes unused
// here.
#[allow(dead_code)]
#[path = "../transcription/local_transcribe/protocol.rs"]
mod protocol;

mod asr;
mod log;
mod wire;

use std::io::{self, Write};

use protocol::{FailKind, Reply};
use wire::Incoming;

const USAGE: &str = "usage: whisrs-engine [--version]

whisrsd runs this worker for the local-transcribe backend and talks to it over
stdin and stdout. It is not meant to be run by hand.";

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [flag] if flag == "--version" => {
            println!("whisrs-engine {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }

    let mut out = wire::take_stdout();
    log::route_native();
    send(&mut out, &asr::hello());

    let mut loaded: Option<asr::Loaded> = None;
    for incoming in wire::spawn_reader() {
        let reply = match incoming {
            Incoming::Load {
                model,
                device,
                threads,
            } => {
                // Free the old model first: two at once may not fit.
                loaded = None;
                match asr::load(&model, device, threads) {
                    Ok(model) => {
                        let reply = Reply::Loaded {
                            caps: model.caps.clone(),
                            device: model.device.clone(),
                        };
                        loaded = Some(model);
                        reply
                    }
                    Err(failure) => failure.reply(None),
                }
            }
            Incoming::Transcribe { id, run, pcm } => match loaded.as_mut() {
                Some(model) => match model.transcribe(&run, &pcm) {
                    Ok(transcript) => Reply::Done { id, transcript },
                    Err(failure) => failure.reply(Some(id)),
                },
                None => {
                    asr::Failure::new(FailKind::NotLoaded, "no model is loaded: send load first")
                        .reply(Some(id))
                }
            },
            Incoming::Bad { id, message } => {
                asr::Failure::new(FailKind::BadRequest, message).reply(id)
            }
            Incoming::Shutdown => wire::exit_now(0),
        };
        send(&mut out, &reply);
    }
    log::error("the stdin reader stopped");
    wire::exit_now(1);
}

/// Write one reply. One over the frame cap (nothing of it was written) is
/// answered by a small failure instead, so the request still gets its reply.
/// A pipe that no longer takes writes means whisrsd is gone: the engine ends.
fn send(out: &mut impl Write, reply: &Reply) {
    match protocol::write_json(out, reply) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            let id = match reply {
                Reply::Done { id, .. } => Some(*id),
                Reply::Failed { id, .. } => *id,
                Reply::Hello { .. } | Reply::Loaded { .. } => None,
            };
            log::error(format!("a reply did not fit in a frame: {e}"));
            send(
                out,
                &asr::Failure::new(FailKind::Other, format!("the reply is too large: {e}"))
                    .reply(id),
            );
        }
        Err(e) => {
            log::error(format!("cannot write to whisrsd: {e}"));
            wire::exit_now(1);
        }
    }
}
