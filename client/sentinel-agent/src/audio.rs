//! The capture thread: which application is on a call, its audio devices, and the
//! [`Pipeline`] they feed.
//!
//! It is a thread of its own because audio does not wait. A device buffers a fraction of a
//! second; a connect to an unreachable gateway takes ten. The only thing this thread
//! shares with the network is the spool's lock, held for one transaction at a time.
//!
//! While no application holds a microphone nothing is open: the thread asks the call
//! monitor three times a second and sleeps. Everything COM is created here, through
//! [`CaptureFactory`], because the objects may not leave the thread that made them.

use crate::clock::{Clock, Now};
use crate::pipeline::{Pipeline, SharedSpool};
use sentinel_capture::call::{CallMonitor, CallSignal};
use sentinel_capture::consent::Denied;
use sentinel_capture::device::{resolve_pinned, DeviceId, Direction};
use sentinel_capture::source::{CaptureError, CaptureSource, StreamHandle};
use sentinel_capture::{FRAME_SAMPLES, SAMPLE_RATE};
use sentinel_core::config::{PinnedDevice, Policy, SoftphoneConfig, VadConfig};
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::{CaptureTier, Channel};
use sentinel_core::state::{BlockReason, CallState};
use sentinel_service::telemetry;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// How often the call monitor is asked. A call's first word usually comes seconds after
/// the microphone opens, so this costs nothing that matters.
const POLL_MS: u64 = 300;

/// While capturing, audio is collected this long before anything looks at it. Waking for
/// every 10 ms packet instead would multiply the thread's wake-ups by five.
const GATHER: Duration = Duration::from_millis(40);

/// How long to wait past [`GATHER`] for a device that has nothing yet.
const READY: Duration = Duration::from_millis(60);

/// A source fills its own gaps, and may be a quarter of a second late doing so. One this
/// far behind has stopped answering: its time is filled with silence here, so that the
/// other channel can go on.
const STALL_MS: u64 = 2_000;

/// Which of two possible origins a stream has is read off its first samples when they are
/// at least this far apart; see [`Stream::place`].
const ORIGIN_CLEAR_MS: u64 = 2_500;

const SAMPLES_PER_MS: u64 = SAMPLE_RATE as u64 / 1_000;

/// More than this unaccounted for, with no call open, is skipped rather than filled: the
/// machine was asleep.
const SKIP_MS: u64 = 2_000;

/// How long a call survives its microphone. Shorter than the detector's ten seconds of
/// silence, so the record says the device was lost rather than that the agent went quiet.
const DEVICE_GRACE_MS: u64 = 8_000;

/// How long the monitor may fail before its last answer stops being believed.
const MONITOR_GRACE_MS: u64 = 10_000;

/// The same while a record is open. Ending a live call because Windows would not say who
/// holds the microphone loses what is said in the rest of it, and ten seconds without the
/// agent end the record without the monitor's help. Bounded all the same: an agent who
/// hangs up unseen and goes on talking to the room must not be recorded for long.
const MONITOR_GRACE_IN_CALL_MS: u64 = 120_000;

/// Between looks at whether Windows lets applications use the microphone. A few registry
/// values, and somebody who has just changed one is watching the widget.
const ACCESS_CHECK_MS: u64 = 5_000;

const RETRY_FIRST_MS: u64 = 500;
const RETRY_MAX_MS: u64 = 15_000;

/// The part of the tenant's policy the capture thread needs.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturePolicy {
    pub pinned_devices: Vec<PinnedDevice>,
    pub softphone: SoftphoneConfig,
    pub vad: VadConfig,
}

impl From<&Policy> for CapturePolicy {
    fn from(p: &Policy) -> Self {
        CapturePolicy {
            pinned_devices: p.pinned_devices.clone(),
            softphone: p.softphone.clone(),
            vad: p.vad,
        }
    }
}

/// Builds the platform objects. Created and used on the capture thread only.
pub trait CaptureFactory {
    fn monitor(&mut self, cfg: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>>;
    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>>;
    /// Whether, and by whom, the microphone is switched off for applications. Must not open
    /// it to find out.
    fn microphone_denied(&mut self) -> Option<Denied> {
        None
    }
}

/// For the person at the PC.
pub fn denied_message(by: Denied) -> &'static str {
    match by {
        Denied::User => {
            "Calls cannot be recorded: Windows does not let apps use the microphone. Open \
             the microphone settings and turn on access, for desktop apps too."
        }
        Denied::Machine => {
            "Calls cannot be recorded: microphone access is turned off for this whole PC. \
             Ask your administrator to turn it on in the microphone settings."
        }
        Denied::Policy => {
            "Calls cannot be recorded: your organisation does not let apps use the \
             microphone on this PC. Ask your administrator to allow it."
        }
    }
}

/// What went wrong with a call although an application was on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Source,
    /// Not there, as opposed to there and not opening.
    Headset,
    Microphone,
    AccessDenied,
    OtherSide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Failure {
    pub fault: Fault,
    /// It was being recorded until then.
    pub cut: bool,
}

