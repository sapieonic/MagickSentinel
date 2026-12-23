//! The capture thread's loop on a simulated clock: whole shifts, in the time it takes to
//! encode them.

mod common;

use common::{app, calls_of as calls, world, Call, FakeFactory, Shared, Time, EPOCH, MIC, SPEAKER};
use sentinel_agent::audio::{denied_message, CaptureLoop, CapturePolicy, Command, Wait};
use sentinel_agent::clock::Now;
use sentinel_agent::pipeline::{lock, SharedSpool};
use sentinel_capture::consent::Denied;
use sentinel_capture::device::Direction;
use sentinel_core::config::{PinnedDevice, Policy, SpoolLimits};
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::{CaptureTier, Channel, EndReason};
use sentinel_core::spool::Spool;
use sentinel_core::state::{BlockReason, CallState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

struct Pc {
    world: Shared,
    clock: Arc<AtomicU64>,
    audio: CaptureLoop,
    spool: SharedSpool,
    events: Vec<ClientEvent>,
}

impl Pc {
    fn new() -> Pc {
        Pc::with(Policy::default())
    }

    fn with(policy: Policy) -> Pc {
        let world = world();
        let clock = Arc::new(AtomicU64::new(1_000));
        let spool = Arc::new(Mutex::new(Spool::open_in_memory(SpoolLimits::default()).unwrap()));
        let factory =
            FakeFactory { world: world.clone(), time: Time::Simulated(clock.clone()) };
        let audio = CaptureLoop::new(
            Box::new(factory),
            spool.clone(),
            "device-1".into(),
            CaptureTier::A,
            CapturePolicy::from(&policy),
        );
        let mut pc = Pc { world, clock, audio, spool, events: Vec::new() };
        pc.command(Command::Allow { user_uid: "uid-a".into() });
        pc
    }

    fn t(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn now(&self) -> Now {
        Now { mono_ms: self.t(), unix_ms: EPOCH + self.t() }
    }

    fn command(&mut self, cmd: Command) {
        self.audio.handle(cmd, self.now());
    }

    fn block(&mut self, reason: BlockReason) {
        self.command(Command::Block { reason, done: std::sync::mpsc::channel().0 });
    }

    fn world(&self) -> MutexGuard<'_, common::World> {
        self.world.lock().unwrap()
    }

    /// Let `ms` pass, waking the loop when it asked to be.
    fn run(&mut self, ms: u64) {
        let until = self.t() + ms;
        while self.t() < until {
            let wait = match self.audio.step(self.now()) {
                Wait::Audio => 60,
                Wait::Idle(d) => d.as_millis() as u64,
            };
            self.clock.store((self.t() + wait.max(1)).min(until), Ordering::SeqCst);
            self.events.extend(self.audio.take_events());
        }
        self.audio.step(self.now());
        self.events.extend(self.audio.take_events());
    }

    /// An application takes the microphone, and plays.
    fn pick_up(&mut self, name: &str) {
        let mut w = self.world();
        w.app = Some(app(name, 100));
        w.rendering = true;
    }

    fn hang_up(&mut self) {
        self.world().app = None;
    }

    /// From now on, for `ms`.
    fn both_speak(&mut self, ms: u64) {
        self.near_speaks(ms);
        self.far_speaks(ms);
    }
    fn near_speaks(&mut self, ms: u64) {
        let t = self.t();
        self.world().near.push((t, t + ms));
    }
    fn far_speaks(&mut self, ms: u64) {
        let t = self.t();
        self.world().far.push((t, t + ms));
    }

    fn state(&self) -> CallState {
        self.audio.status().state
    }
    fn count(&self, kind: EventKind) -> usize {
        self.events.iter().filter(|e| e.kind == kind).count()
    }
    fn only_call(&self) -> Call {
        let mut calls = calls(&self.spool);
        assert_eq!(calls.len(), 1, "one call");
        calls.remove(0)
    }
}

#[track_caller]
fn near_to(got: Option<u64>, want: u64, within: u64) {
    let got = got.expect("speech");
    assert!(got.abs_diff(want) <= within, "{} ms out", got as i64 - want as i64);
}

#[test]
fn an_idle_machine_opens_nothing_for_a_whole_shift() {
    let mut pc = Pc::new();
    pc.run(9 * 3_600_000);
    let w = pc.world();
    assert_eq!((w.sources, w.attempts), (0, 0), "no stream, and not even a source to open one");
    assert!(w.polls <= 9 * 3_600 * 4, "{} polls", w.polls);
}

#[test]
fn nobody_signed_in_means_nobody_even_looks() {
    let mut pc = Pc::new();
    pc.block(BlockReason::SignedOut);
    pc.pick_up("zoiper.exe");
    pc.both_speak(20_000);
    pc.run(20_000);
    assert_eq!(pc.world().polls, 0);
    assert_eq!(pc.world().attempts, 0);
    assert!(calls(&pc.spool).is_empty());
}

#[test]
fn a_call_is_recorded_from_just_before_the_first_word() {
    let mut pc = Pc::new();
    pc.run(5_000);
    pc.pick_up("zoiper.exe");
    // Ringing. Longer than anything the pre-roll should keep.
    pc.run(20_000);
    let spoke = EPOCH + pc.t();
    pc.far_speaks(3_000);
    pc.run(1_500);
    pc.near_speaks(3_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);

    let call = pc.only_call();
    let lead = spoke - call.started_ms();
    assert!((800..=1_100).contains(&lead), "starts {lead} ms before the first word");
    near_to(call.speech_from(Channel::Far, 0), spoke, 40);
    near_to(call.speech_from(Channel::Near, 0), spoke + 1_500, 40);
    assert_eq!(call.start.user_uid, "uid-a");
    assert_eq!(call.start.device_id, "device-1");
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Hangup);
    assert_eq!(pc.state(), CallState::Idle);
    assert_eq!(pc.world().open_now, 0, "and the devices are let go");
}

