//! Ogg Opus uploads for dictation (`[audio] upload_format = "opus"`).
//!
//! A dictation reaches a batch backend as 16 kHz mono i16 WAV, about 32 kB a
//! second. On a slow uplink sending it is most of the wait after the stop.
//! Opus at 24 kb/s, voice tuned, is about a tenth of that, so
//! [`wav_to_ogg_opus`] re-encodes it for the cloud backends whose APIs take
//! Ogg (OpenAI, Groq, Deepgram REST) and for an ASR sidecar when the user
//! picks it.
//!
//! The encoder is libopus itself, from one of two places ([`libopus`]): the
//! `opus` feature compiles in `unsafe-libopus` (libopus 1.3.1 translated to
//! Rust), with no C toolchain or cmake and nothing needed at run time; the
//! `opus-system` feature links the system's shared libopus through
//! pkg-config, so the distribution keeps it updated. Only the encoder calls
//! differ; the Ogg stream below is the same.
//!
//! The stream follows RFC 7845: an `OpusHead` page whose pre-skip is the
//! encoder's lookahead at 48 kHz, an `OpusTags` page, then 20 ms packets, a
//! page a second, with granule positions in 48 kHz samples.
//! The encoder is fed zeros past the end until it has seen the lookahead
//! too, and the last page's granule position (on the page marked end of
//! stream) trims that padding off again, so a decoder returns exactly the
//! samples the WAV held.

mod libopus;

use libopus::{
    encoder_get, encoder_set, opus_encode, opus_encoder_create, opus_encoder_destroy, OpusEncoder,
    OPUS_APPLICATION_VOIP, OPUS_GET_LOOKAHEAD_REQUEST, OPUS_OK, OPUS_SET_BITRATE_REQUEST,
    OPUS_SET_COMPLEXITY_REQUEST, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE,
};

use super::{decode_wav_samples, SEGMENT_SAMPLE_RATE};

/// Bit rate of the upload, voice quality for 16 kHz speech.
const BITRATE: i32 = 24_000;

/// 0 (fastest) to 10. Low, so the encode stays a small part of the wait.
const COMPLEXITY: i32 = 2;

/// Samples in one 20 ms frame at [`SEGMENT_SAMPLE_RATE`].
const FRAME: usize = SEGMENT_SAMPLE_RATE / 50;

/// Ogg granule positions count 48 kHz samples, whatever the input rate.
const GRANULE_RATE: usize = 48_000;

/// Granule positions per input sample.
const GRANULE_PER_SAMPLE: u64 = (GRANULE_RATE / SEGMENT_SAMPLE_RATE) as u64;

/// Packets per Ogg page: a page a second.
const PACKETS_PER_PAGE: usize = 50;

/// Largest packet libopus writes for one frame (its recommended buffer).
const MAX_PACKET: usize = 4000;

/// Stream serial number of the single logical stream ("WHRS").
const SERIAL: u32 = 0x5748_5253;

/// A libopus encoder, destroyed on drop.
struct Encoder(*mut OpusEncoder);

impl Encoder {
    /// A 16 kHz mono VoIP encoder with [`BITRATE`], [`COMPLEXITY`] and the
    /// voice signal hint.
    fn new() -> anyhow::Result<Self> {
        let mut err = 0;
        // SAFETY: valid arguments; the result is checked before use.
        let raw = unsafe {
            opus_encoder_create(
                SEGMENT_SAMPLE_RATE as i32,
                1,
                OPUS_APPLICATION_VOIP,
                &mut err,
            )
        };
        if raw.is_null() || err != OPUS_OK {
            anyhow::bail!("opus_encoder_create failed ({err})");
        }
        let encoder = Self(raw);
        for (request, value) in [
            (OPUS_SET_BITRATE_REQUEST, BITRATE),
            (OPUS_SET_COMPLEXITY_REQUEST, COMPLEXITY),
            (OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_VOICE),
        ] {
            // SAFETY: a live encoder; each SET request takes one opus_int32.
            let rc = unsafe { encoder_set(encoder.0, request, value) };
            anyhow::ensure!(rc == OPUS_OK, "opus_encoder_ctl({request}) failed ({rc})");
        }
        Ok(encoder)
    }

