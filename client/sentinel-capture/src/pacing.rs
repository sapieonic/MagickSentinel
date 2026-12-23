//! Turning what an audio engine delivers into a stream that runs at the rate time passes.
//!
//! WASAPI loopback hands over nothing while nothing plays, a glitch loses samples, and
//! two devices' clocks disagree by up to a few hundred parts per million. Uncorrected,
//! each of those moves one channel against the other and puts later words at the wrong
//! time. [`StreamBuffer`] places every packet by its timestamp and fills what is missing
//! with silence.
//!
//! Times are in 100 ns ticks of the performance counter, the unit WASAPI reports.

use crate::{FRAME_SAMPLES, SAMPLE_RATE};
use std::collections::VecDeque;

pub const TICKS_PER_SECOND: u64 = 10_000_000;
const TICKS_PER_SAMPLE: u64 = TICKS_PER_SECOND / SAMPLE_RATE as u64;

const fn ms(n: i64) -> i64 {
    n * SAMPLE_RATE as i64 / 1000
}

/// Nothing at all for this long means the stream has stopped, not that a packet is late.
/// Generous because audio already delayed on a busy machine still turns up afterwards.
const IDLE_AFTER: i64 = ms(250);
/// Once idle, top up whenever the stream is this far behind.
const IDLE_REFILL: i64 = ms(80);
/// How long a microphone may take to deliver its first packet before that counts as lost
/// audio. Bluetooth headsets need over a second to change profile.
const START_GRACE: i64 = ms(2_000);
/// Synthesised silence stops this far short of now, so that audio resuming lands after
/// it and is placed exactly instead of overlapping.
const IDLE_MARGIN: i64 = ms(60);
/// An error worth correcting at a known break in the stream.
const BREAK_ERROR: i64 = ms(5);
/// A step between consecutive packets that is a break rather than timestamp jitter.
const BREAK_STEP: i64 = ms(20);
/// Accumulated clock drift is corrected here if the audio is quiet, where nobody can hear
/// it, and at the second limit regardless.
const DRIFT_QUIET: i64 = ms(40);
const DRIFT_ANY: i64 = ms(160);
/// A longer hole is a suspended machine, not missing audio: resynchronise instead.
const MAX_FILL: i64 = ms(60_000);
/// Audio held for a reader that has fallen behind: 5 s, 160 KB.
const MAX_QUEUED: usize = SAMPLE_RATE as usize * 5;
/// Peak level treated as quiet, about -44 dBFS.
const QUIET_PEAK: u16 = 200;

/// Whether a stream is supposed to deliver all the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// A microphone: any gap means audio was lost.
    Continuous,
    /// Loopback: a gap usually means nothing was playing.
    WhilePlaying,
}

/// Run of queued samples. Silence is only counted, so an idle far channel costs nothing.
#[derive(Debug, Clone, Copy)]
struct Run {
    len: u64,
    silence: bool,
    /// Stands in for audio that was lost.
    gap: bool,
}

/// One stream's samples, 16 kHz mono, on their way from the engine to the reader.
pub struct StreamBuffer {
    delivery: Delivery,
    /// The time of sample zero.
    anchor: u64,
    /// Samples placed since the anchor.
    written: u64,
    last_end: Option<u64>,
    /// A packet has arrived.
    started: bool,
    /// Silence has been synthesised since the last packet, or there has been none yet.
    idle: bool,
    runs: VecDeque<Run>,
    audio: VecDeque<i16>,
    available: u64,
    discontinuity: bool,
    /// See [`StreamBuffer::missed`].
    missed: bool,
}

impl StreamBuffer {
    /// Streams that must line up share an `anchor`: whatever elapses between it and a
    /// stream's first packet becomes leading silence.
    pub fn new(delivery: Delivery, anchor: u64) -> Self {
        StreamBuffer {
            delivery,
            anchor,
            written: 0,
            last_end: None,
            started: false,
            idle: true,
            runs: VecDeque::new(),
            audio: VecDeque::new(),
            available: 0,
            discontinuity: false,
            missed: false,
        }
    }

    /// Samples waiting to be read.
    pub fn available(&self) -> u64 {
        self.available
    }

    /// The engine was left alone for longer than it holds audio. A hole found from here to
    /// the next [`StreamBuffer::drained`] is audio lost, though a loopback stream otherwise
    /// has holes whenever nothing plays.
    pub fn missed(&mut self) {
        self.missed = true;
    }