#[test]
fn a_long_wait_for_confirmation_keeps_a_minute_and_still_starts_at_sequence_zero() {
    // The agent talks, but the application is not playing anything: it might be dictation.
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.world().rendering = false;
    pc.near_speaks(100_000);
    pc.run(90_000);
    assert_eq!(pc.state(), CallState::Armed);
    let confirmed = EPOCH + pc.t();
    pc.world().rendering = true;
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);
    // `only_call` checks that both channels run from 0.
    let kept = confirmed - pc.only_call().started_ms();
    assert!((59_000..=61_500).contains(&kept), "{kept} ms from before");
}

#[test]
fn two_calls_in_a_row_are_two_unlinked_records() {
    let mut pc = Pc::new();
    for _ in 0..2 {
        pc.pick_up("zoiper.exe");
        pc.run(2_000);
        pc.both_speak(5_000);
        pc.run(6_000);
        pc.hang_up();
        pc.run(6_000);
    }
    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c.start.continues_call_id.is_none()));
    assert!(calls[0].ended_ms() < calls[1].started_ms());
}

#[test]
fn ten_quiet_seconds_end_the_record_and_the_agent_speaking_continues_it_in_another() {
    // A browser dialer: the microphone is never released.
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(4_000);
    pc.run(4_000);
    let quiet_from = EPOCH + pc.t();
    // The borrower going on alone neither keeps the record open nor opens another.
    pc.far_speaks(25_000);
    pc.run(25_000);
    let first = pc.only_call();
    assert_eq!(first.end.as_ref().unwrap().reason, EndReason::Silence);
    let after = first.ended_ms() - quiet_from;
    assert!((9_600..=10_600).contains(&after), "ended after {after} ms");
    assert_eq!(pc.state(), CallState::Armed);
    assert_eq!(pc.world().opened.len(), 2, "the streams stayed open");

    for _ in 0..2 {
        pc.near_speaks(3_000);
        pc.run(20_000);
    }
    let all = calls(&pc.spool);
    assert_eq!(all.len(), 3);
    for pair in all.windows(2) {
        assert_eq!(pair[1].start.continues_call_id, Some(pair[0].start.call_id.clone()));
    }
}

#[test]
fn a_borrower_who_talks_for_three_minutes_is_recorded_throughout() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.near_speaks(4_000);
    let from = EPOCH + pc.t() + 4_000;
    pc.run(4_000);
    // The agent listens. The record ends after ten seconds of that, as it should.
    pc.far_speaks(180_000);
    pc.run(90_000);
    // Not even a moment without a loudspeaker loses it.
    let gone = pc.world().devices.pop().unwrap();
    pc.run(1_000);
    pc.world().devices.push(gone);
    pc.run(40_000);
    // Nor a driver that delivers nothing for five seconds, bar those seconds.
    pc.world().stuck = Some(SPEAKER.into());
    pc.run(5_000);
    pc.world().stuck = None;
    pc.run(44_000);
    pc.near_speaks(3_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);

    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].start.continues_call_id.as_ref(), Some(&calls[0].start.call_id));
    let gap = calls[1].started_ms().saturating_sub(calls[0].ended_ms());
    assert!(gap <= 100, "{gap} ms between the records");
    // He speaks 600 ms of every 800. Every word of it is in one record or the other, bar
    // those the devices never delivered; and in its place, or this would not find it.
    let mut missing = 0;
    for word in 0..180_000 / 800 {
        let at = from + word * 800 + 300;
        let call = if at < calls[0].ended_ms() { &calls[0] } else { &calls[1] };
        let packet = (at - call.started_ms()) as usize / 20;
        missing += usize::from(call.packets[0][packet].len() <= 25);
    }
    assert!(missing <= 11, "{missing} words missing");
    assert_eq!(pc.count(EventKind::SpoolEviction), 0);
}

#[test]
fn a_monologue_too_long_to_hold_is_spooled_in_linked_records() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.near_speaks(4_000);
    pc.run(4_000);
    let from = EPOCH + pc.t();
    pc.far_speaks(700_000);
    pc.run(700_000);
    assert_eq!(calls(&pc.spool).len(), 3, "it does not wait for the agent");
    pc.near_speaks(3_000);
    pc.run(5_000);
    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 4);
    for pair in calls.windows(2) {
        assert_eq!(pair[1].start.continues_call_id, Some(pair[0].start.call_id.clone()));
        assert_eq!(pair[0].end.as_ref().unwrap().reason, EndReason::Silence);
        let gap = pair[1].started_ms() as i64 - pair[0].ended_ms() as i64;
        // A word and its quiet edge: these pauses are too short to end a voiced run.
        assert!((0..=300).contains(&gap), "{gap} ms between the records");
    }
    let mut missing = 0;
    for word in 0..700_000 / 800 {
        let at = from + word * 800 + 300;
        let call = calls.iter().rev().find(|c| c.started_ms() <= at).unwrap();
        let packet = (at - call.started_ms()) as usize / 20;
        missing += usize::from(call.packets[0].get(packet).map_or(true, |p| p.len() <= 25));
    }
    assert_eq!(missing, 0, "words missing");
    assert_eq!(pc.count(EventKind::SpoolEviction), 0);
}

/// A call whose record has ended on silence, 12 s after the last word.
fn after_a_silent_end(app: &str) -> Pc {
    let mut pc = Pc::new();
    pc.pick_up(app);
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(17_000);
    assert_eq!(pc.only_call().end.unwrap().reason, EndReason::Silence);
    pc
}

