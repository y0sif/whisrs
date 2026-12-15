//! Downloading a model into the models folder: a whisper.cpp model from
//! whisper.cpp's Hugging Face repo, or a `local-transcribe` catalog model
//! from the commit its entry pins, its sha256 computed as it streams in.
//!
//! The file is written as a `.part` of its own (`<file>.<pid>-<id>.part`,
//! so two downloads of one model never share one) and renamed only once it
//! is whole and, for a catalog model, its sha256 matched: a cancelled, cut,
//! short or corrupt download never leaves a model that looks installed, and
//! each removes its own `.part` on every way out but success.

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use ring::digest;

use crate::config::catalog::TranscribeModel;

/// Where whisper.cpp's models are, by file name.
pub const BASE_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

/// How long a read may stall, and the answer take, before the download
/// fails.
pub const STALL: Duration = Duration::from_secs(10);

/// What to download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A whisper.cpp model by name (`base.en`), from [`BASE_URL`].
    Whisper(String),
    /// A `local-transcribe` catalog model, from its pinned URL, checked
    /// against its sha256.
    Transcribe(&'static TranscribeModel),
}

impl Source {
    /// The file it is saved as: `ggml-<name>.bin`, or the catalog entry's.
    pub fn file(&self) -> String {
        match self {
            Source::Whisper(name) => file_name(name),
            Source::Transcribe(model) => model.file.to_string(),
        }
    }

    /// Where it downloads from, a whisper model from `whisper_base`.
    fn url(&self, whisper_base: &str) -> String {
        match self {
            Source::Whisper(name) => {
                format!("{}/{}", whisper_base.trim_end_matches('/'), file_name(name))
            }
            Source::Transcribe(model) => model.url(),
        }
    }

    /// The sha256 its file must have: a catalog model's. whisper.cpp's repo
    /// is not pinned to a commit, so its files have none to match.
    fn sha256(&self) -> Option<&'static str> {
        match self {
            Source::Whisper(_) => None,
            Source::Transcribe(model) => Some(model.sha256),
        }
    }

    /// Why it cannot be downloaded: a name that is not a file name.
    fn refused(&self) -> Option<String> {
        let name = match self {
            Source::Whisper(name) => name.as_str(),
            Source::Transcribe(model) => model.file,
        };
        let file_name = !name.is_empty()
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        (!file_name).then(|| format!("{name:?} is not a model name"))
    }
}

/// A new download's id, for its `.part`.
pub fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Where download `id` of `source` writes, in `dir`, until it is whole.
pub fn part_path(dir: &Path, source: &Source, id: u64) -> PathBuf {
    dir.join(format!(
        "{}.{}-{id}.part",
        source.file(),
        std::process::id()
    ))
}

/// The file a whisper model is saved as: `ggml-<name>.bin`.
pub fn file_name(name: &str) -> String {
    format!("ggml-{name}.bin")
}

/// Where whisper model `name` goes in `dir`.
pub fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(file_name(name))
}

/// Why a download did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadError {
    Cancelled,
    Failed(String),
}