impl Failure {
    /// While the call goes on.
    fn now(self) -> &'static str {
        match self.fault {
            Fault::Source => "Windows' audio could not be opened for recording",
            Fault::Headset => "The headset is not connected",
            Fault::Microphone => "The microphone could not be opened",
            Fault::AccessDenied => {
                "Windows does not let Sentinel use the microphone. Open the microphone \
                 settings and turn on access, for desktop apps too."
            }
            Fault::OtherSide => "The other person on the call cannot be recorded",
        }
    }

    /// Once it is over.
    pub fn message(self) -> &'static str {
        match (self.fault, self.cut) {
            (Fault::Source, false) => {
                "The last call was not recorded: Windows' audio could not be opened. If this \
                 happens again, tell your supervisor."
            }
            (Fault::Source, true) => {
                "The last call was not recorded to its end: Windows' audio could not be \
                 opened. If this happens again, tell your supervisor."
            }
            (Fault::Headset, false) => {
                "The last call was not recorded: the headset was not connected. Check it \
                 before your next call."
            }
            (Fault::Headset, true) => {
                "The last call was not recorded to its end: the headset was disconnected. \
                 Check it before your next call."
            }
            (Fault::Microphone, false) => {
                "The last call was not recorded: the microphone could not be opened. If this \
                 happens again, tell your supervisor."
            }
            (Fault::Microphone, true) => {
                "The last call was not recorded to its end: the microphone could not be \
                 opened. If this happens again, tell your supervisor."
            }
            (Fault::AccessDenied, false) => {
                "The last call was not recorded: Windows did not let Sentinel use the \
                 microphone. Open the microphone settings and turn on access."
            }
            (Fault::AccessDenied, true) => {
                "The last call was not recorded to its end: Windows did not let Sentinel use \
                 the microphone. Open the microphone settings and turn on access."
            }
            (Fault::OtherSide, false) => {
                "The last call was recorded without the other person's voice. If this happens \
                 again, tell your supervisor."
            }
            (Fault::OtherSide, true) => {
                "The last call was recorded without all of the other person's voice. If this \
                 happens again, tell your supervisor."
            }
        }
    }
}

/// Wakes the network thread.
#[derive(Default)]
pub struct Waker {
    set: Mutex<bool>,
    cv: Condvar,
}

impl Waker {
    pub fn wake(&self) {
        *self.set.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_one();
    }

    /// Sleep until woken or `timeout` passes. Returns whether it was woken.
    pub fn wait(&self, timeout: Duration) -> bool {
        let set = self.set.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut set, _) = self
            .cv
            .wait_timeout_while(set, timeout, |set| !*set)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut set)
    }
}

/// What the capture thread is doing, for the widget and the heartbeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStatus {
    pub state: CallState,
    pub block_reason: Option<BlockReason>,
    pub call_id: Option<String>,
    /// The tier the far stream is really using.
    pub tier: Option<CaptureTier>,
    /// What stops calls being recorded, in words for the agent.
    pub problem: Option<&'static str>,
    /// The last call was not recorded as it should have been, and none has been since.
    pub last_call_problem: Option<&'static str>,
    /// `problem`, or without one `last_call_problem`, can be put right in Windows' microphone settings.
    pub microphone_settings: bool,
    /// An application is on a call, whether or not it is being recorded.
    pub app_on_call: bool,
    pub device_present: bool,
    pub last_call_unix_ms: Option<u64>,
}

impl Default for AudioStatus {
    fn default() -> Self {
        AudioStatus {
            state: CallState::Blocked,
            block_reason: Some(BlockReason::SignedOut),
            call_id: None,
            tier: None,
            problem: None,
            last_call_problem: None,
            microphone_settings: false,
            app_on_call: false,
            device_present: true,
            last_call_unix_ms: None,
        }
    }
}

impl AudioStatus {
    /// The state as anybody outside should hear it. A detector that waits for a call which
    /// could not be recorded is not ready, whatever it calls itself.
    pub fn reported_state(&self) -> CallState {
        match self.state {
            CallState::Idle | CallState::Armed if self.problem.is_some() => CallState::Blocked,
            state => state,
        }
    }
}

#[derive(Default)]
struct Outbox {
    status: AudioStatus,
    events: Vec<ClientEvent>,
}

pub enum Command {
    Configure(Box<CapturePolicy>),
    /// Capture may run, for this user.
    Allow { user_uid: String },
    /// Capture must stop. `done` is signalled once an open call is closed and stored.
    Block { reason: BlockReason, done: Sender<()> },
}

/// The other threads' end.
pub struct AudioHandle {
    commands: Sender<Command>,
    outbox: Arc<Mutex<Outbox>>,
    /// The process is ending; see [`AudioHandle::shut_down`].
    closed: AtomicBool,
}

impl AudioHandle {
    pub fn configure(&self, policy: CapturePolicy) {
        let _ = self.commands.send(Command::Configure(Box::new(policy)));
    }