#[test]
fn the_borrowers_last_words_are_a_linked_record_and_the_agents_after_hanging_up_are_not() {
    let release = |pc: &mut Pc| pc.world().app = None;
    let stop_playing = |pc: &mut Pc| pc.world().rendering = false;
    let take_over = |pc: &mut Pc| pc.world().app = Some(app("zoiper.exe", 300));
    let endings = [
        ("released", &release as &dyn Fn(&mut Pc)),
        ("stopped playing", &stop_playing),
        ("another application", &take_over),
    ];
    // The application is looked at every 300 ms, and all of this can fall anywhere between.
    for ((name, over), later) in endings.iter().flat_map(|e| [0, 100, 200].map(|ms| (e, ms))) {
        let mut pc = after_a_silent_end("chrome.exe");
        pc.run(later);
        let spoke = EPOCH + pc.t() + 2_000;
        pc.run(2_000);
        pc.far_speaks(3_000);
        pc.run(3_050);
        over(&mut pc);
        let ended = EPOCH + pc.t();
        // To a colleague. Too short to look like the call going on, and then not.
        pc.near_speaks(250);
        pc.run(2_500);
        if *name == "released" {
            pc.near_speaks(5_000);
        }
        pc.run(8_000);

        let calls = calls(&pc.spool);
        assert_eq!(calls.len(), 2, "{name}");
        let (first, last) = (&calls[0], &calls[1]);
        assert_eq!(last.start.continues_call_id.as_ref(), Some(&first.start.call_id), "{name}");
        assert_eq!(last.start.user_uid, "uid-a");
        assert_eq!(last.end.as_ref().unwrap().reason, EndReason::Hangup, "{name}");
        near_to(last.speech_from(Channel::Far, 0), spoke, 40);
        assert!(spoke - last.started_ms() <= 1_200, "{name}: the silence before it is left out");
        // He pauses for 200 ms at the end of it.
        assert!(last.last_speech(Channel::Far).unwrap() >= ended - 500, "{name}");
        assert!(last.ended_ms() <= ended + 350, "{name}: up to one poll to notice");
        assert_eq!(last.last_speech(Channel::Near), None, "{name}: none of the agent");
    }
}

#[test]
fn silence_after_a_record_that_ended_on_silence_is_not_a_record() {
    let mut pc = after_a_silent_end("chrome.exe");
    // A click on the line.
    pc.far_speaks(200);
    pc.run(20_000);
    pc.hang_up();
    pc.run(10_000);
    pc.only_call();

    // Nor is the silence after the last words, however long, a part of theirs.
    let mut pc = after_a_silent_end("chrome.exe");
    pc.far_speaks(3_000);
    pc.run(120_000);
    pc.hang_up();
    pc.run(10_000);
    let calls = calls(&pc.spool);
    let long = calls[1].ended_ms() - calls[1].started_ms();
    assert!((3_000..=6_000).contains(&long), "{long} ms");
}

#[test]
fn what_the_agent_says_after_a_call_that_was_quiet_already_is_no_last_word() {
    for ms in [8_500, 9_300, 9_900] {
        let mut pc = Pc::new();
        pc.pick_up("chrome.exe");
        pc.run(1_000);
        pc.both_speak(5_000);
        pc.run(5_000 + ms);
        // The borrower hangs up, just before the record ends by itself.
        pc.world().rendering = false;
        pc.run(10_500 - ms);
        for _ in 0..3 {
            pc.near_speaks(200);
            pc.run(1_000);
        }
        pc.hang_up();
        pc.run(5_000);
        assert_eq!(pc.only_call().end.unwrap().reason, EndReason::Silence);
    }
}

#[test]
fn last_words_are_kept_for_whoever_they_were_captured_for_if_they_still_may_be() {
    for (reason, end) in [
        (BlockReason::SignedOut, Some(EndReason::SignedOut)),
        (BlockReason::Shutdown, Some(EndReason::Shutdown)),
        (BlockReason::DeviceRevoked, None),
    ] {
        let mut pc = after_a_silent_end("chrome.exe");
        pc.far_speaks(60_000);
        pc.run(5_000);
        pc.block(reason);
        // Before anything else runs: this is what sign-out waits for.
        let kept = calls(&pc.spool);
        match end {
            Some(end) => {
                assert_eq!(kept.len(), 2, "{reason:?}");
                assert_eq!(kept[1].start.continues_call_id.as_ref(), Some(&kept[0].start.call_id));
                assert_eq!(kept[1].start.user_uid, "uid-a");
                assert_eq!(kept[1].end.as_ref().unwrap().reason, end);
            }
            None => assert_eq!(kept.len(), 1, "{reason:?}"),
        }
        // Whoever comes next starts with nothing.
        let next = EPOCH + pc.t();
        pc.command(Command::Allow { user_uid: "uid-b".into() });
        pc.run(5_000);
        let all = calls(&pc.spool);
        assert_eq!(all.len(), kept.len() + 1);
        let theirs = all.last().unwrap();
        assert_eq!((theirs.start.user_uid.as_str(), &theirs.start.continues_call_id), ("uid-b", &None));
        assert!(theirs.started_ms() >= next);
    }
}

#[test]
fn a_change_of_user_without_a_sign_out_splits_what_is_held() {
    let mut pc = after_a_silent_end("chrome.exe");
    pc.far_speaks(60_000);
    pc.run(5_000);
    let changed = EPOCH + pc.t();
    pc.command(Command::Allow { user_uid: "uid-b".into() });
    pc.run(5_000);
    let calls = calls(&pc.spool);
    let users: Vec<&str> = calls.iter().map(|c| c.start.user_uid.as_str()).collect();
    assert_eq!(users, ["uid-a", "uid-a", "uid-b"]);
    assert_eq!(calls[1].start.continues_call_id.as_ref(), Some(&calls[0].start.call_id));
    assert_eq!(calls[2].start.continues_call_id, None);
    assert!(calls[1].ended_ms() <= changed);
    assert!(calls[2].started_ms() >= changed);
}