impl fmt::Display for DownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DownloadError::Cancelled => f.write_str("download cancelled"),
            DownloadError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Download `source` into `dir` as download `id` (its `.part` is
/// [`part_path`]), a whisper model from `whisper_base` ([`BASE_URL`], or a
/// test's server); the file it wrote. `on_progress` hears the bytes so far
/// and the size, when the server said it; `cancel` stops it between reads.
pub fn download_from(
    whisper_base: &str,
    source: &Source,
    dir: &Path,
    id: u64,
    on_progress: impl FnMut(u64, Option<u64>),
    cancel: &AtomicBool,
) -> Result<PathBuf, DownloadError> {
    fetch(
        &source.url(whisper_base),
        STALL,
        source,
        dir,
        id,
        on_progress,
        cancel,
    )
}

/// [`download_from`] from `url`, a read stalling `stall` failing it.
fn fetch(
    url: &str,
    stall: Duration,
    source: &Source,
    dir: &Path,
    id: u64,
    mut on_progress: impl FnMut(u64, Option<u64>),
    cancel: &AtomicBool,
) -> Result<PathBuf, DownloadError> {
    let failed = |why: String| DownloadError::Failed(why);
    if let Some(why) = source.refused() {
        return Err(failed(why));
    }
    fs::create_dir_all(dir)
        .map_err(|e| failed(format!("failed to create {}: {e}", dir.display())))?;
    let client = reqwest::blocking::Client::builder()
        .user_agent("whisrs")
        .connect_timeout(stall)
        .timeout(stall)
        .build()
        .map_err(|e| failed(format!("failed to build an HTTP client: {e}")))?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|e| failed(format!("cannot reach {url}: {e}")))?;
    if !response.status().is_success() {
        return Err(failed(format!(
            "download failed: HTTP {} from {url}",
            response.status()
        )));
    }
    let total = response.content_length();

    let part = part_path(dir, source, id);
    let dest = dir.join(source.file());
    let result = (|| {
        let mut file = File::create(&part)
            .map_err(|e| failed(format!("failed to create {}: {e}", part.display())))?;
        let mut sha256 = digest::Context::new(&digest::SHA256);
        let mut buf = vec![0u8; 64 * 1024];
        let mut done: u64 = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(DownloadError::Cancelled);
            }
            let n = response
                .read(&mut buf)
                .map_err(|e| failed(format!("download interrupted: {e}")))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| failed(format!("failed to write the model: {e}")))?;
            sha256.update(&buf[..n]);
            done += n as u64;
            on_progress(done, total);
        }
        match total {
            Some(total) if total != done => {
                return Err(failed(format!("download ended at {done} of {total} bytes")))
            }
            _ if done == 0 => return Err(failed("the download was empty".to_string())),
            _ => {}
        }
        if let Some(expected) = source.sha256() {
            let got: String = sha256
                .finish()
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            if !got.eq_ignore_ascii_case(expected) {
                return Err(failed(format!(
                    "{} does not match its sha256 (expected {expected}, got {got}), so it was \
                     removed",
                    source.file()
                )));
            }
        }
        file.sync_all()
            .map_err(|e| failed(format!("failed to write the model: {e}")))?;
        fs::rename(&part, &dest)
            .map_err(|e| failed(format!("failed to save {}: {e}", dest.display())))?;
        Ok(dest.clone())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;

    use crate::config::catalog::{TimestampUnit, TRANSCRIBE_MODELS};

    use super::*;

    /// How the fake server answers its one request.
    enum Answer {
        /// 200 with the body, and its length as Content-Length.
        Whole(Vec<u8>),
        /// 200 saying `length`, sending `body`, then closing.
        Short {
            length: usize,
            body: Vec<u8>,
        },
        /// 200 saying `length`, sending `body`, then holding the connection
        /// until the test says so.
        Hold {
            length: usize,
            body: Vec<u8>,
        },
        NotFound,
    }

    /// A server on a free local port for one request; its base URL, what
    /// path it was asked for, and a sender that lets a held answer go.
    fn serve(answer: Answer) -> (String, mpsc::Receiver<String>, mpsc::Sender<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (asked_tx, asked) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let _ = asked_tx.send(first.split_whitespace().nth(1).unwrap_or("").to_string());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let head = |length: usize| {
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
            };
            match answer {
                Answer::Whole(body) => {
                    stream.write_all(head(body.len()).as_bytes()).unwrap();
                    stream.write_all(&body).unwrap();
                }
                Answer::Short { length, body } => {
                    stream.write_all(head(length).as_bytes()).unwrap();
                    stream.write_all(&body).unwrap();
                }
                Answer::Hold { length, body } => {
                    stream.write_all(head(length).as_bytes()).unwrap();
                    stream.write_all(&body).unwrap();
                    stream.flush().unwrap();
                    let _ = released.recv_timeout(Duration::from_secs(10));
                }
                Answer::NotFound => {
                    stream
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                }
            }
        });
        (base, asked, release)
    }

    /// A whisper model by name.
    fn whisper(name: &str) -> Source {
        Source::Whisper(name.to_string())
    }

    /// The files left in `dir`.
    fn left(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// A whole download is renamed into place: a whisper model as it
    /// came, a catalog model once its sha256 matched.
    #[test]
    fn a_whole_download_is_renamed_into_place() {
        let body: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let (base, asked, _release) = serve(Answer::Whole(body.clone()));
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        let mut seen = Vec::new();
        let saved = download_from(
            &base,
            &whisper("tiny.en"),
            &models,
            1,
            |done, total| seen.push((done, total)),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(saved, models.join("ggml-tiny.en.bin"));
        assert_eq!(asked.recv().unwrap(), "/ggml-tiny.en.bin");
        assert_eq!(fs::read(&saved).unwrap(), body);
        assert_eq!(left(&models), ["ggml-tiny.en.bin"]);
        assert_eq!(seen.last(), Some(&(200_000, Some(200_000))));

        // A catalog model is saved as its entry's file only when the bytes
        // match its sha256: a mismatch says both hashes and leaves nothing.
        // sha256("abc"), FIPS 180-2's test vector.
        static ABC: TranscribeModel = TranscribeModel {
            id: "test",
            label: "Test",
            repo: "test/test",
            revision: "0",
            file: "test-Q8_0.gguf",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            license: "",
            languages: &["en"],
            vocabulary: false,
            timestamps: TimestampUnit::Word,
            ram_cpu_mb: 0,
            ram_gpu_mb: 0,
        };
        let source = Source::Transcribe(&ABC);
        for (body, kept) in [(&b"abc"[..], true), (&b"abd"[..], false)] {
            let (base, asked, _release) = serve(Answer::Whole(body.to_vec()));
            let dir = tempfile::tempdir().unwrap();
            let url = format!("{base}/test/test/resolve/0/test-Q8_0.gguf");
            let result = fetch(
                &url,
                STALL,
                &source,
                dir.path(),
                1,
                |_, _| {},
                &AtomicBool::new(false),
            );
            assert_eq!(asked.recv().unwrap(), "/test/test/resolve/0/test-Q8_0.gguf");
            if kept {
                assert_eq!(result, Ok(dir.path().join("test-Q8_0.gguf")), "abc");
                assert_eq!(left(dir.path()), ["test-Q8_0.gguf"]);
            } else {
                let Err(DownloadError::Failed(why)) = result else {
                    panic!("abd: {result:?}");
                };
                assert_eq!(
                    why,
                    "test-Q8_0.gguf does not match its sha256 (expected \
                     ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad, got \
                     a52d159f262b2c6ddb724a61840befc36eb30c88877a4030b65cbe86298449c9), so it \
                     was removed"
                );
                assert!(left(dir.path()).is_empty(), "abd: {:?}", left(dir.path()));
            }
        }
        // The catalog's own come from their pinned revision.
        let nano = Source::Transcribe(&TRANSCRIBE_MODELS[1]);
        assert_eq!(
            nano.url(BASE_URL),
            "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/\
             e964315c3683c5c767418452ccce0819f455ac11/cohere-transcribe-2.0-nano-Q8_0.gguf"
        );
    }

    /// Esc mid-body: nothing is left, neither the model nor its `.part`.
    #[test]
    fn a_cancel_mid_body_leaves_nothing() {
        let (base, _asked, release) = serve(Answer::Hold {
            length: 5_000_000,
            body: vec![7u8; 100_000],
        });
        let dir = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let result = download_from(
            &base,
            &whisper("base.en"),
            dir.path(),
            2,
            |done, _| {
                if done > 0 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );
        let _ = release.send(());
        assert_eq!(result, Err(DownloadError::Cancelled));
        assert!(left(dir.path()).is_empty(), "{:?}", left(dir.path()));
    }

    /// A body shorter than its Content-Length is a failure, and leaves
    /// nothing.
    #[test]
    fn a_short_body_fails_and_leaves_nothing() {
        let (base, _asked, _release) = serve(Answer::Short {
            length: 10_000,
            body: vec![1u8; 4_000],
        });
        let dir = tempfile::tempdir().unwrap();
        let result = download_from(
            &base,
            &whisper("small"),
            dir.path(),
            3,
            |_, _| {},
            &AtomicBool::new(false),
        );
        assert!(
            matches!(result, Err(DownloadError::Failed(_))),
            "{result:?}"
        );
        assert!(left(dir.path()).is_empty(), "{:?}", left(dir.path()));
    }

    #[test]
    fn a_404_fails_and_leaves_nothing() {
        let (base, _asked, _release) = serve(Answer::NotFound);
        let dir = tempfile::tempdir().unwrap();
        let result = download_from(
            &base,
            &whisper("nope"),
            dir.path(),
            3,
            |_, _| {},
            &AtomicBool::new(false),
        );
        match result {
            Err(DownloadError::Failed(why)) => assert!(why.contains("404"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(left(dir.path()).is_empty());
    }

    /// Each download writes a `.part` of its own and removes only it: a
    /// cancelled one leaves another download's `.part` of the same model.
    #[test]
    fn each_download_has_its_own_part() {
        let dir = tempfile::tempdir().unwrap();
        assert_ne!(
            part_path(dir.path(), &whisper("tiny.en"), 1),
            part_path(dir.path(), &whisper("tiny.en"), 2)
        );
        assert_ne!(next_id(), next_id());
        let other = part_path(dir.path(), &whisper("base.en"), 7);
        fs::write(&other, b"another download's bytes").unwrap();
        let (base, _asked, release) = serve(Answer::Hold {
            length: 5_000_000,
            body: vec![7u8; 100_000],
        });
        let cancel = AtomicBool::new(false);
        let result = download_from(
            &base,
            &whisper("base.en"),
            dir.path(),
            8,
            |_, _| cancel.store(true, Ordering::Relaxed),
            &cancel,
        );
        let _ = release.send(());
        assert_eq!(result, Err(DownloadError::Cancelled));
        assert!(!part_path(dir.path(), &whisper("base.en"), 8).exists());
        assert_eq!(fs::read(&other).unwrap(), b"another download's bytes");
        // Not a model either: model_files lists only whole ggml-*.bin.
        assert!(!other.to_string_lossy().ends_with(".bin"));
    }

    /// A read that stalls past the stall time fails the download, and its
    /// `.part` goes.
    #[test]
    fn a_stalled_read_fails_and_leaves_nothing() {
        let (base, _asked, release) = serve(Answer::Hold {
            length: 5_000_000,
            body: vec![7u8; 1_000],
        });
        let dir = tempfile::tempdir().unwrap();
        let start = std::time::Instant::now();
        let tiny = whisper("tiny");
        let result = fetch(
            &tiny.url(&base),
            Duration::from_millis(400),
            &tiny,
            dir.path(),
            9,
            |_, _| {},
            &AtomicBool::new(false),
        );
        let _ = release.send(());
        match result {
            Err(DownloadError::Failed(why)) => assert!(why.contains("interrupted"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(left(dir.path()).is_empty(), "{:?}", left(dir.path()));
        assert_eq!(STALL, Duration::from_secs(10));
    }

    #[test]
    fn a_name_is_never_a_path() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["", "../x", "a/b", ".hidden"] {
            let result = download_from(
                "http://127.0.0.1:9",
                &whisper(name),
                dir.path(),
                4,
                |_, _| {},
                &AtomicBool::new(false),
            );
            assert!(matches!(result, Err(DownloadError::Failed(_))), "{name}");
        }
    }
}