    /// The encoder's delay, in input samples.
    fn lookahead(&self) -> anyhow::Result<usize> {
        let mut lookahead = 0i32;
        // SAFETY: a live encoder; GET_LOOKAHEAD writes one opus_int32.
        let rc = unsafe { encoder_get(self.0, OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead) };
        anyhow::ensure!(rc == OPUS_OK, "opus lookahead query failed ({rc})");
        Ok(usize::try_from(lookahead)?)
    }

    /// Encode one [`FRAME`] of samples into `out`; returns the packet.
    fn encode<'a>(&mut self, frame: &[i16; FRAME], out: &'a mut [u8]) -> anyhow::Result<&'a [u8]> {
        // SAFETY: `frame` holds FRAME samples and `out` is writable for its
        // length.
        let n = unsafe {
            opus_encode(
                self.0,
                frame.as_ptr(),
                FRAME as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        anyhow::ensure!(n > 0, "opus_encode failed ({n})");
        Ok(&out[..n as usize])
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_encoder_create, destroyed once.
        unsafe { opus_encoder_destroy(self.0) }
    }
}

/// The `OpusHead` identification header (RFC 7845 section 5.1): version 1,
/// mono, `pre_skip` at 48 kHz, the input rate, no gain, mapping family 0.
fn opus_head(pre_skip: u16) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(1);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&(SEGMENT_SAMPLE_RATE as u32).to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    head
}

/// The `OpusTags` comment header (RFC 7845 section 5.2): the vendor (whisrs
/// and the libopus that encoded it) and no comments.
fn opus_tags() -> Vec<u8> {
    let vendor = format!(
        "whisrs {} ({})",
        env!("CARGO_PKG_VERSION"),
        libopus::version()
    );
    let vendor = vendor.as_bytes();
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());
    tags
}

/// Encode a 16 kHz mono 16-bit WAV as Ogg Opus. Any other WAV is an error,
/// which sends the WAV as it is.
pub(crate) fn wav_to_ogg_opus(wav: &[u8]) -> anyhow::Result<Vec<u8>> {
    let spec = hound::WavReader::new(std::io::Cursor::new(wav))?.spec();
    anyhow::ensure!(
        spec.sample_rate as usize == SEGMENT_SAMPLE_RATE
            && spec.channels == 1
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "not a 16 kHz mono 16-bit PCM WAV: {spec:?}"
    );
    encode_ogg_opus(&decode_wav_samples(wav)?)
}

