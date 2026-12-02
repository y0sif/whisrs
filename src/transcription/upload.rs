//! What a batch backend puts on the wire, and the dictation upload.
//!
//! Every batch backend gets WAV. A recording chunk may go up as FLAC
//! ([`super::flac`]); a dictation, command or agent turn goes up as
//! `[audio] upload_format` says ([`BatchUpload::prepare`]): the WAV, or Ogg Opus
//! ([`super::opus`]) from OpenAI, Groq, Deepgram REST and an ASR sidecar.
//! Encoding never fails a turn: on any error the WAV goes as it is.
//!
//! [`BatchUpload::log_request`] writes the turn's timing line: format,
//! bytes, encode time, request time (upload and server) and kB/s, the
//! payload bytes over that whole request time. It includes the server's
//! work, so it is a lower bound on the uplink speed, not a measure of it.

use std::borrow::Cow;
use std::time::Duration;

use tracing::{debug, info};

use super::TranscriptionConfig;
use crate::config::UploadCodec;

/// How an upload is labelled on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UploadFormat {
    /// `Content-Type` of a raw body (Deepgram) or of the multipart file part.
    pub mime: &'static str,
    /// File name of the multipart file part.
    pub file_name: &'static str,
}

impl UploadFormat {
    pub(crate) const WAV: Self = Self {
        mime: "audio/wav",
        file_name: "audio.wav",
    };
    #[cfg(feature = "recording")]
    pub(crate) const FLAC: Self = Self {
        mime: "audio/flac",
        file_name: "audio.flac",
    };
    #[cfg(any(feature = "opus", feature = "opus-system"))]
    pub(crate) const OGG_OPUS: Self = Self {
        mime: "audio/ogg",
        file_name: "audio.ogg",
    };

    /// Short name for the log.
    fn name(self) -> &'static str {
        match self.file_name.rsplit('.').next() {
            Some("ogg") => "opus",
            Some(ext) => ext,
            None => "audio",
        }
    }
}

/// Audio ready to send, with the format it is in.
pub(crate) struct Upload<'a> {
    pub bytes: Cow<'a, [u8]>,
    pub format: UploadFormat,
}

/// A batch request's audio as it goes on the wire, and what it took to get
/// there, for the timing line.
pub(crate) struct BatchUpload<'a> {
    pub upload: Upload<'a>,
    /// Bytes of the WAV it was made from.
    wav_len: usize,
    /// Time spent encoding, when it was re-encoded.
    encoded_in: Option<Duration>,
    /// A dictation, command or agent turn (info line), not a recording
    /// phrase (debug line).
    turn: bool,
}

impl<'a> BatchUpload<'a> {
    /// The WAV, unchanged.
    fn wav(wav: &'a [u8], config: &TranscriptionConfig) -> Self {
        Self {
            upload: Upload {
                bytes: Cow::Borrowed(wav),
                format: UploadFormat::WAV,
            },
            wav_len: wav.len(),
            encoded_in: None,
            turn: config.upload.is_some(),
        }
    }

    /// `wav` in the format `config.upload` asks for. Ogg Opus is encoded on
    /// the blocking pool; empty audio, a recording phrase (`upload` is
    /// `None`) and any encoder failure send the WAV unchanged.
    pub(crate) async fn prepare(wav: &'a [u8], config: &TranscriptionConfig) -> Self {
        let unchanged = Self::wav(wav, config);
        if wav.is_empty() || config.upload != Some(UploadCodec::Opus) {
            return unchanged;
        }
        encode_opus(wav, unchanged).await
    }