#[test]
fn two_calls_in_a_dialer_that_never_lets_go_are_two_conversations() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(6_000);
    // The first borrower has the last word, after the record has ended.
    pc.run(18_000);
    pc.far_speaks(3_000);
    pc.run(3_500);
    let over = EPOCH + pc.t();
    pc.world().rendering = false;
    pc.run(20_000);
    pc.world().rendering = true;
    let spoke = EPOCH + pc.t() + 2_000;
    pc.run(2_000);
    pc.both_speak(5_000);
    pc.run(6_000);

    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].start.continues_call_id.as_ref(), Some(&calls[0].start.call_id));
    assert!(calls[1].ended_ms() <= over + 350);
    assert_eq!(calls[2].start.continues_call_id, None);
    assert!(calls[2].started_ms() > over, "nothing of the first call is in the second");
    near_to(calls[2].speech_from(Channel::Far, 0), spoke, 40);
    assert_eq!(pc.world().opened.len(), 2, "the streams stayed open");
}

#[test]
fn a_microphone_held_all_shift_records_only_the_conversations() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(3_600_000);
    assert!(calls(&pc.spool).is_empty());
    let spoke = EPOCH + pc.t();
    pc.both_speak(5_000);
    pc.run(20_000);
    let call = pc.only_call();
    assert_eq!(spoke.saturating_sub(call.started_ms()) / 1_000, 0, "not an hour of pre-roll");
    near_to(call.speech_from(Channel::Near, 0), spoke, 40);
    near_to(call.speech_from(Channel::Far, 0), spoke, 40);
}

#[test]
fn what_the_agent_says_after_hanging_up_is_not_recorded() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(5_000);
    pc.hang_up();
    let released = EPOCH + pc.t();
    pc.near_speaks(10_000);
    pc.run(10_000);

    let call = pc.only_call();
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Hangup);
    // Up to one poll to notice, and 1.5 s of tail.
    let last = call.last_speech(Channel::Near).unwrap();
    assert!(last <= released + 1_900, "{} ms after the hangup", last - released);
    assert!(call.ended_ms() <= released + 1_900);
}

#[test]
fn a_pause_in_holding_the_microphone_is_one_call_with_nothing_missing() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    let spoke = EPOCH + pc.t();
    pc.both_speak(12_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(2_000);
    pc.pick_up("zoiper.exe");
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);

    let call = pc.only_call();
    let from = (spoke - call.started_ms()) as usize / 20 + 2;
    for (ch, packets) in call.packets.iter().enumerate() {
        let gaps = packets[from..from + 590].iter().filter(|p| p.is_empty()).count();
        assert_eq!(gaps, 0, "channel {ch} lost {gaps} packets over the pause");
    }
}

#[test]
fn a_headset_unplugged_and_back_is_one_call_with_the_gap_in_the_right_place() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(5_000);
    let devices = std::mem::take(&mut pc.world().devices);
    pc.run(3_000);
    pc.world().devices = devices;
    pc.run(4_000);
    let again = EPOCH + pc.t();
    pc.both_speak(3_000);
    pc.run(3_000);
    pc.hang_up();
    pc.run(5_000);

    let call = pc.only_call();
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Hangup);
    near_to(call.speech_from(Channel::Near, again - 3_000), again, 40);
    near_to(call.speech_from(Channel::Far, again - 3_000), again, 40);
    assert_eq!(pc.count(EventKind::DeviceLost), 2, "each channel, once");
    assert_eq!(pc.count(EventKind::DeviceRestored), 2);
}

#[test]
fn a_headset_that_does_not_come_back_ends_the_call_and_the_next_one_is_recorded() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(5_000);
    let devices = std::mem::take(&mut pc.world().devices);
    pc.run(12_000);
    assert_eq!(pc.only_call().end.unwrap().reason, EndReason::DeviceLost);
    let status = pc.audio.status();
    assert_eq!(status.block_reason, Some(BlockReason::PinnedDeviceMissing));
    assert!(!status.device_present);
    pc.run(600_000);
    assert!(pc.events.len() < 6, "ten minutes unplugged is not ten minutes of events");

    pc.world().devices = devices;
    pc.run(20_000);
    pc.both_speak(3_000);
    pc.run(20_000);
    assert_eq!(calls(&pc.spool).len(), 2);
    assert!(pc.audio.status().device_present);
}

#[test]
fn a_busy_microphone_is_retried_and_reported_once() {
    let mut pc = Pc::new();
    pc.world().busy.push(MIC.into());
    pc.pick_up("zoiper.exe");
    pc.run(60_000);
    let attempts = pc.world().attempts;
    assert!((5..=12).contains(&attempts), "{attempts} attempts in a minute");
    assert_eq!(pc.count(EventKind::CaptureError), 1);
    assert_eq!(pc.audio.status().problem, Some("The microphone could not be opened"));

    pc.world().busy.clear();
    pc.run(16_000);
    pc.both_speak(3_000);
    pc.run(5_000);
    assert_eq!(pc.state(), CallState::InCall);
    assert_eq!(pc.audio.status().problem, None);
}

#[test]
fn a_microphone_switched_off_in_windows_is_known_before_any_call() {
    let mut pc = Pc::new();
    pc.block(BlockReason::SignedOut);
    pc.world().denied = Some(Denied::User);
    pc.command(Command::Allow { user_uid: "uid-a".into() });
    // At once: the widget would say ready in between.
    let status = pc.audio.status();
    assert_eq!(status.problem, Some(denied_message(Denied::User)));
    assert!(status.microphone_settings);
    assert_eq!((status.state, status.reported_state()), (CallState::Idle, CallState::Blocked));
    pc.run(60_000);
    assert_eq!(pc.world().attempts, 0, "found out without opening it");
    assert_eq!(pc.count(EventKind::CaptureError), 1, "said once");

    // A call comes, is lost, and is over. The reason is still the switch.
    pc.pick_up("zoiper.exe");
    pc.both_speak(5_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);
    assert!(calls(&pc.spool).is_empty());
    assert_eq!(pc.audio.status().problem, Some(denied_message(Denied::User)));

    // Allowed again: ready by itself, and a call going on by then is taken up at once.
    pc.pick_up("zoiper.exe");
    pc.run(40_000);
    pc.world().denied = None;
    pc.run(5_500);
    let status = pc.audio.status();
    assert_eq!((status.problem, status.last_call_problem), (None, None));
    assert_eq!(status.reported_state(), CallState::Armed);
    pc.both_speak(3_000);
    pc.run(3_000);
    pc.only_call();

    pc.world().denied = Some(Denied::Policy);
    pc.run(6_000);
    assert_eq!(pc.audio.status().problem, None, "not while it is recording");
    pc.hang_up();
    pc.run(5_000);
    let status = pc.audio.status();
    assert_eq!(status.problem, Some(denied_message(Denied::Policy)));
    assert!(!status.microphone_settings, "a page that can change nothing is no help");
}

