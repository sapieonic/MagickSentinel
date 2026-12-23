//! Foreign-audio suppression (spec section 3, tier B mitigations).
//!
//! Endpoint loopback captures **everything** rendered to the pinned device — Spotify,
//! Teams, notification sounds. Device pinning limits that to the agent's headset;
//! this module handles the rest.
//!
//! The rule: if loopback energy exceeds the VAD threshold while the calling application is
//! not playing anything, the audio is not call audio. Holding the microphone is not
//! enough: a browser dialer does that all shift, and what is heard between two calls is
//! then the agent's music. Those segments are marked `foreign` in the frame header. The
//! server stores them, so we can show a reviewer exactly what was discarded and prove we
//! did not transcribe it, but never sends them to ASR. Foreign speech is also not the
//! other party talking: it neither confirms a call nor counts as a borrower's last words.
//!
//! The agent and the probe both give this module the whole [`CallSignal`], so that which
//! part of it counts is decided here and nowhere else.
//!
//! Details that matter in practice:
//!
//! * **Session state leads and lags the audio.** A session is seen to start up to two
//!   polls after its first samples, and to stop up to one after its last, so a hard edge
//!   would mark the head and tail of every call foreign. What was marked just before the
//!   application was seen to play is taken back ([`Reclaimed`]), and what follows just
//!   after it stopped is kept.
//! * **When in doubt, mark foreign.** An unrelated program that began to play after the
//!   microphone was taken might be playing the call for the dialer, or be Spotify. It is
//!   marked. Marked audio is still there and is reported; a wrongly kept segment means we
//!   transcribed an agent's music, which is the exact accusation the mitigation exists to
//!   answer.
//! * **Not being able to ask is no doubt.** While Windows cannot say what is playing, the
//!   last answer stands (see [`crate::callwatch`]).
//!
//! What this cannot do is take two sounds apart. While the application plays, everything
//! on that device is kept, and an application that plays silence is playing.

use crate::call::CallSignal;
use sentinel_core::events::{ClientEvent, EventKind};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
pub struct SuppressorParams {
    /// How long after the application stopped playing audio is still treated as call audio.
    pub trailing_grace_ms: u64,
    /// How long before the application was seen to play audio is retroactively treated as
    /// call audio. The caller holds what is marked for this long before it is final.
    pub leading_grace_ms: u64,
    /// Suppressed milliseconds that must accumulate before an event is emitted, so a
    /// single notification chirp does not produce a heartbeat entry.
    pub report_after_ms: u64,
}

impl Default for SuppressorParams {
    fn default() -> Self {
        SuppressorParams {
            trailing_grace_ms: 1_500,
            leading_grace_ms: 1_000,
            report_after_ms: 2_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Call audio. Encode and upload normally.
    Keep,
    /// Not call audio. Encode, mark `foreign`, upload, never transcribe.
    MarkForeign,
}

/// The application has just been seen to play, and what was marked foreign a moment ago was
/// its first sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reclaimed {
    /// Marks this recent are void.
    pub within_ms: u64,
    /// How much audio had been marked in that time.
    pub marked_ms: u64,
}

/// Decides per segment whether tier B loopback audio belongs to the call.
///
/// Tier A never needs this: process loopback only ever hands us the softphone's own
/// audio, so [`ForeignAudioSuppressor::for_tier_a`] returns a suppressor that keeps
/// everything.
#[derive(Debug, Clone)]
pub struct ForeignAudioSuppressor {
    params: SuppressorParams,
    enabled: bool,
    playing: bool,
    /// When the application stopped playing. It has not played at zero.
    stopped_at_ms: u64,
    /// What was marked, and when, while the marks may still be taken back.
    recent: VecDeque<(u64, u64)>,
    suppressed_ms: u64,
    unreported_ms: u64,
}

impl ForeignAudioSuppressor {
    pub fn new(params: SuppressorParams) -> Self {
        ForeignAudioSuppressor {
            params,
            enabled: true,
            playing: false,
            stopped_at_ms: 0,
            recent: VecDeque::new(),
            suppressed_ms: 0,
            unreported_ms: 0,
        }
    }

    /// Tier A: process loopback is already scoped to the softphone, so nothing is
    /// foreign by construction.
    pub fn for_tier_a() -> Self {
        let mut s = ForeignAudioSuppressor::new(SuppressorParams::default());
        s.enabled = false;
        s
    }