/// Encode 16 kHz mono samples as an Ogg Opus stream.
pub(crate) fn encode_ogg_opus(samples: &[i16]) -> anyhow::Result<Vec<u8>> {
    use ogg::writing::{PacketWriteEndInfo, PacketWriter};

    let mut encoder = Encoder::new()?;
    let lookahead = encoder.lookahead()?;
    let pre_skip = u16::try_from(lookahead as u64 * GRANULE_PER_SAMPLE)?;

    // Enough frames for the samples and the lookahead behind them, so the
    // last sample is fully encoded; the padding is trimmed by the final
    // granule position.
    let frames = (samples.len() + lookahead).div_ceil(FRAME);
    let end_granule = u64::from(pre_skip) + samples.len() as u64 * GRANULE_PER_SAMPLE;

    // About 3.2 bytes a frame of header and 60 of payload at 24 kb/s.
    let mut out = Vec::with_capacity(frames * 64 + 256);
    let mut writer = PacketWriter::new(&mut out);
    let ogg_error = |e: std::io::Error| anyhow::anyhow!("Ogg writer: {e}");
    writer
        .write_packet(opus_head(pre_skip), SERIAL, PacketWriteEndInfo::EndPage, 0)
        .map_err(ogg_error)?;
    writer
        .write_packet(opus_tags(), SERIAL, PacketWriteEndInfo::EndPage, 0)
        .map_err(ogg_error)?;

    let mut frame = [0i16; FRAME];
    let mut packet = vec![0u8; MAX_PACKET];
    for index in 0..frames {
        let start = (index * FRAME).min(samples.len());
        let end = (start + FRAME).min(samples.len());
        frame.fill(0);
        frame[..end - start].copy_from_slice(&samples[start..end]);
        let bytes = encoder.encode(&frame, &mut packet)?.to_vec();

        let last = index + 1 == frames;
        let (info, granule) = if last {
            (PacketWriteEndInfo::EndStream, end_granule)
        } else if (index + 1) % PACKETS_PER_PAGE == 0 {
            (
                PacketWriteEndInfo::EndPage,
                (index as u64 + 1) * FRAME as u64 * GRANULE_PER_SAMPLE,
            )
        } else {
            (PacketWriteEndInfo::NormalPacket, 0)
        };
        writer
            .write_packet(bytes, SERIAL, info, granule)
            .map_err(ogg_error)?;
    }
    drop(writer);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::wav::encode_wav;
    use libopus::{opus_decode, opus_decoder_create, opus_decoder_destroy, OpusDecoder};

    /// A decoder at 16 kHz mono from the same libopus, for checking what was
    /// encoded.
    struct Decoder(*mut OpusDecoder);

    impl Decoder {
        fn new() -> Self {
            let mut err = 0;
            let raw = unsafe { opus_decoder_create(SEGMENT_SAMPLE_RATE as i32, 1, &mut err) };
            assert!(!raw.is_null() && err == OPUS_OK, "decoder ({err})");
            Self(raw)
        }

        fn decode(&mut self, packet: &[u8]) -> Vec<i16> {
            let mut pcm = vec![0i16; FRAME * 6];
            let n = unsafe {
                opus_decode(
                    self.0,
                    packet.as_ptr(),
                    packet.len() as i32,
                    pcm.as_mut_ptr(),
                    pcm.len() as i32,
                    0,
                )
            };
            assert!(n > 0, "opus_decode ({n})");
            pcm.truncate(n as usize);
            pcm
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            unsafe { opus_decoder_destroy(self.0) }
        }
    }

    /// What a reader finds in an Ogg Opus stream.
    struct Parsed {
        head: Vec<u8>,
        tags: Vec<u8>,
        /// Audio packets with the granule position of the page they end.
        packets: Vec<(Vec<u8>, u64)>,
        last_is_eos: bool,
    }

    /// Read every packet with the ogg crate, which checks each page's CRC.
    fn parse(ogg: &[u8]) -> Parsed {
        let mut reader = ogg::PacketReader::new(std::io::Cursor::new(ogg));
        let mut packets = Vec::new();
        let mut last_is_eos = false;
        while let Some(packet) = reader.read_packet().expect("valid Ogg page and CRC") {
            assert_eq!(packet.stream_serial(), SERIAL);
            last_is_eos = packet.last_in_stream();
            let granule = packet.absgp_page();
            packets.push((packet.data, granule));
        }
        let mut packets = packets.into_iter();
        let head = packets.next().expect("OpusHead").0;
        let tags = packets.next().expect("OpusTags").0;
        Parsed {
            head,
            tags,
            packets: packets.collect(),
            last_is_eos,
        }
    }

    /// Syllables of a voiced tone over a noise floor: 120-220 Hz pitch with
    /// harmonics, 200 ms on and 100 ms off.
    fn speech_like(len: usize) -> Vec<i16> {
        let mut state = 0x2545_f491_u32;
        (0..len)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state as i16 / 200) as f64;
                let t = i as f64 / SEGMENT_SAMPLE_RATE as f64;
                let voiced = (i / 1600) % 3 != 2;
                let pitch = 170.0 + 50.0 * (t * 1.3).sin();
                let tone: f64 = (1..=6)
                    .map(|h| (std::f64::consts::TAU * pitch * h as f64 * t).sin() / h as f64)
                    .sum();
                (if voiced { tone * 5000.0 } else { 0.0 } + noise) as i16
            })
            .collect()
    }

    #[test]
    fn ogg_opus_stream_is_well_formed() {
        let lookahead = Encoder::new().unwrap().lookahead().unwrap();
        // Lengths around a frame and a page: a single sample, one frame, a
        // second and a bit, 17 s.
        for len in [
            1,
            FRAME,
            FRAME * PACKETS_PER_PAGE + 77,
            17 * SEGMENT_SAMPLE_RATE,
        ] {
            let samples = speech_like(len);
            let parsed = parse(&encode_ogg_opus(&samples).unwrap());

            let head = &parsed.head;
            assert_eq!(head.len(), 19);
            assert_eq!(&head[..8], b"OpusHead");
            assert_eq!(head[8], 1, "version");
            assert_eq!(head[9], 1, "channels");
            let pre_skip = u16::from_le_bytes([head[10], head[11]]);
            assert_eq!(usize::from(pre_skip), lookahead * 3, "pre-skip at 48 kHz");
            assert_eq!(&head[12..16], &16_000u32.to_le_bytes(), "input rate");
            assert_eq!(&head[16..19], &[0, 0, 0], "gain and mapping family");
            assert!(parsed.tags.starts_with(b"OpusTags"));
            let vendor = String::from_utf8_lossy(&parsed.tags[12..parsed.tags.len() - 4]);
            assert!(vendor.starts_with("whisrs "), "{vendor}");
            assert!(
                vendor.ends_with(&format!("({})", libopus::version())),
                "{vendor}"
            );

            assert!(parsed.last_is_eos, "len {len}");
            let frames = (len + lookahead).div_ceil(FRAME);
            assert_eq!(parsed.packets.len(), frames, "len {len}");
            let end = parsed.packets.last().unwrap().1;
            assert_eq!(end, u64::from(pre_skip) + len as u64 * 3, "len {len}");
            // The granule positions of the pages before it are whole frames.
            assert!(end <= frames as u64 * FRAME as u64 * 3, "len {len}");
            let mut previous = 0;
            for (i, (_, granule)) in parsed.packets.iter().enumerate() {
                if (i + 1) % PACKETS_PER_PAGE == 0 && i + 1 < frames {
                    assert_eq!(*granule, (i as u64 + 1) * 960, "packet {i}");
                }
                assert!(*granule >= previous, "packet {i}");
                previous = *granule;
            }
        }
    }

    #[test]
    fn ogg_opus_decodes_to_the_same_length_and_is_a_tenth_of_the_wav() {
        let samples = speech_like(17 * SEGMENT_SAMPLE_RATE);
        let wav = encode_wav(&samples).unwrap();
        let ogg = wav_to_ogg_opus(&wav).unwrap();
        assert!(
            ogg.len() * 8 < wav.len(),
            "{} of {} bytes",
            ogg.len(),
            wav.len()
        );

        let parsed = parse(&ogg);
        let pre_skip = usize::from(u16::from_le_bytes([parsed.head[10], parsed.head[11]])) / 3;
        let mut decoder = Decoder::new();
        let mut decoded: Vec<i16> = Vec::new();
        for (packet, _) in &parsed.packets {
            decoded.extend(decoder.decode(packet));
        }
        // What a player keeps: the pre-skip off the front, and the end the
        // final granule position names.
        let end = parsed.packets.last().unwrap().1 as usize / 3;
        let kept = &decoded[pre_skip..end];
        assert_eq!(kept.len(), samples.len());

        // Lossy, but the same sound: the energy within a few dB, and the
        // syllables where they were.
        let energy = |s: &[i16]| s.iter().map(|&x| (x as f64).powi(2)).sum::<f64>();
        let ratio = energy(kept) / energy(&samples);
        assert!((0.5..2.0).contains(&ratio), "energy ratio {ratio}");
        let dot: f64 = kept
            .iter()
            .zip(&samples)
            .map(|(&a, &b)| a as f64 * b as f64)
            .sum();
        let correlation = dot / (energy(kept) * energy(&samples)).sqrt();
        assert!(correlation > 0.5, "correlation {correlation}");
    }

    #[test]
    fn other_wav_formats_are_refused() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
        writer.write_sample(0i16).unwrap();
        writer.finalize().unwrap();
        assert!(wav_to_ogg_opus(&cursor.into_inner()).is_err());
        assert!(wav_to_ogg_opus(b"not a wav").is_err());
    }
}