    pub fn allow(&self, user_uid: &str) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.commands.send(Command::Allow { user_uid: user_uid.into() });
    }

    /// Stop capture, and wait until it has stopped. Returns false if the thread did not
    /// answer in time.
    pub fn block(&self, reason: BlockReason, timeout: Duration) -> bool {
        let (done, wait) = std::sync::mpsc::channel();
        self.commands.send(Command::Block { reason, done }).is_ok()
            && wait.recv_timeout(timeout).is_ok()
    }

    /// [`AudioHandle::block`], for good: whatever [`AudioHandle::allow`] is asked later, by
    /// a thread that does not know yet that the process is ending, is refused.
    pub fn shut_down(&self, reason: BlockReason, timeout: Duration) -> bool {
        self.closed.store(true, Ordering::SeqCst);
        self.block(reason, timeout)
    }

    pub fn status(&self) -> AudioStatus {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner).status.clone()
    }

    pub fn take_events(&self) -> Vec<ClientEvent> {
        std::mem::take(&mut self.outbox.lock().unwrap_or_else(PoisonError::into_inner).events)
    }

    /// A handle with nothing behind it, for a machine that cannot capture at all.
    pub fn detached() -> Self {
        AudioHandle {
            commands: std::sync::mpsc::channel().0,
            outbox: Arc::default(),
            closed: AtomicBool::new(false),
        }
    }

    /// [`AudioHandle::detached`], with the commands readable and the status settable.
    #[cfg(test)]
    pub(crate) fn scripted() -> (Self, Receiver<Command>, impl Fn(AudioStatus)) {
        let (commands, rx) = std::sync::mpsc::channel();
        let outbox = Arc::<Mutex<Outbox>>::default();
        let set = outbox.clone();
        let handle = AudioHandle { commands, outbox, closed: AtomicBool::new(false) };
        (handle, rx, move |s| set.lock().unwrap().status = s)
    }
}

/// Start the capture thread. It stops when the handle is dropped.
///
/// A panic on it ends the process. The alternative is an agent that is signed in,
/// heartbeating and recording nothing; the service relaunches one that exits.
pub fn spawn<F>(
    make: F,
    spool: SharedSpool,
    device_id: String,
    tier: CaptureTier,
    policy: CapturePolicy,
    clock: Clock,
    waker: Arc<Waker>,
) -> std::io::Result<AudioHandle>
where
    F: FnOnce() -> Box<dyn CaptureFactory> + Send + 'static,
{
    let (commands, rx) = std::sync::mpsc::channel();
    let outbox = Arc::<Mutex<Outbox>>::default();
    let theirs = outbox.clone();
    std::thread::Builder::new().name("capture".into()).stack_size(1 << 20).spawn(move || {
        let _guard = AbortOnPanic;
        crate::power::set_audio_thread_priority();
        let mut l = CaptureLoop::new(make(), spool, device_id, tier, policy);
        l.run(&rx, clock, &theirs, &waker);
    })?;
    Ok(AudioHandle { commands, outbox, closed: AtomicBool::new(false) })
}

struct AbortOnPanic;

impl Drop for AbortOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::abort();
        }
    }
}

/// What to do until the next [`CaptureLoop::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Streams are open: come back when there is audio.
    Audio,
    /// Nothing is open.
    Idle(Duration),
}

/// Where a stream is, or should be, connected.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    device: DeviceId,
    pid: u32,
}

/// Exponential delay between attempts at something that keeps failing.
#[derive(Debug, Default)]
struct Retry {
    at_ms: u64,
    delay_ms: u64,
}

impl Retry {
    fn due(&self, now_ms: u64) -> bool {
        now_ms >= self.at_ms
    }
    /// Returns whether this is the first failure in a row.
    fn failed(&mut self, now_ms: u64) -> bool {
        let first = self.delay_ms == 0;
        self.delay_ms = (self.delay_ms * 2).clamp(RETRY_FIRST_MS, RETRY_MAX_MS);
        self.at_ms = now_ms + self.delay_ms;
        first
    }
    fn reset(&mut self) {
        *self = Retry::default();
    }
}

/// One channel's device.
struct Stream {
    channel: Channel,
    direction: Direction,
    open: Option<Open>,
    /// Read but not yet processed. Its first sample is for the pipeline's clock or for
    /// `gap_to`, whichever is later.
    pending: VecDeque<i16>,
    /// This channel has no audio for the time before this.
    gap_to: u64,
    retry: Retry,
    /// When the device was lost, until it is back.
    lost_at: Option<u64>,
}

struct Open {
    handle: StreamHandle,
    target: Target,
    opened_ms: u64,
    origin: Origin,
    /// Samples read since the origin.
    read: u64,
}

/// The time of a stream's first sample.
///
/// A source places samples by the clock and delivers them when it can, so this and a
/// count say when any sample was heard. When it arrived does not.
#[derive(Debug, Clone, Copy)]
enum Origin {
    Known(u64),
    /// Its own opening, or that of the stream beside it if the source treats the two as
    /// one capture. Its first samples tell.
    Either { own: u64, shared: u64 },
    /// It stopped answering, and may have started its count again.
    Unknown,
}

enum Slot {
    Audio,
    Gap,
    Wait,
}

impl Stream {
    fn new(channel: Channel, direction: Direction) -> Self {
        Stream {
            channel,
            direction,
            open: None,
            pending: VecDeque::new(),
            gap_to: 0,
            retry: Retry::default(),
            lost_at: None,
        }
    }

    /// What this channel has for the 20 ms starting at `clock`.
    fn slot(&self, clock: u64) -> Slot {
        if clock < self.gap_to {
            Slot::Gap
        } else if self.pending.len() >= FRAME_SAMPLES {
            Slot::Audio
        } else {
            Slot::Wait
        }
    }

    /// The time up to which this channel is accounted for.
    fn end_ms(&self, clock: u64) -> u64 {
        clock.max(self.gap_to) + self.pending.len() as u64 / SAMPLES_PER_MS
    }