    /// Whether the far channel is endpoint loopback, tier B, after all, or no longer.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// What the call monitor sees. Whether the application holds the microphone is not
    /// looked at, nor whether some other program plays.
    #[must_use = "marks already made may have to be taken back"]
    pub fn observe(&mut self, now_ms: u64, signal: &CallSignal) -> Option<Reclaimed> {
        self.set_playing(now_ms, signal.plays_itself)
    }

    fn set_playing(&mut self, now_ms: u64, playing: bool) -> Option<Reclaimed> {
        if playing == std::mem::replace(&mut self.playing, playing) {
            return None;
        }
        if !playing {
            self.stopped_at_ms = now_ms;
            return None;
        }
        self.settle(now_ms);
        let marked_ms = self.recent.drain(..).map(|(_, ms)| ms).sum();
        let within_ms = self.hold_ms();
        (marked_ms > 0).then_some(Reclaimed { within_ms, marked_ms })
    }

    /// Count what can no longer be taken back.
    fn settle(&mut self, now_ms: u64) {
        let grace = self.params.leading_grace_ms;
        while let Some((_, ms)) = self.recent.front().filter(|(at, _)| at + grace <= now_ms) {
            self.suppressed_ms += ms;
            self.unreported_ms += ms;
            self.recent.pop_front();
        }
    }

    /// Total milliseconds suppressed since construction. Reported per device so the
    /// portal can show a customer how much non-call audio the pinning is catching.
    pub fn suppressed_ms(&self) -> u64 {
        self.suppressed_ms + self.recent.iter().map(|(_, ms)| ms).sum::<u64>()
    }

    /// Judge one segment, which ends at `now_ms`.
    ///
    /// `voiced` is the VAD's verdict on the loopback channel for this segment;
    /// `duration_ms` is its length.
    pub fn judge(&mut self, now_ms: u64, voiced: bool, duration_ms: u64) -> Decision {
        if !self.enabled || self.playing {
            return Decision::Keep;
        }
        if self.stopped_at_ms > 0
            && now_ms.saturating_sub(self.stopped_at_ms) < self.params.trailing_grace_ms
        {
            return Decision::Keep;
        }
        if !voiced {
            // Silence while the softphone is idle is neither call audio nor a privacy
            // problem. Marking it foreign would drown the useful signal in noise.
            return Decision::Keep;
        }
        self.settle(now_ms);
        self.recent.push_back((now_ms, duration_ms));
        Decision::MarkForeign
    }

    /// How long a mark may still be taken back by [`observe`](Self::observe).
    pub fn hold_ms(&self) -> u64 {
        if self.enabled { self.params.leading_grace_ms } else { 0 }
    }

