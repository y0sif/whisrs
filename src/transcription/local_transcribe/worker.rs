//! One running `whisrs-engine` process: starting it, its hello, its pipes.
//!
//! In every build, with the `local-transcribe` feature or not: `whisrs
//! setup` checks an engine with [`super::probe_engine`], which runs one of
//! these and stops it.
//!
//! - The process gets SIGKILL when the thread that started it ends
//!   (`PR_SET_PDEATHSIG`), and refuses to start when its parent is already
//!   gone. The signal follows the *thread*, so only a thread that lives as
//!   long as the process should start one: the engine's supervisor, or a
//!   caller that stops it before returning (the probe).
//! - Its first frame is read as raw JSON and its `protocol` checked before
//!   anything is parsed as a [`Reply`], so an engine of another build is
//!   refused with a message instead of a parse error.
//! - A thread reads its stdout into a channel, so a wait for a reply can
//!   time out; another re-emits every stderr line through `tracing` (target
//!   `whisrs_engine`) and keeps the last [`STDERR_TAIL`] that are not INFO
//!   or DEBUG for an error to quote: warnings, errors, and lines with no
//!   level, such as a C library's failed assertion.

// The probe uses only the start and the close; the rest serves the engine.
#![cfg_attr(not(feature = "local-transcribe"), allow(dead_code))]

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::protocol::{self, Reply, Request, PROTOCOL_VERSION};
use super::EngineHello;

/// How many of the engine's last stderr lines an error quotes, INFO and
/// DEBUG lines left out ([`quoted`]).
pub(crate) const STDERR_TAIL: usize = 3;

/// How long a new engine gets to say hello. It lists the GPUs first, which
/// starts the GPU driver.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a closed engine gets to exit before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// How long the stderr reader gets to drain once the process is gone.
const STDERR_DRAIN: Duration = Duration::from_secs(1);

/// What the stdout reader hands over.
enum Frame {
    Reply(Reply),
    /// A frame that is not a reply this build knows.
    Garbled(String),
    /// stdout closed or broke: nothing more comes.
    Closed(io::Error),
}

/// Why a request did not go out.
pub(crate) enum SendError {
    /// Refused before a byte of it was written: it does not encode, or it
    /// is past its frame's cap. The engine is untouched.
    Refused(String),
    /// The engine no longer reads: it is gone.
    Gone(io::Error),
}

/// Why no reply came.
pub(crate) enum NoReply {
    /// stdout closed, broke, or carried a frame that is not a reply.
    Broken(String),
    /// Nothing within the wait.
    Timeout,
}

/// A running engine that said hello and speaks this build's protocol.
pub(crate) struct Worker {
    child: Child,
    /// `None` once closed.
    stdin: Option<ChildStdin>,
    frames: Receiver<Frame>,
    stderr: StderrTail,
    pub(crate) hello: EngineHello,
}