#[test]
fn a_call_that_was_lost_is_said_until_another_is_recorded_or_the_user_leaves() {
    let lose_a_call = |pc: &mut Pc| {
        pc.pick_up("zoiper.exe");
        pc.both_speak(5_000);
        pc.run(5_000);
        assert!(pc.audio.status().problem.is_some());
        pc.hang_up();
        pc.run(60_000);
        let status = pc.audio.status();
        assert_eq!((status.state, status.problem), (CallState::Idle, None));
        assert!(status.last_call_problem.unwrap().starts_with("The last call was not recorded:"));
        status.microphone_settings
    };
    let mut pc = Pc::new();
    pc.world().busy.push(MIC.into());
    assert!(!lose_a_call(&mut pc), "privacy settings are not the matter");

    // The microphone opens, but nobody says anything: no proof yet.
    pc.world().busy.clear();
    pc.pick_up("zoiper.exe");
    pc.run(3_000);
    assert!(pc.audio.status().last_call_problem.is_some());
    pc.both_speak(3_000);
    pc.run(3_000);
    assert_eq!(pc.audio.status().last_call_problem, None);
    pc.hang_up();
    pc.run(5_000);

    // Refused although no switch says so.
    pc.world().refuse = true;
    assert!(lose_a_call(&mut pc), "privacy settings may be");
    pc.block(BlockReason::OfflineGraceExpired);
    assert!(pc.audio.status().last_call_problem.is_some());
    pc.command(Command::Allow { user_uid: "uid-a".into() });
    pc.block(BlockReason::SignedOut);
    assert_eq!(pc.audio.status().last_call_problem, None);
}

#[test]
fn a_call_that_lost_a_side_says_which() {
    let mut pc = Pc::new();
    pc.world().busy.push(SPEAKER.into());
    pc.pick_up("zoiper.exe");
    pc.both_speak(5_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);
    pc.only_call();
    let said = |pc: &Pc| pc.audio.status().last_call_problem.unwrap();
    assert!(said(&pc).contains("recorded without the other person's voice"));

    // The microphone goes away in the middle and does not come back.
    pc.world().busy.clear();
    pc.pick_up("zoiper.exe");
    pc.both_speak(5_000);
    pc.run(5_000);
    assert_eq!(pc.audio.status().last_call_problem, None);
    let mic = pc.world().devices.remove(0);
    pc.run(500);
    pc.world().busy.push(MIC.into());
    pc.world().devices.push(mic);
    pc.run(30_000);
    pc.hang_up();
    pc.run(5_000);
    assert!(said(&pc).contains("not recorded to its end"), "{}", said(&pc));
}

#[test]
fn a_call_without_the_headset_is_not_forgotten_when_it_is_plugged_in_again() {
    let mut pc = Pc::with(pinned("cont-headset"));
    let devices = std::mem::take(&mut pc.world().devices);
    pc.pick_up("zoiper.exe");
    pc.both_speak(5_000);
    pc.run(5_000);
    assert_eq!(pc.audio.status().block_reason, Some(BlockReason::PinnedDeviceMissing));
    pc.hang_up();
    pc.run(5_000);
    pc.world().devices = devices;
    pc.run(40_000);
    let status = pc.audio.status();
    assert_eq!((status.state, status.problem), (CallState::Idle, None));
    assert!(status.last_call_problem.unwrap().contains("the headset was not connected"));
    assert!(!status.microphone_settings);

    pc.pick_up("zoiper.exe");
    pc.both_speak(5_000);
    pc.run(5_000);
    assert_eq!(pc.audio.status().last_call_problem, None);
}

#[test]
fn a_far_side_that_starts_playing_late_is_still_in_step() {
    // Around 5 s the source changes its mind about where a stream's count begins.
    for delay in [300, 2_000, 3_500, 4_700, 5_300, 8_000, 30_000] {
        let mut pc = Pc::new();
        pc.pick_up("chrome.exe");
        pc.world().app.as_mut().unwrap().render_endpoint = None;
        pc.run(delay);
        assert_eq!(pc.world().opened.len(), 1, "nothing guessed for the far side");
        pc.world().app.as_mut().unwrap().render_endpoint = Some(SPEAKER.into());
        pc.run(2_000);
        let spoke = EPOCH + pc.t();
        pc.both_speak(3_000);
        pc.run(20_000);
        let call = pc.only_call();
        near_to(call.speech_from(Channel::Far, 0), spoke, 40);
        near_to(call.speech_from(Channel::Near, 0), spoke, 40);
    }
}

#[test]
fn a_call_that_starts_with_the_agent_talking_gets_its_far_side_when_there_is_one() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.world().app.as_mut().unwrap().render_endpoint = None;
    pc.run(1_000);
    pc.near_speaks(9_000);
    pc.run(7_000);
    assert_eq!(pc.state(), CallState::InCall);
    pc.world().app.as_mut().unwrap().render_endpoint = Some(SPEAKER.into());
    pc.run(1_000);
    let answered = EPOCH + pc.t();
    pc.both_speak(3_000);
    pc.run(20_000);
    near_to(pc.only_call().speech_from(Channel::Far, 0), answered, 40);
}

