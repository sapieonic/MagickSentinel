//! Audio in, spooled segments out (spec 6.3–6.5).
//!
//! Two channels, kept separate end to end. Channel 0 (`far`) is render loopback
//! carrying the borrower; channel 1 (`near`) is microphone capture carrying the
//! agent. Each has its own VAD and its own Opus encoder. They advance in lock-step, one
//! 20 ms frame of each at a time, so that the same sequence number is the same second of
//! the call on both: channel drift breaks transcript alignment.
//!
//! What is held in memory and what reaches the spool follows the detector:
//!
//! | State | Audio |
//! |---|---|
//! | Armed, nobody speaking | the last second, as PCM; no encoder exists |
//! | Armed, someone speaking | encoded, held here, at most [`PREROLL_MAX_SEGMENTS`] |
//! | Armed, the last record ended on silence | encoded and held until the agent speaks, at most [`CONTINUATION_MAX_SEGMENTS`] |
//! | In a call | encoded and spooled each second |
//! | Application let go of the microphone | encoded and held until that is settled |
//!
//! [`crate::audio`] owns the devices and feeds this. Nothing here touches one, so the
//! whole of it runs in CI.

use crate::clock::{rfc3339, Now};
use crate::encode::{EncodeError, Segment, SegmentEncoder};
use sentinel_capture::foreign::{Decision, ForeignAudioSuppressor};
use sentinel_capture::{Vad, FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};
use sentinel_core::config::VadConfig;
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::{
    CallEnd, CallStart, CaptureTier, Channel, ControlMessage, Direction as CallDirection,
    EndReason, FRAMES_PER_SEGMENT,
};
use sentinel_core::spool::{CallBatch, SegmentRow, Spool, SpoolError};
use sentinel_core::state::{
    BlockReason, CallState, ChannelVoice, Detector, DetectorInput, Transition,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The spool, shared by the capture thread that writes it and the network thread that
/// drains it. Lock it for database work only, never across anything that can wait.
pub type SharedSpool = Arc<Mutex<Spool>>;

/// Lock the spool. A panic elsewhere cannot have left it half-written: every change is a
/// transaction.
pub fn lock(spool: &SharedSpool) -> MutexGuard<'_, Spool> {
    spool.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Seconds of speech kept while `ARMED` and waiting for a call to be confirmed.
pub const PREROLL_MAX_SEGMENTS: usize = 60;

/// The same after a record has ended on silence, while the agent may still go on with that
/// conversation. A borrower who talks for minutes while the agent listens is only here, so
/// this is much longer. About 2 MB when full.
pub const CONTINUATION_MAX_SEGMENTS: usize = 300;

/// Seconds of finished audio held in memory when the spool cannot be written, before the
/// call is given up on.
const UNSAVED_MAX_SEGMENTS: usize = 300;

const FRAME: u64 = FRAME_MS as u64;

/// Audio kept from before the first voiced frame: one second. The VAD needs a few frames
/// to be sure, and a word starts quietly.
const LEAD_FRAMES: usize = 1_000 / FRAME_MS as usize;

/// Audio kept from after the application released the microphone: 1.5 s. The session
/// change is seen up to one poll after the last word, and what follows is the agent
/// talking to the room, which must not be uploaded.
const TAIL_FRAMES: u64 = 1_500 / FRAME;

/// The last second before anybody spoke, as PCM.
struct LeadIn {
    pcm: Box<[i16]>,
    /// Whether each slot holds audio, or a gap on that channel.
    present: [[bool; 2]; LEAD_FRAMES],
    head: usize,
    len: usize,
}

impl LeadIn {
    fn new() -> Self {
        LeadIn {
            pcm: vec![0; LEAD_FRAMES * 2 * FRAME_SAMPLES].into_boxed_slice(),
            present: [[false; 2]; LEAD_FRAMES],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, frames: [Option<&[i16]>; 2]) {
        for (ch, frame) in frames.into_iter().enumerate() {
            self.present[self.head][ch] = frame.is_some();
            if let Some(f) = frame {
                let at = (self.head * 2 + ch) * FRAME_SAMPLES;
                self.pcm[at..at + FRAME_SAMPLES].copy_from_slice(f);
            }
        }
        self.head = (self.head + 1) % LEAD_FRAMES;
        self.len = (self.len + 1).min(LEAD_FRAMES);
    }

    /// Oldest first.
    fn frames(&self) -> impl Iterator<Item = [Option<&[i16]>; 2]> + '_ {
        (0..self.len).map(move |i| {
            let slot = (self.head + LEAD_FRAMES - self.len + i) % LEAD_FRAMES;
            [0, 1].map(|ch| {
                let at = (slot * 2 + ch) * FRAME_SAMPLES;
                self.present[slot][ch].then(|| &self.pcm[at..at + FRAME_SAMPLES])
            })
        })
    }
}

/// The encoders and what they have produced since the audio now being kept began.
struct Recording {
    enc: [SegmentEncoder; 2],
    /// Whole seconds not yet spooled. The two channels always finish one together.
    held: VecDeque<[Segment; 2]>,
    /// 20 ms frames encoded, on each channel.
    frames: u64,
    /// Frames since anyone spoke.
    quiet_frames: u64,
    /// Where the talk after the last long pause begins, in frames.
    fresh: u64,
}

impl Recording {
    fn new() -> Result<Self, EncodeError> {
        Ok(Recording {
            enc: [SegmentEncoder::new(Channel::Far)?, SegmentEncoder::new(Channel::Near)?],
            held: VecDeque::new(),
            frames: 0,
            quiet_frames: 0,
            fresh: 0,
        })
    }

    fn push(&mut self, frames: [Option<&[i16]>; 2]) -> Result<(), EncodeError> {
        let mut done = [None, None];
        for ((enc, frame), done) in self.enc.iter_mut().zip(frames).zip(&mut done) {
            *done = match frame {
                Some(f) => enc.push_frame(f)?,
                None => enc.push_gap(),
            };
        }
        self.frames += 1;
        self.take(done);
        Ok(())
    }

    fn take(&mut self, done: [Option<Segment>; 2]) {
        if let [Some(far), Some(near)] = done {
            self.held.push_back([far, near]);
        }
    }

    fn flush(&mut self) {
        let [far, near] = &mut self.enc;
        let done = [far.flush(), near.flush()];
        self.take(done);
    }

    /// Drop whole seconds from the front beyond `max`. Returns how many.
    fn bound(&mut self, max: usize) -> usize {
        let extra = self.held.len().saturating_sub(max);
        self.held.drain(..extra);
        extra
    }

    /// Drop whole seconds that end before frame `from`.
    fn drop_before(&mut self, from: u64) {
        self.held.retain(|pair| u64::from(pair[0].seq + 1) * FRAMES_PER_SEGMENT as u64 > from);
    }

    /// Make the oldest second still held sequence 0.
    fn renumber(&mut self) {
        let by = self.held.front().map_or(0, |pair| pair[0].seq);
        if by == 0 {
            return;
        }
        for seg in self.held.iter_mut().flatten() {
            seg.seq -= by;
            seg.timestamp_ms = u64::from(seg.seq) * crate::encode::SEGMENT_MS;
        }
        for enc in &mut self.enc {
            enc.renumber(by);
        }
        self.frames -= u64::from(by) * FRAMES_PER_SEGMENT as u64;
    }

    /// Discard everything after the first `keep` frames. Only reaches what is held.
    fn cut(&mut self, keep: u64) {
        let per = FRAMES_PER_SEGMENT as u64;
        self.held.retain(|pair| u64::from(pair[0].seq) * per < keep);
        if let Some(pair) = self.held.back_mut() {
            let from = u64::from(pair[0].seq) * per;
            for seg in pair {
                seg.truncate((keep - from) as usize);
            }
        }
        self.frames = self.frames.min(keep);
    }
}

struct CurrentCall {
    call_id: String,
    started_unix_ms: u64,
    /// Highest sequence handed over for spooling.
    last_seq: Option<u32>,
    /// Frames encoded when the application released the microphone.
    released_at: Option<u64>,
    /// The server rejected this call, or it could not be stored. Nothing more is kept.
    lost: bool,
}

/// Something for the spool that has not been written yet. Normally there is one, for a
/// few milliseconds; there are more only while the disk is failing.
#[derive(Default)]
struct Unsaved {
    call_id: String,
    start: Option<String>,
    rows: Vec<SegmentRow>,
    end: Option<String>,
}

/// The capture pipeline.
pub struct Pipeline {
    detector: Detector,
    vad_cfg: VadConfig,
    vads: [Vad; 2],
    suppressor: ForeignAudioSuppressor,
    spool: SharedSpool,
    device_id: String,
    tier: CaptureTier,
    session_active: bool,
    /// Position of the last frame processed, on the monotonic clock. It trails the real
    /// one by however much audio is still in the devices' buffers.
    clock_ms: u64,
    now: Now,
    lead: Option<LeadIn>,
    recording: Option<Recording>,
    call: Option<CurrentCall>,
    /// The last record, if it ended on silence and may yet be continued.
    previous: Option<String>,
    /// Seconds dropped from what is held for its continuation.
    overflowed: usize,
    unsaved: VecDeque<Unsaved>,
    spool_failing: bool,
    /// While it is failing, when to try again.
    save_again_ms: u64,
    events: Vec<ClientEvent>,
    last_call_unix_ms: Option<u64>,
}

impl Pipeline {
    pub fn new(spool: SharedSpool, device_id: String, tier: CaptureTier, vad: VadConfig) -> Self {
        Pipeline {
            detector: Detector::new(vad),
            vad_cfg: vad,
            vads: [Vad::default(), Vad::for_microphone()],
            suppressor: suppressor_for(tier),
            spool,
            device_id,
            tier,
            session_active: false,
            clock_ms: 0,
            now: Now::default(),
            lead: None,
            recording: None,
            call: None,
            previous: None,
            overflowed: 0,
            unsaved: VecDeque::new(),
            spool_failing: false,
            save_again_ms: 0,
            events: Vec::new(),
            last_call_unix_ms: None,
        }
    }

    pub fn state(&self) -> CallState {
        self.detector.state()
    }

    /// Whether the detector wants the devices open.
    pub fn wants_audio(&self) -> bool {
        matches!(self.state(), CallState::Armed | CallState::InCall | CallState::Wrap)
    }

    pub fn block_reason(&self) -> Option<BlockReason> {
        self.detector.block_reason()
    }

    pub fn clock_ms(&self) -> u64 {
        self.clock_ms
    }

    pub fn call_id(&self) -> Option<&str> {
        self.call.as_ref().map(|c| c.call_id.as_str())
    }

    /// Whether audio is being kept that belongs to a conversation: a call, or what has been
    /// said since the last record of one ended on silence. Time must then be accounted for,
    /// not skipped.
    pub fn is_keeping(&self) -> bool {
        self.call.is_some() || (self.previous.is_some() && self.recording.is_some())
    }

    /// When the last call ended, Unix milliseconds.
    pub fn last_call_unix_ms(&self) -> Option<u64> {
        self.last_call_unix_ms
    }

    /// Finished audio cannot be written to disk.
    pub fn is_failing_to_store(&self) -> bool {
        self.spool_failing
    }

    pub fn take_events(&mut self) -> Vec<ClientEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn set_now(&mut self, now: Now) {
        self.now = now;
    }

    pub fn set_vad(&mut self, vad: VadConfig) {
        self.vad_cfg = vad;
        self.detector.set_config(vad);
    }

    /// The tier the far stream now open is really using. Stamped on the next `call.start`.
    pub fn set_tier(&mut self, tier: CaptureTier) {
        if tier == self.tier {
            return;
        }
        self.tier = tier;
        self.suppressor = suppressor_for(tier);
        self.suppressor.set_session_active(self.clock_ms, self.session_active);
    }

    /// Capture may run, on behalf of `user_uid`.
    pub fn allow(&mut self, user_uid: &str) -> Transition {
        let t = self.detector.feed(
            self.clock_ms,
            DetectorInput::UserChanged { user_uid: user_uid.to_string() },
        );
        self.apply(&t);
        self.feed(DetectorInput::Unblock)
    }

    /// Capture must stop. An open call is closed and stored before this returns.
    pub fn block(&mut self, reason: BlockReason) -> Transition {
        self.feed(DetectorInput::Block(reason))
    }

    /// What the call monitor sees.
    ///
    /// The primary detection signal (spec 6.4). It also drives foreign-audio
    /// suppression: loopback energy while no application is on a call is, by definition,
    /// not call audio.
    pub fn on_session(&mut self, mic_active: bool, rendering: bool) -> Transition {
        self.session_active = mic_active;
        self.suppressor.set_session_active(self.clock_ms, mic_active);
        self.feed(DetectorInput::Session { mic_active, rendering })
    }

    /// The application is gone for good: end what it was doing now, not after the pause
    /// that allows for a hold or a device switch.
    pub fn hang_up(&mut self) {
        let cfg = self.vad_cfg;
        self.detector.set_config(VadConfig { wrap_ms: 0, debounce_ms: 0, ..cfg });
        self.on_session(false, false);
        self.feed(DetectorInput::Tick);
        self.detector.set_config(cfg);
    }

    /// Move the clock on without audio: nothing is open, or nothing is being kept that the
    /// time in between matters to.
    pub fn skip_to(&mut self, mono_ms: u64) -> Transition {
        if !self.is_keeping() {
            self.reset_audio();
        }
        self.clock_ms = self.clock_ms.max(mono_ms);
        self.feed(DetectorInput::Tick)
    }

    /// The audio engine lost samples on `channel` inside the second being built.
    pub fn mark_gap(&mut self, channel: Channel) {
        if let Some(r) = self.recording.as_mut() {
            r.enc[channel.as_u8() as usize].mark_silence_inserted();
        }
    }

    /// One 20 ms frame of each channel. `None` where there is no audio for that time.
    pub fn push_frame(&mut self, far: Option<&[i16]>, near: Option<&[i16]>) -> Transition {
        self.clock_ms += FRAME;
        let frames = [far, near];
        let mut voice = [ChannelVoice::silent(); 2];
        for ((vad, frame), voice) in self.vads.iter_mut().zip(frames).zip(&mut voice) {
            // A gap is not shown to the VAD: a run of digital silence would drag its
            // noise floor down until the room itself sounded like speech.
            if let Some(f) = frame {
                let voiced = vad.push_frame(f);
                let speech_ms = if voiced && vad.last_frame_was_speech() { FRAME } else { 0 };
                *voice = ChannelVoice { voiced, speech_ms };
            }
        }
        let voiced = voice[0].voiced || voice[1].voiced;

        // Tier B: energy on the loopback channel with no application on a call is Spotify,
        // Teams or a notification. Stored so we can prove what was discarded, never
        // transcribed, and never allowed to confirm a call.
        let foreign = self.suppressor.judge(self.clock_ms, voice[0].voiced, FRAME)
            == Decision::MarkForeign;
        if foreign {
            voice[0] = ChannelVoice::silent();
        }
        if let Some(ev) = self.suppressor.take_event(self.clock_ms) {
            self.events.push(ev);
        }

        if let Err(e) = self.keep(frames, voiced, foreign) {
            tracing::error!(error = %e, "audio could not be encoded");
            self.events.push(
                ClientEvent::new(EventKind::CaptureError, self.clock_ms)
                    .with_detail("encode_failed".into()),
            );
        }
        self.feed(DetectorInput::Voice { far: voice[0], near: voice[1] })
    }

    fn feed(&mut self, input: DetectorInput) -> Transition {
        let t = self.detector.feed(self.clock_ms, input);
        self.apply(&t);
        t
    }

    fn keep(
        &mut self,
        frames: [Option<&[i16]>; 2],
        voiced: bool,
        foreign: bool,
    ) -> Result<(), EncodeError> {
        let Some(rec) = self.recording.as_mut() else {
            let lead = self.lead.get_or_insert_with(LeadIn::new);
            lead.push(frames);
            if voiced {
                self.start_recording(foreign)?;
            }
            return Ok(());
        };
        if foreign {
            rec.enc[0].mark_foreign();
        }
        rec.push(frames)?;
        let long_pause = self.vad_cfg.hangup_silence_ms / FRAME;
        if !voiced {
            rec.quiet_frames += 1;
        } else {
            if rec.quiet_frames >= long_pause {
                rec.fresh = rec.frames.saturating_sub(LEAD_FRAMES as u64);
            }
            rec.quiet_frames = 0;
        }

        if self.call.is_some() {
            return Ok(());
        }
        let (max, give_up_after) = if self.previous.is_some() {
            let max = CONTINUATION_MAX_SEGMENTS;
            (max, max as u64 * FRAMES_PER_SEGMENT as u64)
        } else {
            (PREROLL_MAX_SEGMENTS, long_pause)
        };
        let dropped = rec.bound(max);
        if self.previous.is_some() {
            self.overflowed += dropped;
        }
        if rec.quiet_frames >= give_up_after {
            // Whoever spoke is not the start of the next call. Holding the microphone all
            // shift, as browser dialers do, must not mean encoding all shift.
            self.reset_audio();
        }
        Ok(())
    }

    /// Someone spoke: bring the encoders up and give them the last second.
    fn start_recording(&mut self, foreign: bool) -> Result<(), EncodeError> {
        let mut rec = Recording::new()?;
        if let Some(lead) = self.lead.take() {
            let last = lead.len.saturating_sub(1);
            for (i, frames) in lead.frames().enumerate() {
                if foreign && i == last {
                    rec.enc[0].mark_foreign();
                }
                rec.push(frames)?;
            }
        }
        self.recording = Some(rec);
        Ok(())
    }

    fn reset_audio(&mut self) {
        self.lead = None;
        self.recording = None;
    }

    fn apply(&mut self, transition: &Transition) {
        match transition {
            Transition::CallStarted { continuation } => self.start_call(*continuation),
            Transition::WrapStarted => {
                let at = self.recording.as_ref().map(|r| r.frames);
                if let Some(call) = self.call.as_mut() {
                    call.released_at = at;
                }
            }
            Transition::Resumed => {
                if let Some(call) = self.call.as_mut() {
                    call.released_at = None;
                }
            }
            Transition::CallEnded(reason) => self.end_call(*reason),
            // No call came of it. Discarded, not spooled: audio with no `call_id` is
            // unattributable, and recording an agent who is not on a call is the
            // surveillance complaint this product cannot afford.
            // `ConversationOver`: what was held is the end of a finished conversation. In the
            // next record it would put one borrower's words into another's call.
            Transition::ArmDiscarded
            | Transition::ConversationOver
            | Transition::Blocked(_)
            | Transition::Unblocked => {
                self.previous = None;
                self.reset_audio();
            }
            // Fresh streams, and perhaps another microphone in another room.
            Transition::Armed => {
                self.previous = None;
                self.vads = [Vad::default(), Vad::for_microphone()];
                self.reset_audio();
            }
            Transition::None => {}
        }
        if self.call.as_ref().is_some_and(|c| c.released_at.is_none()) {
            self.collect();
        }
        self.save();
    }

    /// The wall clock at the last frame processed.
    fn unix_at_clock(&self) -> u64 {
        (self.now.unix_ms + self.clock_ms).saturating_sub(self.now.mono_ms)
    }

    fn start_call(&mut self, continuation: bool) {
        let continues_call_id = self.previous.take().filter(|_| continuation);
        let overflowed = std::mem::take(&mut self.overflowed);
        if continuation && overflowed > 0 {
            self.events.push(
                ClientEvent::new(EventKind::SpoolEviction, self.clock_ms)
                    .with_count(overflowed as u64 * Channel::ALL.len() as u64)
                    .with_detail("continuation_hold_full".into()),
            );
        }
        let kept_ms = match self.recording.as_mut() {
            Some(rec) => {
                if !continuation {
                    // It was held in case it was one. As the start of a new call it gets
                    // what any other call gets.
                    rec.bound(PREROLL_MAX_SEGMENTS);
                    rec.drop_before(rec.fresh);
                }
                rec.renumber();
                rec.frames * FRAME
            }
            None => 0,
        };
        let call_id = ulid::Ulid::new().to_string();
        let started_unix_ms = self.unix_at_clock().saturating_sub(kept_ms);
        let start = ControlMessage::CallStart(CallStart {
            call_id: call_id.clone(),
            started_at: rfc3339(started_unix_ms),
            // Stamped at call.start and never changed: if the signed-in user changes
            // mid-call the record is closed and a new one opened.
            user_uid: self.detector.user_uid().unwrap_or_default().to_string(),
            device_id: self.device_id.clone(),
            tier: self.tier,
            account_ref: None,
            dialer_call_id: None,
            continues_call_id,
            direction: CallDirection::Outbound,
            codec: "opus".into(),
            rate: SAMPLE_RATE,
        });
        // No call_id and no user: this reaches a log file.
        tracing::info!(preroll_ms = kept_ms, continuation, "call started");
        self.unsaved.push_back(Unsaved {
            call_id: call_id.clone(),
            start: start.to_json().ok(),
            ..Unsaved::default()
        });
        self.call = Some(CurrentCall {
            call_id,
            started_unix_ms,
            last_seq: None,
            released_at: None,
            lost: false,
        });
    }

    fn end_call(&mut self, reason: EndReason) {
        let Some(released_at) = self.call.as_ref().map(|c| c.released_at) else { return };
        let mut frames = 0;
        if let Some(rec) = self.recording.as_mut() {
            frames = rec.frames;
            rec.flush();
            if let Some(at) = released_at {
                rec.cut(at + TAIL_FRAMES);
                frames = frames.min(at + TAIL_FRAMES);
            }
        }
        self.collect();
        self.reset_audio();

        let Some(call) = self.call.take() else { return };
        let ended_unix_ms = call.started_unix_ms + frames * FRAME;
        let last_seq = call
            .last_seq
            .map(|seq| Channel::ALL.map(|ch| (ch.as_u8().to_string(), seq)).into())
            .unwrap_or_default();
        let end = ControlMessage::CallEnd(CallEnd {
            call_id: call.call_id.clone(),
            ended_at: rfc3339(ended_unix_ms),
            reason,
            last_seq,
        });
        tracing::info!(?reason, duration_ms = frames * FRAME, "call ended");
        self.last_call_unix_ms = Some(ended_unix_ms);
        self.batch_for(&call.call_id).end = end.to_json().ok();
        self.previous = (reason == EndReason::Silence).then_some(call.call_id);
        self.overflowed = 0;
    }

    /// Move finished seconds of the current call to the write queue.
    fn collect(&mut self) {
        let Some(rec) = self.recording.as_mut().filter(|r| !r.held.is_empty()) else { return };
        let held = std::mem::take(&mut rec.held);
        let Some(call) = self.call.as_mut() else { return };
        if call.lost {
            return;
        }
        call.last_seq = held.back().map(|pair| pair[0].seq);
        let call_id = call.call_id.clone();
        let created_ms = self.unix_at_clock();
        let batch = self.batch_for(&call_id);
        for seg in held.into_iter().flatten() {
            batch.rows.push(SegmentRow {
                call_id: call_id.clone(),
                channel: seg.channel,
                seq: seg.seq,
                timestamp_ms: seg.timestamp_ms,
                flags: seg.flags,
                payload: seg.payload,
                created_ms,
            });
        }
    }

    fn batch_for(&mut self, call_id: &str) -> &mut Unsaved {
        if self.unsaved.back().map(|b| b.call_id.as_str()) != Some(call_id) {
            self.unsaved.push_back(Unsaved { call_id: call_id.into(), ..Unsaved::default() });
        }
        self.unsaved.back_mut().expect("just pushed")
    }

    /// Write the queue to the spool. What cannot be written is kept, and tried again a
    /// second later.
    fn save(&mut self) {
        if self.spool_failing && self.clock_ms < self.save_again_ms {
            return;
        }
        while let Some(batch) = self.unsaved.front() {
            let result = lock(&self.spool).store(
                &CallBatch {
                    call_id: &batch.call_id,
                    start: batch.start.as_deref(),
                    segments: &batch.rows,
                    end: batch.end.as_deref(),
                },
                self.now.unix_ms,
            );
            match result {
                Ok(evicted) => {
                    self.events.extend(evicted.map(|e| ClientEvent { at_ms: self.clock_ms, ..e }));
                    if std::mem::take(&mut self.spool_failing) {
                        tracing::info!("the spool can be written again");
                    }
                }
                Err(SpoolError::Sealed(_)) => {
                    // The server will never take this call. The uplink reported what was
                    // already lost; report the rest once, and stop adding to it.
                    let rows = batch.rows.len();
                    let end = batch.end.clone();
                    let call_id = batch.call_id.clone();
                    if let Some(end) = end {
                        let _ = lock(&self.spool).end_call(&call_id, &end);
                    }
                    self.lose_call(&call_id, rows, "call_rejected");
                }
                Err(e) => {
                    self.save_again_ms = self.clock_ms + 1_000;
                    if !std::mem::replace(&mut self.spool_failing, true) {
                        tracing::error!(error = %e, "the spool cannot be written; holding audio in memory");
                        self.events.push(
                            ClientEvent::new(EventKind::CaptureError, self.clock_ms)
                                .with_detail("spool_write_failed".into()),
                        );
                    }
                    let held: usize = self.unsaved.iter().map(|b| b.rows.len()).sum();
                    if held <= UNSAVED_MAX_SEGMENTS * 2 {
                        return;
                    }
                    let call_id = batch.call_id.clone();
                    let rows = batch.rows.len();
                    self.lose_call(&call_id, rows, "spool_write_failed");
                }
            }
            self.unsaved.pop_front();
        }
    }

    fn lose_call(&mut self, call_id: &str, rows: usize, why: &str) {
        self.events.push(
            ClientEvent::new(EventKind::SpoolEviction, self.clock_ms)
                .with_count(rows as u64)
                .with_detail(why.into()),
        );
        if let Some(call) = self.call.as_mut().filter(|c| c.call_id == call_id) {
            call.lost = true;
        }
    }
}

fn suppressor_for(tier: CaptureTier) -> ForeignAudioSuppressor {
    match tier {
        // Tier A captures only the calling application's process tree, so nothing foreign
        // can reach the stream and suppression is a no-op.
        CaptureTier::A => ForeignAudioSuppressor::for_tier_a(),
        CaptureTier::B => ForeignAudioSuppressor::new(Default::default()),
    }
}