impl Worker {
    /// Start the engine at `path` and read its hello. The error is the
    /// message to show: the binary would not start, or stopped before its
    /// hello, or speaks another protocol (it is killed then).
    pub(crate) fn spawn(path: &Path) -> Result<Worker, String> {
        let parent = std::process::id();
        let mut command = Command::new(path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: `die_with_parent` makes only async-signal-safe calls.
        unsafe {
            command.pre_exec(move || die_with_parent(parent));
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start whisrs-engine at {}: {e}", path.display()))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("all three pipes were asked for");
        };
        let stderr = StderrTail::start(stderr);
        let (hello_tx, hello_rx) = mpsc::channel();
        let (frames_tx, frames) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("whisrs-engine-out".into())
            .spawn(move || read_frames(stdout, hello_tx, frames_tx));
        let mut worker = Worker {
            child,
            stdin: Some(stdin),
            frames,
            stderr,
            hello: EngineHello::default(),
        };
        if let Err(e) = reader {
            let (status, _) = worker.stop();
            return Err(format!(
                "cannot read whisrs-engine's output: {e} ({status})"
            ));
        }
        let first = match hello_rx.recv_timeout(HELLO_TIMEOUT) {
            Ok(Ok(first)) => first,
            Ok(Err(e)) => {
                let (status, tail) = worker.stop();
                return Err(format!(
                    "whisrs-engine at {} stopped before its hello ({e}; {status}){}",
                    path.display(),
                    quote_tail(&tail)
                ));
            }
            Err(_) => {
                let (status, tail) = worker.stop();
                return Err(format!(
                    "whisrs-engine at {} sent no hello in {} s ({status}){}",
                    path.display(),
                    HELLO_TIMEOUT.as_secs(),
                    quote_tail(&tail)
                ));
            }
        };
        match check_hello(path, &first) {
            Ok(hello) => {
                worker.hello = hello;
                Ok(worker)
            }
            Err(e) => {
                worker.stop();
                Err(e)
            }
        }
    }

    /// The process id.
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Whether the process has exited, reaping it if so: a worker that
    /// cannot be asked counts as exited. [`Worker::stop`] then says how it
    /// ended.
    pub(crate) fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    /// Send `request`, and `pcm` after it for a transcription. The request
    /// is encoded whole before a byte goes out, so one refused there leaves
    /// the stream in step. `pcm` is the caller's to keep within its cap.
    pub(crate) fn send(&mut self, request: &Request, pcm: Option<&[f32]>) -> Result<(), SendError> {
        let body = protocol::encode_json(request).map_err(|e| SendError::Refused(e.to_string()))?;
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            SendError::Gone(io::Error::new(io::ErrorKind::BrokenPipe, "stdin is closed"))
        })?;
        protocol::write_body(stdin, &body).map_err(SendError::Gone)?;
        if let Some(pcm) = pcm {
            protocol::write_pcm(stdin, pcm).map_err(SendError::Gone)?;
        }
        Ok(())
    }

    /// The next reply, waiting at most `timeout`.
    pub(crate) fn recv(&mut self, timeout: Duration) -> Result<Reply, NoReply> {
        match self.frames.recv_timeout(timeout) {
            Ok(Frame::Reply(reply)) => Ok(reply),
            Ok(Frame::Garbled(e)) => Err(NoReply::Broken(format!("a reply did not parse: {e}"))),
            Ok(Frame::Closed(e)) => Err(NoReply::Broken(e.to_string())),
            Err(RecvTimeoutError::Timeout) => Err(NoReply::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                Err(NoReply::Broken("its output reader stopped".into()))
            }
        }
    }

    /// Kill the engine, reap it, and hand back how it ended and its last
    /// stderr lines.
    pub(crate) fn stop(&mut self) -> (String, Vec<String>) {
        self.stdin = None;
        // Already gone is the usual case: nothing to report.
        let _ = self.child.kill();
        let status = describe(self.child.wait());
        (status, self.stderr.drain())
    }

    /// Close the engine's stdin, which ends it, and reap it, killing it
    /// when it does not exit within [`EXIT_GRACE`].
    pub(crate) fn close(mut self) {
        self.stdin = None;
        let deadline = Instant::now() + EXIT_GRACE;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        tracing::warn!("whisrs-engine did not exit when closed: killing it");
        self.stop();
    }
}

/// In the child, between fork and exec: get SIGKILL when the thread that
/// started it ends, and fail when the parent is already gone. Only
/// async-signal-safe calls.
fn die_with_parent(parent: u32) -> io::Result<()> {
    // SAFETY: prctl(PR_SET_PDEATHSIG) takes a signal number and changes
    // only this process.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getppid has no preconditions.
    if unsafe { libc::getppid() } as u32 != parent {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    }
    Ok(())
}

/// The hello in `first`, once its `protocol` is this build's.
fn check_hello(path: &Path, first: &serde_json::Value) -> Result<EngineHello, String> {
    match protocol::protocol_of(first) {
        Some(n) if n == u64::from(PROTOCOL_VERSION) => {}
        Some(n) => return Err(version_mismatch(path, &n.to_string())),
        None => return Err(version_mismatch(path, "none")),
    }
    match serde_json::from_value::<Reply>(first.clone()) {
        Ok(Reply::Hello {
            protocol,
            engine,
            transcribe_cpp,
            gpu,
        }) => Ok(EngineHello {
            path: path.to_path_buf(),
            protocol,
            engine,
            transcribe_cpp,
            gpu,
        }),
        Ok(_) => Err(format!(
            "whisrs-engine at {} did not start with a hello",
            path.display()
        )),
        Err(e) => Err(format!(
            "whisrs-engine at {} sent a hello that does not parse: {e}",
            path.display()
        )),
    }
}

/// The refusal of an engine that speaks protocol `spoken`.
fn version_mismatch(path: &Path, spoken: &str) -> String {
    format!(
        "whisrs-engine at {} speaks protocol {spoken}, this whisrsd needs {PROTOCOL_VERSION}: \
         reinstall so both come from one build",
        path.display()
    )
}

