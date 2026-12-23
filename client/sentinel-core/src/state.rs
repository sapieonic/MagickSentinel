//! Call detection state machine (spec section 6.4).
//!
//! The rules, in the order they matter:
//!
//! 1. **An application holding the microphone** is what makes a call possible. It is
//!    the one signal a standalone softphone and a browser dialer have in common, and
//!    nothing is captured without it.
//! 2. **Speech confirms it.** Far-channel speech is enough. Near-channel speech counts
//!    only while the application is also playing audio, which separates a call from
//!    dictation or a voice recorder.
//! 3. **Silence on the agent's microphone ends the record** after `hangup_silence_ms`.
//!    The machine stays armed, and when the agent speaks again the same conversation
//!    carries on in a new, linked record. Unless the application stopped playing
//!    meanwhile: that is what the end of a call looks like in a dialer that holds the
//!    microphone all shift, and the next record is then a different call.
//! 4. **The application releasing the microphone** for `wrap_ms` is a hangup, whatever
//!    the microphone hears: an agent talking to a colleague afterwards is not on a call.
//!
//! The machine is pure: it takes timestamped inputs and returns transitions, so the
//! whole of it is unit-testable with no audio hardware.

use crate::config::VadConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallState {
    Idle,
    Armed,
    InCall,
    Wrap,
    /// Unused by the detector, which goes straight on to `Idle` or `Armed`. Kept because
    /// it is part of the `CaptureState` enum in `contracts/openapi.yaml`.
    Finalize,
    /// Capture cannot run: no signed-in user, pinned device missing, offline past
    /// grace, or the device was revoked. Distinct from Idle so the widget and the
    /// heartbeat can say which.
    Blocked,
}

impl CallState {
    pub fn as_str(self) -> &'static str {
        match self {
            CallState::Idle => "IDLE",
            CallState::Armed => "ARMED",
            CallState::InCall => "IN_CALL",
            CallState::Wrap => "WRAP",
            CallState::Finalize => "FINALIZE",
            CallState::Blocked => "BLOCKED",
        }
    }
}

/// Why capture is blocked. Surfaced verbatim in the widget's error state so an agent
/// is told what to fix rather than that "something went wrong".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    SignedOut,
    PinnedDeviceMissing,
    OfflineGraceExpired,
    DeviceRevoked,
    Shutdown,
}

/// Raw speech needed inside one voiced run before the microphone counts as having
/// spoken. The VAD's hangover stretches a single 40 ms key click to half a second of
/// `voiced`, and one click every ten seconds would otherwise hold a call open for ever.
const SPEECH_RUN_MS: u64 = 120;

/// How long the application must have stopped playing, with the agent quiet too, for the
/// conversation to count as over. Linking two borrowers' calls is what this prevents:
/// the compliance rules read linked records as one conversation.
const PLAYBACK_GAP_MS: u64 = 3_000;

/// One channel's voice activity over the slice that just elapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChannelVoice {
    /// The VAD's verdict, hangover included.
    pub voiced: bool,
    /// Milliseconds of the slice that were speech, hangover excluded.
    pub speech_ms: u64,
}

impl ChannelVoice {
    pub fn silent() -> Self {
        ChannelVoice::default()
    }
    /// A slice that was speech throughout.
    pub fn speech(ms: u64) -> Self {
        ChannelVoice { voiced: true, speech_ms: ms }
    }
}

/// One observation fed to the machine.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectorInput {
    /// Whether a calling application holds the microphone, and whether it is also
    /// playing audio.
    Session { mic_active: bool, rendering: bool },
    /// Nobody can say whether the application still holds the microphone, and nobody could
    /// for too long to go on as if it did.
    Lost,
    /// Voice activity on both channels over one slice. One input for both: fed
    /// separately, the second arrives with no time elapsed and its silence never counts.
    Voice { far: ChannelVoice, near: ChannelVoice },
    /// Time passing with no other observation.
    Tick,
    /// Capture became impossible, or possible again.
    Block(BlockReason),
    Unblock,
    /// The signed-in user changed. Never split attribution within a record: the
    /// current call is closed and a new one opens.
    UserChanged { user_uid: String },
}

