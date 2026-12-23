//! Voice activity detection.
//!
//! Used for two things: confirming a human is present before opening a call (rather
//! than ringback or hold music), and driving foreign-audio suppression on tier B.
//!
//! This is an energy-plus-zero-crossing detector with an adaptive noise floor and
//! hangover. It is deliberately simple and dependency-free: it decides *whether to
//! record*, and the real speech/non-speech judgement happens server-side where a
//! proper model runs. Swapping in WebRTC VAD or Silero later only changes this file.

use crate::FRAME_SAMPLES;

#[derive(Debug, Clone, Copy)]
pub struct VadParams {
    /// How far above the adaptive noise floor a frame must sit to count as speech.
    pub speech_margin_db: f32,
    /// Absolute floor: below this a frame is silence no matter what the noise
    /// estimate says. Prevents a dead-quiet line from adapting itself into hearing
    /// speech in its own dither.
    pub absolute_floor_db: f32,
    /// Frames of speech required before the detector flips to voiced.
    pub onset_frames: u32,
    /// Frames of silence tolerated before it flips back. Speech has gaps; without
    /// hangover every inter-word pause reads as the end of the call.
    pub hangover_frames: u32,
    /// Zero-crossing rate above which a frame is treated as noise rather than voice,
    /// which keeps keyboard clatter and line hiss out.
    pub max_zcr: f32,
    /// Frames over which the noise floor is estimated as a running minimum.
    pub floor_window_frames: usize,
    /// How far below the talker's own level a frame may sit and still be the talker, or
    /// `None` to hear anyone. See [`Vad::for_microphone`].
    pub talker_range_db: Option<f32>,
}