    /// Samples have been appended to `pending`, the last `n` of them new. Put them where
    /// they belong in time.
    fn place(&mut self, n: usize, clock: u64, now_ms: u64) {
        let Some(open) = self.open.as_mut() else { return };
        let arrived = now_ms.saturating_sub((open.read + n as u64) / SAMPLES_PER_MS);
        let origin = match open.origin {
            Origin::Known(at) => at,
            Origin::Either { own, shared } if own.abs_diff(shared) < ORIGIN_CLEAR_MS => shared,
            Origin::Either { own, shared } => {
                if arrived.abs_diff(own) < arrived.abs_diff(shared) { own } else { shared }
            }
            Origin::Unknown => arrived,
        };
        open.origin = Origin::Known(origin);

        let start = origin * SAMPLES_PER_MS + open.read;
        open.read += n as u64;
        let old = self.pending.len() - n;
        let expected = clock.max(self.gap_to) * SAMPLES_PER_MS + old as u64;
        if start < expected {
            // For time that has been accounted for without it.
            let late = ((expected - start) as usize).min(n);
            self.pending.drain(old..old + late);
        } else if start > expected {
            // Only ever the first samples of a stream, so nothing is queued before them.
            // Whole frames are skipped; the rest is made up, so that a frame is still one
            // 20 ms slice of the pipeline's clock.
            let ahead = start - expected;
            let rest = ahead % FRAME_SAMPLES as u64;
            self.gap_to = clock.max(self.gap_to) + (ahead - rest) / SAMPLES_PER_MS;
            for _ in 0..rest {
                self.pending.push_front(0);
            }
        }
    }

    fn close(&mut self, source: &mut dyn CaptureSource) {
        if let Some(open) = self.open.take() {
            let _ = source.close(open.handle);
        }
        // Freed, not cleared: this is what an idle agent does not hold on to.
        self.pending = VecDeque::new();
    }

    fn describe(&self) -> &'static str {
        match self.channel {
            Channel::Far => "far",
            Channel::Near => "near",
        }
    }
}

/// Everything the capture thread does, one step at a time and on whatever clock it is
/// given, so that a shift can be simulated in a second.
pub struct CaptureLoop {
    monitor: Option<Box<dyn CallMonitor>>,
    /// The monitor was built with settings that have since changed.
    monitor_stale: bool,
    source: Option<Box<dyn CaptureSource>>,
    pipeline: Pipeline,
    policy: CapturePolicy,
    configured_tier: CaptureTier,
    tier: Option<CaptureTier>,
    signal: CallSignal,
    /// The application capture is, or was last, open for.
    app_name: Option<String>,
    next_poll_ms: u64,
    monitor_retry: Retry,
    /// When the monitor last answered.
    monitor_ok_ms: u64,
    source_retry: Retry,
    near: Stream,
    far: Stream,
    /// The pinned devices have changed, so what is open has to be chosen again.
    repin: bool,
    /// Who capture is allowed for. `None` while it is not.
    allowed: Option<String>,
    /// Capture is blocked because the headset is not there, rather than by the identity
    /// gate.
    device_missing: bool,
    missing_retry: Retry,
    /// Who has switched the microphone off, at the last look.
    denied: Option<Denied>,
    next_access_check_ms: u64,
    /// What is wrong with the call an application is on.
    failing: Option<Failure>,
    /// What was wrong with the last one, until another is recorded.
    last_failed: Option<Failure>,
    events: Vec<ClientEvent>,
    scratch: Box<[i16]>,
    /// Streams have been open since memory was last given back.
    warm: bool,
    factory: Box<dyn CaptureFactory>,
}

impl CaptureLoop {
    pub fn new(
        factory: Box<dyn CaptureFactory>,
        spool: SharedSpool,
        device_id: String,
        tier: CaptureTier,
        policy: CapturePolicy,
    ) -> Self {
        CaptureLoop {
            monitor: None,
            monitor_stale: false,
            source: None,
            pipeline: Pipeline::new(spool, device_id, tier, policy.vad),
            policy,
            configured_tier: tier,
            tier: None,
            signal: CallSignal::default(),
            app_name: None,
            next_poll_ms: 0,
            monitor_retry: Retry::default(),
            monitor_ok_ms: 0,
            source_retry: Retry::default(),
            near: Stream::new(Channel::Near, Direction::Capture),
            far: Stream::new(Channel::Far, Direction::Render),
            repin: false,
            allowed: None,
            device_missing: false,
            missing_retry: Retry::default(),
            denied: None,
            next_access_check_ms: 0,
            failing: None,
            last_failed: None,
            events: Vec::new(),
            scratch: vec![0; SAMPLE_RATE as usize / 10].into_boxed_slice(),
            warm: false,
            factory,
        }
    }

    fn run(&mut self, rx: &Receiver<Command>, clock: Clock, outbox: &Mutex<Outbox>, waker: &Waker) {
        loop {
            loop {
                match rx.try_recv() {
                    Ok(cmd) => self.handle(cmd, clock.now()),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return self.stop(clock.now()),
                }
            }
            let wait = self.step(clock.now());
            self.publish(outbox, waker);
            match wait {
                Wait::Audio => {
                    std::thread::sleep(GATHER);
                    if let Some(s) = self.source.as_mut() {
                        s.wait_ready(READY);
                    }
                }
                Wait::Idle(d) => match rx.recv_timeout(d) {
                    Ok(cmd) => self.handle(cmd, clock.now()),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return self.stop(clock.now()),
                },
            }
        }
    }

    fn stop(&mut self, now: Now) {
        self.pipeline.set_now(now);
        self.block(BlockReason::Shutdown, now);
    }

