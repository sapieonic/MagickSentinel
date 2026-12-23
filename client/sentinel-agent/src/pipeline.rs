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
//! | Armed, the last record ended on silence | encoded and held until the agent speaks or the conversation is over; spooled as a record of its own every [`CONTINUATION_MAX_SEGMENTS`] |
//! | In a call | encoded and spooled each second |
//! | Application let go of the microphone | encoded and held until that is settled |
//!
//! [`crate::audio`] owns the devices and feeds this. Nothing here touches one, so the
//! whole of it runs in CI.

use crate::clock::{rfc3339, Now};
use crate::encode::{EncodeError, Segment, SegmentEncoder};
use sentinel_capture::call::CallSignal;
use sentinel_capture::foreign::{Decision, ForeignAudioSuppressor, Reclaimed};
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
/// this is much longer, and when it is full it is spooled rather than cut. About 2 MB.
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
    /// Whether the far side of it is not the call's.
    foreign: [bool; LEAD_FRAMES],
    head: usize,
    len: usize,
}

impl LeadIn {
    fn new() -> Self {
        LeadIn {
            pcm: vec![0; LEAD_FRAMES * 2 * FRAME_SAMPLES].into_boxed_slice(),
            present: [[false; 2]; LEAD_FRAMES],
            foreign: [false; LEAD_FRAMES],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, frames: [Option<&[i16]>; 2], foreign: bool) {
        self.foreign[self.head] = foreign;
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

    /// Where the audio `age` frames before the newest is.
    fn slot(&self, age: usize) -> usize {
        (self.head + LEAD_FRAMES - 1 - age) % LEAD_FRAMES
    }

    /// Take back the marks on the last `frames` frames.
    fn unmark_foreign(&mut self, frames: usize) {
        for age in 0..frames.min(self.len) {
            self.foreign[self.slot(age)] = false;
        }
    }

    /// Oldest first, each with whether it is foreign.
    fn frames(&self) -> impl Iterator<Item = ([Option<&[i16]>; 2], bool)> + '_ {
        (0..self.len).rev().map(move |age| {
            let slot = self.slot(age);
            let frames = [0, 1].map(|ch| {
                let at = (slot * 2 + ch) * FRAME_SAMPLES;
                self.present[slot][ch].then(|| &self.pcm[at..at + FRAME_SAMPLES])
            });
            (frames, self.foreign[slot])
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
    /// Speech heard from the borrower.
    far_speech_ms: u64,
}

impl Recording {
    fn new() -> Result<Self, EncodeError> {
        Ok(Recording {
            enc: [SegmentEncoder::new(Channel::Far)?, SegmentEncoder::new(Channel::Near)?],
            held: VecDeque::new(),
            frames: 0,
            quiet_frames: 0,
            fresh: 0,
            far_speech_ms: 0,
        })
    }

    fn push(&mut self, frames: [Option<&[i16]>; 2], foreign: bool) -> Result<(), EncodeError> {
        if foreign {
            self.enc[0].mark_foreign();
        }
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

    /// Somebody spoke just now.
    fn heard(&mut self, long_pause: u64) {
        if self.quiet_frames >= long_pause {
            self.fresh = self.frames.saturating_sub(LEAD_FRAMES as u64);
        }
        self.quiet_frames = 0;
    }

    /// Take back the marks on the last `frames` frames of the far side.
    fn unmark_foreign(&mut self, frames: u64) {
        self.enc[0].unmark_foreign(frames as usize);
        let from = self.frames.saturating_sub(frames);
        for [far, _] in &mut self.held {
            let start = u64::from(far.seq) * FRAMES_PER_SEGMENT as u64;
            far.unmark_foreign_from(from.saturating_sub(start) as usize);
        }
    }

    /// How many of the seconds held can be handed over: all before the first with a mark
    /// made in the last `hold` frames, which may yet be taken back.
    fn decided(&self, hold: u64) -> usize {
        let decided = |far: &Segment| {
            let start = u64::from(far.seq) * FRAMES_PER_SEGMENT as u64;
            far.first_foreign().map_or(true, |f| start + f as u64 + hold < self.frames)
        };
        self.held.iter().take_while(|pair| decided(&pair[0])).count()
    }

    /// Drop whole seconds from the front beyond `max`.
    fn bound(&mut self, max: usize) {
        self.held.drain(..self.held.len().saturating_sub(max));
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

    /// Discard everything after the first `keep` frames, and the microphone after the first
    /// `near`. Only reaches what is held.
    fn cut(&mut self, keep: u64, near: u64) {
        let per = FRAMES_PER_SEGMENT as u64;
        self.held.retain(|pair| u64::from(pair[0].seq) * per < keep);
        for pair in &mut self.held {
            let from = u64::from(pair[0].seq) * per;
            for (seg, keep) in pair.iter_mut().zip([keep, near.min(keep)]) {
                seg.truncate(keep.saturating_sub(from) as usize);
            }
        }
        self.frames = self.frames.min(keep);
    }
}

/// A moment in the audio being kept.
#[derive(Clone, Copy, Default)]
struct Mark {
    /// Frames before it.
    frames: u64,
    /// The same, up to the last look at the application before it. Whatever it is that
    /// ended had not ended then, which nobody can say of the moments in between.
    seen: u64,
    far_speech_ms: u64,
}

struct CurrentCall {
    call_id: String,
    started_unix_ms: u64,
    /// Highest sequence handed over for spooling.
    last_seq: Option<u32>,
    /// Set while the application has let go of the microphone: how many frames of each
    /// channel are the call's if it stays that way.
    keep: Option<[u64; 2]>,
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
    rendering: bool,
    /// Frames kept when the application was last looked at.
    looked_at: u64,
    /// When the application let go of the microphone, and when it stopped playing, unless
    /// it has taken either up again.
    released: Option<Mark>,
    fell_silent: Option<Mark>,
    /// Position of the last frame processed, on the monotonic clock. It trails the real
    /// one by however much audio is still in the devices' buffers.
    clock_ms: u64,
    now: Now,
    lead: Option<LeadIn>,
    recording: Option<Recording>,
    call: Option<CurrentCall>,
    /// The last record, if it ended on silence and may yet be continued.
    previous: Option<String>,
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
            rendering: false,
            looked_at: 0,
            released: None,
            fell_silent: None,
            clock_ms: 0,
            now: Now::default(),
            lead: None,
            recording: None,
            call: None,
            previous: None,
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
        self.suppressor.set_enabled(tier == CaptureTier::B);
    }

    /// Capture may run, on behalf of `user_uid`. [`block`](Self::block) first if that is
    /// somebody else than before: what is held is theirs.
    pub fn allow(&mut self, user_uid: &str) -> Transition {
        let t = self.detector.feed(
            self.clock_ms,
            DetectorInput::UserChanged { user_uid: user_uid.to_string() },
        );
        self.apply(&t);
        self.feed(DetectorInput::Unblock)
    }

    /// Capture must stop. An open call is closed and stored before this returns, and so is
    /// what the borrower said since a record that ended on silence.
    pub fn block(&mut self, reason: BlockReason) -> Transition {
        self.feed(DetectorInput::Block(reason))
    }

    /// What the call monitor sees.
    ///
    /// The primary detection signal (spec 6.4). It also drives foreign-audio
    /// suppression: loopback energy while the application on the call is not playing is
    /// not call audio, whether or not it holds the microphone.
    pub fn on_session(&mut self, signal: &CallSignal) -> Transition {
        let (mic_active, rendering) = (signal.mic_active(), signal.rendering);
        if let Some(back) = self.suppressor.observe(self.clock_ms, signal) {
            self.reclaim(back);
        }
        let here = self.recording.as_ref().map_or_else(Mark::default, |r| Mark {
            frames: r.frames,
            seen: self.looked_at.min(r.frames),
            far_speech_ms: r.far_speech_ms,
        });
        self.looked_at = here.frames;
        for (mark, was, is) in [
            (&mut self.released, self.session_active, mic_active),
            (&mut self.fell_silent, self.rendering, rendering),
        ] {
            if is {
                *mark = None;
            } else if was {
                *mark = Some(here);
            }
        }
        self.session_active = mic_active;
        self.rendering = rendering;
        self.feed(DetectorInput::Session { mic_active, rendering })
    }

    /// What was taken for somebody else's sound was the first the application made.
    fn reclaim(&mut self, back: Reclaimed) {
        let frames = back.within_ms / FRAME;
        if let Some(rec) = self.recording.as_mut() {
            rec.unmark_foreign(frames);
            rec.far_speech_ms += back.marked_ms;
            rec.heard(self.vad_cfg.hangup_silence_ms / FRAME);
        } else if let Some(lead) = self.lead.as_mut() {
            // It is speech after all, so from here on everything is kept.
            lead.unmark_foreign(frames as usize);
            match self.start_recording() {
                Ok(rec) => rec.far_speech_ms = back.marked_ms,
                Err(e) => self.encode_failed(&e),
            }
        }
    }

    /// The application is gone for good: end what it was doing now, not after the pause
    /// that allows for a hold or a device switch.
    pub fn hang_up(&mut self) {
        let cfg = self.vad_cfg;
        self.detector.set_config(VadConfig { wrap_ms: 0, debounce_ms: 0, ..cfg });
        self.on_session(&CallSignal::default());
        self.feed(DetectorInput::Tick);
        self.detector.set_config(cfg);
    }

    /// Nobody can say any more what the application is doing. That is not a hangup, and the
    /// record does not say that it was one.
    pub fn lose_sight(&mut self) {
        self.store_last_words(EndReason::Error);
        self.previous = None;
        self.feed(DetectorInput::Lost);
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

        // Tier B: energy on the loopback channel while the application is not playing is
        // Spotify, Teams or a notification. Stored so we can prove what was discarded, never
        // transcribed, and never taken for somebody speaking on the call.
        let foreign = self.suppressor.judge(self.clock_ms, voice[0].voiced, FRAME)
            == Decision::MarkForeign;
        if foreign {
            voice[0] = ChannelVoice::silent();
        }
        if let Some(ev) = self.suppressor.take_event(self.clock_ms) {
            self.events.push(ev);
        }

        let voiced = voice[0].voiced || voice[1].voiced;
        if let Err(e) = self.keep(frames, voiced, foreign, voice[0].speech_ms) {
            self.encode_failed(&e);
        }
        self.feed(DetectorInput::Voice { far: voice[0], near: voice[1] })
    }

    fn encode_failed(&mut self, e: &EncodeError) {
        tracing::error!(error = %e, "audio could not be encoded");
        self.events.push(
            ClientEvent::new(EventKind::CaptureError, self.clock_ms)
                .with_detail("encode_failed".into()),
        );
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
        far_speech_ms: u64,
    ) -> Result<(), EncodeError> {
        let Some(rec) = self.recording.as_mut() else {
            let lead = self.lead.get_or_insert_with(LeadIn::new);
            lead.push(frames, foreign);
            if voiced {
                self.start_recording()?.far_speech_ms = far_speech_ms;
            }
            return Ok(());
        };
        rec.push(frames, foreign)?;
        rec.far_speech_ms += far_speech_ms;
        let long_pause = self.vad_cfg.hangup_silence_ms / FRAME;
        if !voiced {
            rec.quiet_frames += 1;
        } else {
            rec.heard(long_pause);
        }

        if self.call.is_some() {
            return Ok(());
        }
        if self.previous.is_some() {
            if rec.held.len() >= CONTINUATION_MAX_SEGMENTS {
                // Nothing the borrower said is dropped for want of room. The conversation
                // goes on, and so does the chain of records. If they said nothing, there is
                // nothing here to miss.
                self.store_last_words(EndReason::Silence);
                self.reset_audio();
            }
            return Ok(());
        }
        rec.bound(PREROLL_MAX_SEGMENTS);
        if rec.quiet_frames >= long_pause {
            // Whoever spoke is not the start of the next call. Holding the microphone all
            // shift, as browser dialers do, must not mean encoding all shift.
            self.reset_audio();
        }
        Ok(())
    }

    /// Someone spoke: bring the encoders up and give them the last second.
    fn start_recording(&mut self) -> Result<&mut Recording, EncodeError> {
        let mut rec = Recording::new()?;
        if let Some(lead) = self.lead.take() {
            for (frames, foreign) in lead.frames() {
                rec.push(frames, foreign)?;
            }
        }
        Ok(self.recording.insert(rec))
    }

    fn reset_audio(&mut self) {
        self.lead = None;
        self.recording = None;
        // Positions in what is now gone. Whatever is kept next came after them.
        self.looked_at = 0;
        for mark in [&mut self.released, &mut self.fell_silent].into_iter().flatten() {
            *mark = Mark::default();
        }
    }

    fn apply(&mut self, transition: &Transition) {
        match transition {
            Transition::CallStarted { continuation } => self.start_call(*continuation),
            Transition::WrapStarted => {
                let keep = self.recording.as_ref().map(|r| [r.frames + TAIL_FRAMES; 2]);
                if let Some(call) = self.call.as_mut() {
                    call.keep = keep;
                }
            }
            Transition::Resumed => {
                if let Some(call) = self.call.as_mut() {
                    call.keep = None;
                }
            }
            Transition::CallEnded(reason) => self.end_call(*reason),
            // No call came of it. Discarded, not spooled: audio with no `call_id` is
            // unattributable, and recording an agent who is not on a call is the
            // surveillance complaint this product cannot afford.
            //
            // Unless it is the end of a conversation already on record. Those words belong to
            // that one, and in the next they would be put into another borrower's mouth.
            Transition::ArmDiscarded | Transition::ConversationOver => {
                self.store_last_words(EndReason::Hangup);
                self.previous = None;
                self.reset_audio();
            }
            Transition::Blocked(reason) => {
                match reason {
                    // The server has withdrawn this device's permission to hold it.
                    BlockReason::DeviceRevoked => {}
                    BlockReason::SignedOut => self.store_last_words(EndReason::SignedOut),
                    BlockReason::PinnedDeviceMissing => {
                        self.store_last_words(EndReason::DeviceLost)
                    }
                    BlockReason::OfflineGraceExpired => self.store_last_words(EndReason::Error),
                    BlockReason::Shutdown => self.store_last_words(EndReason::Shutdown),
                }
                self.previous = None;
                self.reset_audio();
            }
            Transition::Unblocked => {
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
        if self.call.as_ref().is_some_and(|c| c.keep.is_none()) {
            let hold = self.suppressor.hold_ms() / FRAME;
            let decided = self.recording.as_ref().map_or(0, |r| r.decided(hold));
            self.collect(decided);
        }
        self.save();
    }

    /// The wall clock at the last frame processed.
    fn unix_at_clock(&self) -> u64 {
        (self.now.unix_ms + self.clock_ms).saturating_sub(self.now.mono_ms)
    }

    /// A record ended on silence, and nothing the agent said has reopened it. If the borrower
    /// went on talking, that becomes a linked record of its own.
    fn store_last_words(&mut self, reason: EndReason) {
        if self.previous.is_none() {
            return;
        }
        let Some(rec) = self.recording.as_ref() else { return };
        let end = Mark { frames: rec.frames, seen: rec.frames, far_speech_ms: rec.far_speech_ms };
        // Neither the agent talking to the room after the hangup, nor what else they listen
        // to, is the call.
        let end = [self.released, self.fell_silent]
            .into_iter()
            .flatten()
            .fold(end, |a, b| if b.frames <= a.frames { b } else { a });
        if end.far_speech_ms < self.vad_cfg.speech_ms_to_confirm {
            return;
        }
        // Nor is the silence that followed.
        let spoken = rec.frames - rec.quiet_frames.min(rec.frames) + TAIL_FRAMES;
        self.start_call(true);
        if let Some(call) = self.call.as_mut() {
            call.keep = Some([end.frames.min(spoken), end.seen.min(spoken)]);
        }
        self.end_call(reason);
        self.save();
    }

    fn start_call(&mut self, continuation: bool) {
        let continues_call_id = self.previous.take().filter(|_| continuation);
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
            keep: None,
            lost: false,
        });
    }

    fn end_call(&mut self, reason: EndReason) {
        let Some(keep) = self.call.as_ref().map(|c| c.keep) else { return };
        let mut frames = 0;
        if let Some(rec) = self.recording.as_mut() {
            frames = rec.frames;
            rec.flush();
            if let Some([far, near]) = keep {
                rec.cut(far, near);
                frames = frames.min(far);
            }
        }
        self.collect(usize::MAX);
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
        // Not when the application had stopped playing: then that conversation is over.
        self.previous = self.detector.is_awaiting_near().then_some(call.call_id);
    }

    /// Move the first `max` finished seconds of the current call to the write queue.
    fn collect(&mut self, max: usize) {
        let Some(rec) = self.recording.as_mut() else { return };
        let held: Vec<[Segment; 2]> = rec.held.drain(..rec.held.len().min(max)).collect();
        if held.is_empty() {
            return;
        }
        let Some(call) = self.call.as_mut() else { return };
        if call.lost {
            return;
        }
        call.last_seq = held.last().map(|pair| pair[0].seq);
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
