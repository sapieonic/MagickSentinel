//! Conversion to 16 kHz mono `i16`.
//!
//! Normally Windows does this: every stream is opened asking for that format, and the
//! audio engine converts. This is the fallback for a driver that refuses, where packets
//! arrive in the device's own mix format, typically 48 kHz stereo float.
//!
//! The rate converter is a windowed-sinc polyphase filter with its coefficients computed
//! once, and a history buffer that carries over between calls. That statefulness matters:
//! a per-buffer resampler clicks every 10 ms, which the VAD reads as onsets and the
//! encoder spends bits on.

use crate::SAMPLE_RATE;

/// Sample layout of a WASAPI mix format. 24 valid bits in a 32-bit container are
/// left-justified, so they are read as [`SampleFormat::I32`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    U8,
    I16,
    /// Packed, three bytes per sample.
    I24,
    I32,
    F32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::U8 => 1,
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::I32 | SampleFormat::F32 => 4,
        }
    }

    fn read(self, b: &[u8]) -> f32 {
        match self {
            SampleFormat::U8 => (b[0] as f32 - 128.0) / 128.0,
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
            SampleFormat::I24 => {
                i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 / 2_147_483_648.0
            }
            SampleFormat::I32 => {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
            }
            SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        }
    }
}

/// Converts raw packets of one format. Buffers are reused, so nothing is allocated once
/// the largest packet has been seen.
pub struct Converter {
    format: SampleFormat,
    channels: usize,
    resampler: Resampler,
    mono: Vec<f32>,
    resampled: Vec<f32>,
    out: Vec<i16>,
}

impl Converter {
    pub fn new(format: SampleFormat, channels: usize, rate: u32) -> Self {
        Converter {
            format,
            channels: channels.max(1),
            resampler: Resampler::new(rate, SAMPLE_RATE),
            mono: Vec::new(),
            resampled: Vec::new(),
            out: Vec::new(),
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.format.bytes() * self.channels
    }

    /// Convert one packet of interleaved frames.
    pub fn convert(&mut self, bytes: &[u8]) -> &[i16] {
        if self.is_passthrough() {
            self.out.clear();
            self.out.extend(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
            return &self.out;
        }
        // The front pair only: on a surround device the other channels are empty for
        // speech, and averaging them in would cost it 12 dB.
        let used = self.channels.min(2);
        let width = self.format.bytes();
        let format = self.format;
        self.mono.clear();
        self.mono.extend(bytes.chunks_exact(width * self.channels).map(|frame| {
            let sum: f32 = frame.chunks_exact(width).take(used).map(|b| format.read(b)).sum();
            sum / used as f32
        }));
        self.finish()
    }

    /// Convert a packet the engine marked as silent, whose bytes must not be read.
    pub fn silence(&mut self, frames: usize) -> &[i16] {
        if self.is_passthrough() {
            self.out.clear();
            self.out.resize(frames, 0);
            return &self.out;
        }
        self.mono.clear();
        self.mono.resize(frames, 0.0);
        self.finish()
    }

    fn is_passthrough(&self) -> bool {
        self.format == SampleFormat::I16 && self.channels == 1 && self.resampler.is_identity()
    }

    fn finish(&mut self) -> &[i16] {
        self.resampled.clear();
        self.resampler.process(&self.mono, &mut self.resampled);
        self.out.clear();
        self.out.extend(self.resampled.iter().map(|&v| to_i16(v)));
        &self.out
    }
}

fn to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

/// Half-width of the filter, in samples of the lower of the two rates.
const HALF_WIDTH: u32 = 27;
/// Kaiser window shape: about 63 dB of stop-band attenuation.
const BETA: f64 = 6.0;
/// Cutoff as a fraction of the lower Nyquist. With this window and width the stop band
/// starts at about 8.2 kHz for 16 kHz output, and speech up to 7.1 kHz is untouched.
const CUTOFF: f64 = 0.96;
/// Coefficient rows kept for rates with no small common factor.
const MAX_PHASES: u32 = 640;

/// A stateful sample-rate converter.
pub struct Resampler {
    /// Source samples advanced per output sample, as the fraction `num / den`.
    num: u32,
    den: u32,
    /// Position of the next output sample: `pos + phase / den` in `history`.
    pos: usize,
    phase: u32,
    half: usize,
    phases: u32,
    /// `phases` rows of `2 * half` coefficients.
    table: Vec<f32>,
    history: Vec<f32>,
}

impl Resampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let g = gcd(src_rate, dst_rate).max(1);
        let (num, den) = (src_rate / g, dst_rate / g);
        if num == den {
            return Resampler {
                num,
                den,
                pos: 0,
                phase: 0,
                half: 0,
                phases: 0,
                table: Vec::new(),
                history: Vec::new(),
            };
        }
        let half = (HALF_WIDTH * num.max(den)).div_ceil(den) as usize;
        let phases = den.min(MAX_PHASES);
        let bandwidth = (dst_rate as f64 / src_rate as f64).min(1.0) * CUTOFF;
        let mut table = Vec::with_capacity(phases as usize * half * 2);
        for p in 0..phases {
            let frac = p as f64 / phases as f64;
            let row: Vec<f64> = (0..half * 2)
                .map(|i| {
                    let x = i as f64 - (half as f64 - 1.0) - frac;
                    sinc(x * bandwidth) * kaiser(x / half as f64)
                })
                .collect();
            let gain: f64 = row.iter().sum();
            table.extend(row.iter().map(|c| (c / gain) as f32));
        }
        // Left context for the first sample; the filter adds latency but no offset.
        let pos = half - 1;
        Resampler { num, den, pos, phase: 0, half, phases, table, history: vec![0.0; pos] }
    }