    fn publish(&mut self, outbox: &Mutex<Outbox>, waker: &Waker) {
        let status = self.status();
        let events = self.take_events();
        let mut out = outbox.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = out.status != status || !events.is_empty();
        out.status = status;
        out.events.extend(events);
        drop(out);
        if changed {
            waker.wake();
        }
    }

    pub fn handle(&mut self, cmd: Command, now: Now) {
        self.pipeline.set_now(now);
        match cmd {
            Command::Configure(policy) => {
                self.monitor_stale |= policy.softphone != self.policy.softphone;
                if policy.pinned_devices != self.policy.pinned_devices {
                    // Re-resolved from scratch; an open call carries on in the new place.
                    self.missing_retry.reset();
                    self.repin = true;
                }
                self.pipeline.set_vad(policy.vad);
                self.policy = *policy;
            }
            Command::Allow { user_uid } => {
                if self.allowed.as_ref().is_some_and(|user| *user != user_uid) {
                    // Nothing captured for one person may reach another's record.
                    self.block(BlockReason::SignedOut, now);
                }
                if !self.device_missing {
                    self.pipeline.allow(&user_uid);
                }
                self.allowed = Some(user_uid);
                self.next_poll_ms = 0;
                // Before the widget can say that it is ready.
                self.next_access_check_ms = 0;
                self.check_access(now);
            }
            Command::Block { reason, done } => {
                self.block(reason, now);
                let _ = done.send(());
            }
        }
    }

    fn block(&mut self, reason: BlockReason, now: Now) {
        // What the devices have already delivered belongs to the call being closed.
        self.read(now);
        self.process(now);
        self.allowed = None;
        self.signal = CallSignal::default();
        self.device_missing = false;
        self.pipeline.block(reason);
        self.close_streams();
        match self.failing.take() {
            // The next person's calls are not to blame.
            _ if reason == BlockReason::SignedOut => self.last_failed = None,
            None => {}
            failed => self.last_failed = failed,
        }
    }

    pub fn step(&mut self, now: Now) -> Wait {
        self.pipeline.set_now(now);
        self.check_access(now);
        self.poll(now);

        if self.streaming() || self.pipeline.is_keeping() {
            self.read(now);
            self.process(now);
            self.fill_stalls(now);
            self.process(now);
        } else {
            self.pipeline.skip_to(now.mono_ms);
        }

        self.reconcile(now);
        self.settle_failure();
        if self.streaming() {
            if !std::mem::replace(&mut self.warm, true) {
                crate::power::capturing();
            }
            Wait::Audio
        } else {
            if std::mem::take(&mut self.warm) {
                crate::power::went_idle();
            }
            Wait::Idle(Duration::from_millis(
                self.next_poll_ms.saturating_sub(now.mono_ms).clamp(1, POLL_MS),
            ))
        }
    }

    fn streaming(&self) -> bool {
        self.near.open.is_some() || self.far.open.is_some()
    }

    pub fn status(&self) -> AudioStatus {
        let state = self.pipeline.state();
        let refused = |f: Option<Failure>| f.is_some_and(|f| f.fault == Fault::AccessDenied);
        let mut microphone_settings = false;
        let problem = if self.pipeline.is_failing_to_store() {
            Some("Recordings cannot be saved on this computer")
        } else if let Some(by) = self.denied.filter(|_| self.pipeline.call_id().is_none()) {
            microphone_settings = by != Denied::Policy;
            Some(denied_message(by))
        } else if let Some(failure) = self.failing.filter(|_| !self.device_missing) {
            microphone_settings = refused(self.failing);
            Some(failure.now())
        } else if self.near.open.is_none() && self.near.retry.delay_ms > 0 {
            Some("The microphone could not be opened")
        } else if self.allowed.is_some() && self.monitor_retry.delay_ms > 0 {
            Some("Calls cannot be detected on this computer")
        } else {
            microphone_settings = refused(self.last_failed);
            None
        };
        AudioStatus {
            state,
            block_reason: self.pipeline.block_reason(),
            call_id: self.pipeline.call_id().map(str::to_string),
            tier: Some(self.tier.unwrap_or(self.configured_tier)),
            problem,
            last_call_problem: self.last_failed.map(Failure::message),
            microphone_settings,
            app_on_call: self.signal.mic_active(),
            device_present: !self.device_missing,
            last_call_unix_ms: self.pipeline.last_call_unix_ms(),
        }
    }

    pub fn take_events(&mut self) -> Vec<ClientEvent> {
        let mut events = std::mem::take(&mut self.events);
        events.extend(self.pipeline.take_events());
        events
    }

    // ---------------------------------------------------- whether recording is possible

    /// See whether Windows lets applications use the microphone, so that a PC on which it
    /// does not says so before a call is lost to it.
    fn check_access(&mut self, now: Now) {
        let t = now.mono_ms;
        if self.allowed.is_none() || t < self.next_access_check_ms {
            return;
        }
        self.next_access_check_ms = t + ACCESS_CHECK_MS;
        let denied = self.factory.microphone_denied();
        if denied == self.denied {
            return;
        }
        match denied {
            Some(by) => {
                tracing::warn!(?by, "Windows does not let applications use the microphone");
                self.event(EventKind::CaptureError, t, "microphone_access_denied");
            }
            None => {
                tracing::info!("applications may use the microphone again");
                // Somebody has just put it right, perhaps because of a call going on now.
                self.near.retry.reset();
                self.last_failed = self.last_failed.filter(|f| f.fault != Fault::AccessDenied);
            }
        }
        self.denied = denied;
    }

