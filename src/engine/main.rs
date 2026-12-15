//! PILOT `whisrs-engine`: the transcribe-cpp worker. Must never `use whisrs::`
//! (the lib links whisper-rs; two static ggml copies in one process collide).
//!
//! whisrs-engine <model> <wav> [cpu|vulkan|auto] [--words]

// The whole protocol, both sides: this pilot uses only the version yet.
#[allow(dead_code)]
#[path = "../transcription/local_transcribe/protocol.rs"]
mod protocol;

/// One transcription from the command line.
#[derive(Debug)]
struct TranscribeRequest {
    model: String,
    wav: String,
    device: String,
    word_timestamps: bool,
}

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions, SessionOptions, TimestampKind};

/// This process's GPU buffer memory (i915/xe GEM, from DRM fdinfo), in MB.
fn drm_total_mb() -> u64 {
    let mut kib = 0u64;
    if let Ok(rd) = std::fs::read_dir("/proc/self/fdinfo") {
        for e in rd.flatten() {
            let Ok(s) = std::fs::read_to_string(e.path()) else {
                continue;
            };
            if !s.contains("drm-driver") {
                continue;
            }
            for l in s.lines().filter(|l| l.starts_with("drm-total-")) {
                let mut it = l.split_whitespace().skip(1);
                let v: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
                kib += match it.next() {
                    Some("KiB") => v,
                    Some("MiB") => v * 1024,
                    _ => v / 1024,
                };
            }
        }
    }
    kib / 1024
}

fn vm_hwm_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .unwrap_or(0)
        / 1024
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: whisrs-engine <model> <wav> [cpu|vulkan|auto] [--words]");
        std::process::exit(2);
    }
    let req = TranscribeRequest {
        model: args[1].clone(),
        wav: args[2].clone(),
        device: args.get(3).cloned().unwrap_or_else(|| "auto".into()),
        word_timestamps: args.iter().any(|a| a == "--words"),
    };
    eprintln!("protocol v{} {:?}", protocol::PROTOCOL_VERSION, req);

    // GPU memory sampler (peak over the whole run).
    let peak = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (p, s) = (peak.clone(), stop.clone());
    let sampler = std::thread::spawn(move || {
        while !s.load(Ordering::Relaxed) {
            p.fetch_max(drm_total_mb(), Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });

    let mut reader = hound::WavReader::open(&req.wav)?;
    anyhow::ensure!(
        reader.spec().sample_rate == 16_000 && reader.spec().channels == 1,
        "need 16 kHz mono"
    );
    let pcm: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.map(|v| v as f32 / 32768.0))
        .collect::<Result<_, _>>()?;

    let backend = match req.device.as_str() {
        "cpu" => Backend::Cpu,
        "vulkan" => Backend::Vulkan,
        _ => Backend::Auto,
    };
    let t = Instant::now();
    let model = Model::load_with(
        &req.model,
        &ModelOptions {
            backend,
            ..Default::default()
        },
    )?;
    let mut session = model.session_with(&SessionOptions {
        n_threads: 4,
        ..Default::default()
    })?;
    let load_s = t.elapsed().as_secs_f64();
    let caps = model.capabilities()?;

    let t = Instant::now();
    let r = session.run(
        &pcm,
        &RunOptions {
            language: caps
                .languages
                .iter()
                .any(|l| l == "en")
                .then(|| "en".to_string()),
            timestamps: if req.word_timestamps {
                TimestampKind::Word
            } else {
                TimestampKind::None
            },
            ..Default::default()
        },
    );
    let run_s = t.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let _ = sampler.join();

    let audio_s = pcm.len() as f64 / 16_000.0;
    match r {
        Ok(tr) => {
            println!("{}", tr.text.trim());
            eprintln!(
                "arch={} backend={} audio={audio_s:.1}s load={load_s:.2}s run={run_s:.2}s xrt={:.1} words={} segments={} last_word_end_ms={} max_audio_ms={} vm_hwm_mb={} gpu_peak_mb={}",
                model.arch(),
                model.backend(),
                audio_s / run_s,
                tr.words.len(),
                tr.segments.len(),
                tr.words.last().map_or(0, |w| w.t1_ms),
                caps.max_audio_ms,
                vm_hwm_mb(),
                peak.load(Ordering::Relaxed),
            );
        }
        Err(e) => {
            eprintln!("run failed after {run_s:.2}s: {e}");
            std::process::exit(1);
        }
    }
    Ok(())
}
