//! Judging a recording: whose voice is in it, and where in the script it falls.

use crate::voice::{Speaker, Voice};
use sentinel_capture::SAMPLE_RATE;
use std::f64::consts::TAU;
use std::path::Path;

/// Levels in dBFS over the parts of a channel that are not quiet.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Content {
    pub far_db: f64,
    pub near_db: f64,
    /// Seconds louder than -45 dBFS.
    pub loud_s: f64,
}

impl Content {
    /// Whether this channel carries `who` and at least 20 dB less of the other side.
    pub fn is_only(&self, who: Speaker) -> bool {
        let (own, other) = match who {
            Speaker::Far => (self.far_db, self.near_db),
            Speaker::Near => (self.near_db, self.far_db),
        };
        self.loud_s > 1.0 && own > -45.0 && own - other > 20.0
    }
}

const WINDOW: usize = SAMPLE_RATE as usize / 10;

pub fn content(samples: &[i16]) -> Content {
    let (mut far, mut near, mut loud) = (0.0, 0.0, 0u32);
    for w in samples.chunks_exact(WINDOW) {
        let rms = (w.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / WINDOW as f64).sqrt();
        if db(rms / i16::MAX as f64) < -45.0 {
            continue;
        }
        loud += 1;
        far += power(w, Speaker::Far);
        near += power(w, Speaker::Near);
    }
    let n = loud.max(1) as f64;
    Content {
        far_db: db((far / n).sqrt()),
        near_db: db((near / n).sqrt()),
        loud_s: loud as f64 / 10.0,
    }
}

fn db(amplitude: f64) -> f64 {
    20.0 * amplitude.max(1e-6).log10()
}

/// Power at a speaker's signature frequencies in one Hann-windowed block.
fn power(w: &[i16], who: Speaker) -> f64 {
    who.signature()
        .iter()
        .map(|f| {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &s) in w.iter().enumerate() {
                let hann = 0.5 - 0.5 * (TAU * i as f64 / w.len() as f64).cos();
                let phase = TAU * f * i as f64 / SAMPLE_RATE as f64;
                re += s as f64 * hann * phase.cos();
                im += s as f64 * hann * phase.sin();
            }
            let scale = i16::MAX as f64 * w.len() as f64 / 4.0;
            (re * re + im * im) / (scale * scale)
        })
        .sum()
}

const HOP_MS: usize = 4;

/// Where the script starts in a recording: the offset in milliseconds, negative when the
/// recording began later, and how sure that is (1 is a perfect match).
pub fn script_offset_ms(samples: &[i16], voice: &Voice, spans: &[(u64, u64)]) -> (f64, f64) {
    let hop = SAMPLE_RATE as usize * HOP_MS / 1000;
    let heard: Vec<f32> = samples
        .chunks_exact(hop)
        .map(|c| (c.iter().map(|&s| (s as f32 / 32768.0).powi(2)).sum::<f32>() / hop as f32).sqrt())
        .collect();
    let end = spans.last().map_or(0, |s| s.1);
    let said: Vec<f32> = (0..end as usize / HOP_MS)
        .map(|i| {
            let ms = (i * HOP_MS) as f64 + HOP_MS as f64 / 2.0;
            let on = spans.iter().any(|&(s, e)| ms >= s as f64 && ms < e as f64);
            if on { voice.envelope(ms) as f32 } else { 0.0 }
        })
        .collect();

    let shortest = heard.len().min(said.len()).min(2_000 / HOP_MS) as isize;
    let mut best = (0isize, f64::MIN);
    for lag in shortest - said.len() as isize..=heard.len() as isize - shortest {
        let (h0, s0) = (lag.max(0) as usize, (-lag).max(0) as usize);
        let n = (heard.len() - h0).min(said.len() - s0);
        let r = correlation(&heard[h0..h0 + n], &said[s0..s0 + n]);
        // Overlap counts: a short stretch can match by accident.
        let score = r * (n as f64 / heard.len().min(said.len()) as f64).sqrt();
        if score > best.1 {
            best = (lag, score);
        }
    }
    let lag = best.0;
    let (h0, s0) = (lag.max(0) as usize, (-lag).max(0) as usize);
    let n = (heard.len().saturating_sub(h0)).min(said.len().saturating_sub(s0));
    (lag as f64 * HOP_MS as f64, correlation(&heard[h0..h0 + n], &said[s0..s0 + n]))
}

fn correlation(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len() as f64;
    if a.is_empty() {
        return 0.0;
    }
    let (mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (x as f64, y as f64);
        sa += x;
        sb += y;
        saa += x * x;
        sbb += y * y;
        sab += x * y;
    }
    let var = (saa - sa * sa / n) * (sbb - sb * sb / n);
    if var <= 1e-12 { 0.0 } else { (sab - sa * sb / n) / var.sqrt() }
}

/// Split a two-channel recording into far and near.
pub fn read_call_wav(path: &Path) -> anyhow::Result<(Vec<i16>, Vec<i16>)> {
    let mut r = hound::WavReader::open(path)?;
    let spec = r.spec();
    anyhow::ensure!(
        spec.channels == 2 && spec.sample_rate == SAMPLE_RATE && spec.bits_per_sample == 16,
        "{}: expected 16 kHz stereo 16-bit",
        path.display()
    );
    let (mut far, mut near) = (Vec::new(), Vec::new());
    for (i, s) in r.samples::<i16>().enumerate() {
        if i % 2 == 0 { far.push(s?) } else { near.push(s?) }
    }
    Ok((far, near))
}

pub fn write_wav(path: &Path, rate: u32, samples: &[i16]) -> anyhow::Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in samples {
        w.write_sample(s)?;
    }
    Ok(w.finalize()?)
}

/// The most samples in a row no further from zero than `limit`.
pub fn longest_below(samples: &[i16], limit: u16) -> usize {
    samples.split(|s| s.unsigned_abs() > limit).map(<[i16]>::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_voice_is_told_from_the_other_and_a_mix_is_neither() {
        let far = Voice::new(Speaker::Far).render(SAMPLE_RATE, 6_000);
        let near = Voice::new(Speaker::Near).render(SAMPLE_RATE, 6_000);
        let mix: Vec<i16> = far.iter().zip(&near).map(|(a, b)| a / 2 + b / 2).collect();
        assert!(content(&far).is_only(Speaker::Far), "{:?}", content(&far));
        assert!(!content(&far).is_only(Speaker::Near));
        assert!(content(&near).is_only(Speaker::Near), "{:?}", content(&near));
        for who in [Speaker::Far, Speaker::Near] {
            assert!(!content(&mix).is_only(who), "{:?}", content(&mix));
            assert!(!content(&[0; 32_000]).is_only(who));
        }
    }

    #[test]
    fn the_script_is_found_wherever_the_recording_starts() {
        let voice = Voice::new(Speaker::Near);
        let spans = [(0, 5_000), (9_000, 12_000)];
        let mut whole = voice.render(SAMPLE_RATE, 5_000);
        whole.resize(9 * 16_000, 0);
        whole.extend_from_slice(&voice.render(SAMPLE_RATE, 12_000)[9 * 16_000..]);

        let late_start = &whole[16_000..];
        let (at, sure) = script_offset_ms(late_start, &voice, &spans);
        assert!((at + 1_000.0).abs() <= 8.0 && sure > 0.8, "{at} {sure}");

        let mut early_start = vec![0; 24_000];
        early_start.extend_from_slice(&whole);
        let (at, sure) = script_offset_ms(&early_start, &voice, &spans);
        assert!((at - 1_500.0).abs() <= 8.0 && sure > 0.8, "{at} {sure}");
    }
}
