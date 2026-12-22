//! Remove speaker pickup of the start sweep before dictation detects speech.
//! Keep at most one sweep of lookahead and release unmatched audio verbatim.

use super::start_sweep;
use crate::audio::capture::SAMPLE_RATE;

// Search the first 800 ms for the onset. Probe every half millisecond,
// then refine to an individual sample only near a match.
const SEARCH: usize = SAMPLE_RATE as usize * 8 / 10;
const STEP: usize = 8;
// On a quick stop require just over half the sweep. A shorter chirp can
// match ordinary pitched sounds.
const MIN_LEN: usize = SAMPLE_RATE as usize / 12;

/// A single dictation's start cue matcher for mono 16 kHz PCM.
pub struct StartCueFilter {
    reference: Vec<(f32, f32)>,
    pending: Vec<i16>,
    searched: usize,
}

impl Default for StartCueFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl StartCueFilter {
    pub fn new() -> Self {
        Self {
            reference: start_sweep(SAMPLE_RATE).collect(),
            pending: Vec::new(),
            searched: 0,
        }
    }

    /// Later audio can bypass the filter entirely.
    pub fn is_finished(&self) -> bool {
        self.searched >= SEARCH
    }

    /// Filter a complete dictation in place, scanning only its beginning.
    pub fn filter_prefix(samples: &mut [i16]) {
        let filter = Self::new();
        process(samples, &filter.reference, SEARCH, MIN_LEN);
    }

    /// Return ready audio, keeping at most 150 ms for the next match.
    pub fn push(&mut self, samples: &[i16]) -> Vec<i16> {
        if self.is_finished() {
            return samples.to_vec();
        }
        self.pending.extend_from_slice(samples);
        let ready = process(
            &mut self.pending,
            &self.reference,
            SEARCH - self.searched,
            self.reference.len(),
        );
        self.searched += ready;
        if self.is_finished() {
            return std::mem::take(&mut self.pending);
        }
        self.pending.drain(..ready).collect()
    }

    /// Flush even a short toggle. A fragment too short to identify passes through.
    pub fn finish(&mut self) -> Vec<i16> {
        process(
            &mut self.pending,
            &self.reference,
            SEARCH - self.searched,
            MIN_LEN,
        );
        self.searched = SEARCH;
        std::mem::take(&mut self.pending)
    }
}

fn process(
    samples: &mut [i16],
    reference: &[(f32, f32)],
    remaining: usize,
    required: usize,
) -> usize {
    let mut pos = 0;
    while pos < remaining && pos + required <= samples.len() {
        let n = reference.len().min(samples.len() - pos);
        let window = &mut samples[pos..pos + n];
        let score = |lag: usize| fit(&window[lag..], reference);
        // A cheap coarse probe can be slightly misaligned. For subtraction,
        // require a stronger match (about 0.25 normalized correlation), and
        // wait until its peak falls in the step we are about to release.
        if score(STEP).fraction > 0.04 {
            let (lag, best) = (0..=STEP * 4)
                .map(|lag| (lag, score(lag)))
                .max_by(|a, b| a.1.fraction.total_cmp(&b.1.fraction))
                .expect("the lag range includes zero");
            if best.fraction > 0.065 && lag < STEP {
                for (x, &(s, c)) in window[lag..].iter_mut().zip(reference) {
                    *x = (f32::from(*x) - best.sin * s - best.cos * c).round() as i16;
                }
            }
        }
        pos += STEP;
    }
    pos
}

struct Fit {
    fraction: f32,
    sin: f32,
    cos: f32,
}

// Project onto both phases of the sweep, which are orthogonal and have
// equal energy over a full sweep. Return the fraction of microphone energy
// explained by the match and both coefficients.
fn fit(samples: &[i16], reference: &[(f32, f32)]) -> Fit {
    let (mut energy, mut norm, mut sin, mut cos) = (0., 0., 0., 0.);
    for (&x, &(s, c)) in samples.iter().zip(reference) {
        let x = f32::from(x);
        energy += x * x;
        norm += (s * s + c * c) * 0.5;
        sin += x * s;
        cos += x * c;
    }
    Fit {
        fraction: (sin * sin + cos * cos) / (norm * energy).max(1.),
        sin: sin / norm,
        cos: cos / norm,
    }
}

#[cfg(test)]
mod tests {
    use super::super::TONE_SAMPLE_RATE;
    use super::*;

    #[test]
    fn suppresses_the_start_sweep_without_cutting_overlapping_audio() {
        // Sample the actual playback waveform at the microphone rate.
        let playback: Vec<_> = start_sweep(TONE_SAMPLE_RATE).map(|(s, _)| s).collect();
        for (name, len, start, peak, voice) in [
            ("no cue", 18000, 0, 0., true),
            ("quick stop", 600, 0, 0., true),
            ("normal", 16000, 4311, 1840., false),
            ("loud", 16000, 8325, 3680., false),
            ("overlap", 16000, 1337, 1840., true),
            ("partial sweep", 1900, 174, 3680., true),
        ] {
            let clean: Vec<_> = (0..len)
                .map(|i| {
                    if voice {
                        (800. * (i as f32 * 0.08).sin()) as i16
                    } else {
                        0
                    }
                })
                .collect();
            let mut mixed = clean.clone();
            for (i, x) in mixed[start..].iter_mut().enumerate() {
                let t = i as f32 * TONE_SAMPLE_RATE as f32 / SAMPLE_RATE as f32;
                let Some(pair) = playback.get(t as usize..t as usize + 2) else {
                    break;
                };
                *x += (peak * (pair[0] + (pair[1] - pair[0]) * t.fract())).round() as i16;
            }
            let mut filter = StartCueFilter::new();
            let mut out = Vec::new();
            for chunk in mixed.chunks(197) {
                out.extend(filter.push(chunk));
                assert!(filter.pending.len() <= 2400, "{name}");
            }
            out.extend(filter.finish());
            StartCueFilter::filter_prefix(&mut mixed);
            assert_eq!(out, mixed, "{name}");
            let error = out
                .iter()
                .zip(clean)
                .map(|(&x, y)| x.abs_diff(y))
                .max()
                .unwrap_or_else(|| panic!("{name}: no samples"));
            assert!(
                error <= if peak == 0. { 0 } else { 100 },
                "{name}: peak error {error}"
            );
        }
    }
}
