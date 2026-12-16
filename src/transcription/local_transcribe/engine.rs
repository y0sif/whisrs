//! [`Engine`]: whisrsd's handle on its `whisrs-engine` worker.
//!
//! One supervisor thread per handle owns the worker process and serves
//! jobs one at a time, live dictation before recording work:
//!
//! - Nothing starts until the first job or [`Engine::warm`]: building the
//!   handle spawns no thread and no process.
//! - The supervisor is the only thread that starts the worker. The worker
//!   gets SIGKILL when the thread that started it ends, and the supervisor
//!   lives as long as the handle (an async caller's blocking thread may
//!   not).
//! - A job starts the worker when none runs, loads the model when none is
//!   loaded, then runs. A load the engine refuses (no file, a file it cannot
//!   load) fails that job with [`EngineError::Load`], and the next job tries
//!   again.
//! - Once the job's request (a load, or a transcription) went out whole, a
//!   worker that dies, closes its output, garbles a reply or does not
//!   answer within its wait ([`run_timeout`] for a run, `LOAD_TIMEOUT` for
//!   a load) fails the job with [`EngineError::Crashed`]. The error quotes
//!   how the worker ended and its last warnings and errors; it is killed
//!   and reaped, and the next job starts a new one.
//! - A worker found gone before that costs no job the first time: one that
//!   exited while idle (checked as each job starts, which reaps it), or
//!   whose stdin broke while the job's request was being written. It is
//!   reaped, how it ended is logged, and the job runs on a new worker. A
//!   job that finds that new worker gone too fails with
//!   [`EngineError::Crashed`], so an engine that dies at every start does
//!   not loop.
//! - A request refused before a byte of it went out (it does not encode,
//!   or is past its frame's cap) fails only its job: the worker stays.
//! - A job whose caller stopped waiting before it started is skipped.
//! - Dropping the handle ends the supervisor, which closes the worker's
//!   stdin; the worker exits on that.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;
use tracing::{info, warn};

use super::protocol::{
    Capabilities, Device, FailKind, Reply, Request, Run, Transcript, MAX_PCM_FRAME,
};
use super::worker::{self, NoReply, SendError, Worker};

/// How long a load may take: a first GPU load compiles its shaders.
const LOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// The least time a run gets before the worker counts as hung.
pub const RUN_FLOOR: Duration = Duration::from_secs(60);

/// How long a run of `samples` samples (16 kHz) may take before the worker
/// counts as hung: `floor` ([`RUN_FLOOR`]), plus four times the audio's
/// length.
pub fn run_timeout(floor: Duration, samples: usize) -> Duration {
    floor + Duration::from_millis(samples as u64 * 4 * 1000 / 16_000)
}

/// Which queue a job waits in. Every live job runs before any background
/// one, so a dictation waits for at most the one run in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Dictation, typed as it is spoken.
    Live,
    /// A recording, transcribed after it ends.
    Background,
}

/// Why a job failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EngineError {
    /// No engine to run: not found, would not start, or another build's.
    #[error("{0}")]
    Unavailable(String),
    /// The engine would not load the model. It still runs; the next job
    /// tries the load again.
    #[error("{}", load_message(.model, .kind, .message))]
    Load {
        model: PathBuf,
        kind: FailKind,
        message: String,
    },
    /// The engine refused or failed this run. `partial` holds the text
    /// decoded before a [`FailKind::Truncated`] or
    /// [`FailKind::Repetition`] stop.
    #[error("whisrs-engine: {message}")]
    Failed {
        kind: FailKind,
        message: String,
        partial: Option<Box<Transcript>>,
    },
    /// The worker died or hung during the job: `status` is how it ended,
    /// `stderr` its last warnings and errors. The next job starts a new one.
    #[error(
        "whisrs-engine stopped ({status}); the next transcription restarts it{}",
        worker::quote_tail(.stderr)
    )]
    Crashed { status: String, stderr: Vec<String> },
}

impl EngineError {
    /// Whether the engine cannot transcribe anything until something
    /// changes: it is missing, crashed, or cannot load its model. A failed
    /// run is not: the backend's `ends_the_stream` says which kinds repeat.
    pub fn is_engine_down(&self) -> bool {
        !matches!(self, EngineError::Failed { .. })
    }
}