    pub fn is_identity(&self) -> bool {
        self.num == self.den
    }

    /// Convert one buffer, appending to `out` and carrying state across calls.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        self.history.extend_from_slice(input);
        let width = self.half * 2;
        while self.pos + self.half < self.history.len() {
            let row = (self.phase as u64 * self.phases as u64 / self.den as u64) as usize;
            let coefficients = &self.table[row * width..(row + 1) * width];
            let samples = &self.history[self.pos + 1 - self.half..=self.pos + self.half];
            out.push(samples.iter().zip(coefficients).map(|(s, c)| s * c).sum());
            self.phase += self.num;
            self.pos += (self.phase / self.den) as usize;
            self.phase %= self.den;
        }
        // Drop what no later output needs.
        let spent = (self.pos + 1 - self.half).min(self.history.len());
        self.history.drain(..spent);
        self.pos -= spent;
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-9 {
        1.0
    } else {
        let pix = std::f64::consts::PI * x;
        pix.sin() / pix
    }
}

/// Kaiser window over [-1, 1].
fn kaiser(t: f64) -> f64 {
    if t.abs() >= 1.0 {
        0.0
    } else {
        bessel_i0(BETA * (1.0 - t * t).sqrt()) / bessel_i0(BETA)
    }
}

fn bessel_i0(x: f64) -> f64 {
    let mut term = 1.0;
    let mut sum = 1.0;
    for k in 1..32 {
        term *= (x / 2.0 / k as f64).powi(2);
        sum += term;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn tone(freq: f64, rate: u32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (TAU * freq * i as f64 / rate as f64).sin() as f32)
            .collect()
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    fn run(r: &mut Resampler, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        r.process(input, &mut out);
        out
    }

    /// Level of a steady tone after conversion, start-up transient excluded.
    fn level_of(freq: f64, src: u32) -> f32 {
        let mut r = Resampler::new(src, 16_000);
        let out = run(&mut r, &tone(freq, src, src as usize));
        rms(&out[200..])
    }

    #[test]
    fn downmix_averages_channels() {
        let stereo: Vec<u8> = [0.5f32, 0.0, 0.5, 0.5, -1.0, 1.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut c = Converter::new(SampleFormat::F32, 2, 16_000);
        assert_eq!(c.convert(&stereo), [to_i16(0.25), to_i16(0.5), 0]);
    }

    #[test]
    fn surround_devices_do_not_attenuate_speech() {
        let frame: Vec<u8> = [0.5f32, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut c = Converter::new(SampleFormat::F32, 8, 16_000);
        assert_eq!(c.convert(&frame), [to_i16(0.5)]);
    }

    #[test]
    fn every_integer_width_reads_at_the_same_level() {
        // -0.5 in each layout. Reading 24- or 32-bit samples as 16-bit gives noise.
        let half = to_i16(-0.5);
        for (format, bytes) in [
            (SampleFormat::U8, vec![64u8]),
            (SampleFormat::I24, vec![0, 0, 0xC0]),
            (SampleFormat::I32, vec![0, 0, 0, 0xC0]),
            (SampleFormat::F32, (-0.5f32).to_le_bytes().to_vec()),
        ] {
            let mut c = Converter::new(format, 1, 16_000);
            assert_eq!(c.convert(&bytes), [half], "{format:?}");
            assert_eq!(c.frame_bytes(), bytes.len());
        }
        let mut c = Converter::new(SampleFormat::I16, 2, 16_000);
        assert_eq!(c.convert(&[0, 0xC0, 0, 0xC0]), [half]);
    }

    #[test]
    fn the_engines_own_format_passes_through_untouched() {
        let mut c = Converter::new(SampleFormat::I16, 1, 16_000);
        for v in [i16::MIN, -1, 0, 1, i16::MAX] {
            assert_eq!(c.convert(&v.to_le_bytes()), [v]);
        }
        assert_eq!(c.silence(3), [0, 0, 0]);
    }

    #[test]
    fn a_packet_marked_silent_keeps_its_duration() {
        let mut c = Converter::new(SampleFormat::F32, 2, 48_000);
        let n: usize = (0..100).map(|_| c.silence(480).len()).sum();
        assert!((15_970..=16_000).contains(&n), "got {n}");
    }

    #[test]
    fn identity_rate_passes_through_untouched() {
        let mut r = Resampler::new(16_000, 16_000);
        assert!(r.is_identity());
        let input = tone(440.0, 16_000, 320);
        assert_eq!(run(&mut r, &input), input);
    }

    #[test]
    fn output_length_follows_the_rate_and_does_not_creep() {
        for src in [8_000, 11_025, 32_000, 44_100, 48_000, 96_000, 192_000, 48_001] {
            let mut r = Resampler::new(src, 16_000);
            let mut out = Vec::new();
            let seconds = 10;
            for chunk in tone(300.0, src, src as usize * seconds).chunks(441) {
                r.process(chunk, &mut out);
            }
            // Short by the filter's look-ahead, and by nothing else.
            let missing = 16_000 * seconds as i64 - out.len() as i64;
            assert!((0..=60).contains(&missing), "{src} Hz: {missing} samples short");
        }
    }

    #[test]
    fn speech_up_to_seven_kilohertz_survives() {
        for src in [44_100, 48_000] {
            for freq in [300.0, 3_400.0, 6_000.0, 7_000.0] {
                let level = level_of(freq, src);
                assert!((level - 0.707).abs() < 0.01, "{freq} Hz from {src}: rms {level}");
            }
        }
    }

    #[test]
    fn content_above_the_output_nyquist_is_attenuated() {
        // It cannot be represented at 16 kHz; unfiltered it would fold down into the
        // speech band, where it corrupts the VAD and the ASR.
        for src in [44_100, 48_000] {
            for freq in [8_400.0, 9_000.0, 10_000.0, 15_000.0] {
                let level = level_of(freq, src);
                assert!(level < 0.002, "{freq} Hz from {src} aliased: rms {level}");
            }
        }
    }

    #[test]
    fn buffer_boundaries_do_not_click() {
        // The same tone in one piece and in awkward ones must give the same samples.
        let full = tone(300.0, 44_100, 44_100);
        let whole = run(&mut Resampler::new(44_100, 16_000), &full);
        let mut r = Resampler::new(44_100, 16_000);
        let mut pieces = Vec::new();
        for chunk in full.chunks(97) {
            r.process(chunk, &mut pieces);
        }
        assert_eq!(whole, pieces);
    }

    #[test]
    fn history_does_not_grow() {
        let mut r = Resampler::new(48_000, 16_000);
        let mut out = Vec::new();
        for _ in 0..1_000 {
            out.clear();
            r.process(&[0.1; 480], &mut out);
        }
        assert!(r.history.len() < 480, "{}", r.history.len());
    }

    #[test]
    fn clipping_is_clamped_not_wrapped() {
        assert_eq!([to_i16(2.0), to_i16(-2.0)], [i16::MAX, -i16::MAX]);
    }
}