    /// Queue a packet. `start` is the engine's timestamp for its first sample, if it gave
    /// one; `flagged` is the engine saying that audio was lost before it.
    pub fn packet(&mut self, start: Option<u64>, now: u64, samples: &[i16], flagged: bool) {
        if samples.is_empty() {
            return;
        }
        let quiet = samples.iter().all(|s| s.unsigned_abs() < QUIET_PEAK);
        let start = start.filter(|&t| {
            t + TICKS_PER_SECOND >= self.anchor && t <= now + TICKS_PER_SECOND / 2
        });
        let skip = self.place(start, quiet, flagged).min(samples.len());
        let kept = &samples[skip..];
        self.last_end = start.map(|t| t + samples.len() as u64 * TICKS_PER_SAMPLE);
        self.started = true;
        self.idle = false;
        if !kept.is_empty() {
            self.push(Run { len: kept.len() as u64, silence: false, gap: false });
            self.audio.extend(kept);
            self.bound();
        }
    }

    /// Correct the position before a packet. Returns how much of its head to drop.
    fn place(&mut self, start: Option<u64>, quiet: bool, flagged: bool) -> usize {
        // The engine flags the first packet after every start, which loses nothing.
        let resumed = self.idle;
        let lost = flagged && !resumed;
        let Some(start) = start else {
            // How much was lost is unknown; `drained` restores the length.
            self.discontinuity |= lost;
            return 0;
        };
        let error = samples_between(self.anchor, start) - self.written as i64;
        let step = self.last_end.map_or(0, |end| samples_between(end, start));

        if error > MAX_FILL {
            self.anchor = start.saturating_sub(self.written * TICKS_PER_SAMPLE);
            self.discontinuity = true;
            return 0;
        }
        let limit = if flagged || resumed || self.missed || step >= BREAK_STEP {
            BREAK_ERROR
        } else if quiet {
            DRIFT_QUIET
        } else {
            DRIFT_ANY
        };
        if error >= limit {
            let expected = self.delivery == Delivery::Continuous && self.started;
            self.silence(error as u64, lost || expected || self.missed);
            return 0;
        }
        self.discontinuity |= lost;
        // Ahead of time: silence was synthesised for audio that then arrived late, or the
        // device's clock runs fast. Never made up at the cost of speech.
        if quiet && error <= -DRIFT_QUIET {
            -error as usize
        } else {
            0
        }
    }

    /// Call when the engine has nothing more to give, to make up for time in which it
    /// delivered nothing.
    pub fn drained(&mut self, now: u64) {
        let missed = std::mem::take(&mut self.missed);
        let behind = samples_between(self.anchor, now) - self.written as i64;
        let continuous = self.delivery == Delivery::Continuous;
        if behind > MAX_FILL {
            let resume = now.saturating_sub(IDLE_MARGIN as u64 * TICKS_PER_SAMPLE);
            self.anchor = resume.saturating_sub(self.written * TICKS_PER_SAMPLE);
            self.discontinuity = true;
            self.idle = true;
            return;
        }
        let limit = if self.idle && !continuous && self.written > 0 {
            IDLE_REFILL
        } else {
            IDLE_AFTER
        };
        if behind >= limit {
            // A microphone may take a while to start, but not this long.
            let overdue = self.started || self.written as i64 > START_GRACE;
            self.silence((behind - IDLE_MARGIN) as u64, (continuous && overdue) || missed);
            self.idle = true;
        }
    }

    /// Copy samples out. Whole 20 ms frames only when `buf` can hold one, because half a
    /// frame is useless to the VAD.
    pub fn read(&mut self, buf: &mut [i16]) -> usize {
        let mut n = self.available.min(buf.len() as u64) as usize;
        if buf.len() >= FRAME_SAMPLES {
            n -= n % FRAME_SAMPLES;
        }
        let mut done = 0;
        while done < n {
            let Some(run) = self.runs.front_mut() else { break };
            let take = run.len.min((n - done) as u64) as usize;
            let out = &mut buf[done..done + take];
            self.discontinuity |= run.gap;
            if run.silence {
                out.fill(0);
            } else {
                let (a, b) = self.audio.as_slices();
                let head = take.min(a.len());
                out[..head].copy_from_slice(&a[..head]);
                out[head..].copy_from_slice(&b[..take - head]);
                self.audio.drain(..take);
            }
            run.len -= take as u64;
            if run.len == 0 {
                self.runs.pop_front();
            }
            done += take;
        }
        self.available -= done as u64;
        done
    }