    /// Log the request that sent this upload: `elapsed` from the first byte
    /// sent to the answer read, `ok` whether it succeeded.
    pub(crate) fn log_request(&self, elapsed: Duration, ok: bool) {
        let bytes = self.upload.bytes.len();
        let encoded = match self.encoded_in {
            Some(took) => format!(
                " (WAV {} bytes, encoded in {} ms)",
                self.wav_len,
                took.as_millis()
            ),
            None => String::new(),
        };
        let outcome = if ok { "" } else { " (failed)" };
        let ms = elapsed.as_millis().max(1);
        // Bytes per ms is kB per second.
        let rate = bytes as f64 / ms as f64;
        let line = format!(
            "upload: {} {bytes} bytes{encoded}; request{outcome} {ms} ms, {rate:.1} kB/s",
            self.upload.format.name()
        );
        if self.turn {
            info!("{line}");
        } else {
            debug!("{line}");
        }
    }
}

#[cfg(any(feature = "opus", feature = "opus-system"))]
async fn encode_opus<'a>(wav: &'a [u8], unchanged: BatchUpload<'a>) -> BatchUpload<'a> {
    use tracing::warn;

    let owned = wav.to_vec();
    let started = std::time::Instant::now();
    match tokio::task::spawn_blocking(move || super::opus::wav_to_ogg_opus(&owned)).await {
        Ok(Ok(ogg)) => BatchUpload {
            upload: Upload {
                bytes: Cow::Owned(ogg),
                format: UploadFormat::OGG_OPUS,
            },
            encoded_in: Some(started.elapsed()),
            ..unchanged
        },
        Ok(Err(e)) => {
            warn!("Opus encoding failed, uploading WAV instead: {e:#}");
            unchanged
        }
        Err(e) => {
            warn!("Opus encoder did not finish, uploading WAV instead: {e}");
            unchanged
        }
    }
}

/// Without the `opus` or `opus-system` feature there is no encoder: the WAV, unchanged. The
/// config never asks for Opus in such a build
/// ([`AudioConfig::upload_codec`](crate::config::AudioConfig::upload_codec)),
/// and its load warned once about an `upload_format = "opus"`.
#[cfg(not(any(feature = "opus", feature = "opus-system")))]
async fn encode_opus<'a>(_wav: &'a [u8], unchanged: BatchUpload<'a>) -> BatchUpload<'a> {
    unchanged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::wav::encode_wav;

    fn config(upload: Option<UploadCodec>) -> TranscriptionConfig {
        TranscriptionConfig {
            language: "en".to_string(),
            model: "m".to_string(),
            prompt: None,
            keyterms: Vec::new(),
            diarize: false,
            vad: Default::default(),
            soft_voices: true,
            upload,
        }
    }

    /// Opus only for a turn that asks for it, in a build that has it; WAV
    /// for everything else, including a recording phrase and empty audio.
    #[tokio::test]
    async fn dictation_upload_format_follows_the_config() {
        let wav = encode_wav(&[300i16; 16_000]).unwrap();
        let opus = if cfg!(any(feature = "opus", feature = "opus-system")) {
            "audio/ogg"
        } else {
            "audio/wav"
        };
        for (upload, audio, mime) in [
            (Some(UploadCodec::Opus), &wav[..], opus),
            (Some(UploadCodec::Wav), &wav[..], "audio/wav"),
            (None, &wav[..], "audio/wav"),
            (Some(UploadCodec::Opus), &[][..], "audio/wav"),
        ] {
            let prepared = BatchUpload::prepare(audio, &config(upload)).await;
            assert_eq!(prepared.upload.format.mime, mime, "{upload:?}");
            if prepared.upload.format == UploadFormat::WAV {
                assert_eq!(&prepared.upload.bytes[..], audio);
                assert!(prepared.encoded_in.is_none());
            } else {
                assert!(prepared.upload.bytes.starts_with(b"OggS"));
                assert!(prepared.encoded_in.is_some());
            }
        }
    }

    /// A WAV the encoder refuses goes as it is.
    #[tokio::test]
    async fn an_encoder_failure_sends_the_wav() {
        let not_wav = b"RIFF but not really".to_vec();
        let prepared = BatchUpload::prepare(&not_wav, &config(Some(UploadCodec::Opus))).await;
        assert_eq!(prepared.upload.format, UploadFormat::WAV);
        assert_eq!(&prepared.upload.bytes[..], &not_wav[..]);
    }
}