#[test]
fn the_streams_follow_the_application_to_another_headset() {
    let mut pc = Pc::new();
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    pc.world().devices.extend([
        ("ep-mic-2".into(), "cont-2".into(), Direction::Capture),
        ("ep-speaker-2".into(), "cont-2".into(), Direction::Render),
    ]);
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(30_000);
    pc.run(8_000);
    {
        let mut w = pc.world();
        let a = w.app.as_mut().unwrap();
        a.mic_endpoint = "ep-mic-2".into();
        a.render_endpoint = Some("ep-speaker-2".into());
    }
    pc.run(8_000);
    pc.hang_up();
    pc.run(5_000);
    let ids: Vec<String> = pc.world().opened.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, [MIC, SPEAKER, "ep-mic-2", "ep-speaker-2"]);
    pc.only_call();
}

#[test]
fn a_new_process_of_the_same_application_reopens_only_the_far_side() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(20_000);
    pc.run(8_000);
    pc.world().app.as_mut().unwrap().pid = 200;
    pc.run(2_000);
    let opened = pc.world().opened.clone();
    assert_eq!(opened[2..], [(SPEAKER.to_string(), 200)]);
    pc.hang_up();
    pc.run(5_000);
    pc.only_call();
}

#[test]
fn another_application_taking_over_is_another_call() {
    // Two borrowers in one record would put one's findings on the other.
    let mut pc = Pc::new();
    pc.pick_up("teams.exe");
    pc.run(1_000);
    pc.both_speak(20_000);
    pc.run(8_000);
    pc.world().app = Some(app("zoiper.exe", 300));
    pc.run(8_000);
    pc.hang_up();
    pc.run(5_000);
    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].end.as_ref().unwrap().reason, EndReason::Hangup);
    assert_eq!(calls[1].start.continues_call_id, None);
    assert!(calls[1].started_ms() >= calls[0].ended_ms(), "and none of it is in both");
    assert!(calls[1].started_ms() - calls[0].ended_ms() < 500);
}

#[test]
fn an_audio_service_that_cannot_be_asked_is_not_a_hangup_until_it_goes_on() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(60_000);
    pc.run(5_000);
    pc.world().monitor_down = true;
    pc.run(8_000);
    assert_eq!(pc.state(), CallState::InCall);
    pc.world().monitor_down = false;
    pc.run(1_000);
    pc.world().monitor_down = true;
    pc.run(30_000);
    assert_eq!(pc.state(), CallState::InCall, "they are still talking");
    assert_eq!(pc.count(EventKind::CaptureError), 2, "once each time");
    pc.world().monitor_down = false;
    let over = EPOCH + pc.t() + 5_000;
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);
    let call = pc.only_call();
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Hangup);
    near_to(Some(call.ended_ms()), over + 1_500, 400);
}

#[test]
fn a_call_nobody_can_see_ends_by_itself_and_not_as_a_hangup() {
    // The agent goes on talking, on the call or not, for longer than can be believed.
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(400_000);
    pc.run(5_000);
    pc.world().monitor_down = true;
    let blind = EPOCH + pc.t();
    pc.run(300_000);
    let call = pc.only_call();
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Error);
    near_to(Some(call.ended_ms()), blind + 120_000, 700);
    assert_eq!(pc.state(), CallState::Idle);
    assert_eq!(pc.world().open_now, 0);
    assert!(pc.audio.status().problem.is_some());

    // The microphone falling silent needs no monitor. And nothing new begins on a guess.
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(20_000);
    pc.run(5_000);
    pc.world().monitor_down = true;
    pc.run(35_000);
    pc.both_speak(20_000);
    pc.run(60_000);
    assert_eq!(pc.only_call().end.unwrap().reason, EndReason::Silence);
    assert_eq!(pc.state(), CallState::Idle);
}

#[test]
fn last_words_are_kept_when_nobody_can_see_the_application() {
    let mut pc = after_a_silent_end("chrome.exe");
    pc.far_speaks(30_000);
    pc.run(5_000);
    pc.world().monitor_down = true;
    pc.run(20_000);
    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].start.continues_call_id.as_ref(), Some(&calls[0].start.call_id));
    assert_eq!(calls[1].end.as_ref().unwrap().reason, EndReason::Error);
}

#[test]
fn falling_back_to_endpoint_loopback_is_stamped_on_the_call_and_reported_once() {
    let mut pc = Pc::new();
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    for _ in 0..3 {
        pc.pick_up("zoiper.exe");
        pc.run(1_000);
        pc.both_speak(3_000);
        pc.run(4_000);
        pc.hang_up();
        pc.run(5_000);
    }
    let calls = calls(&pc.spool);
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|c| c.start.tier == CaptureTier::B));
    assert_eq!(pc.count(EventKind::TierDowngrade), 1);
}

fn pinned(container: &str) -> Policy {
    Policy {
        pinned_devices: vec![PinnedDevice {
            container_id: container.into(),
            friendly_name: None,
        }],
        ..Policy::default()
    }
}

#[test]
fn a_pinned_headset_is_required_and_nothing_else_is_ever_opened() {
    let mut pc = Pc::with(pinned("cont-tenant"));
    pc.pick_up("zoiper.exe");
    pc.both_speak(60_000);
    pc.run(10_000);
    assert_eq!(pc.world().attempts, 0);
    assert_eq!(pc.audio.status().block_reason, Some(BlockReason::PinnedDeviceMissing));
    assert_eq!(pc.count(EventKind::DeviceLost), 1);

    pc.world().devices.extend([
        ("ep-t-mic".into(), "cont-tenant".into(), Direction::Capture),
        ("ep-t-speaker".into(), "cont-tenant".into(), Direction::Render),
    ]);
    pc.run(20_000);
    assert_eq!(pc.state(), CallState::InCall);
    let ids: Vec<String> = pc.world().opened.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, ["ep-t-mic", "ep-t-speaker"]);
}