    /// Whether audio was lost up to the last sample read, clearing the flag.
    pub fn take_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.discontinuity)
    }

    fn silence(&mut self, len: u64, gap: bool) {
        self.push(Run { len, silence: true, gap });
    }

    fn push(&mut self, run: Run) {
        self.written += run.len;
        self.available += run.len;
        match self.runs.back_mut() {
            Some(last) if last.silence == run.silence => {
                last.len += run.len;
                last.gap |= run.gap;
            }
            _ => self.runs.push_back(run),
        }
    }

    /// Turn the oldest audio into silence once too much is queued. Its duration is kept,
    /// so what follows is still at the right time.
    fn bound(&mut self) {
        while self.audio.len() > MAX_QUEUED {
            // Neighbouring silences are always merged, so audio is first or second.
            if self.runs.front().is_some_and(|r| !r.silence) {
                self.runs.push_front(Run { len: 0, silence: true, gap: true });
            }
            let excess = (self.audio.len() - MAX_QUEUED) as u64;
            let n = self.runs[1].len.min(excess);
            self.audio.drain(..n as usize);
            self.runs[0].len += n;
            self.runs[0].gap = true;
            self.runs[1].len -= n;
            if self.runs[1].len == 0 {
                self.runs.remove(1);
                if let Some(next) = self.runs.get(1).copied().filter(|r| r.silence) {
                    self.runs[0].len += next.len;
                    self.runs.remove(1);
                }
            }
        }
    }
}

