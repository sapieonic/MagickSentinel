//! Opus encoding and segmentation (spec 6.5).
//!
//! 16 kHz mono, 24 kbps, 20 ms frames; 50 frames packed into a one-second segment;
//! 10 segments batched per WebSocket message. One encoder per channel — the two are
//! never mixed, because separate channels give exact speaker attribution with no
//! diarization step.
//!
//! Encoder state is per-stream and stateful: Opus frames depend on their predecessors,
//! so feeding both channels through one encoder would produce a decodable stream that
//! is quietly wrong. Two encoders, always.

use sentinel_capture::{FRAME_MS, FRAME_SAMPLES};
use sentinel_core::protocol::{Channel, MediaFlags, FRAMES_PER_SEGMENT};

/// Target bitrate per channel. 24 kbps is ≈60 bytes per 20 ms frame; two channels are
/// ≈6 KB/s, and 200 concurrent agents ≈1.2 MB/s aggregate upstream.
pub const BITRATE_BPS: i32 = 24_000;

/// Milliseconds of audio in one segment.
pub const SEGMENT_MS: u64 = FRAMES_PER_SEGMENT as u64 * FRAME_MS as u64;

/// libopus's effort setting, 0 to 10. The default of 9 costs about twice this for a
/// difference in 24 kbps wideband speech that a transcriber does not hear, and these
/// machines are also running the dialer.
const COMPLEXITY: u8 = 4;

/// Largest packet Opus can produce at these settings, with headroom.
const MAX_PACKET: usize = 400;

/// The wire has 16 bits for the length of a segment.
const _: () = assert!(FRAMES_PER_SEGMENT * (2 + MAX_PACKET) <= u16::MAX as usize);

/// A segment of speech at the target bitrate, length prefixes included.
const TYPICAL_SEGMENT_BYTES: usize = 3_200;

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("opus encoder error: {0}")]
    Opus(String),
}

impl From<audiopus::Error> for EncodeError {
    fn from(e: audiopus::Error) -> Self {
        EncodeError::Opus(e.to_string())
    }
}

/// One finished segment, ready to spool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub channel: Channel,
    pub seq: u32,
    /// Call-relative, from the single call-scoped clock shared by both channels.
    pub timestamp_ms: u64,
    pub flags: MediaFlags,
    /// 50 length-delimited Opus packets.
    pub payload: Vec<u8>,
    /// Index of the first frame marked foreign, so that cutting the segment short can
    /// tell whether any foreign audio is left in it.
    first_foreign: Option<usize>,
}

impl Segment {
    /// Drop every frame from `frames` on, padding back to a whole second with
    /// zero-length packets.
    pub fn truncate(&mut self, frames: usize) {
        if frames >= FRAMES_PER_SEGMENT {
            return;
        }
        let mut at = 0;
        for _ in 0..frames {
            let len = u16::from_le_bytes([self.payload[at], self.payload[at + 1]]) as usize;
            at += 2 + len;
        }
        self.payload.truncate(at);
        self.payload.resize(at + 2 * (FRAMES_PER_SEGMENT - frames), 0);
        self.flags.silence_inserted = true;
        self.unmark_foreign_from(frames);
    }

    /// Index of the first frame marked foreign, if any is.
    pub fn first_foreign(&self) -> Option<usize> {
        self.first_foreign
    }

    /// Take back the marks on every frame from `frame` on.
    pub fn unmark_foreign_from(&mut self, frame: usize) {
        self.first_foreign = self.first_foreign.filter(|&f| f < frame);
        self.flags.foreign = self.first_foreign.is_some();
    }
}

/// Encodes one channel's PCM, a 20 ms frame at a time, into sequenced segments.
pub struct SegmentEncoder {
    encoder: audiopus::coder::Encoder,
    channel: Channel,
    /// The segment being built, already in wire form.
    payload: Vec<u8>,
    frames: usize,
    next_seq: u32,
    /// Set when silence was synthesised inside the segment being built.
    silence_inserted: bool,
    /// First frame of the segment being built that is tier-B foreign audio.
    first_foreign: Option<usize>,
}

impl SegmentEncoder {
    pub fn new(channel: Channel) -> Result<Self, EncodeError> {
        let mut encoder = audiopus::coder::Encoder::new(
            audiopus::SampleRate::Hz16000,
            audiopus::Channels::Mono,
            // Voip rather than Audio: it is tuned for speech intelligibility over
            // music fidelity, which is the whole content of a collections call, and
            // it is what keeps numeric entities recoverable at 24 kbps.
            audiopus::Application::Voip,
        )?;
        encoder.set_bitrate(audiopus::Bitrate::BitsPerSecond(BITRATE_BPS))?;
        encoder.set_complexity(COMPLEXITY)?;
        // No in-band FEC. It spends bits and CPU re-encoding each packet inside the next
        // one, against packets lost in transit, and these travel over TCP.
        Ok(SegmentEncoder {
            encoder,
            channel,
            payload: Vec::with_capacity(TYPICAL_SEGMENT_BYTES),
            frames: 0,
            next_seq: 0,
            silence_inserted: false,
            first_foreign: None,
        })
    }

