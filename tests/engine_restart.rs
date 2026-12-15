//! whisrsd's handle on `whisrs-engine` when the worker dies or comes from
//! another build. No model is needed: a missing one is a load error the
//! engine answers, which proves a worker is there to answer.
#![cfg(feature = "local-transcribe")]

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

/// A stand-in engine: a shell script that says hello with `protocol`,
/// then runs `then`.
fn fake_engine(name: &str, protocol: u32, then: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hello = format!(
        r#"{{"event":"hello","protocol":{protocol},"engine":"0.0.0","transcribe_cpp":"0.0.0","gpu":[]}}"#
    );
    assert!(hello.len() < 256);
    let script = format!(
        "#!/bin/sh\nprintf '\\000\\000\\000\\{:03o}%s' '{hello}'\n{then}\n",
        hello.len()
    );
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("fake-engine-{name}.sh"));
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Wait until process `pid` has died (a zombie, or reaped).
fn wait_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat)
                if !stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, s)| s.starts_with('Z')) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return,
        }
    }
    panic!("process {pid} did not die");
}

/// A worker killed with SIGKILL fails the one job that finds it dead, with
/// how it ended; the job after starts a new worker. A worker that dies
/// after logging has its last lines quoted.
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

    // SAFETY: kill takes a pid and a signal number.
    assert_eq!(unsafe { libc::kill(first as i32, libc::SIGKILL) }, 0);
    wait_dead(first);
    let err = one_second(&engine).await.unwrap_err();
    match &err {
        EngineError::Crashed { status, .. } => {
            assert!(status.contains("SIGKILL"), "{err}")
        }
        other => panic!("not a crash: {other:?}"),
    }
    assert_eq!(engine.worker_pid(), None, "the dead worker is reaped");

    assert_model_missing(&one_second(&engine).await.unwrap_err());
    let second = engine.worker_pid().expect("a new worker");
    assert_ne!(second, first);

    let dies = fake_engine(
        "dies",
        PROTOCOL_VERSION,
        "head -c 4 >/dev/null\necho 'ERROR the GPU fell over' >&2\nexit 3",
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
}

/// An engine that speaks another protocol is refused, by the handle and by
/// the setup probe alike, with the message that says what to do; the real
/// engine passes the probe.
#[tokio::test]
async fn an_engine_of_another_build_is_refused() {
    let _serial = SERIAL.lock().await;
    let other = fake_engine("other-build", 999, "cat >/dev/null");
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