fn load_message(model: &Path, kind: &FailKind, message: &str) -> String {
    match kind {
        FailKind::ModelNotFound => format!(
            "no local-transcribe model at {}: run `whisrs setup` to download it, or set \
             [local-transcribe] model",
            model.display()
        ),
        _ => format!(
            "whisrs-engine cannot load the model {}: {message}",
            model.display()
        ),
    }
}

/// The handle on one worker running one model.
pub struct Engine {
    shared: Arc<Shared>,
}

struct Shared {
    /// The engine binary; `None` finds it ([`super::locate_engine`]) at
    /// each start.
    program: Option<PathBuf>,
    model: PathBuf,
    device: Device,
    /// [`RUN_FLOOR`], but in a test of a worker that hangs.
    run_floor: Duration,
    jobs: Mutex<Queues>,
    wake: Condvar,
    /// The loaded model's capabilities, kept across restarts (the same
    /// model loads again).
    caps: Mutex<Option<Capabilities>>,
    /// The running worker's pid, 0 when none runs.
    pid: AtomicU32,
}

#[derive(Default)]
struct Queues {
    live: VecDeque<Job>,
    background: VecDeque<Job>,
    started: bool,
    closed: bool,
}

struct Job {
    work: Work,
    /// `None` for a warm-up nobody waits for.
    reply: Option<oneshot::Sender<Result<Done, EngineError>>>,
}

enum Work {
    Load,
    Transcribe { samples: Vec<f32>, run: Run },
}

enum Done {
    Loaded(Capabilities),
    Transcript(Transcript),
}

impl Engine {
    /// A handle that runs `model` on `device` in the engine at `program`
    /// (`None`: found when it starts). Starts nothing.
    pub fn new(program: Option<PathBuf>, model: PathBuf, device: Device) -> Engine {
        Engine::with_run_floor(program, model, device, RUN_FLOOR)
    }

    /// [`Engine::new`] with `run_floor` in place of [`RUN_FLOOR`]: for a
    /// test of a worker that hangs, which should not wait a minute.
    #[doc(hidden)]
    pub fn with_run_floor(
        program: Option<PathBuf>,
        model: PathBuf,
        device: Device,
        run_floor: Duration,
    ) -> Engine {
        Engine {
            shared: Arc::new(Shared {
                program,
                model,
                device,
                run_floor,
                jobs: Mutex::new(Queues::default()),
                wake: Condvar::new(),
                caps: Mutex::new(None),
                pid: AtomicU32::new(0),
            }),
        }
    }

    /// Ready the worker now, without waiting: start it (replacing one found
    /// gone) and load the model, so the next job does not pay for it. A
    /// failure is logged, and the next job meets it again. Queues nothing
    /// when the last job waiting is a warm-up.
    pub fn warm(&self) {
        self.enqueue(Priority::Live, Work::Load, None);
    }

    /// The model file it runs.
    pub fn model(&self) -> &Path {
        &self.shared.model
    }

    /// The loaded model's capabilities, once a load succeeded.
    pub fn loaded_caps(&self) -> Option<Capabilities> {
        lock(&self.shared.caps).clone()
    }

    /// The loaded model's capabilities, loading it first when none is.
    pub async fn capabilities(&self, priority: Priority) -> Result<Capabilities, EngineError> {
        if let Some(caps) = self.loaded_caps() {
            return Ok(caps);
        }
        match self.submit(priority, Work::Load).await? {
            Done::Loaded(caps) => Ok(caps),
            Done::Transcript(_) => unreachable!("a load answers with capabilities"),
        }
    }

    /// Transcribe `samples` (16 kHz mono) as `run` says.
    pub async fn transcribe(
        &self,
        priority: Priority,
        samples: Vec<f32>,
        run: Run,
    ) -> Result<Transcript, EngineError> {
        match self
            .submit(priority, Work::Transcribe { samples, run })
            .await?
        {
            Done::Transcript(transcript) => Ok(transcript),
            Done::Loaded(_) => unreachable!("a transcription answers with a transcript"),
        }
    }