#[test]
fn a_policy_naming_another_headset_moves_the_call_to_it() {
    let mut pc = Pc::with(pinned("cont-headset"));
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    pc.world().devices.extend([
        ("ep-mic-2".into(), "cont-2".into(), Direction::Capture),
        ("ep-speaker-2".into(), "cont-2".into(), Direction::Render),
    ]);
    pc.pick_up("zoiper.exe");
    pc.both_speak(30_000);
    pc.run(8_000);
    pc.command(Command::Configure(Box::new(CapturePolicy::from(&pinned("cont-2")))));
    pc.run(8_000);
    let ids: Vec<String> = pc.world().opened.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(ids, [MIC, SPEAKER, "ep-mic-2", "ep-speaker-2"]);
    assert_eq!(pc.state(), CallState::InCall);
}

#[test]
fn blocking_closes_the_call_at_once_and_nothing_is_recorded_after() {
    for (reason, end) in [
        (BlockReason::SignedOut, EndReason::SignedOut),
        (BlockReason::DeviceRevoked, EndReason::Revoked),
        (BlockReason::Shutdown, EndReason::Shutdown),
    ] {
        let mut pc = Pc::new();
        pc.pick_up("zoiper.exe");
        pc.both_speak(60_000);
        pc.run(8_000);
        let blocked = EPOCH + pc.t();
        pc.block(reason);
        // Before anything else runs: this is what sign-out waits for.
        let call = pc.only_call();
        assert_eq!(call.end.as_ref().unwrap().reason, end);
        assert!(blocked - call.ended_ms() <= 250, "up to what the devices had delivered");
        let size = lock(&pc.spool).stats().unwrap().bytes;
        assert_eq!(pc.world().open_now, 0);
        pc.run(20_000);
        assert_eq!(lock(&pc.spool).stats().unwrap().bytes, size);
        assert_eq!(calls(&pc.spool).len(), 1);
    }
}

#[test]
fn a_change_of_user_never_shares_a_record() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.both_speak(60_000);
    pc.run(8_000);
    pc.block(BlockReason::SignedOut);
    pc.command(Command::Allow { user_uid: "uid-b".into() });
    pc.run(8_000);
    let calls = calls(&pc.spool);
    let users: Vec<&str> = calls.iter().map(|c| c.start.user_uid.as_str()).collect();
    assert_eq!(users, ["uid-a", "uid-b"]);
    assert_eq!(calls[1].start.continues_call_id, None);
}

#[test]
fn a_stream_that_silently_stops_does_not_stop_the_other() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(5_000);
    pc.world().stuck = Some(SPEAKER.into());
    let again = EPOCH + pc.t() + 6_000;
    pc.run(6_000);
    pc.near_speaks(4_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(6_000);
    near_to(pc.only_call().speech_from(Channel::Near, again - 2_000), again, 40);
}

#[test]
fn a_call_the_server_will_not_take_stops_growing() {
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.both_speak(30_000);
    pc.run(8_000);
    let id = pc.audio.status().call_id.unwrap();
    lock(&pc.spool).seal(&id, "tenant_mismatch", 0).unwrap();
    pc.run(10_000);
    assert_eq!(lock(&pc.spool).stats().unwrap().segments, 0);
    assert_eq!(pc.count(EventKind::SpoolEviction), 1, "said once");
}

#[test]
fn music_played_on_hold_is_stored_as_foreign_on_tier_b() {
    // The application has let go of the microphone and the loopback hears something. If
    // the call resumes, that second is evidence, and must never be transcribed.
    let mut policy = Policy::default();
    policy.vad.wrap_ms = 10_000;
    let mut pc = Pc::with(policy);
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(6_000);
    pc.hang_up();
    let held = EPOCH + pc.t();
    pc.run(2_500);
    pc.far_speaks(3_000);
    pc.run(4_000);
    pc.pick_up("zoiper.exe");
    pc.both_speak(3_000);
    pc.run(5_000);
    pc.hang_up();
    pc.run(12_000);

    let call = pc.only_call();
    let rows = lock(&pc.spool).next_segments(&call.start.call_id, Channel::Far, 0, 99).unwrap();
    let second = |t: u64| ((t - call.started_ms()) / 1_000) as u32;
    let foreign: Vec<u32> = rows.iter().filter(|r| r.flags.foreign).map(|r| r.seq).collect();
    let (from, to) = (second(held + 2_500), second(held + 5_500));
    assert!(foreign.contains(&(from + 1)), "{foreign:?}");
    assert!(foreign.iter().all(|s| (from..=to).contains(s)), "{foreign:?} not in {from}..={to}");
    let near = lock(&pc.spool).next_segments(&call.start.call_id, Channel::Near, 0, 99).unwrap();
    assert!(near.iter().all(|r| !r.flags.foreign));
}

/// Tier B, and a browser that has taken the microphone and plays nothing.
fn dialer_between_calls() -> Pc {
    let mut pc = Pc::new();
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    pc.pick_up("chrome.exe");
    pc.world().rendering = false;
    pc.run(5_000);
    pc
}

fn foreign_seconds(pc: &Pc, call: &Call) -> Vec<u32> {
    let id = &call.start.call_id;
    let rows = lock(&pc.spool).next_segments(id, Channel::Far, 0, usize::MAX >> 1).unwrap();
    rows.iter().filter(|r| r.flags.foreign).map(|r| r.seq).collect()
}

#[test]
fn music_between_two_calls_is_no_call_although_the_microphone_is_held() {
    let mut pc = dialer_between_calls();
    // As the call monitor sees Spotify when it is started after the dialer.
    pc.world().other_playing = true;
    pc.far_speaks(65_000);
    pc.run(60_000);
    assert_eq!(pc.state(), CallState::Armed);
    assert!(calls(&pc.spool).is_empty(), "nothing was said on any call");
    assert!(pc.count(EventKind::ForeignAudioSuppressed) > 0, "and it is reported");

    // The next call, with the music still on for a while.
    pc.run(3_000);
    pc.world().rendering = true;
    let rang = EPOCH + pc.t();
    pc.run(4_000);
    pc.both_speak(5_000);
    pc.run(6_000);
    pc.hang_up();
    pc.run(5_000);
    let call = pc.only_call();
    // The usual second of lead-in, and the loopback runs a quarter of a second behind.
    let before = rang - call.started_ms();
    assert!(before <= 1_300, "{before} ms of the music before it");
}