/// What the caller must do as a result of feeding an input.
#[derive(Debug, Clone, PartialEq)]
pub enum Transition {
    /// No state change.
    None,
    /// Entered `Armed`: open the streams and start the pre-roll.
    Armed,
    /// A call has begun. Mint a ULID, emit `call.start`, begin spooling. `continuation`
    /// is true when it carries on the record that last ended with `Silence`.
    CallStarted { continuation: bool },
    /// The application released the microphone. Hold what is captured from here on;
    /// do not spool it until `Resumed`.
    WrapStarted,
    /// The application took the microphone back. Spool what was held.
    Resumed,
    /// Emit `call.end` with this reason and flush. Check [`Detector::state`]: `Armed`
    /// means keep the streams open and start a new pre-roll, anything else means close
    /// them. After a `Hangup`, audio held since `WrapStarted` must be discarded.
    CallEnded(crate::protocol::EndReason),
    /// The application went away with no call: close the streams. The pre-roll is no part
    /// of one, unless the last record ended on silence and this is how that conversation
    /// ended.
    ArmDiscarded,
    /// The conversation that ended on silence is over, though the application still
    /// holds the microphone. The pre-roll belongs to it and not to whatever comes next.
    /// Keep the streams open: still `Armed`, and the next record continues nothing.
    ConversationOver,
    /// Capture stopped.
    Blocked(BlockReason),
    /// Capture is possible again.
    Unblocked,
}

/// Accumulates raw speech across one voiced run.
#[derive(Debug, Clone, Copy, Default)]
struct SpeechRun {
    ms: u64,
}

impl SpeechRun {
    fn observe(&mut self, v: ChannelVoice) {
        if v.voiced {
            self.ms += v.speech_ms;
        } else {
            self.ms = 0;
        }
    }
}

/// The state machine. All timings come from [`VadConfig`], so a tenant can tune them
/// without a client release.
#[derive(Debug, Clone)]
pub struct Detector {
    cfg: VadConfig,
    state: CallState,
    /// Clock reading at which the current state was entered.
    entered_at_ms: u64,
    now_ms: u64,
    mic_active: bool,
    rendering: bool,
    /// When the application last released the microphone.
    released_at_ms: u64,
    far: SpeechRun,
    near: SpeechRun,
    /// Last moment the microphone carried speech, or the call's start.
    near_spoke_at_ms: u64,
    /// The last record ended on silence and the application has held the microphone
    /// ever since, so whatever comes next is the same conversation. Only the agent
    /// speaking reopens it: if far-channel speech did, one long borrower monologue
    /// would be cut into a record every `hangup_silence_ms`.
    awaiting_near: bool,
    /// When the application stopped playing, while it has not resumed.
    playback_stopped_at_ms: Option<u64>,
    /// Playback stopped for [`PLAYBACK_GAP_MS`] since the agent last spoke.
    playback_gap: bool,
    block_reason: Option<BlockReason>,
    user_uid: Option<String>,
}

impl Detector {
    pub fn new(cfg: VadConfig) -> Self {
        Detector {
            cfg,
            state: CallState::Blocked,
            entered_at_ms: 0,
            now_ms: 0,
            mic_active: false,
            rendering: false,
            released_at_ms: 0,
            far: SpeechRun::default(),
            near: SpeechRun::default(),
            near_spoke_at_ms: 0,
            awaiting_near: false,
            playback_stopped_at_ms: None,
            playback_gap: false,
            block_reason: Some(BlockReason::SignedOut),
            user_uid: None,
        }
    }

    pub fn state(&self) -> CallState {
        self.state
    }

    pub fn block_reason(&self) -> Option<BlockReason> {
        self.block_reason
    }

    pub fn user_uid(&self) -> Option<&str> {
        self.user_uid.as_deref()
    }