/// The stdout reader: the first frame as raw JSON to `hello`, the rest as
/// replies to `frames`, until stdout ends.
fn read_frames(
    stdout: std::process::ChildStdout,
    hello: mpsc::Sender<io::Result<serde_json::Value>>,
    frames: mpsc::Sender<Frame>,
) {
    let mut stdout = BufReader::new(stdout);
    match protocol::read_json_value(&mut stdout) {
        Ok(first) => {
            if hello.send(Ok(first)).is_err() {
                return;
            }
        }
        Err(e) => {
            let _ = hello.send(Err(e));
            return;
        }
    }
    loop {
        let frame = match protocol::read_json::<Reply>(&mut stdout) {
            Ok(reply) => Frame::Reply(reply),
            Err(e) if e.get_ref().is_some_and(|i| i.is::<serde_json::Error>()) => {
                Frame::Garbled(e.to_string())
            }
            Err(e) => {
                let _ = frames.send(Frame::Closed(e));
                return;
            }
        };
        if frames.send(frame).is_err() {
            return;
        }
    }
}

/// The engine's stderr: re-emitted line by line, the last
/// [`STDERR_TAIL`] an error quotes kept.
struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
    /// Disconnects when the reader reaches the end of stderr.
    done: Receiver<()>,
}

impl StderrTail {
    fn start(stderr: std::process::ChildStderr) -> StderrTail {
        let lines = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL)));
        let (done_tx, done) = mpsc::channel::<()>();
        let kept = Arc::clone(&lines);
        let started = std::thread::Builder::new()
            .name("whisrs-engine-err".into())
            .spawn(move || {
                let _done = done_tx;
                let mut stderr = BufReader::new(stderr);
                let mut bytes = Vec::new();
                // Bytes, decoded lossily: a line that is not UTF-8 (a GPU
                // driver's) must not end the reading.
                while matches!(stderr.read_until(b'\n', &mut bytes), Ok(1..)) {
                    let line = String::from_utf8_lossy(&bytes);
                    let line = line.trim_end_matches(['\n', '\r']).to_string();
                    bytes.clear();
                    if line.trim().is_empty() {
                        continue;
                    }
                    reemit(&line);
                    if !quoted(&line) {
                        continue;
                    }
                    let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
                    if kept.len() == STDERR_TAIL {
                        kept.pop_front();
                    }
                    kept.push_back(line);
                }
            });
        if let Err(e) = started {
            tracing::warn!("cannot read whisrs-engine's log: {e}");
        }
        StderrTail { lines, done }
    }

    /// The kept lines, once the reader reached the end of stderr or
    /// [`STDERR_DRAIN`] passed.
    fn drain(&self) -> Vec<String> {
        let _ = self.done.recv_timeout(STDERR_DRAIN);
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().cloned().collect()
    }
}

/// One engine log line (`LEVEL message`) as a tracing event of its level.
fn reemit(line: &str) {
    let (level, message) = line.split_once(' ').unwrap_or(("INFO", line));
    match level {
        "ERROR" => tracing::error!(target: "whisrs_engine", "{message}"),
        "WARN" => tracing::warn!(target: "whisrs_engine", "{message}"),
        "DEBUG" => tracing::debug!(target: "whisrs_engine", "{message}"),
        "INFO" => tracing::info!(target: "whisrs_engine", "{message}"),
        _ => tracing::info!(target: "whisrs_engine", "{line}"),
    }
}

/// Whether an error quotes the engine log line `line`: every line but
/// INFO and DEBUG ones, which tell how a run went, not why it failed.
fn quoted(line: &str) -> bool {
    !matches!(line.split_once(' '), Some(("INFO" | "DEBUG", _)))
}

/// How a reaped process ended, as a person reads it.
fn describe(status: io::Result<ExitStatus>) -> String {
    match status {
        Ok(status) => status.to_string(),
        Err(e) => format!("its exit is unknown: {e}"),
    }
}

/// `tail` for the end of an error message: its lines after a colon, or
/// nothing when the engine logged nothing.
pub(crate) fn quote_tail(tail: &[String]) -> String {
    if tail.is_empty() {
        String::new()
    } else {
        format!(". Its last log lines:\n{}", tail.join("\n"))
    }
}

/// The engine binary to run: `program`, else [`super::locate_engine`].
pub(crate) fn engine_path(program: Option<&Path>) -> Result<PathBuf, String> {
    program
        .map(Path::to_path_buf)
        .or_else(super::locate_engine)
        .ok_or_else(super::engine_not_found)
}