    fn failed(&mut self, fault: Fault) {
        let cut = self.pipeline.call_id().is_some();
        // The first thing to go wrong, except that a call with no other side is still a
        // record and a call with no microphone is not.
        let worse = |f: Failure| f.fault == Fault::OtherSide && fault != Fault::OtherSide;
        if self.failing.map_or(true, worse) {
            self.failing = Some(Failure { fault, cut });
        }
    }

    /// Remember what was wrong with a call when it is over, and forget it once one is
    /// recorded.
    fn settle_failure(&mut self) {
        if !self.signal.mic_active() {
            self.last_failed = self.failing.take().or(self.last_failed);
        } else if self.failing.is_none() && self.pipeline.call_id().is_some() {
            self.last_failed = None;
        }
    }

    // ----------------------------------------------------------- the call monitor

    fn poll(&mut self, now: Now) {
        let t = now.mono_ms;
        if t < self.next_poll_ms {
            return;
        }
        self.next_poll_ms = t + POLL_MS;
        // Nobody to record for: do not even look.
        if self.allowed.is_none() {
            return;
        }

        // The monitor remembers which application it settled on, so it is not replaced in
        // the middle of a call.
        if self.monitor_stale && !self.pipeline.is_keeping() {
            self.monitor_stale = false;
            self.monitor = None;
        }
        if self.monitor.is_none() && self.monitor_retry.due(t) {
            match self.factory.monitor(&self.policy.softphone) {
                Ok(m) => self.monitor = Some(m),
                Err(e) => self.monitor_failed(t, &e.to_string()),
            }
        }
        match self.monitor.as_mut().map(|m| m.poll()) {
            Some(Ok(signal)) => {
                self.monitor_ok_ms = t;
                self.monitor_retry.reset();
                self.signal = signal;
            }
            // Nobody could say, which is not the same as a hangup.
            Some(Err(e)) => self.monitor_failed(t, &e.to_string()),
            None => {}
        }
        // No record is begun on a guess, so the longer grace is for one that is open.
        let grace = match self.pipeline.call_id() {
            Some(_) => MONITOR_GRACE_IN_CALL_MS,
            None => MONITOR_GRACE_MS,
        };
        if t.saturating_sub(self.monitor_ok_ms) > grace {
            if self.signal.mic_active() {
                self.read(now);
                self.process(now);
                self.pipeline.lose_sight();
            }
            self.signal = CallSignal::default();
        }
        if let Some(name) = self.signal.app.as_ref().map(|a| a.process_name.clone()) {
            // Another application has the call now, so it is another call. Two borrowers in
            // one record would put one's findings on the other; an app that hands its own
            // call to a different program costs a second record instead. A change of `pid`
            // alone is the same application seen from further up its process tree.
            let other = self.app_name.as_ref().is_some_and(|n| *n != name);
            if other && self.pipeline.wants_audio() {
                self.read(now);
                self.process(now);
                self.pipeline.hang_up();
            }
            self.app_name = Some(name);
        }
        self.pipeline.on_session(self.signal.mic_active(), self.signal.rendering);
    }

    fn monitor_failed(&mut self, t: u64, why: &str) {
        if self.monitor_retry.failed(t) {
            tracing::error!(error = why, "calls cannot be detected");
            self.event(EventKind::CaptureError, t, "call_monitor_failed");
        }
    }

    fn event(&mut self, kind: EventKind, t: u64, detail: &str) {
        self.events.push(ClientEvent::new(kind, t).with_detail(detail.into()));
    }

    // --------------------------------------------------------------- the devices

    /// Open, close and move streams until they match what the detector and the call
    /// signal ask for.
    fn reconcile(&mut self, now: Now) {
        let t = now.mono_ms;
        if self.device_missing {
            if self.signal.mic_active() {
                self.failed(Fault::Headset);
            }
            self.look_for_device(t);
            return;
        }
        if !self.pipeline.wants_audio() {
            self.close_streams();
            return;
        }
        if let Some(at) = self.near.lost_at {
            let in_call = self.pipeline.call_id().is_some();
            if in_call && t.saturating_sub(at) >= DEVICE_GRACE_MS {
                return self.device_is_missing(t);
            }
        }
        // While the application has let go, the devices it was using stay open.
        let Some(app) = self.signal.app.clone() else { return };
        if self.source.is_none() {
            if !self.source_retry.due(t) {
                return;
            }
            match self.factory.source() {
                Ok(s) => {
                    self.source = Some(s);
                    self.source_retry.reset();
                }
                Err(e) => {
                    self.failed(Fault::Source);
                    if self.source_retry.failed(t) {
                        open_failed_log("no_capture_source", &e.to_string());
                        self.event(EventKind::CaptureError, t, "capture_source_failed");
                    }
                    return;
                }
            }
        }

        let pinned = !self.policy.pinned_devices.is_empty();
        let (near, far) = if !pinned {
            // Exactly the endpoints the application itself is using, wherever it moves.
            // Never the system default: on tier B that records whatever else is playing.
            (Some(app.mic_endpoint.clone()), app.render_endpoint.clone())
        } else {
            let settled = |s: &Stream| {
                s.open.as_ref().filter(|_| !self.repin).map(|o| o.target.device.clone())
            };
            match (settled(&self.near), settled(&self.far)) {
                (Some(n), Some(f)) => (Some(n), Some(f)),
                // Do not list the machine's devices three times a second while one is
                // failing to open.
                _ if !self.near.retry.due(t) || (self.near.open.is_some() && !self.far.retry.due(t)) => return,
                _ => {
                    let devices = self
                        .source
                        .as_ref()
                        .and_then(|s| s.enumerate().ok())
                        .unwrap_or_default();
                    let pick = |d| {
                        resolve_pinned(&self.policy.pinned_devices, &devices, d).map(|d| d.id.clone())
                    };
                    (pick(Direction::Capture), pick(Direction::Render))
                }
            }
        };
        let Some(near) = near else {
            // Mid-call it may be back in a moment; `lost_at` counts that down.
            if self.near.lost_at.is_none() || self.pipeline.call_id().is_none() {
                self.device_is_missing(t);
            } else {
                self.near.retry.failed(t);
            }
            return;
        };
        if pinned && far.is_none() && self.pipeline.call_id().is_none() {
            return self.device_is_missing(t);
        }

        if far.is_none() && pinned {
            self.far.retry.failed(t);
        }
        self.repin = false;
        if let Some(source) = self.source.as_mut() {
            source.set_call_app(Some(&app));
        }
        self.connect(Channel::Near, Target { device: near, pid: app.pid }, now);
        // The agent's side is what decides when a call ends, so without it there is
        // nothing to record against.
        if self.near.open.is_none() {
            return;
        }
        if let Some(far) = far {
            self.connect(Channel::Far, Target { device: far, pid: app.pid }, now);
        }
    }