    /// The bitrate libopus actually accepted, read back from the encoder.
    ///
    /// Read back rather than remembered: `set_bitrate` can clamp, and the fleet
    /// bandwidth estimate depends on the value in force, not the one requested.
    pub fn configured_bitrate(&self) -> Option<i32> {
        match self.encoder.bitrate() {
            Ok(audiopus::Bitrate::BitsPerSecond(v)) => Some(v),
            _ => None,
        }
    }

    /// Sequence number the next completed segment will carry.
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Give the segment being built, and those after it, sequence numbers `by` lower.
    /// Used when the front of an over-long pre-roll has been dropped: a call's sequences
    /// start at 0 and have no holes, whatever was cut to get there.
    pub fn renumber(&mut self, by: u32) {
        self.next_seq -= by;
    }

    /// Mark the next frame, and so the whole segment it falls in, as tier-B foreign audio.
    ///
    /// Erring toward flagging costs a second of transcription; erring the other way
    /// transcribes somebody's music.
    pub fn mark_foreign(&mut self) {
        self.first_foreign.get_or_insert(self.frames);
    }

    /// Take back the marks on the last `frames` frames, as far as they are in the segment
    /// being built.
    pub fn unmark_foreign(&mut self, frames: usize) {
        let from = self.frames.saturating_sub(frames);
        self.first_foreign = self.first_foreign.filter(|&f| f < from);
    }

    /// Declare that the segment being built contains synthesised silence.
    pub fn mark_silence_inserted(&mut self) {
        self.silence_inserted = true;
    }