#[test]
fn music_in_a_record_whose_application_stopped_playing_is_foreign_and_nobodys_last_words() {
    let mut pc = Pc::new();
    pc.world().tier = sentinel_capture::tier::CaptureTier::B;
    pc.pick_up("chrome.exe");
    pc.run(1_000);
    pc.both_speak(5_000);
    pc.run(6_000);
    {
        let mut w = pc.world();
        w.rendering = false;
        w.other_playing = true;
    }
    let over = EPOCH + pc.t();
    pc.run(2_500);
    let music = EPOCH + pc.t();
    pc.far_speaks(60_000);
    pc.run(65_000);
    pc.hang_up();
    pc.run(5_000);
    let call = pc.only_call();
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Silence);
    let second = |t: u64| ((t - call.started_ms()) / 1_000) as u32;
    let foreign = foreign_seconds(&pc, &call);
    assert_eq!(foreign.first(), Some(&second(music)));
    assert_eq!(foreign.last(), Some(&(second(call.ended_ms() - 1))), "{foreign:?}");
    assert!(foreign.len() >= 6 && music > over, "{foreign:?}");
}

#[test]
fn the_first_words_are_the_borrowers_however_late_the_session_is_reported() {
    // And wherever in a second of the record it falls: a finished one may be spooled already.
    for (late, phase) in [300, 600, 800].iter().flat_map(|l| [0, 250, 500, 750].map(|p| (*l, p))) {
        // The first word of a call.
        let mut pc = dialer_between_calls();
        let spoke = EPOCH + pc.t();
        pc.far_speaks(550);
        pc.run(late);
        pc.world().rendering = true;
        pc.run(4_000);
        pc.both_speak(4_000);
        pc.run(5_000);
        // And of one that went on after a stop.
        pc.world().rendering = false;
        pc.run(2_500);
        pc.near_speaks(300);
        pc.run(500 + phase);
        let again = EPOCH + pc.t();
        pc.far_speaks(3_000);
        pc.run(late);
        pc.world().rendering = true;
        pc.run(6_000);
        pc.hang_up();
        pc.run(5_000);
        let call = pc.only_call();
        assert_eq!(foreign_seconds(&pc, &call), [0u32; 0], "{late} ms late at {phase}");
        near_to(call.speech_from(Channel::Far, 0), spoke, 40);
        near_to(call.speech_from(Channel::Far, again - 500), again, 40);
        assert_eq!(pc.count(EventKind::ForeignAudioSuppressed), 0);
    }
}

#[test]
fn on_tier_a_whatever_is_heard_is_the_application() {
    let mut pc = Pc::new();
    pc.pick_up("chrome.exe");
    pc.world().rendering = false;
    pc.run(5_000);
    pc.far_speaks(4_000);
    pc.run(5_000);
    assert_eq!(pc.state(), CallState::InCall);
    pc.run(10_000);
    let call = pc.only_call();
    assert_eq!(foreign_seconds(&pc, &call), [0u32; 0]);
}

#[test]
fn audio_waits_in_memory_for_a_disk_that_is_full_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spool.db");
    let mut pc = Pc::new();
    pc.pick_up("zoiper.exe");
    pc.run(1_000);
    // Swapped in before any call, as if it had been this one all along.
    *lock(&pc.spool) = Spool::open(&path, "k", SpoolLimits::default(), EPOCH).unwrap();
    pc.both_speak(20_000);
    pc.run(5_000);
    let other = rusqlite::Connection::open(&path).unwrap();
    // For a build with SQLCipher. Any other ignores it.
    other.pragma_update(None, "key", "k").unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON segments
             BEGIN SELECT RAISE(FAIL, 'disk full'); END",
        )
        .unwrap();
    pc.run(10_000);
    assert_eq!(pc.audio.status().problem, Some("Recordings cannot be saved on this computer"));
    assert_eq!(pc.count(EventKind::CaptureError), 1, "reported once");
    other.execute_batch("DROP TRIGGER full").unwrap();
    pc.run(5_000);
    pc.hang_up();
    pc.run(5_000);
    let call = pc.only_call();
    assert!(call.packets[0].len() >= 19 * 50, "nothing was lost");
    assert_eq!(pc.audio.status().problem, None);
}

#[test]
fn a_shift_of_calls_leaves_nothing_behind_in_memory() {
    let mut pc = Pc::new();
    for i in 0..60 {
        pc.pick_up(if i % 2 == 0 { "chrome.exe" } else { "zoiper.exe" });
        pc.run(1_500);
        pc.both_speak(6_000);
        pc.run(6_000);
        pc.hang_up();
        pc.run(480_000);
        let mut w = pc.world.lock().unwrap();
        (w.near, w.far) = (Vec::new(), Vec::new());
        assert_eq!(w.open_now, 0, "call {i}");
        assert_eq!(w.sources, 1);
        drop(w);
        // Uploaded, the way the network thread would.
        let recorded = calls(&pc.spool);
        assert_eq!(recorded.len(), 1, "call {i}");
        assert!(recorded[0].start.continues_call_id.is_none());
        let mut spool = lock(&pc.spool);
        spool.ack_all(&Channel::ALL.map(|ch| (recorded[0].start.call_id.clone(), ch, 1_000))).unwrap();
        assert!(spool.finish_call(&recorded[0].start.call_id).unwrap());
    }
    assert!(pc.t() > 8 * 3_600_000);
    assert!(pc.events.is_empty(), "{:?}", pc.events);
}