    fn connect(&mut self, channel: Channel, target: Target, now: Now) {
        let t = now.mono_ms;
        // Tier A follows the application wherever it plays; everything else is a device.
        let by_process = channel == Channel::Far && self.tier == Some(CaptureTier::A);
        let (stream, beside) = match channel {
            Channel::Near => (&mut self.near, &self.far),
            Channel::Far => (&mut self.far, &self.near),
        };
        let beside = beside.open.as_ref().map(|o| (o.opened_ms, o.origin));
        let first = beside.is_none() && stream.open.is_none();
        let Some(source) = self.source.as_mut() else { return };
        let settled = stream.open.as_ref().is_some_and(|o| {
            if by_process { o.target.pid == target.pid } else { o.target.device == target.device }
        });
        if settled || !stream.retry.due(t) {
            return;
        }
        if stream.open.is_some() {
            tracing::info!(channel = stream.describe(), "following the application");
        }
        stream.close(source.as_mut());
        match source.open(&target.device, stream.direction) {
            Ok(handle) => {
                let origin = match beside {
                    None => Origin::Known(t),
                    // Beside a stream just opened it starts where that one did.
                    Some((_, Origin::Known(shared) | Origin::Either { shared, .. })) => {
                        Origin::Either { own: t, shared }
                    }
                    Some((opened_ms, Origin::Unknown)) => {
                        Origin::Either { own: t, shared: opened_ms }
                    }
                };
                stream.open = Some(Open { handle, target, opened_ms: t, origin, read: 0 });
                stream.retry.reset();
                stream.gap_to = t;
                if stream.lost_at.take().is_some() {
                    let what = stream.describe();
                    self.event(EventKind::DeviceRestored, t, what);
                }
                // The microphone comes first, so with the other side everything is there.
                if self.failing.is_some_and(|f| channel == Channel::Far || f.fault != Fault::OtherSide) {
                    self.failing = None;
                }
            }
            Err(e) => {
                let what = stream.describe();
                let first = stream.retry.failed(t);
                self.failed(match (channel, &e) {
                    (Channel::Far, _) => Fault::OtherSide,
                    (Channel::Near, CaptureError::AccessDenied(_)) => Fault::AccessDenied,
                    (Channel::Near, _) => Fault::Microphone,
                });
                if first {
                    open_failed_log(what, &e.to_string());
                    let detail = match channel {
                        Channel::Near => "microphone_open_failed",
                        Channel::Far => "loopback_open_failed",
                    };
                    self.event(EventKind::CaptureError, t, detail);
                }
                return;
            }
        }
        if first && !self.pipeline.is_keeping() {
            self.pipeline.skip_to(t);
        }
        if channel == Channel::Far {
            self.note_tier(t);
        }
    }

    /// Record which tier the far stream really got.
    fn note_tier(&mut self, t: u64) {
        let got = match self.source.as_ref().and_then(|s| s.effective_tier()) {
            Some(sentinel_capture::tier::CaptureTier::A) => CaptureTier::A,
            Some(sentinel_capture::tier::CaptureTier::B) => CaptureTier::B,
            None => self.configured_tier,
        };
        let before = self.tier.replace(got).unwrap_or(self.configured_tier);
        self.pipeline.set_tier(got);
        if before == CaptureTier::A && got == CaptureTier::B {
            tracing::warn!("process loopback is not available; capturing the endpoint instead");
            self.event(EventKind::TierDowngrade, t, "process_loopback_unavailable");
        }
    }

    fn device_is_missing(&mut self, t: u64) {
        tracing::warn!(
            target: telemetry::TARGET,
            event = telemetry::event::CAPTURE_OPEN_FAILED,
            reason = "device_missing",
            "the audio device is not present"
        );
        if self.near.lost_at.is_none() {
            self.event(EventKind::DeviceLost, t, "near");
        }
        self.failed(Fault::Headset);
        self.device_missing = true;
        self.missing_retry.reset();
        self.missing_retry.failed(t);
        self.pipeline.block(BlockReason::PinnedDeviceMissing);
        self.close_streams();
    }