    /// Encode one frame of [`FRAME_SAMPLES`] samples. Returns the segment it completed,
    /// if it completed one.
    pub fn push_frame(&mut self, frame: &[i16]) -> Result<Option<Segment>, EncodeError> {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES);
        let mut packet = [0u8; MAX_PACKET];
        let n = self.encoder.encode(frame, &mut packet)?;
        Ok(self.append(&packet[..n]))
    }

    /// Account for 20 ms this channel has no audio for: a capture glitch, a device being
    /// reopened, an application that is not playing anything yet.
    ///
    /// Skipping the time instead would shorten one channel relative to the other, and
    /// every later word would land at the wrong time in the transcript alignment. The
    /// frame is written as a zero-length packet, which the decoder expands to 20 ms of
    /// silence; that is cheaper than encoding silence and unambiguous about what happened.
    pub fn push_gap(&mut self) -> Option<Segment> {
        self.silence_inserted = true;
        self.append(&[])
    }

    /// Close out a partial segment at the end of a call.
    ///
    /// Padded to a full 50 frames rather than emitted short: the wire format defines a
    /// segment as 50 packets, and a short one would decode as a second that is not a
    /// second, shifting every subsequent timestamp.
    pub fn flush(&mut self) -> Option<Segment> {
        if self.frames == 0 {
            return None;
        }
        loop {
            if let Some(seg) = self.push_gap() {
                return Some(seg);
            }
        }
    }

    fn append(&mut self, packet: &[u8]) -> Option<Segment> {
        self.payload.extend_from_slice(&(packet.len() as u16).to_le_bytes());
        self.payload.extend_from_slice(packet);
        self.frames += 1;
        if self.frames < FRAMES_PER_SEGMENT {
            return None;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.frames = 0;
        let first_foreign = self.first_foreign.take();
        Some(Segment {
            channel: self.channel,
            seq,
            timestamp_ms: u64::from(seq) * SEGMENT_MS,
            flags: MediaFlags {
                foreign: first_foreign.is_some(),
                silence_inserted: std::mem::take(&mut self.silence_inserted),
            },
            payload: std::mem::replace(
                &mut self.payload,
                Vec::with_capacity(TYPICAL_SEGMENT_BYTES),
            ),
            first_foreign,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_capture::SAMPLE_RATE;
    use sentinel_core::protocol::{pack_segment, unpack_segment};
    use std::f32::consts::TAU;

    fn tone(ms: usize) -> Vec<i16> {
        let n = ms * SAMPLE_RATE as usize / 1000;
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                (0.3 * i16::MAX as f32 * (TAU * 300.0 * t).sin()) as i16
            })
            .collect()
    }

    fn push(e: &mut SegmentEncoder, samples: &[i16]) -> Vec<Segment> {
        assert_eq!(samples.len() % FRAME_SAMPLES, 0);
        samples.chunks(FRAME_SAMPLES).filter_map(|f| e.push_frame(f).unwrap()).collect()
    }

    #[test]
    fn one_second_of_audio_is_exactly_one_segment_of_fifty_frames() {
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        let segs = push(&mut e, &tone(1000));
        assert_eq!(segs.len(), 1);
        let frames = unpack_segment(&segs[0].payload).unwrap();
        assert_eq!(frames.len(), FRAMES_PER_SEGMENT);
        assert!(frames.iter().all(|f| !f.is_empty()), "no dropped frames in clean audio");
        assert_eq!(segs[0].seq, 0);
        assert_eq!(segs[0].timestamp_ms, 0);
        assert_eq!(segs[0].channel, Channel::Far);
        assert_eq!(segs[0].flags, MediaFlags::default());
    }

    #[test]
    fn sequence_numbers_and_timestamps_advance_by_one_second() {
        let mut e = SegmentEncoder::new(Channel::Near).unwrap();
        let segs = push(&mut e, &tone(3000));
        assert_eq!(segs.len(), 3);
        assert_eq!(segs.iter().map(|s| s.seq).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(
            segs.iter().map(|s| s.timestamp_ms).collect::<Vec<_>>(),
            [0, 1000, 2000]
        );
        assert_eq!(e.next_seq(), 3);
    }

    #[test]
    fn the_encoder_is_configured_at_24_kbps_and_never_exceeds_it_by_much() {
        // The spec sizes the fleet at 24 kbps per channel — ≈6 KB/s for both, ≈1.2 MB/s
        // for 200 agents. Opus is VBR, so a given signal encodes *below* the target
        // (a pure tone costs almost nothing); what matters for the sizing is that the
        // configured ceiling is right and that the encoder does not run away above it.
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        assert_eq!(
            e.configured_bitrate(),
            Some(BITRATE_BPS),
            "the bitrate must actually reach libopus, not just be passed to a setter"
        );

        // Broadband noise is the worst case: nothing for the codec to predict.
        let mut x: u32 = 12345;
        let noise: Vec<i16> = (0..5 * SAMPLE_RATE as usize)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((x >> 16) as i16) / 4
            })
            .collect();
        let segs = push(&mut e, &noise);
        let payload_bytes: usize = segs.iter().map(|s| s.payload.len()).sum();
        // Two bytes of length prefix per frame are framing, not codec output.
        let codec_bytes = payload_bytes - segs.len() * FRAMES_PER_SEGMENT * 2;
        let bits_per_second = (codec_bytes as f64 * 8.0) / segs.len() as f64;
        assert!(
            bits_per_second <= BITRATE_BPS as f64 * 1.25,
            "worst-case signal produced {bits_per_second:.0} bps against a 24 kbps target"
        );
    }

    #[test]
    fn a_glitch_gap_is_filled_and_flagged() {
        // Skipping the lost samples instead would shorten one channel relative to the
        // other and shift every later word in the transcript alignment.
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        push(&mut e, &tone(500));
        let segs: Vec<Segment> = (0..25).filter_map(|_| e.push_gap()).collect();
        assert_eq!(segs.len(), 1, "the gap completes the first second");
        assert!(segs[0].flags.silence_inserted);
        assert!(!segs[0].flags.foreign);

        // The flag does not leak into the next segment.
        let next = push(&mut e, &tone(1000));
        assert_eq!(next.len(), 1);
        assert!(!next[0].flags.silence_inserted);
    }

    #[test]
    fn a_second_containing_any_foreign_audio_is_flagged_whole() {
        // Tier B: erring toward flagging costs a second of transcription; erring the
        // other way transcribes somebody's music.
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        push(&mut e, &tone(200));
        e.mark_foreign();
        let segs = push(&mut e, &tone(800));
        assert_eq!(segs.len(), 1);
        assert!(segs[0].flags.foreign);

        let next = push(&mut e, &tone(1000));
        assert!(!next[0].flags.foreign, "the flag is per segment, not sticky forever");
    }

    #[test]
    fn flush_pads_a_partial_segment_to_a_full_second() {
        // The wire format defines a segment as 50 packets. A short one would decode
        // as a second that is not a second.
        let mut e = SegmentEncoder::new(Channel::Near).unwrap();
        push(&mut e, &tone(240));
        let seg = e.flush().expect("a partial segment is flushed");
        let frames = unpack_segment(&seg.payload).unwrap();
        assert_eq!(frames.len(), FRAMES_PER_SEGMENT);
        assert!(seg.flags.silence_inserted, "the padding is declared, not hidden");
        assert!(!frames[0].is_empty(), "the real audio survives");
        assert!(frames[FRAMES_PER_SEGMENT - 1].is_empty(), "the tail is dropped-frame padding");
    }

    #[test]
    fn flushing_an_empty_encoder_produces_nothing() {
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        assert_eq!(e.flush(), None);
        push(&mut e, &tone(1000));
        assert_eq!(e.flush(), None, "a segment boundary leaves nothing pending");
    }

    #[test]
    fn the_two_channels_keep_independent_sequence_numbers() {
        let mut far = SegmentEncoder::new(Channel::Far).unwrap();
        let mut near = SegmentEncoder::new(Channel::Near).unwrap();
        push(&mut far, &tone(3000));
        let n = push(&mut near, &tone(1000));
        assert_eq!(far.next_seq(), 3);
        assert_eq!(near.next_seq(), 1);
        assert_eq!(n[0].seq, 0, "the near channel starts at 0 regardless of the far channel");
    }

    #[test]
    fn silence_encodes_to_something_much_smaller_than_speech() {
        // Not a correctness requirement, but it is what keeps the spool inside its
        // caps on a floor where agents spend half a call listening.
        let mut quiet = SegmentEncoder::new(Channel::Far).unwrap();
        let mut loud = SegmentEncoder::new(Channel::Far).unwrap();
        let q = push(&mut quiet, &vec![0i16; SAMPLE_RATE as usize]);
        let l = push(&mut loud, &tone(1000));
        assert!(
            q[0].payload.len() * 4 < l[0].payload.len(),
            "silence {} bytes vs speech {} bytes",
            q[0].payload.len(),
            l[0].payload.len()
        );
    }

    #[test]
    fn the_payload_is_what_the_shared_packer_would_have_written() {
        let mut e = SegmentEncoder::new(Channel::Far).unwrap();
        push(&mut e, &tone(400));
        e.push_gap();
        let seg = push(&mut e, &tone(580)).remove(0);
        assert_eq!(seg.payload, pack_segment(&unpack_segment(&seg.payload).unwrap()));
    }

    #[test]
    fn cutting_a_segment_short_keeps_exactly_the_frames_before_the_cut() {
        let mut e = SegmentEncoder::new(Channel::Near).unwrap();
        push(&mut e, &tone(700));
        e.mark_foreign();
        let whole = push(&mut e, &tone(300)).remove(0);
        assert!(whole.flags.foreign);

        let mut cut = whole.clone();
        cut.truncate(20);
        let (before, after) =
            (unpack_segment(&whole.payload).unwrap(), unpack_segment(&cut.payload).unwrap());
        assert_eq!(after.len(), FRAMES_PER_SEGMENT);
        assert_eq!(after[..20], before[..20]);
        assert!(after[20..].iter().all(Vec::is_empty));
        assert!(cut.flags.silence_inserted);
        assert!(!cut.flags.foreign, "what was foreign is no longer in it");

        let mut cut = whole.clone();
        cut.truncate(40);
        assert!(cut.flags.foreign);
        let mut same = whole.clone();
        same.truncate(50);
        assert_eq!(same, whole);
    }

    #[test]
    #[ignore = "a measurement, not a check: cargo test --release -- --ignored --nocapture"]
    fn encoding_cost() {
        // Speech-like: a gliding harmonic stack under a syllable envelope, plus noise.
        let mut x: u32 = 1;
        let audio: Vec<i16> = (0..60 * SAMPLE_RATE as usize)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                let f0 = 130.0 + 30.0 * (TAU * 0.7 * t).sin();
                let v: f32 = (1..12).map(|h| (TAU * f0 * h as f32 * t).sin() / h as f32).sum();
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((x >> 16) as i16) as f32 / 32_768.0;
                let env = (TAU * 2.0 * t).sin().max(0.0);
                ((v * 0.25 * env + noise * 0.02) * 20_000.0) as i16
            })
            .collect();
        for c in [0, 2, 4, 5, 7, 9] {
            let mut e = SegmentEncoder::new(Channel::Far).unwrap();
            e.encoder.set_complexity(c).unwrap();
            let t = std::time::Instant::now();
            let bytes: usize = push(&mut e, &audio).iter().map(|s| s.payload.len()).sum();
            println!(
                "complexity {c}: {:.3} % of one core per channel, {} bytes/s",
                t.elapsed().as_secs_f64() / 60.0 * 100.0,
                bytes / 60
            );
        }
    }
}
