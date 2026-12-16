//! whisrsd's handle on `whisrs-engine` when the worker dies or comes from
//! another build. No model is needed: a missing one is a load error the
//! engine answers, which proves a worker is there to answer.
#![cfg(feature = "local-transcribe")]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use whisrs::transcription::local_transcribe::engine::{Engine, EngineError, Priority};
use whisrs::transcription::local_transcribe::probe_engine;
use whisrs::transcription::local_transcribe::protocol::{
    Device, FailKind, Run, Transcript, PROTOCOL_VERSION,
};

const ENGINE: &str = env!("CARGO_BIN_EXE_whisrs-engine");

/// One test at a time: a script written while another test forks could be
/// held open for writing by that child, and fail to run (ETXTBSY).
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn missing_model() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-such-model.gguf")
}

/// A second of silence, transcribed live.
async fn one_second(engine: &Engine) -> Result<Transcript, EngineError> {
    engine
        .transcribe(Priority::Live, vec![0.0; 16_000], Run::default())
        .await
}

fn assert_model_missing(err: &EngineError) {
    assert!(
        matches!(
            err,
            EngineError::Load {
                kind: FailKind::ModelNotFound,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("no-such-model.gguf"), "{err}");
}

/// A shell line that writes `json` (under 256 bytes) as one frame.
fn frame(json: &str) -> String {
    assert!(json.len() < 256);
    format!("printf '\\000\\000\\000\\{:03o}%s' '{json}'", json.len())
}

/// A stand-in engine: a shell script that runs `before`, says hello with
/// `protocol`, then runs `then`.
fn fake_engine(name: &str, before: &str, protocol: u32, then: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hello = format!(
        r#"{{"event":"hello","protocol":{protocol},"engine":"0.0.0","transcribe_cpp":"0.0.0","gpu":[]}}"#
    );
    let script = format!("#!/bin/sh\n{before}\n{}\n{then}\n", frame(&hello));
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fake-engine-{name}.sh"));
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Wait until process `pid` has died: reaped, or a zombie with no other
/// thread left (a zombie leader's threads still hold its pipes, and
/// `waitpid` does not report it until they are gone).
fn wait_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return;
        };
        let zombie = stat
            .rsplit_once(") ")
            .is_some_and(|(_, s)| s.starts_with('Z'));
        let threads = std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, Iterator::count);
        if zombie && threads <= 1 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("process {pid} did not die");
}

/// Kill `pid` with SIGKILL and wait until it has died.
fn kill(pid: u32) {
    // SAFETY: kill takes a pid and a signal number.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    wait_dead(pid);
}