    /// Whether the last record ended on silence and may still be continued: only by the
    /// agent speaking, and not once the conversation is over.
    pub fn is_awaiting_near(&self) -> bool {
        self.awaiting_near
    }

    pub fn time_in_state_ms(&self) -> u64 {
        self.now_ms.saturating_sub(self.entered_at_ms)
    }

    /// New timings from a policy refresh. Applies from the next input.
    pub fn set_config(&mut self, cfg: VadConfig) {
        self.cfg = cfg;
    }

    /// Advance the clock and feed one observation. `now_ms` must be monotonic.
    pub fn feed(&mut self, now_ms: u64, input: DetectorInput) -> Transition {
        debug_assert!(now_ms >= self.now_ms, "detector clock must be monotonic");
        self.now_ms = self.now_ms.max(now_ms);

        let mut resumed_after_gap = false;
        match input {
            DetectorInput::Block(reason) => return self.enter_blocked(reason),
            DetectorInput::Unblock => {
                if self.state == CallState::Blocked {
                    self.block_reason = None;
                    self.awaiting_near = false;
                    return self.goto(CallState::Idle, Transition::Unblocked);
                }
                return Transition::None;
            }
            DetectorInput::UserChanged { user_uid } => {
                let changed = self.user_uid.as_deref() != Some(user_uid.as_str());
                self.user_uid = Some(user_uid);
                if changed {
                    // The next record belongs to someone else; it continues nothing.
                    self.awaiting_near = false;
                    if matches!(self.state, CallState::InCall | CallState::Wrap) {
                        return self.end_call(crate::protocol::EndReason::SignedOut);
                    }
                }
                return Transition::None;
            }
            DetectorInput::Session { mic_active, rendering } => {
                if self.mic_active && !mic_active {
                    self.released_at_ms = self.now_ms;
                }
                if self.rendering && !rendering {
                    self.playback_stopped_at_ms = Some(self.now_ms);
                } else if rendering {
                    self.playback_gap |= self.playback_has_gap();
                    self.playback_stopped_at_ms = None;
                    resumed_after_gap = self.playback_gap;
                }
                self.mic_active = mic_active;
                self.rendering = rendering;
            }
            DetectorInput::Lost => {
                self.mic_active = false;
                self.rendering = false;
                self.awaiting_near = false;
                self.playback_stopped_at_ms = None;
                return match self.state {
                    CallState::InCall | CallState::Wrap => {
                        self.end_call(crate::protocol::EndReason::Error)
                    }
                    CallState::Armed => self.goto(CallState::Idle, Transition::ArmDiscarded),
                    _ => Transition::None,
                };
            }
            DetectorInput::Voice { far, near } => {
                self.far.observe(far);
                self.near.observe(near);
                if near.speech_ms > 0 && self.near.ms >= SPEECH_RUN_MS {
                    self.near_spoke_at_ms = self.now_ms;
                    if self.state == CallState::InCall {
                        self.playback_gap = false;
                    }
                }
            }
            DetectorInput::Tick => {}
        }

        // Playing again after a stop in which the agent said nothing either: the next
        // call, dialled before `hangup_silence_ms` was up. One record for both would file
        // the first borrower's words under the second.
        if resumed_after_gap && self.mic_active && self.state == CallState::InCall {
            return self.end_call(crate::protocol::EndReason::Hangup);
        }
        self.evaluate()
    }

