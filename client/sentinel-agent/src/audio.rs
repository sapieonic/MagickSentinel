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
use sentinel_capture::device::{resolve_pinned, DeviceId, Direction};
use sentinel_capture::source::{CaptureError, CaptureSource, StreamHandle};
use sentinel_capture::{FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};
use sentinel_core::config::{PinnedDevice, Policy, SoftphoneConfig, VadConfig};
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::{CaptureTier, Channel};
use sentinel_core::state::{BlockReason, CallState};
use sentinel_service::telemetry;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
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

/// An open stream this far behind real time has lost audio, not delayed it. The time is
/// filled with silence so that the other channel can go on.
const STALL_MS: u64 = 500;

/// A stream this far ahead of real time is a device clock running fast, or late audio for
/// time that has been filled already. The excess is dropped.
const MAX_AHEAD_MS: u64 = 250;

/// More than this unaccounted for, with no call open, is skipped rather than filled: the
/// machine was asleep.
const SKIP_MS: u64 = 2_000;

/// Most audio read from one stream before the other gets a turn: two seconds.
const MAX_READ_SAMPLES: usize = 2 * SAMPLE_RATE as usize;

/// How long a call survives its microphone. Shorter than the detector's ten seconds of
/// silence, so the record says the device was lost rather than that the agent went quiet.
const DEVICE_GRACE_MS: u64 = 8_000;

/// How long the monitor may fail before its last answer stops being believed.
const MONITOR_GRACE_MS: u64 = 5_000;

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
            app_on_call: false,
            device_present: true,
            last_call_unix_ms: None,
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
}

impl AudioHandle {
    pub fn configure(&self, policy: CapturePolicy) {
        let _ = self.commands.send(Command::Configure(Box::new(policy)));
    }

    pub fn allow(&self, user_uid: &str) {
        let _ = self.commands.send(Command::Allow { user_uid: user_uid.into() });
    }

    /// Stop capture, and wait until it has stopped. Returns false if the thread did not
    /// answer in time.
    pub fn block(&self, reason: BlockReason, timeout: Duration) -> bool {
        let (done, wait) = std::sync::mpsc::channel();
        self.commands.send(Command::Block { reason, done }).is_ok()
            && wait.recv_timeout(timeout).is_ok()
    }

    pub fn status(&self) -> AudioStatus {
        self.outbox.lock().unwrap_or_else(PoisonError::into_inner).status.clone()
    }

    pub fn take_events(&self) -> Vec<ClientEvent> {
        std::mem::take(&mut self.outbox.lock().unwrap_or_else(PoisonError::into_inner).events)
    }

    /// A handle with nothing behind it, for a machine that cannot capture at all.
    pub fn detached() -> Self {
        AudioHandle { commands: std::sync::mpsc::channel().0, outbox: Arc::default() }
    }

    /// [`AudioHandle::detached`], with the commands readable and the status settable.
    #[cfg(test)]
    pub(crate) fn scripted() -> (Self, Receiver<Command>, impl Fn(AudioStatus)) {
        let (commands, rx) = std::sync::mpsc::channel();
        let outbox = Arc::<Mutex<Outbox>>::default();
        let set = outbox.clone();
        (AudioHandle { commands, outbox }, rx, move |s| set.lock().unwrap().status = s)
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
    Ok(AudioHandle { commands, outbox })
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
    open: Option<(StreamHandle, Target)>,
    /// Read but not yet processed. Only ever audio from after `gap_to`.
    pending: VecDeque<i16>,
    /// This channel has no audio for the time before this.
    gap_to: u64,
    /// Opened, and nothing read yet.
    fresh: bool,
    retry: Retry,
    /// When the device was lost, until it is back.
    lost_at: Option<u64>,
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
            fresh: false,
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
        clock.max(self.gap_to) + self.pending.len() as u64 * 1_000 / u64::from(SAMPLE_RATE)
    }