    /// Blocked for want of a device: is it back?
    fn look_for_device(&mut self, t: u64) {
        if !self.missing_retry.due(t) {
            return;
        }
        let devices = self.source.as_ref().and_then(|s| s.enumerate().ok()).unwrap_or_default();
        let present = if self.policy.pinned_devices.is_empty() {
            // The application's own device: gone if it still names one that is not there.
            self.signal.app.as_ref().map_or(true, |a| devices.iter().any(|d| d.id == a.mic_endpoint))
        } else {
            [Direction::Capture, Direction::Render]
                .into_iter()
                .all(|d| resolve_pinned(&self.policy.pinned_devices, &devices, d).is_some())
        };
        if !present {
            self.missing_retry.failed(t);
            return;
        }
        self.device_missing = false;
        self.missing_retry.reset();
        self.event(EventKind::DeviceRestored, t, "near");
        if let Some(user) = &self.allowed {
            self.pipeline.allow(user);
        }
        self.next_poll_ms = t;
    }

    fn close_streams(&mut self) {
        if let Some(source) = self.source.as_mut() {
            for s in [&mut self.near, &mut self.far] {
                s.close(source.as_mut());
            }
        }
        for s in [&mut self.near, &mut self.far] {
            s.retry.reset();
            s.lost_at = None;
        }
    }

    // ----------------------------------------------------------------- the audio

    fn read(&mut self, now: Now) {
        let Some(source) = self.source.as_mut() else { return };
        let clock = self.pipeline.clock_ms();
        for stream in [&mut self.near, &mut self.far] {
            let Some(h) = stream.open.as_ref().map(|o| o.handle) else { continue };
            let before = stream.pending.len();
            let result = loop {
                match source.read_frames(h, &mut self.scratch) {
                    Ok(0) => break Ok(()),
                    Ok(n) => stream.pending.extend(&self.scratch[..n]),
                    Err(e) => break Err(e),
                }
            };
            let n = stream.pending.len() - before;
            if n > 0 {
                stream.place(n, clock, now.mono_ms);
            }
            if let Ok(true) = source.take_discontinuity(h) {
                self.pipeline.mark_gap(stream.channel);
            }
            if let Err(e) = result {
                stream.close(source.as_mut());
                stream.retry.reset();
                // Reported once per loss, not once per failed attempt to get it back.
                if stream.lost_at.replace(now.mono_ms).is_none() {
                    let invalidated = matches!(e, CaptureError::DeviceInvalidated);
                    tracing::warn!(channel = stream.describe(), error = %e, "the audio stream was lost");
                    let (kind, detail) = if invalidated {
                        (EventKind::DeviceLost, stream.describe())
                    } else {
                        (EventKind::CaptureError, "stream_failed")
                    };
                    self.events
                        .push(ClientEvent::new(kind, now.mono_ms).with_detail(detail.into()));
                }
            }
        }
    }

    /// Feed the pipeline every frame both channels can account for.
    fn process(&mut self, now: Now) {
        let mut far_buf = [0i16; FRAME_SAMPLES];
        let mut near_buf = [0i16; FRAME_SAMPLES];
        while self.pipeline.wants_audio() {
            let clock = self.pipeline.clock_ms();
            for s in [&mut self.near, &mut self.far] {
                if s.open.is_none() {
                    s.gap_to = now.mono_ms;
                }
            }
            // Both settled before either is taken from.
            let (far, near) = match (self.far.slot(clock), self.near.slot(clock)) {
                (Slot::Wait, _) | (_, Slot::Wait) => return,
                (far, near) => (matches!(far, Slot::Audio), matches!(near, Slot::Audio)),
            };
            let far = far.then(|| take_frame(&mut self.far.pending, &mut far_buf));
            let near = near.then(|| take_frame(&mut self.near.pending, &mut near_buf));
            self.pipeline.push_frame(far, near);
        }
    }

    /// Give up waiting for audio that is not coming.
    fn fill_stalls(&mut self, now: Now) {
        let t = now.mono_ms;
        let clock = self.pipeline.clock_ms();
        if !self.pipeline.is_keeping() && t.saturating_sub(clock) > SKIP_MS {
            for s in [&mut self.near, &mut self.far] {
                s.pending.clear();
                s.gap_to = t;
                if let Some(open) = s.open.as_mut() {
                    open.origin = Origin::Unknown;
                    open.read = 0;
                }
            }
            self.pipeline.skip_to(t);
            return;
        }
        for s in [&mut self.near, &mut self.far] {
            let end = s.end_ms(clock);
            if let Some(open) = s.open.as_mut().filter(|_| end + STALL_MS < t) {
                open.origin = Origin::Unknown;
                open.read = 0;
                s.pending.clear();
                s.gap_to = t;
            }
        }
    }
}

fn take_frame<'a>(from: &mut VecDeque<i16>, buf: &'a mut [i16; FRAME_SAMPLES]) -> &'a [i16] {
    for (slot, sample) in buf.iter_mut().zip(from.drain(..FRAME_SAMPLES)) {
        *slot = sample;
    }
    buf
}

fn open_failed_log(reason: &str, error: &str) {
    tracing::warn!(
        target: telemetry::TARGET,
        event = telemetry::event::CAPTURE_OPEN_FAILED,
        reason,
        error,
        "capture could not be opened"
    );
}