    fn evaluate(&mut self) -> Transition {
        match self.state {
            CallState::Blocked => Transition::None,

            // Not debounced: arming only opens streams, and every millisecond of delay
            // here is missing from the front of the call.
            CallState::Idle | CallState::Finalize => {
                if self.mic_active {
                    self.arm();
                    self.goto(CallState::Armed, Transition::Armed)
                } else {
                    Transition::None
                }
            }

            CallState::Armed => {
                if !self.mic_active {
                    if self.now_ms.saturating_sub(self.released_at_ms) >= self.cfg.debounce_ms {
                        self.awaiting_near = false;
                        return self.goto(CallState::Idle, Transition::ArmDiscarded);
                    }
                    return Transition::None;
                }
                if self.awaiting_near && self.playback_has_gap() {
                    self.awaiting_near = false;
                    self.playback_gap = false;
                    self.arm();
                    return Transition::ConversationOver;
                }
                let near = self.near.ms >= self.cfg.speech_ms_to_confirm;
                let far = self.far.ms >= self.cfg.speech_ms_to_confirm;
                let confirmed =
                    if self.awaiting_near { near } else { far || (near && self.rendering) };
                if !confirmed {
                    return Transition::None;
                }
                let continuation = std::mem::take(&mut self.awaiting_near);
                self.near_spoke_at_ms = self.now_ms;
                self.playback_gap = false;
                self.goto(CallState::InCall, Transition::CallStarted { continuation })
            }

            CallState::InCall => {
                if self.near_silence_ms() >= self.cfg.hangup_silence_ms {
                    self.end_call(crate::protocol::EndReason::Silence)
                } else if !self.mic_active {
                    self.goto(CallState::Wrap, Transition::WrapStarted)
                } else {
                    Transition::None
                }
            }

            CallState::Wrap => {
                if self.mic_active {
                    // A hold or a device switch. One call, not two records.
                    self.goto(CallState::InCall, Transition::Resumed)
                } else if self.time_in_state_ms() >= self.cfg.wrap_ms {
                    self.end_call(crate::protocol::EndReason::Hangup)
                } else {
                    Transition::None
                }
            }
        }
    }

    /// Milliseconds since the agent's microphone last carried speech.
    pub fn near_silence_ms(&self) -> u64 {
        self.now_ms.saturating_sub(self.near_spoke_at_ms)
    }

    /// Neither the application nor the agent has made a sound for long enough. The
    /// agent's part matters because someone who goes on talking may still be on the call.
    fn playback_has_gap(&self) -> bool {
        self.playback_gap
            || self.playback_stopped_at_ms.is_some_and(|t| {
                self.now_ms.saturating_sub(t.max(self.near_spoke_at_ms)) >= PLAYBACK_GAP_MS
            })
    }

    fn arm(&mut self) {
        self.far = SpeechRun::default();
        self.near = SpeechRun::default();
    }

    /// Close the record. Straight back to `Armed` if the application still holds the
    /// microphone, so nothing said in between is lost.
    fn end_call(&mut self, reason: crate::protocol::EndReason) -> Transition {
        self.arm();
        self.awaiting_near = self.mic_active
            && reason == crate::protocol::EndReason::Silence
            && !self.playback_has_gap();
        let next = if self.mic_active { CallState::Armed } else { CallState::Idle };
        self.goto(next, Transition::CallEnded(reason))
    }

    fn enter_blocked(&mut self, reason: BlockReason) -> Transition {
        let was_in_call = matches!(self.state, CallState::InCall | CallState::Wrap);
        self.block_reason = Some(reason);
        self.awaiting_near = false;
        self.state = CallState::Blocked;
        self.entered_at_ms = self.now_ms;
        if was_in_call {
            // The audio already captured is still attributable and still uploads;
            // the call is simply cut short with an honest reason.
            Transition::CallEnded(match reason {
                BlockReason::SignedOut => crate::protocol::EndReason::SignedOut,
                BlockReason::PinnedDeviceMissing => crate::protocol::EndReason::DeviceLost,
                BlockReason::OfflineGraceExpired => crate::protocol::EndReason::Error,
                BlockReason::DeviceRevoked => crate::protocol::EndReason::Revoked,
                BlockReason::Shutdown => crate::protocol::EndReason::Shutdown,
            })
        } else {
            Transition::Blocked(reason)
        }
    }