/// A worker that died while idle costs no job: the next one reaps it and
/// runs on a new worker. A worker that dies during a job fails that job
/// with how it ended and its last warnings and errors, and the job after
/// starts a new worker; one that never answers a run is killed once the
/// run's wait is over. A worker that stopped reading is replaced once per
/// job, so one that stops at every start fails the job instead of
/// looping. A request refused before it is sent costs only its job.
#[tokio::test]
async fn a_dead_engine_fails_one_job_and_the_next_restarts_it() {
    let _serial = SERIAL.lock().await;
    let engine = Engine::new(Some(ENGINE.into()), missing_model(), Device::Cpu);
    assert_eq!(engine.worker_pid(), None, "a new handle starts nothing");

    // The worker runs and answers: the model is missing, which is not a
    // crash.
    assert_model_missing(&one_second(&engine).await.unwrap_err());
    let first = engine
        .worker_pid()
        .expect("the worker outlives a failed load");

    // Killed while idle: the next job runs on a new worker.
    kill(first);
    assert_model_missing(&one_second(&engine).await.unwrap_err());
    let second = engine.worker_pid().expect("a new worker");
    assert_ne!(second, first);

    // Loads and answers transcription n on its n-th start; each start
    // appends its pid. Killed while idle with its model loaded, the next
    // job loads it on a new worker and runs.
    let loaded = r#"{"event":"loaded","caps":{"arch":"fake","languages":[],"timestamps":"none","vocabulary":false,"context_prompt":false,"initial_prompt":false,"long_form":false,"language_detect":false,"max_audio_ms":30000},"device":"cpu"}"#;
    let done = |id: u32| {
        frame(&format!(
            r#"{{"event":"done","id":{id},"transcript":{{"text":"yes","language":null,"segments":[],"words":[]}}}}"#
        ))
    };
    let answered = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-engine-answers.pids");
    let _ = std::fs::remove_file(&answered);
    let answers = fake_engine(
        "answers",
        "",
        PROTOCOL_VERSION,
        &format!(
            "echo $$ >>'{pids}'\n{}\ncase $(($(wc -l <'{pids}'))) in\n1) {} ;;\n2) {} ;;\nesac\nexec cat 3>&1 >/dev/null",
            frame(loaded),
            done(1),
            done(2),
            pids = answered.display(),
        ),
    );
    let engine = Engine::new(Some(answers), missing_model(), Device::Cpu);
    assert_eq!(
        one_second(&engine).await.expect("the first job").text,
        "yes"
    );
    let first = engine.worker_pid().expect("the worker runs");
    kill(first);
    let after = one_second(&engine).await;
    assert_eq!(after.expect("the job after an idle death").text, "yes");
    assert_ne!(engine.worker_pid(), Some(first), "a new worker");
    let pids = std::fs::read_to_string(&answered).unwrap();
    assert_eq!(pids.lines().count(), 2, "one new worker: {pids}");

    // Dies during the load, logging an error and then a DEBUG line: the
    // crash quotes the error only.
    let dies = fake_engine(
        "dies",
        "",
        PROTOCOL_VERSION,
        "head -c 4 >/dev/null\necho 'ERROR the GPU fell over' >&2\n\
         echo 'DEBUG decoder: 12 ms' >&2\nexit 3",
    );
    let engine = Engine::new(Some(dies), missing_model(), Device::Cpu);
    let err = one_second(&engine).await.unwrap_err();
    match &err {
        EngineError::Crashed { status, stderr } => {
            assert!(status.contains("exit status: 3"), "{err}");
            assert_eq!(stderr, &["ERROR the GPU fell over"]);
        }
        other => panic!("not a crash: {other:?}"),
    }
    assert!(
        err.to_string().ends_with("ERROR the GPU fell over"),
        "{err}"
    );
    assert!(!err.to_string().contains("DEBUG"), "{err}");

    // Closes its stdin before its hello and stays, so the load request
    // breaks on it, and on its replacement too: the job fails instead of
    // starting a third. Each start appends its pid.
    let started = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-engine-deaf.pids");
    let _ = std::fs::remove_file(&started);
    let deaf = fake_engine(
        "deaf",
        &format!("exec 0<&-\necho $$ >>'{}'", started.display()),
        PROTOCOL_VERSION,
        "exec sleep 30",
    );
    let engine = Engine::new(Some(deaf), missing_model(), Device::Cpu);
    let job = tokio::time::timeout(Duration::from_secs(10), one_second(&engine)).await;
    let pids = std::fs::read_to_string(&started).unwrap_or_default();
    let err = job
        .unwrap_or_else(|_| {
            panic!(
                "the job never ended: {} workers started",
                pids.lines().count()
            )
        })
        .unwrap_err();
    match &err {
        EngineError::Crashed { status, .. } => {
            assert!(status.starts_with("it stopped reading"), "{err}")
        }
        other => panic!("not a crash: {other:?}"),
    }
    assert_eq!(pids.lines().count(), 2, "one replacement: {pids}");
    assert_eq!(engine.worker_pid(), None, "no worker is kept");
    for pid in pids.lines() {
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "worker {pid} was killed and reaped"
        );
    }

    // Loads, then reads every request and answers none, its stdout held
    // open on fd 3; each start appends its pid.
    let spawned = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-engine-hangs.pids");
    let _ = std::fs::remove_file(&spawned);
    let hangs = fake_engine(
        "hangs",
        "",
        PROTOCOL_VERSION,
        &format!(
            "echo $$ >>'{}'\n{}\nexec cat 3>&1 >/dev/null",
            spawned.display(),
            frame(loaded)
        ),
    );
    let floor = Duration::from_millis(100);
    let engine = Engine::with_run_floor(Some(hangs), missing_model(), Device::Cpu, floor);
    for job in 1..=2 {
        let err = engine
            .transcribe(Priority::Live, vec![0.0; 160], Run::default())
            .await
            .unwrap_err();
        match &err {
            EngineError::Crashed { status, .. } => {
                assert!(status.starts_with("no answer in"), "job {job}: {err}")
            }
            other => panic!("job {job}: not a crash: {other:?}"),
        }
        assert_eq!(
            engine.worker_pid(),
            None,
            "job {job}: the hung worker is reaped"
        );
    }
    let pids = std::fs::read_to_string(&spawned).unwrap();
    assert_eq!(pids.lines().count(), 2, "a new worker per job: {pids}");

    // A model path that is not UTF-8 does not encode: the load fails, the
    // worker stays.
    let model = PathBuf::from(OsStr::from_bytes(b"/no-such-\xff.gguf"));
    let engine = Engine::new(Some(ENGINE.into()), model, Device::Cpu);
    let err = one_second(&engine).await.unwrap_err();
    assert!(
        matches!(
            err,
            EngineError::Load {
                kind: FailKind::BadRequest,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(engine.worker_pid().is_some(), "the worker stays");
}

/// An engine that speaks another protocol is refused, by the handle and by
/// the setup probe alike, with the message that says what to do; the real
/// engine passes the probe.
#[tokio::test]
async fn an_engine_of_another_build_is_refused() {
    let _serial = SERIAL.lock().await;
    let other = fake_engine("other-build", "", 999, "cat >/dev/null");
    let refusal = format!(
        "whisrs-engine at {} speaks protocol 999, this whisrsd needs {PROTOCOL_VERSION}: \
         reinstall so both come from one build",
        other.display()
    );

    let engine = Engine::new(Some(other.clone()), missing_model(), Device::Cpu);
    let err = one_second(&engine).await.unwrap_err();
    assert!(matches!(err, EngineError::Unavailable(_)), "{err:?}");
    assert_eq!(err.to_string(), refusal);
    assert_eq!(engine.worker_pid(), None, "the other build is not kept");

    assert_eq!(probe_engine(&other).unwrap_err(), refusal);
    let hello = probe_engine(Path::new(ENGINE)).expect("this build's engine");
    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert_eq!(hello.engine, env!("CARGO_PKG_VERSION"));
}