/// Signed distance in samples.
fn samples_between(from: u64, to: u64) -> i64 {
    (to as i64 - from as i64) / TICKS_PER_SAMPLE as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: u64 = 1_000 * TICKS_PER_SECOND;
    const MS: u64 = TICKS_PER_SECOND / 1000;
    const LOUD: i16 = 5_000;

    #[test]
    fn a_loopback_hole_is_a_loss_only_if_nobody_was_listening() {
        for missed in [false, true] {
            let mut b = StreamBuffer::new(Delivery::WhilePlaying, T0);
            (0..100).for_each(|i| feed(&mut b, i * 10, LOUD));
            assert!(!b.take_discontinuity());
            if missed {
                b.missed();
            }
            (400..500).for_each(|i| feed(&mut b, i * 10, LOUD));
            let mut out = vec![0; 5 * SAMPLE_RATE as usize];
            assert_eq!(b.read(&mut out), out.len(), "the length is kept either way");
            assert_eq!(b.take_discontinuity(), missed);
        }
    }

    /// A 10 ms packet whose first sample was heard at `at` ms, delivered 10 ms later.
    fn feed(b: &mut StreamBuffer, at: u64, value: i16) {
        let start = T0 + at * MS;
        b.packet(Some(start), start + 10 * MS, &[value; 160], false);
        b.drained(start + 10 * MS);
    }

    fn drain(b: &mut StreamBuffer) -> Vec<i16> {
        let mut out = Vec::new();
        let mut buf = [0i16; 160];
        loop {
            match b.read(&mut buf) {
                0 => return out,
                n => out.extend(&buf[..n]),
            }
        }
    }

    /// Where the first loud sample is, in ms.
    fn onset(samples: &[i16]) -> usize {
        samples.iter().position(|&s| s == LOUD).expect("no audio") / 16
    }

    #[test]
    fn an_idle_loopback_delivers_silence_at_the_rate_time_passes() {
        let mut b = StreamBuffer::new(Delivery::WhilePlaying, T0);
        for t in (0..60_000).step_by(20) {
            b.drained(T0 + t * MS);
            let behind = t as i64 - (b.available() / 16) as i64;
            assert!((0..=250).contains(&behind), "{behind} ms behind at {t} ms");
        }
        assert!(b.available() / 16 >= 59_900);
        assert!(drain(&mut b).iter().all(|&s| s == 0));
        assert!(!b.take_discontinuity(), "nothing playing is not a fault");
    }

    #[test]
    fn audio_resuming_after_idle_lands_where_it_was_played() {
        for resume in [300, 1_003, 4_777] {
            let mut b = StreamBuffer::new(Delivery::WhilePlaying, T0);
            for t in (0..resume).step_by(10) {
                b.drained(T0 + t * MS);
            }
            for i in 0..50 {
                feed(&mut b, resume + i * 10, LOUD);
            }
            let out = drain(&mut b);
            assert_eq!(onset(&out) as u64, resume);
            assert_eq!(out.len() as u64 / 16, resume + 500, "nothing inserted twice");
            assert!(out[resume as usize * 16..].iter().all(|&s| s == LOUD));
        }
    }

    #[test]
    fn scheduling_jitter_is_not_filled() {
        // The reader wakes late and irregularly; the engine loses nothing.
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        let mut heard = 0u64;
        for wake in [10, 20, 200, 210, 390, 400, 410, 600, 830, 840, 1_000] {
            while heard + 10 <= wake {
                // Timestamps wobble by a couple of milliseconds, as real ones do.
                let jitter = (heard / 10 % 3) * MS;
                let start = T0 + heard * MS + jitter;
                b.packet(Some(start), T0 + wake * MS, &[LOUD; 160], false);
                heard += 10;
            }
            b.drained(T0 + wake * MS);
        }
        let out = drain(&mut b);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|&s| s == LOUD));
        assert!(!b.take_discontinuity());
    }

    #[test]
    fn a_glitch_becomes_silence_of_the_same_length_and_is_reported_when_read() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        for i in 0..10 {
            feed(&mut b, i * 10, LOUD);
        }
        b.packet(Some(T0 + 137 * MS), T0 + 147 * MS, &[LOUD; 160], true);
        assert!(!b.take_discontinuity(), "not reached by the reader yet");
        let out = drain(&mut b);
        assert_eq!(out.len(), 147 * 16);
        assert!(out[100 * 16..137 * 16].iter().all(|&s| s == 0));
        assert!(b.take_discontinuity());
        assert!(!b.take_discontinuity(), "cleared by being taken");
    }

    #[test]
    fn a_glitch_without_a_timestamp_is_still_reported() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        b.packet(None, T0 + 10 * MS, &[LOUD; 160], true);
        assert!(!b.take_discontinuity(), "the first packet is always flagged");
        b.packet(None, T0 + 20 * MS, &[LOUD; 160], true);
        assert!(b.take_discontinuity());
    }

    #[test]
    fn a_stream_opened_later_lines_up_with_the_first() {
        // The microphone starts 180 ms after the far channel. Same instant, same index.
        let mut far = StreamBuffer::new(Delivery::WhilePlaying, T0);
        let mut near = StreamBuffer::new(Delivery::Continuous, T0);
        for t in (0..500).step_by(10) {
            let v = if t < 400 { 0 } else { LOUD };
            feed(&mut far, t, v);
            if t >= 180 {
                feed(&mut near, t, v);
            }
        }
        assert_eq!(onset(&drain(&mut far)), 400);
        assert_eq!(onset(&drain(&mut near)), 400);
        assert!(!near.take_discontinuity(), "starting up is not a loss");
    }

    #[test]
    fn a_stalled_microphone_is_silence_and_is_reported() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        feed(&mut b, 0, LOUD);
        for t in (20..2_000).step_by(20) {
            b.drained(T0 + t * MS);
        }
        let out = drain(&mut b);
        assert!(out.len() / 16 >= 1_700, "got {} ms", out.len() / 16);
        assert!(b.take_discontinuity());
    }

    #[test]
    fn a_slow_start_is_not_a_loss_but_a_dead_microphone_is() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        let quiet_until = |b: &mut StreamBuffer, from: u64, to: u64| {
            for t in (from..to).step_by(20) {
                b.drained(T0 + t * MS);
            }
            drain(b).len()
        };
        quiet_until(&mut b, 0, 1_500);
        assert!(!b.take_discontinuity());
        quiet_until(&mut b, 1_500, 5_000);
        assert!(b.take_discontinuity());
    }

    /// Ten minutes from a device whose clock is off by `ppm`. Returns the final error in
    /// samples and how much speech went missing.
    fn drift(ppm: i64) -> (i64, i64) {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        let (mut total, mut speech_in, mut speech_out) = (0i64, 0i64, 0i64);
        let mut buf = [0i16; 320];
        for i in 0..60_000i64 {
            let at = (T0 as i64 + i * 10 * MS as i64 * 1_000_000 / (1_000_000 + ppm)) as u64;
            // Speech with a pause every second.
            let v = if i % 100 < 80 { LOUD } else { 3 };
            speech_in += if v == LOUD { 160 } else { 0 };
            b.packet(Some(at), at + 10 * MS, &[v; 160], false);
            b.drained(at + 10 * MS);
            loop {
                let n = b.read(&mut buf);
                if n == 0 {
                    break;
                }
                total += n as i64;
                speech_out += buf[..n].iter().filter(|&&s| s == LOUD).count() as i64;
            }
        }
        (total - 60_000 * 160 * 1_000_000 / (1_000_000 + ppm), speech_in - speech_out)
    }

    #[test]
    fn clock_drift_is_absorbed_in_the_pauses() {
        for ppm in [-300, -50, 50, 300] {
            let (error, speech_lost) = drift(ppm);
            assert!(error.abs() <= ms(60), "{ppm} ppm left {error} samples of error");
            assert_eq!(speech_lost, 0, "{ppm} ppm");
        }
    }

    #[test]
    fn an_unusable_timestamp_is_ignored() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        for (i, bad) in [0, 7, T0 * 9].into_iter().cycle().take(100).enumerate() {
            let now = T0 + (i as u64 + 1) * 10 * MS;
            b.packet(Some(bad), now, &[LOUD; 160], false);
            b.drained(now);
        }
        let out = drain(&mut b);
        assert_eq!(out.len(), 16_000);
        assert!(out.iter().all(|&s| s == LOUD));
    }

    #[test]
    fn a_reader_that_stops_costs_bounded_memory_and_no_alignment() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        for i in 0..2_000 {
            feed(&mut b, i * 10, LOUD);
        }
        assert!(b.audio.len() <= MAX_QUEUED);
        assert!(b.runs.len() <= 3);
        let out = drain(&mut b);
        assert_eq!(out.len() / 16, 20_000);
        assert_eq!(onset(&out), 15_000, "the newest five seconds survive, in place");
        assert!(b.take_discontinuity());
    }

    #[test]
    fn queued_runs_stay_bounded_when_audio_and_silence_alternate() {
        let mut b = StreamBuffer::new(Delivery::WhilePlaying, T0);
        let mut t = 0;
        for _ in 0..3_000 {
            feed(&mut b, t, LOUD);
            t += 400;
            b.drained(T0 + t * MS);
        }
        assert!(b.audio.len() <= MAX_QUEUED);
        assert!(b.runs.len() <= 2 * (MAX_QUEUED / 160) + 3, "{} runs", b.runs.len());
        let queued: u64 = b.runs.iter().map(|r| r.len).sum();
        assert_eq!(queued, b.available());
        assert!(b.runs.iter().zip(b.runs.iter().skip(1)).all(|(x, y)| x.silence != y.silence));
    }

    #[test]
    fn a_suspended_machine_resynchronises_instead_of_recording_the_night() {
        for delivery in [Delivery::Continuous, Delivery::WhilePlaying] {
            let mut b = StreamBuffer::new(delivery, T0);
            feed(&mut b, 0, LOUD);
            let morning = 8 * 3_600 * 1_000;
            b.drained(T0 + morning * MS);
            assert!(b.available() < 16_000);
            assert!(b.take_discontinuity());
            for i in 0..100 {
                feed(&mut b, morning + i * 10, LOUD);
            }
            assert!(b.available() / 16 <= 1_100, "{} ms", b.available() / 16);
        }
    }

    #[test]
    fn whole_frames_are_read_unless_the_buffer_is_smaller() {
        let mut b = StreamBuffer::new(Delivery::Continuous, T0);
        feed(&mut b, 0, LOUD);
        let mut frame = [0i16; FRAME_SAMPLES];
        assert_eq!(b.read(&mut frame), 0, "half a frame waits for the rest");
        feed(&mut b, 10, LOUD);
        assert_eq!(b.read(&mut frame), FRAME_SAMPLES);
        feed(&mut b, 20, LOUD);
        assert_eq!(b.read(&mut [0i16; 100]), 100);
    }
}