    fn goto(&mut self, next: CallState, t: Transition) -> Transition {
        self.state = next;
        self.entered_at_ms = self.now_ms;
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::EndReason;

    const SLICE: u64 = 20;

    struct Rig {
        d: Detector,
        t: u64,
    }

    impl Rig {
        fn new() -> Self {
            let mut d = Detector::new(VadConfig::default());
            d.feed(0, DetectorInput::UserChanged { user_uid: "agent-a".into() });
            assert_eq!(d.feed(0, DetectorInput::Unblock), Transition::Unblocked);
            Rig { d, t: 0 }
        }
        fn session(&mut self, mic_active: bool, rendering: bool) -> Transition {
            self.d.feed(self.t, DetectorInput::Session { mic_active, rendering })
        }
        /// Feed `ms` of audio, returning each transition with the time it happened.
        fn voice(&mut self, ms: u64, far: bool, near: bool) -> Vec<(u64, Transition)> {
            let v = |on| if on { ChannelVoice::speech(SLICE) } else { ChannelVoice::silent() };
            let mut out = Vec::new();
            for _ in 0..ms / SLICE {
                self.t += SLICE;
                let tr = self.d.feed(self.t, DetectorInput::Voice { far: v(far), near: v(near) });
                if tr != Transition::None {
                    out.push((self.t, tr));
                }
            }
            out
        }
        fn in_call(&mut self) {
            assert_eq!(self.session(true, true), Transition::Armed);
            let trs = self.voice(400, true, true);
            assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
        }
    }

    fn kinds(trs: &[(u64, Transition)]) -> Vec<Transition> {
        trs.iter().map(|(_, t)| t.clone()).collect()
    }

    #[test]
    fn a_call_arms_at_once_confirms_on_speech_and_ends_on_hangup() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(30_000, true, true);
        r.session(false, false);
        assert_eq!(r.d.state(), CallState::Wrap);
        let trs = r.voice(4_000, false, false);
        assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Hangup)]);
        assert_eq!(r.d.state(), CallState::Idle);
    }

    #[test]
    fn ten_seconds_of_microphone_silence_ends_the_record_and_not_before() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(5_000, true, true);
        let quiet_from = r.t;
        assert!(r.voice(9_900, false, false).is_empty(), "9.9 s is not more than 10 s");
        let trs = r.voice(200, false, false);
        assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Silence)]);
        assert_eq!(trs[0].0 - quiet_from, 10_000);
    }

    #[test]
    fn losing_sight_of_the_application_is_an_error_and_not_a_hangup() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(5_000, true, true);
        assert_eq!(r.d.feed(r.t, DetectorInput::Lost), Transition::CallEnded(EndReason::Error));
        assert_eq!(r.d.state(), CallState::Idle);
        assert_eq!(r.d.feed(r.t, DetectorInput::Lost), Transition::None);
        assert!(r.voice(5_000, true, true).is_empty(), "nothing starts without an application");
        r.in_call();
        r.voice(10_100, true, false);
        assert!(r.d.is_awaiting_near());
        assert_eq!(r.d.feed(r.t, DetectorInput::Lost), Transition::ArmDiscarded);
        assert_eq!(r.session(true, true), Transition::Armed);
        assert_eq!(kinds(&r.voice(400, true, false)), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn it_is_the_microphone_that_counts_not_the_far_side() {
        // The borrower talks throughout; the agent's microphone is silent.
        let mut r = Rig::new();
        r.in_call();
        let trs = r.voice(10_100, true, false);
        assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Silence)]);
    }

    #[test]
    fn a_pause_shorter_than_the_limit_keeps_one_record() {
        let mut r = Rig::new();
        r.in_call();
        for _ in 0..5 {
            assert!(r.voice(9_000, true, false).is_empty());
            assert!(r.voice(500, false, true).is_empty());
        }
        assert_eq!(r.d.state(), CallState::InCall);
    }

    #[test]
    fn after_silence_the_agent_speaking_continues_the_conversation_in_a_linked_record() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(10_100, true, false);
        assert_eq!(r.d.state(), CallState::Armed, "the streams stay open");
        // A long monologue does not fragment into a record every ten seconds.
        assert!(r.voice(60_000, true, false).is_empty());
        let trs = r.voice(400, true, true);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: true }]);
    }

    #[test]
    fn a_new_call_after_the_microphone_was_released_continues_nothing() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(10_100, false, false);
        r.session(false, false);
        assert_eq!(kinds(&r.voice(2_100, false, false)), [Transition::ArmDiscarded]);
        assert_eq!(r.session(true, true), Transition::Armed);
        let trs = r.voice(400, true, false);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn a_browser_dialer_holding_the_microphone_all_shift_still_captures_every_call() {
        // The regression this replaces: arming used to time out after 20 s and stay
        // off until the audio session cycled, which a browser dialer's never does.
        let mut r = Rig::new();
        assert_eq!(r.session(true, true), Transition::Armed);
        for _ in 0..3 {
            assert!(r.voice(600_000, false, false).is_empty());
            let trs = r.voice(5_000, true, true);
            assert!(matches!(kinds(&trs)[..], [Transition::CallStarted { .. }]), "{trs:?}");
            let trs = r.voice(10_100, false, false);
            assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Silence)]);
        }
    }

    #[test]
    fn dictation_is_not_a_call() {
        // The microphone is held and the agent is talking, but nothing is played back.
        let mut r = Rig::new();
        assert_eq!(r.session(true, false), Transition::Armed);
        assert!(r.voice(60_000, false, true).is_empty());
        // The moment the application starts playing audio, it is one.
        assert_eq!(r.session(true, true), Transition::CallStarted { continuation: false });
    }

    #[test]
    fn a_hold_that_releases_the_microphone_stays_one_call() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(3_000, true, true);
        r.session(false, false);
        assert!(r.voice(2_500, false, false).is_empty());
        assert_eq!(r.session(true, true), Transition::Resumed);
        assert_eq!(r.d.state(), CallState::InCall);
        assert!(r.voice(5_000, true, true).is_empty());
    }

    #[test]
    fn talking_to_a_colleague_after_the_hangup_does_not_hold_the_call_open() {
        let mut r = Rig::new();
        r.in_call();
        r.session(false, false);
        let trs = r.voice(4_000, false, true);
        assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Hangup)]);
        assert!(r.voice(60_000, false, true).is_empty(), "nothing is captured off a call");
    }

    #[test]
    fn key_clicks_neither_start_a_call_nor_keep_one_open() {
        let click = ChannelVoice { voiced: true, speech_ms: 20 };
        let tail = ChannelVoice { voiced: true, speech_ms: 0 };
        // A 40 ms click every second, stretched to 500 ms by the VAD's hangover.
        let run = |r: &mut Rig, seconds: u64| {
            let mut out = Vec::new();
            for i in 0..seconds * 50 {
                r.t += SLICE;
                let near = match i % 50 {
                    0 | 1 => click,
                    2..=24 => tail,
                    _ => ChannelVoice::silent(),
                };
                let tr = r.d.feed(
                    r.t,
                    DetectorInput::Voice { far: ChannelVoice::silent(), near },
                );
                if tr != Transition::None {
                    out.push(tr);
                }
            }
            out
        };
        let mut r = Rig::new();
        r.session(true, true);
        assert!(run(&mut r, 60).is_empty(), "typing must not open a call");
        r.voice(400, true, true);
        assert_eq!(run(&mut r, 11), [Transition::CallEnded(EndReason::Silence)]);
    }

    #[test]
    fn a_session_flap_while_armed_does_not_close_the_streams() {
        let mut r = Rig::new();
        r.session(true, true);
        for _ in 0..10 {
            r.session(false, false);
            assert!(r.voice(500, false, false).is_empty());
            r.session(true, true);
            assert_eq!(r.d.state(), CallState::Armed);
        }
    }

    #[test]
    fn a_user_change_mid_call_closes_the_record_and_the_next_one_continues_nothing() {
        let mut r = Rig::new();
        r.in_call();
        let tr = r.d.feed(r.t, DetectorInput::UserChanged { user_uid: "agent-b".into() });
        assert_eq!(tr, Transition::CallEnded(EndReason::SignedOut));
        assert_eq!(r.d.user_uid(), Some("agent-b"));
        let trs = r.voice(400, true, true);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn a_block_ends_the_call_with_its_reason_and_nothing_restarts_until_unblocked() {
        for (block, end) in [
            (BlockReason::DeviceRevoked, EndReason::Revoked),
            (BlockReason::PinnedDeviceMissing, EndReason::DeviceLost),
            (BlockReason::SignedOut, EndReason::SignedOut),
            (BlockReason::OfflineGraceExpired, EndReason::Error),
            (BlockReason::Shutdown, EndReason::Shutdown),
        ] {
            let mut r = Rig::new();
            r.in_call();
            assert_eq!(r.d.feed(r.t, DetectorInput::Block(block)), Transition::CallEnded(end));
            assert_eq!(r.d.block_reason(), Some(block));
            assert!(r.voice(30_000, true, true).is_empty());
            assert_eq!(r.d.feed(r.t, DetectorInput::Unblock), Transition::Unblocked);
            // The application still holds the microphone: re-arm without waiting.
            assert_eq!(kinds(&r.voice(20, false, false)), [Transition::Armed]);
        }
    }

    #[test]
    fn no_signed_in_user_means_no_capture() {
        let mut d = Detector::new(VadConfig::default());
        assert_eq!(d.block_reason(), Some(BlockReason::SignedOut));
        let input = DetectorInput::Session { mic_active: true, rendering: true };
        assert_eq!(d.feed(0, input), Transition::None);
        assert_eq!(d.state(), CallState::Blocked);
    }

    #[test]
    fn a_dialer_that_holds_the_microphone_all_shift_does_not_link_separate_calls() {
        let mut r = Rig::new();
        r.in_call();
        // The borrower hangs up; the page keeps the microphone but stops playing.
        r.session(true, false);
        let trs = r.voice(11_000, false, false);
        assert_eq!(kinds(&trs), [Transition::CallEnded(EndReason::Silence)]);
        // Next call: ringback, then the borrower. Far speech may open it again.
        r.session(true, true);
        let trs = r.voice(400, true, false);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn a_call_that_ends_after_the_silence_does_not_continue_either() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(10_000, true, false);
        assert_eq!(r.d.state(), CallState::Armed);
        // The borrower's long answer goes on, then the call ends.
        assert_eq!(r.voice(5_000, true, false), []);
        r.session(true, false);
        assert_eq!(kinds(&r.voice(4_000, false, false)), [Transition::ConversationOver]);
        assert_eq!(r.d.state(), CallState::Armed);
        r.session(true, true);
        let trs = r.voice(400, false, true);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn the_next_call_within_the_silence_limit_is_still_a_record_of_its_own() {
        let mut r = Rig::new();
        r.in_call();
        r.session(true, false);
        assert_eq!(r.voice(8_000, false, false), []);
        assert_eq!(r.session(true, true), Transition::CallEnded(EndReason::Hangup));
        let trs = r.voice(400, true, false);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: false }]);
    }

    #[test]
    fn a_softphone_that_stops_playing_while_the_agent_talks_keeps_one_record() {
        let mut r = Rig::new();
        r.in_call();
        r.session(true, false);
        r.voice(8_000, false, true);
        r.voice(1_000, false, false);
        assert_eq!(r.session(true, true), Transition::None);
        assert_eq!(r.d.state(), CallState::InCall);
    }

    #[test]
    fn a_short_playback_dropout_is_still_the_same_conversation() {
        let mut r = Rig::new();
        r.in_call();
        r.voice(10_000, true, false);
        r.session(true, false);
        r.voice(1_000, false, false);
        r.session(true, true);
        let trs = r.voice(400, false, true);
        assert_eq!(kinds(&trs), [Transition::CallStarted { continuation: true }]);
    }
}