impl Default for VadParams {
    fn default() -> Self {
        VadParams {
            speech_margin_db: 9.0,
            absolute_floor_db: -55.0,
            onset_frames: 2,
            hangover_frames: 25, // 500 ms at 20 ms frames
            max_zcr: 0.45,
            floor_window_frames: 150, // 3 s
            talker_range_db: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Vad {
    params: VadParams,
    /// Recent frame levels, oldest first. The noise floor is their minimum.
    ///
    /// A minimum over a window rather than an exponential average, because the two
    /// requirements on this estimator cannot both be met by a single adapting
    /// scalar. An average seeded from the first frame goes permanently deaf when a
    /// stream opens mid-speech — which is exactly what happens when a stream is
    /// reopened after AUDCLNT_E_DEVICE_INVALIDATED, mid-call, while someone is
    /// talking. Seeding it low instead makes a noisy line read as continuous speech,
    /// and since the floor only adapts upward on non-speech frames, it then never
    /// recovers.
    ///
    /// A windowed minimum has neither failure. Speech has gaps — inter-word pauses
    /// sit 20 dB or more below the words — so within a few seconds the minimum finds
    /// the real background whether the stream opened on silence or mid-sentence, and
    /// a steady background is its own minimum from the first frame.
    levels: std::collections::VecDeque<f32>,
    speech_run: u32,
    silence_run: u32,
    voiced: bool,
    /// Whether the last frame was itself speech, hangover excluded.
    last_frame_speech: bool,
    talker: TalkerLevel,
}

/// How loud the person at this microphone is: a histogram of the levels of speech, in
/// steps of 1 dB from 0 dBFS down, that forgets over about a minute of speech.
///
/// The level that a tenth of it exceeds, and not its maximum, so that a cough or a knock
/// on the microphone does not make the person inaudible. It follows someone who moves away
/// from the microphone or turns it down, because their own speech soon is that tenth.
#[derive(Debug, Clone)]
struct TalkerLevel {
    weight: [f32; 64],
}

impl TalkerLevel {
    const KEEP: f32 = 1.0 - 1.0 / 3_000.0; // 60 s of 20 ms frames

    fn observe(&mut self, db: f32) {
        for w in &mut self.weight {
            *w *= Self::KEEP;
        }
        self.weight[(-db).clamp(0.0, 63.0) as usize] += 1.0;
    }

    fn db(&self) -> f32 {
        let loudest_tenth = self.weight.iter().sum::<f32>() * 0.1;
        let mut above = 0.0;
        let bin = self.weight.iter().position(|w| {
            above += w;
            above > loudest_tenth
        });
        -(bin.unwrap_or(self.weight.len()) as f32)
    }
}

impl Default for Vad {
    fn default() -> Self {
        Vad::new(VadParams::default())
    }
}

impl Vad {
    pub fn new(params: VadParams) -> Self {
        Vad {
            levels: std::collections::VecDeque::with_capacity(params.floor_window_frames),
            params,
            speech_run: 0,
            silence_run: 0,
            voiced: false,
            last_frame_speech: false,
            talker: TalkerLevel { weight: [0.0; 64] },
        }
    }

    /// For the agent's microphone, which also hears the next desk.
    ///
    /// Other people talking are speech, and vary far more than `speech_margin_db` above the
    /// quietest moment of the last seconds. To the plain detector the microphone of someone
    /// who has gone silent among them is never silent, and their call never ends. What tells
    /// them apart is that the agent is much nearer. 15 dB keeps an agent who drops their
    /// voice by 10 dB, and leaves out a neighbour 20 dB below them. A neighbour as loud as
    /// that, on a microphone that is not a headset's, still holds a call open.
    pub fn for_microphone() -> Self {
        Vad::new(VadParams { talker_range_db: Some(15.0), ..VadParams::default() })
    }

    /// Whether the last frame was itself speech. Unlike [`Vad::is_voiced`] this drops
    /// the moment speech stops, so accumulating it measures how much was said.
    pub fn last_frame_was_speech(&self) -> bool {
        self.last_frame_speech
    }

    pub fn is_voiced(&self) -> bool {
        self.voiced
    }

    pub fn noise_floor_db(&self) -> f32 {
        self.levels
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min)
            .max(self.params.absolute_floor_db)
    }

    /// Feed one 20 ms frame. Returns the current voiced state.
    pub fn push_frame(&mut self, frame: &[i16]) -> bool {
        let db = frame_db(frame);
        let zcr = zero_crossing_rate(frame);

        if self.levels.len() == self.params.floor_window_frames {
            self.levels.pop_front();
        }
        self.levels.push_back(db);

        let noise = self.noise_floor_db();
        let loud_enough =
            db > self.params.absolute_floor_db && db > noise + self.params.speech_margin_db;
        let mut speechlike = loud_enough && zcr <= self.params.max_zcr;
        if let (true, Some(range)) = (speechlike, self.params.talker_range_db) {
            self.talker.observe(db);
            speechlike = db >= self.talker.db() - range;
        }

        self.last_frame_speech = speechlike;
        if speechlike {
            self.speech_run += 1;
            self.silence_run = 0;
            if self.speech_run >= self.params.onset_frames {
                self.voiced = true;
            }
        } else {
            self.silence_run += 1;
            self.speech_run = 0;
            if self.silence_run >= self.params.hangover_frames {
                self.voiced = false;
            }
        }

        self.voiced
    }

    /// Convenience: run a whole buffer, frame by frame, and report the milliseconds
    /// judged voiced.
    pub fn voiced_ms(&mut self, samples: &[i16]) -> u64 {
        let mut ms = 0;
        for frame in samples.chunks(FRAME_SAMPLES) {
            if frame.len() < FRAME_SAMPLES {
                break;
            }
            if self.push_frame(frame) {
                ms += crate::FRAME_MS as u64;
            }
        }
        ms
    }

    pub fn reset(&mut self) {
        let params = self.params;
        *self = Vad::new(params);
    }
}

/// RMS level of a frame in dBFS.
pub fn frame_db(frame: &[i16]) -> f32 {
    if frame.is_empty() {
        return -120.0;
    }
    let sum: f64 = frame.iter().map(|&s| {
        let v = s as f64 / i16::MAX as f64;
        v * v
    }).sum();
    let rms = (sum / frame.len() as f64).sqrt();
    if rms <= 1e-9 {
        -120.0
    } else {
        20.0 * rms.log10() as f32
    }
}

fn zero_crossing_rate(frame: &[i16]) -> f32 {
    if frame.len() < 2 {
        return 0.0;
    }
    let crossings = frame
        .windows(2)
        .filter(|w| (w[0] >= 0) != (w[1] >= 0))
        .count();
    crossings as f32 / (frame.len() - 1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn tone(freq: f32, amplitude: f32, frames: usize) -> Vec<i16> {
        let n = frames * FRAME_SAMPLES;
        (0..n)
            .map(|i| {
                let t = i as f32 / crate::SAMPLE_RATE as f32;
                (amplitude * i16::MAX as f32 * (TAU * freq * t).sin()) as i16
            })
            .collect()
    }

    fn silence(frames: usize) -> Vec<i16> {
        vec![0; frames * FRAME_SAMPLES]
    }

    fn quiet_noise(frames: usize) -> Vec<i16> {
        // Deterministic low-level dither, roughly -60 dBFS.
        let n = frames * FRAME_SAMPLES;
        (0..n).map(|i| (((i * 7919) % 61) as i16) - 30).collect()
    }

    #[test]
    fn silence_is_never_voiced() {
        let mut vad = Vad::default();
        assert_eq!(vad.voiced_ms(&silence(100)), 0);
        assert!(!vad.is_voiced());
    }

    #[test]
    fn a_speech_level_tone_is_voiced() {
        let mut vad = Vad::default();
        vad.voiced_ms(&quiet_noise(50)); // let the floor settle
        let ms = vad.voiced_ms(&tone(300.0, 0.25, 50));
        assert!(ms >= 900, "expected most of 1 s to be voiced, got {ms} ms");
    }

    #[test]
    fn hangover_bridges_the_gaps_between_words() {
        let mut vad = Vad::default();
        vad.voiced_ms(&quiet_noise(50));
        let mut speech = tone(300.0, 0.25, 10);
        speech.extend(silence(8)); // 160 ms pause, shorter than the 500 ms hangover
        speech.extend(tone(300.0, 0.25, 10));
        let ms = vad.voiced_ms(&speech);
        assert!(ms >= 500, "hangover should carry through a short pause, got {ms} ms");
        assert!(vad.is_voiced());
    }

    #[test]
    fn a_long_silence_ends_the_voiced_run() {
        let mut vad = Vad::default();
        vad.voiced_ms(&quiet_noise(50));
        vad.voiced_ms(&tone(300.0, 0.3, 20));
        assert!(vad.is_voiced());
        vad.voiced_ms(&silence(60)); // 1.2 s, well past the hangover
        assert!(!vad.is_voiced());
    }

    /// Speech-shaped audio: bursts of voicing with the inter-word pauses real
    /// speech always has. A continuous tone is not a stand-in for speech when the
    /// property under test is how the detector finds the gaps.
    fn speech(bursts: usize) -> Vec<i16> {
        let mut out = Vec::new();
        for _ in 0..bursts {
            out.extend(tone(300.0, 0.3, 12)); // ~240 ms of voicing
            out.extend(quiet_noise(4)); // ~80 ms pause
        }
        out
    }

    #[test]
    fn a_stream_that_opens_mid_speech_still_detects_it() {
        // The failure this guards against loses a whole call and leaves no trace.
        // Reopening a stream after a device invalidation happens mid-call, while
        // someone is talking, and an estimator seeded from that first frame learns
        // speech as the background level and never fires again.
        let mut vad = Vad::default();
        let ms = vad.voiced_ms(&speech(8));
        assert!(ms >= 1_500, "speech from the first frame must register, got {ms} ms");
    }

    #[test]
    fn a_mid_speech_start_still_ends_the_call_on_silence() {
        let mut vad = Vad::default();
        vad.voiced_ms(&speech(8));
        assert!(vad.is_voiced());
        vad.voiced_ms(&silence(60));
        assert!(!vad.is_voiced());
    }

    #[test]
    fn the_noise_floor_adapts_without_going_deaf_to_speech() {
        // A noisy collections floor: constant background, then someone talks.
        let mut vad = Vad::default();
        let background: Vec<i16> = (0..50 * FRAME_SAMPLES)
            .map(|i| (((i * 7919) % 2001) as i16) - 1000)
            .collect();
        vad.voiced_ms(&background);
        assert!(!vad.is_voiced(), "steady background must not read as speech");
        let ms = vad.voiced_ms(&tone(280.0, 0.35, 40));
        assert!(ms >= 600, "speech over background should still register, got {ms} ms");
    }

    #[test]
    fn high_zero_crossing_hiss_is_rejected() {
        let mut vad = Vad::default();
        vad.voiced_ms(&quiet_noise(50));
        // Alternating full-scale samples: loud, but ZCR of 1.0.
        let hiss: Vec<i16> = (0..40 * FRAME_SAMPLES)
            .map(|i| if i % 2 == 0 { 12000 } else { -12000 })
            .collect();
        assert_eq!(vad.voiced_ms(&hiss), 0);
    }

    #[test]
    fn frame_db_is_monotonic_in_amplitude() {
        let quiet = frame_db(&tone(300.0, 0.01, 1));
        let loud = frame_db(&tone(300.0, 0.5, 1));
        assert!(loud > quiet + 20.0, "{loud} vs {quiet}");
        assert_eq!(frame_db(&[]), -120.0);
        assert_eq!(frame_db(&[0; 320]), -120.0);
    }

    /// Bursts of voicing at `amplitude`, with pauses between them.
    fn talk(amplitude: f32, seconds: usize) -> Vec<i16> {
        let mut out = Vec::new();
        for _ in 0..seconds * 50 / 16 {
            out.extend(tone(300.0, amplitude, 12));
            out.extend(quiet_noise(4));
        }
        out
    }

    const AGENT: f32 = 0.08; // -25 dBFS
    const NEXT_DESK: f32 = 0.01; // -43 dBFS

    #[test]
    fn the_next_desk_does_not_keep_a_silent_agent_talking() {
        let mut plain = Vad::default();
        let mut mic = Vad::for_microphone();
        for vad in [&mut plain, &mut mic] {
            assert!(vad.voiced_ms(&talk(AGENT, 20)) > 18_000);
        }
        let chatter = talk(NEXT_DESK, 30);
        assert!(plain.voiced_ms(&chatter) > 28_000, "the reason for all this");
        assert!(mic.voiced_ms(&chatter) <= 500, "only the hangover");
        assert!(mic.voiced_ms(&talk(AGENT, 5)) > 4_000, "the agent is heard again");
    }

    #[test]
    fn an_agent_who_lowers_their_voice_is_still_heard() {
        let mut vad = Vad::for_microphone();
        vad.voiced_ms(&talk(AGENT, 60));
        assert!(vad.voiced_ms(&talk(AGENT * 0.3, 10)) > 9_000);
    }

    #[test]
    fn a_microphone_turned_down_for_good_is_learned() {
        let mut vad = Vad::for_microphone();
        vad.voiced_ms(&talk(AGENT * 4.0, 60));
        vad.voiced_ms(&talk(AGENT * 0.25, 240));
        assert!(vad.voiced_ms(&talk(AGENT * 0.25, 10)) > 9_000);
    }

    #[test]
    fn a_knock_on_the_microphone_does_not_deafen_it() {
        let mut vad = Vad::for_microphone();
        vad.voiced_ms(&talk(AGENT, 10));
        vad.voiced_ms(&tone(200.0, 1.0, 10));
        assert!(vad.voiced_ms(&talk(AGENT, 10)) > 9_000);
    }
}
