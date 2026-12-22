//! Synthetic speech.
//!
//! Loud harmonics of a fixed pitch, cut into irregular syllables with pauses between
//! phrases. That is what `sentinel_capture::vad` listens for: energy well above the gaps
//! and a low zero-crossing rate. The two sides of a call have different pitches, so a
//! recording says by itself which voice is on which channel, and the syllable pattern is
//! seeded, so it also says when.

use std::f64::consts::TAU;

/// Which side of the call is talking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speaker {
    /// The borrower, coming out of the calling application.
    Far,
    /// The agent, going into the microphone.
    Near,
}

impl Speaker {
    fn pitch(self) -> f64 {
        match self {
            Speaker::Far => 130.0,
            Speaker::Near => 210.0,
        }
    }

    /// Harmonics at least 30 Hz from any harmonic of the other voice.
    pub fn signature(self) -> [f64; 3] {
        match self {
            Speaker::Far => [260.0, 520.0, 780.0],
            Speaker::Near => [210.0, 420.0, 840.0],
        }
    }

    fn seed(self) -> u32 {
        match self {
            Speaker::Far => 0x51ED_270B,
            Speaker::Near => 0x2545_F491,
        }
    }
}

/// A repeating pattern of syllables, long enough not to repeat inside a test.
pub struct Voice {
    who: Speaker,
    /// `(start, end)` of each syllable, in milliseconds.
    syllables: Vec<(f64, f64)>,
    period_ms: f64,
}

const PERIOD_MS: f64 = 60_000.0;
const EDGE_MS: f64 = 8.0;
const LEVEL: f64 = 0.30;

impl Voice {
    pub fn new(who: Speaker) -> Self {
        let mut rng = who.seed();
        let mut next = |lo: f64, hi: f64| {
            // xorshift32: deterministic, so the analysis can rebuild the pattern.
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            lo + (hi - lo) * (rng as f64 / u32::MAX as f64)
        };
        let mut syllables = Vec::new();
        let mut t = 0.0;
        while t < PERIOD_MS {
            for _ in 0..next(3.0, 7.0) as usize {
                let on = next(110.0, 260.0);
                syllables.push((t, t + on));
                t += on + next(40.0, 110.0);
            }
            t += next(150.0, 320.0);
        }
        Voice { who, syllables, period_ms: t }
    }

    /// Loudness at `ms` into the pattern, 0 to 1.
    pub fn envelope(&self, ms: f64) -> f64 {
        let ms = ms.rem_euclid(self.period_ms);
        let i = self.syllables.partition_point(|s| s.0 <= ms);
        let Some(&(start, end)) = i.checked_sub(1).and_then(|i| self.syllables.get(i)) else {
            return 0.0;
        };
        ((ms - start).min(end - ms) / EDGE_MS).clamp(0.0, 1.0)
    }

    /// The sample at `ms` into the pattern, -1 to 1.
    pub fn sample(&self, ms: f64) -> f64 {
        let env = self.envelope(ms);
        if env == 0.0 {
            return 0.0;
        }
        let w = TAU * self.who.pitch() * ms / 1000.0;
        // Falling weights with a bump at the fourth to sixth harmonic, roughly a vowel.
        const WEIGHTS: [f64; 8] = [0.8, 1.0, 0.7, 0.8, 0.5, 0.4, 0.2, 0.15];
        let sum: f64 =
            WEIGHTS.iter().enumerate().map(|(k, a)| a * (w * (k + 1) as f64).sin()).sum();
        LEVEL * env * sum / 2.0
    }

    /// When the last syllable before `ms` ended, in milliseconds into the pattern.
    pub fn last_sound_before(&self, ms: f64) -> f64 {
        let i = self.syllables.partition_point(|s| s.0 < ms);
        i.checked_sub(1).map_or(0.0, |i| self.syllables[i].1.min(ms))
    }

    /// `ms` of the pattern from its start.
    pub fn render(&self, rate: u32, ms: u64) -> Vec<i16> {
        (0..ms * rate as u64 / 1000)
            .map(|i| to_i16(self.sample(i as f64 * 1000.0 / rate as f64)))
            .collect()
    }
}

pub fn to_i16(v: f64) -> i16 {
    (v.clamp(-1.0, 1.0) * i16::MAX as f64) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_capture::{Vad, SAMPLE_RATE};

    #[test]
    fn both_voices_pass_the_products_vad_and_their_pauses_do_not_end_it() {
        for who in [Speaker::Far, Speaker::Near] {
            let mut vad = Vad::default();
            vad.voiced_ms(&[0; 16_000]);
            let ms = vad.voiced_ms(&Voice::new(who).render(SAMPLE_RATE, 10_000));
            assert!(ms > 9_500, "{who:?}: {ms} of 10000 ms voiced");
            vad.voiced_ms(&[0; 16_000]);
            assert!(!vad.is_voiced());
        }
    }

    #[test]
    fn nothing_clips() {
        for who in [Speaker::Far, Speaker::Near] {
            let peak = Voice::new(who)
                .render(48_000, 5_000)
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap();
            assert!((8_000..32_000).contains(&peak), "{who:?} peak {peak}");
        }
    }
}