    fn close(&mut self, source: &mut dyn CaptureSource) {
        if let Some((h, _)) = self.open.take() {
            let _ = source.close(h);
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
    source: Option<Box<dyn CaptureSource>>,
    pipeline: Pipeline,
    policy: CapturePolicy,
    configured_tier: CaptureTier,
    tier: Option<CaptureTier>,
    signal: CallSignal,
    next_poll_ms: u64,
    monitor_retry: Retry,
    /// When the monitor last answered.
    monitor_ok_ms: u64,
    source_retry: Retry,
    near: Stream,
    far: Stream,
    /// Who capture is allowed for. `None` while it is not.
    allowed: Option<String>,
    /// Capture is blocked because the headset is not there, rather than by the identity
    /// gate.
    device_missing: bool,
    missing_retry: Retry,
    events: Vec<ClientEvent>,
    scratch: Box<[i16]>,
    /// Streams have been open since memory was last given back.
    warm: bool,
    /// Last, so that it is dropped last: it holds the thread's COM initialisation, which
    /// the monitor and the source need until they are gone.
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
            source: None,
            pipeline: Pipeline::new(spool, device_id, tier, policy.vad),
            policy,
            configured_tier: tier,
            tier: None,
            signal: CallSignal::default(),
            next_poll_ms: 0,
            monitor_retry: Retry::default(),
            monitor_ok_ms: 0,
            source_retry: Retry::default(),
            near: Stream::new(Channel::Near, Direction::Capture),
            far: Stream::new(Channel::Far, Direction::Render),
            allowed: None,
            device_missing: false,
            missing_retry: Retry::default(),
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
        let (done, _) = std::sync::mpsc::channel();
        self.handle(Command::Block { reason: BlockReason::Shutdown, done }, now);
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
                if policy.softphone != self.policy.softphone {
                    self.monitor = None;
                }
                if policy.pinned_devices != self.policy.pinned_devices {
                    // Re-resolved from scratch; an open call carries on in the new place.
                    self.missing_retry.reset();
                    for s in [&mut self.near, &mut self.far] {
                        if let Some((_, target)) = s.open.as_mut() {
                            target.pid = 0;
                        }
                    }
                }
                self.pipeline.set_vad(policy.vad);
                self.policy = *policy;
            }
            Command::Allow { user_uid } => {
                if !self.device_missing {
                    self.pipeline.allow(&user_uid);
                }
                self.allowed = Some(user_uid);
                self.next_poll_ms = 0;
            }
            Command::Block { reason, done } => {
                // What the devices have already delivered belongs to the call being closed.
                self.read(now);
                self.process(now);
                self.allowed = None;
                self.signal = CallSignal::default();
                self.device_missing = false;
                self.pipeline.block(reason);
                self.close_streams();
                let _ = done.send(());
            }
        }
    }

    pub fn step(&mut self, now: Now) -> Wait {
        self.pipeline.set_now(now);
        self.poll(now);

        if self.streaming() || self.pipeline.call_id().is_some() {
            self.read(now);
            self.process(now);
            self.fill_stalls(now);
            self.process(now);
        } else {
            self.pipeline.skip_to(now.mono_ms);
        }

        self.reconcile(now);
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
        let problem = if self.pipeline.is_failing_to_store() {
            Some("Recordings cannot be saved on this computer")
        } else if self.near.open.is_none() && self.near.retry.delay_ms > 0 {
            Some("The microphone could not be opened")
        } else if self.monitor.is_none() && self.allowed.is_some() && self.monitor_retry.delay_ms > 0 {
            Some("Calls cannot be detected on this computer")
        } else {
            None
        };
        AudioStatus {
            state,
            block_reason: self.pipeline.block_reason(),
            call_id: self.pipeline.call_id().map(str::to_string),
            tier: Some(self.tier.unwrap_or(self.configured_tier)),
            problem,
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
            Some(Err(e)) => {
                self.monitor = None;
                self.monitor_failed(t, &e.to_string());
            }
            None => {}
        }
        if t.saturating_sub(self.monitor_ok_ms) > MONITOR_GRACE_MS {
            self.signal = CallSignal::default();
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
            let settled = |s: &Stream| s.open.as_ref().filter(|(_, t)| t.pid == app.pid).map(|(_, t)| t.device.clone());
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
        let first = self.near.open.is_none() && self.far.open.is_none();
        let stream = match channel {
            Channel::Near => &mut self.near,
            Channel::Far => &mut self.far,
        };
        let Some(source) = self.source.as_mut() else { return };
        if stream.open.as_ref().is_some_and(|(_, at)| *at == target) || !stream.retry.due(t) {
            return;
        }
        if stream.open.is_some() {
            tracing::info!(channel = stream.describe(), "the application moved to another device");
        }
        stream.close(source.as_mut());
        match source.open(&target.device, stream.direction) {
            Ok(h) => {
                stream.open = Some((h, target));
                stream.retry.reset();
                stream.gap_to = t;
                stream.fresh = true;
                if stream.lost_at.take().is_some() {
                    let what = stream.describe();
                    self.event(EventKind::DeviceRestored, t, what);
                }
            }
            Err(e) => {
                let what = stream.describe();
                if stream.retry.failed(t) {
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
        if first && self.pipeline.call_id().is_none() {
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
            let Some((h, _)) = stream.open else { continue };
            let mut total = 0;
            let result = loop {
                match source.read_frames(h, &mut self.scratch) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        stream.pending.extend(&self.scratch[..n]);
                        total += n;
                        if total >= MAX_READ_SAMPLES {
                            break Ok(());
                        }
                    }
                    Err(e) => break Err(e),
                }
            };
            if total > 0 && std::mem::take(&mut stream.fresh) {
                // Opening takes tens to hundreds of milliseconds, differently for each
                // channel. The first samples say when the stream really began.
                let ms = total as u64 * 1_000 / u64::from(SAMPLE_RATE);
                stream.gap_to = stream.gap_to.max(now.mono_ms.saturating_sub(ms));
            }
            let end = stream.end_ms(clock);
            let ahead = end.saturating_sub(now.mono_ms + MAX_AHEAD_MS) as usize;
            if ahead > 0 {
                let excess = ahead * SAMPLE_RATE as usize / 1_000;
                stream.pending.truncate(stream.pending.len().saturating_sub(excess));
            }
            if let Ok(true) = source.take_discontinuity(h) {
                self.pipeline.mark_gap(stream.channel);
                // What was lost is however far this leaves the channel behind, beyond the
                // few milliseconds that are always in flight.
                let behind = now.mono_ms.saturating_sub(end).min(STALL_MS);
                if behind > 60 {
                    let samples = (behind as usize - 20) * SAMPLE_RATE as usize / 1_000;
                    stream.pending.extend(std::iter::repeat(0).take(samples));
                }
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
        if self.pipeline.call_id().is_none() && t.saturating_sub(clock) > SKIP_MS {
            for s in [&mut self.near, &mut self.far] {
                s.pending.clear();
                s.gap_to = t;
            }
            self.pipeline.skip_to(t);
            return;
        }
        for s in [&mut self.near, &mut self.far] {
            if s.open.is_some() && s.end_ms(clock) + STALL_MS < t {
                s.pending.clear();
                s.gap_to = t - FRAME_MS as u64;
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