    /// The running worker's process id, if one runs.
    pub fn worker_pid(&self) -> Option<u32> {
        match self.shared.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    async fn submit(&self, priority: Priority, work: Work) -> Result<Done, EngineError> {
        let (tx, rx) = oneshot::channel();
        self.enqueue(priority, work, Some(tx));
        rx.await.unwrap_or_else(|_| {
            Err(EngineError::Unavailable(
                "the whisrs-engine supervisor stopped".into(),
            ))
        })
    }

    fn enqueue(
        &self,
        priority: Priority,
        work: Work,
        reply: Option<oneshot::Sender<Result<Done, EngineError>>>,
    ) {
        let mut jobs = lock(&self.shared.jobs);
        // A warm-up right behind another does nothing that one does not: a
        // dictation that starts again and again during a slow load queues
        // one, not one per start. A warm-up behind a live job stays, since
        // that job may crash the worker.
        if reply.is_none() && jobs.live.back().is_some_and(|job| job.reply.is_none()) {
            return;
        }
        if !jobs.started {
            let shared = Arc::clone(&self.shared);
            let started = std::thread::Builder::new()
                .name("whisrs-engine".into())
                .spawn(move || supervise(&shared));
            if let Err(e) = started {
                drop(jobs);
                let error = EngineError::Unavailable(format!(
                    "cannot start the whisrs-engine supervisor: {e}"
                ));
                match reply {
                    Some(reply) => {
                        let _ = reply.send(Err(error));
                    }
                    None => warn!("{error}"),
                }
                return;
            }
            jobs.started = true;
        }
        let job = Job { work, reply };
        match priority {
            Priority::Live => jobs.live.push_back(job),
            Priority::Background => jobs.background.push_back(job),
        }
        self.shared.wake.notify_one();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        lock(&self.shared.jobs).closed = true;
        self.shared.wake.notify_one();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The supervisor thread: serve jobs until the handle is dropped, then
/// close the worker.
fn supervise(shared: &Shared) {
    let mut slot = Slot::default();
    while let Some(job) = next_job(shared) {
        let Job { work, reply } = job;
        let result = slot.serve(shared, work);
        match reply {
            Some(reply) => {
                let _ = reply.send(result);
            }
            None => {
                if let Err(e) = result {
                    warn!("local-transcribe warm-up: {e}");
                }
            }
        }
    }
    if let Some(worker) = slot.worker.take() {
        shared.pid.store(0, Ordering::SeqCst);
        worker.close();
    }
}

/// The next job, live first, skipping one whose caller stopped waiting;
/// `None` once the handle is dropped.
fn next_job(shared: &Shared) -> Option<Job> {
    let mut jobs = lock(&shared.jobs);
    loop {
        if jobs.closed {
            return None;
        }
        while let Some(job) = jobs
            .live
            .pop_front()
            .or_else(|| jobs.background.pop_front())
        {
            if !job.reply.as_ref().is_some_and(|r| r.is_closed()) {
                return Some(job);
            }
        }
        jobs = shared.wake.wait(jobs).unwrap_or_else(|e| e.into_inner());
    }
}

/// The supervisor's worker, and whether its model is loaded.
#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    loaded: bool,
    next_id: u64,
    /// The job being served replaced a worker it found gone.
    replaced: bool,
}

impl Slot {
    fn serve(&mut self, shared: &Shared, work: Work) -> Result<Done, EngineError> {
        self.replaced = false;
        let (samples, run) = match work {
            Work::Load => return self.ready(shared).map(Done::Loaded),
            Work::Transcribe { samples, run } => (samples, run),
        };
        // Checked before the request goes out: the engine would wait for a
        // PCM frame that the writer refuses to send.
        if samples.len().saturating_mul(4) > MAX_PCM_FRAME {
            return Err(EngineError::Failed {
                kind: FailKind::InputTooLong,
                message: format!(
                    "{:.0} s of audio is past the {} MiB a request carries",
                    samples.len() as f64 / 16_000.0,
                    MAX_PCM_FRAME / (1024 * 1024)
                ),
                partial: None,
            });
        }
        self.next_id += 1;
        let id = self.next_id;
        let request = Request::Transcribe {
            id,
            samples: samples.len() as u32,
            run,
        };
        let worker = loop {
            self.ready(shared)?;
            let Some(worker) = self.worker.as_mut() else {
                unreachable!("ready() leaves a worker");
            };
            match worker.send(&request, Some(&samples)) {
                Ok(()) => break worker,
                Err(SendError::Refused(why)) => {
                    return Err(EngineError::Failed {
                        kind: FailKind::BadRequest,
                        message: format!("the request was not sent: {why}"),
                        partial: None,
                    })
                }
                Err(SendError::Gone(e)) => self.lost(shared, format!("it stopped reading: {e}"))?,
            }
        };
        let timeout = run_timeout(shared.run_floor, samples.len());
        match worker.recv(timeout) {
            Ok(Reply::Done {
                id: done,
                transcript,
            }) if done == id => Ok(Done::Transcript(transcript)),
            Ok(Reply::Failed {
                id: failed,
                kind,
                message,
                partial,
            }) if failed.is_none_or(|failed| failed == id) => Err(EngineError::Failed {
                kind,
                message,
                partial: partial.map(Box::new),
            }),
            Ok(other) => Err(self.crash(shared, out_of_turn(&other))),
            Err(no_reply) => Err(self.crash(shared, no_reply_reason(no_reply, timeout))),
        }
    }

    /// A worker with the model loaded: started and loaded as needed, after
    /// replacing one found gone ([`Slot::lost`]).
    fn ready(&mut self, shared: &Shared) -> Result<Capabilities, EngineError> {
        loop {
            if self.worker.as_mut().is_some_and(Worker::exited) {
                self.lost(shared, "it exited while idle".to_string())?;
            }
            if let Some(caps) = self.start_and_load(shared)? {
                return Ok(caps);
            }
        }
    }

    /// Start the worker when none runs and load the model when it is not
    /// loaded. `None` when the worker was found gone while the load request
    /// was being written, and replaced: the caller tries again.
    fn start_and_load(&mut self, shared: &Shared) -> Result<Option<Capabilities>, EngineError> {
        if self.worker.is_none() {
            let path =
                worker::engine_path(shared.program.as_deref()).map_err(EngineError::Unavailable)?;
            let worker = Worker::spawn(&path).map_err(EngineError::Unavailable)?;
            info!(
                "started whisrs-engine {} (pid {}, transcribe-cpp {}, GPUs: {})",
                worker.hello.engine,
                worker.pid(),
                worker.hello.transcribe_cpp,
                if worker.hello.gpu.is_empty() {
                    "none".to_string()
                } else {
                    worker.hello.gpu.join(", ")
                }
            );
            shared.pid.store(worker.pid(), Ordering::SeqCst);
            self.worker = Some(worker);
            self.loaded = false;
        }
        if self.loaded {
            if let Some(caps) = lock(&shared.caps).clone() {
                return Ok(Some(caps));
            }
        }
        let load = Request::Load {
            model: shared.model.clone(),
            device: shared.device,
            // The engine picks.
            threads: 0,
        };
        let Some(worker) = self.worker.as_mut() else {
            unreachable!("a worker was started above");
        };
        match worker.send(&load, None) {
            Ok(()) => {}
            Err(SendError::Refused(why)) => {
                return Err(EngineError::Load {
                    model: shared.model.clone(),
                    kind: FailKind::BadRequest,
                    message: format!("the request was not sent: {why}"),
                })
            }
            Err(SendError::Gone(e)) => {
                self.lost(shared, format!("it stopped reading: {e}"))?;
                return Ok(None);
            }
        }
        match worker.recv(LOAD_TIMEOUT) {
            Ok(Reply::Loaded { caps, device }) => {
                info!(
                    "whisrs-engine loaded {} ({}) on {device}",
                    shared.model.display(),
                    caps.arch
                );
                *lock(&shared.caps) = Some(caps.clone());
                self.loaded = true;
                Ok(Some(caps))
            }
            Ok(Reply::Failed {
                id: None,
                kind,
                message,
                ..
            }) => Err(EngineError::Load {
                model: shared.model.clone(),
                kind,
                message,
            }),
            Ok(other) => Err(self.crash(shared, out_of_turn(&other))),
            Err(no_reply) => Err(self.crash(shared, no_reply_reason(no_reply, LOAD_TIMEOUT))),
        }
    }

    /// The worker was found gone before this job's request went out whole
    /// (`reason`): reap it, log how it ended, and leave the slot empty for
    /// a new one. A job replaces one worker at most: a second one gone
    /// fails it with [`EngineError::Crashed`].
    fn lost(&mut self, shared: &Shared, reason: String) -> Result<(), EngineError> {
        if self.replaced {
            return Err(self.crash(shared, reason));
        }
        self.replaced = true;
        self.loaded = false;
        shared.pid.store(0, Ordering::SeqCst);
        if let Some(mut worker) = self.worker.take() {
            let pid = worker.pid();
            let (status, stderr) = worker.stop();
            warn!(
                "whisrs-engine (pid {pid}) was gone before this job reached it ({reason}; \
                 {status}): starting a new one{}",
                worker::quote_tail(&stderr)
            );
        }
        Ok(())
    }

    /// Kill and reap the worker after `reason`, for the next job to start
    /// a new one.
    fn crash(&mut self, shared: &Shared, reason: String) -> EngineError {
        self.loaded = false;
        shared.pid.store(0, Ordering::SeqCst);
        let (status, stderr) = match self.worker.take() {
            Some(mut worker) => worker.stop(),
            None => ("not running".to_string(), Vec::new()),
        };
        let error = EngineError::Crashed {
            status: format!("{reason}; {status}"),
            stderr,
        };
        warn!("{error}");
        error
    }
}

/// A reply that does not answer the request sent.
fn out_of_turn(reply: &Reply) -> String {
    let what = match reply {
        Reply::Hello { .. } => "a second hello".to_string(),
        Reply::Loaded { .. } => "a load it was not asked for".to_string(),
        Reply::Done { id, .. } => format!("transcription {id}"),
        Reply::Failed { id, .. } => format!("a failure of request {id:?}"),
    };
    format!("it answered out of turn with {what}")
}

fn no_reply_reason(no_reply: NoReply, waited: Duration) -> String {
    match no_reply {
        NoReply::Broken(e) => format!("its output ended: {e}"),
        NoReply::Timeout => format!("no answer in {} s", waited.as_secs()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every live job goes before any background one, a job whose caller
    /// stopped waiting is skipped, and a warm-up is not queued while
    /// another waits.
    #[test]
    fn the_next_job_is_live_first_and_still_awaited() {
        let engine = Engine::new(None, PathBuf::new(), Device::Cpu);
        // No supervisor: the test takes the jobs itself.
        lock(&engine.shared.jobs).started = true;
        // (row, jobs queued in turn: a warm-up (`None`), or a
        // transcription's queue, length and whether its caller waits; what
        // is served, in order: a load (`None`) or a transcription's length)
        let rows = [
            (
                "a background job, then a live one",
                vec![
                    Some((Priority::Background, 1, true)),
                    Some((Priority::Live, 2, true)),
                ],
                vec![Some(2), Some(1)],
            ),
            (
                "a live job nobody waits for",
                vec![
                    Some((Priority::Live, 1, false)),
                    Some((Priority::Background, 2, true)),
                ],
                vec![Some(2)],
            ),
            (
                "warm-ups while one waits",
                vec![None, None, Some((Priority::Live, 1, true)), None],
                vec![None, Some(1), None],
            ),
        ];
        for (row, queued, served) in rows {
            let mut waiting = Vec::new();
            for job in queued {
                let Some((priority, len, waits)) = job else {
                    engine.warm();
                    continue;
                };
                let (tx, rx) = oneshot::channel();
                if waits {
                    waiting.push(rx);
                }
                let samples = vec![0.0; len];
                let work = Work::Transcribe {
                    samples,
                    run: Run::default(),
                };
                engine.enqueue(priority, work, Some(tx));
            }
            let got: Vec<Option<usize>> = served
                .iter()
                .map(|_| match next_job(&engine.shared).map(|job| job.work) {
                    Some(Work::Load) => None,
                    Some(Work::Transcribe { samples, .. }) => Some(samples.len()),
                    None => panic!("{row}: the handle closed"),
                })
                .collect();
            assert_eq!(got, served, "{row}");
            let jobs = lock(&engine.shared.jobs);
            assert!(
                jobs.live.is_empty() && jobs.background.is_empty(),
                "{row}: jobs left over"
            );
        }
    }
}
