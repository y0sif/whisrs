//! The engine's pipes: the private stdout the protocol writes to, and the
//! thread that reads requests from stdin.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use crate::log;
use crate::protocol::{self, Device, Request, Run};

/// A request as the main thread serves it.
pub enum Incoming {
    Load {
        model: PathBuf,
        device: Device,
        threads: u32,
    },
    /// A transcription with its samples, as many as it announced.
    Transcribe {
        id: u64,
        run: Run,
        pcm: Vec<f32>,
    },
    Shutdown,
    /// A request that was read whole but cannot be served: answered with
    /// [`protocol::FailKind::BadRequest`].
    Bad {
        id: Option<u64>,
        message: String,
    },
}

/// The protocol's stdout. fd 1 is copied to a private fd for the frames,
/// then pointed at stderr: anything else that writes to stdout, native code
/// included, ends up in the log.
pub fn take_stdout() -> File {
    let frames = match io::stdout().as_fd().try_clone_to_owned() {
        Ok(fd) => fd,
        Err(e) => fatal(format!("cannot copy stdout: {e}")),
    };
    // SAFETY: dup2 on two descriptors this process holds open; it only
    // repoints fd 1, which nothing else holds a copy of yet.
    if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        fatal(format!(
            "cannot point stdout at stderr: {}",
            io::Error::last_os_error()
        ));
    }
    File::from(frames)
}

/// Start the thread that reads requests from stdin. Requests come out of
/// the receiver in the order they were sent.
pub fn spawn_reader() -> Receiver<Incoming> {
    let (tx, rx) = mpsc::channel();
    if let Err(e) = std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || read_requests(tx))
    {
        fatal(format!("cannot start the stdin reader: {e}"));
    }
    rx
}

/// End the process now, without exit handlers: a run may be in flight on
/// the main thread, and the native library's static destructors must not
/// race it. Nothing is left unwritten: stderr is unbuffered and every frame
/// is flushed as it is written.
pub fn exit_now(code: i32) -> ! {
    // SAFETY: _exit takes no pointers and does not return.
    unsafe { libc::_exit(code) }
}

fn read_requests(tx: Sender<Incoming>) {
    let mut stdin = Counted {
        inner: io::stdin().lock(),
        read: 0,
    };
    loop {
        let incoming = match protocol::read_json::<Request>(&mut stdin) {
            Ok(Request::Load {
                model,
                device,
                threads,
            }) => Incoming::Load {
                model,
                device,
                threads,
            },
            Ok(Request::Transcribe { id, samples, run }) => {
                read_samples(&mut stdin, id, samples, run)
            }
            Ok(Request::Shutdown) => Incoming::Shutdown,
            Err(e) if is_parse_error(&e) => Incoming::Bad {
                id: None,
                message: format!("the request does not parse: {e}"),
            },
            Err(e) => stream_ended(e),
        };
        if tx.send(incoming).is_err() {
            return;
        }
    }
}

/// Read the PCM frame that follows a transcription request. It is read
/// whatever it holds, so the stream stays in step.
fn read_samples(stdin: &mut Counted<impl Read>, id: u64, samples: u32, run: Run) -> Incoming {
    let before = stdin.read;
    match protocol::read_pcm(stdin) {
        Ok(pcm) if pcm.len() == samples as usize => Incoming::Transcribe { id, run, pcm },
        Ok(pcm) => Incoming::Bad {
            id: Some(id),
            message: format!(
                "the request announced {samples} samples, its PCM frame holds {}",
                pcm.len()
            ),
        },
        // A frame refused for its length leaves only its 4-byte header read;
        // past that, the whole body was read and the stream is in step.
        Err(e) if e.kind() == io::ErrorKind::InvalidData && stdin.read - before > 4 => {
            Incoming::Bad {
                id: Some(id),
                message: format!("bad PCM frame: {e}"),
            }
        }
        Err(e) => stream_ended(e),
    }
}

/// A frame body that was read whole but is not a request. serde_json's
/// errors keep themselves inside the `io::Error`; framing errors do not.
fn is_parse_error(e: &io::Error) -> bool {
    e.get_ref()
        .is_some_and(|inner| inner.is::<serde_json::Error>())
}

/// stdin closed, or the stream is out of step after a refused frame length:
/// either way no further request can be read.
fn stream_ended(e: io::Error) -> ! {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        // whisrsd closed the pipe: it is gone.
        exit_now(0);
    }
    log::error(format!("cannot read requests: {e}"));
    exit_now(1)
}

fn fatal(message: String) -> ! {
    log::error(message);
    exit_now(1)
}

/// stdin, counting the bytes read, for telling a frame read whole from one
/// refused by its length.
struct Counted<R> {
    inner: R,
    read: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}