    /// Drain an event if enough audio has been suppressed to be worth reporting.
    pub fn take_event(&mut self, now_ms: u64) -> Option<ClientEvent> {
        self.settle(now_ms);
        if self.unreported_ms < self.params.report_after_ms {
            return None;
        }
        let ms = std::mem::take(&mut self.unreported_ms);
        Some(
            ClientEvent::new(EventKind::ForeignAudioSuppressed, now_ms)
                .with_count(ms)
                .with_detail("loopback energy while the calling application was not playing".into()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::CallApp;

    const SEG: u64 = 1_000;

    fn suppressor() -> ForeignAudioSuppressor {
        ForeignAudioSuppressor::new(SuppressorParams::default())
    }

    #[test]
    fn music_while_the_softphone_is_idle_is_marked_foreign() {
        let mut s = suppressor();
        s.set_playing(0, false);
        // Past the trailing grace, loud audio with no call is Spotify.
        assert_eq!(s.judge(5_000, true, SEG), Decision::MarkForeign);
        assert_eq!(s.suppressed_ms(), SEG);
    }

    #[test]
    fn call_audio_is_kept() {
        let mut s = suppressor();
        s.set_playing(1_000, true);
        assert_eq!(s.judge(2_000, true, SEG), Decision::Keep);
        assert_eq!(s.judge(60_000, true, SEG), Decision::Keep);
        assert_eq!(s.suppressed_ms(), 0);
    }

    #[test]
    fn the_tail_of_a_call_is_not_marked_foreign() {
        // OnStateChanged lags the last samples. Without the trailing grace the final
        // second of every call would be discarded, which loses exactly the part of
        // the conversation where the promise to pay is confirmed.
        let mut s = suppressor();
        s.set_playing(0, true);
        s.set_playing(10_000, false);
        assert_eq!(s.judge(10_500, true, SEG), Decision::Keep);
        assert_eq!(s.judge(11_400, true, SEG), Decision::Keep);
        assert_eq!(s.judge(12_000, true, SEG), Decision::MarkForeign);
    }

    #[test]
    fn silence_while_idle_is_kept_not_flagged() {
        let mut s = suppressor();
        s.set_playing(0, false);
        assert_eq!(s.judge(30_000, false, SEG), Decision::Keep);
        assert_eq!(s.suppressed_ms(), 0);
    }

    #[test]
    fn tier_a_suppresses_nothing() {
        let mut s = ForeignAudioSuppressor::for_tier_a();
        s.set_playing(0, false);
        assert_eq!(s.judge(60_000, true, SEG), Decision::Keep);
        assert_eq!(s.hold_ms(), 0);
        assert!(s.take_event(60_000).is_none());
    }

    #[test]
    fn a_short_chirp_does_not_produce_an_event_but_a_playlist_does() {
        let mut s = suppressor();
        s.set_playing(0, false);
        s.judge(5_000, true, 1_000);
        assert!(s.take_event(5_000).is_none(), "one second is not worth reporting");

        for i in 0..10 {
            s.judge(6_000 + i * SEG, true, SEG);
        }
        let ev = s.take_event(20_000).expect("sustained foreign audio must be reported");
        assert_eq!(ev.kind, EventKind::ForeignAudioSuppressed);
        assert!(ev.count.unwrap() >= 10_000);
        assert!(s.take_event(20_000).is_none(), "the counter resets after reporting");
    }

    #[test]
    fn resuming_a_call_stops_suppression_immediately() {
        let mut s = suppressor();
        s.set_playing(0, false);
        assert_eq!(s.judge(10_000, true, SEG), Decision::MarkForeign);
        assert_eq!(s.set_playing(11_500, true), None, "too long ago to be its first sound");
        assert_eq!(s.judge(12_000, true, SEG), Decision::Keep);
    }

    #[test]
    fn repeated_state_reports_do_not_reset_the_grace_window() {
        let mut s = suppressor();
        s.set_playing(0, true);
        s.set_playing(10_000, false);
        // The session enumerator polls; the same Inactive is observed repeatedly.
        for t in [10_100, 10_500, 11_000, 11_800] {
            s.set_playing(t, false);
        }
        assert_eq!(
            s.judge(12_000, true, SEG),
            Decision::MarkForeign,
            "grace must run from the edge, not from the last observation"
        );
    }

    #[test]
    fn holding_the_microphone_is_not_playing() {
        let mut s = suppressor();
        let app = CallApp {
            pid: 1,
            process_name: "chrome.exe".into(),
            mic_endpoint: "mic".into(),
            render_endpoint: None,
        };
        // A dialer between calls, and somebody else's sound taken for its far channel.
        let mut signal = CallSignal { app: Some(app), rendering: true, plays_itself: false };
        assert_eq!(s.observe(0, &signal), None);
        assert_eq!(s.judge(5_000, true, SEG), Decision::MarkForeign);
        signal.plays_itself = true;
        assert!(s.observe(5_200, &signal).is_some());
        assert_eq!(s.judge(6_000, true, SEG), Decision::Keep);
    }

    #[test]
    fn the_first_sound_of_a_session_seen_late_is_taken_back_and_not_counted() {
        let mut s = suppressor();
        for t in (20..=3_000).step_by(20) {
            assert_eq!(s.judge(t, true, 20), Decision::MarkForeign);
        }
        let back = s.set_playing(3_000, true).expect("some of it was the call");
        assert_eq!(back, Reclaimed { within_ms: 1_000, marked_ms: 1_000 });
        assert_eq!(s.suppressed_ms(), 2_000);
        assert_eq!(s.take_event(3_000).unwrap().count, Some(2_000));
        s.set_playing(4_000, false);
        assert_eq!(s.set_playing(4_100, true), None, "nothing was marked");
    }
}
