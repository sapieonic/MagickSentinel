//! The network thread's loop: identity, uplink, heartbeat, policy and the widget.
//!
//! Two threads do the agent's work. [`crate::audio`] captures and must never wait;
//! everything that can wait is here. They share the spool and nothing else. (The main
//! thread has the widget: [`crate::ui`].) This one tells the other whether capture is allowed, and for whom, and reads
//! back what it is doing.
//!
//! The orderings that matter are kept across the two:
//!
//! * Capture is allowed only for a user the server has verified, and is stopped, with the
//!   stop acknowledged, before anything about that user changes. So audio cannot be
//!   spooled under an identity that has gone.
//! * Sign-out is stop, flush, clear the token, end the session, in that order.
//! * Revocation stops capture before the tick that learned of it ends.
//!
//! Everything it depends on is injected, so the whole of it runs in CI.

use crate::api::{ApiError, SentinelApi, ServerCommand};
use crate::audio::{AudioHandle, AudioStatus, CapturePolicy, Waker};
use crate::auth::browser::BrowserLauncher;
use crate::auth::{AuthError, AuthService, Credentials, SignOutStep, SpoolFlush};
use crate::clock::{rfc3339, Clock, Now};
use crate::heartbeat::{self, HeartbeatInputs};
use crate::identity::{IdentityGate, IdentityStatus};
use crate::ipc::ServiceClient;
use crate::pipeline::{lock, SharedSpool};
use crate::uplink::Uplink;
use crate::widget::{validate_portal_path, HostCall, WidgetShell, WidgetState};
use sentinel_core::config::Policy;
use sentinel_core::events::ClientEvent;
use sentinel_core::protocol::{CallEnd, CaptureTier, ControlMessage, EndReason};
use sentinel_core::state::{BlockReason, CallState};
use sentinel_service::ipc::codec::{HealthReport, Request};
use sentinel_service::telemetry;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long sign-out waits for the spool to drain before giving up and clearing the
/// token anyway. Long enough for a shift's backlog on a slow link; short enough that
/// an agent leaving at the end of a shift is not held at a spinner.
pub const SIGNOUT_FLUSH_DEADLINE: Duration = Duration::from_secs(30);

/// What is left of the few seconds Windows gives a process at logoff, once the call is
/// closed. Whatever does not make it uploads next time.
const SHUTDOWN_FLUSH_DEADLINE: Duration = Duration::from_millis(1_500);

/// How long to wait for the capture thread to say it has stopped.
const BLOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the browser has to come back from a sign-in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

/// The loop's pace when there is nothing to send. Anything that cannot wait this long, a
/// click or a call starting, wakes it.
const IDLE_WAIT: Duration = Duration::from_secs(5);

/// And while there is something to send but no connection to send it on.
const OFFLINE_WAIT: Duration = Duration::from_secs(1);

/// Between attempts at anything the network refused.
const RETRY_MS: u64 = 30_000;

/// How long without the server before the widget says so. Three heartbeats: one lost
/// request is not an outage.
const OFFLINE_NOTICE_MS: u64 = 3 * heartbeat::INTERVAL_MS;

const MAINTENANCE_MS: u64 = 60_000;

/// The least time after a call before an unattended PC is signed out, however short the
/// policy's own limit. A conversation can go this long without a record being open: while
/// the other side alone talks, it is written every five minutes.
const IDLE_AFTER_CALL_MS: u64 = 360_000;

/// Events kept for a heartbeat that cannot be sent. Repeats are folded together, so this
/// is a number of kinds of trouble, not of occurrences.
const MAX_EVENTS: usize = 64;

/// Static facts about this installation.
#[derive(Debug, Clone, Default)]
pub struct AgentIdentityInfo {
    pub device_id: String,
    pub os_build: String,
    pub tier: Option<CaptureTier>,
    pub agent_restarts: u32,
    /// Where the widget's links go, e.g. `https://portal.example.com`.
    pub portal_origin: Option<String>,
    /// A reason found at start-up that this machine cannot record at all, in words for
    /// the person at it. Capture stays blocked.
    pub cannot_capture: Option<&'static str>,
    /// The installation is incomplete, so that nobody can sign in: what to tell them.
    pub not_set_up: Option<String>,
}

/// What one tick did, for the caller and for tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickResult {
    pub segments_sent: usize,
    pub segments_acked: usize,
    pub heartbeat_sent: bool,
    pub signed_out: bool,
    /// The process is ending: call [`Agent::shutdown`].
    pub shutdown: bool,
    /// How long the loop may sleep before the next tick.
    pub wait: Duration,
}

/// What said this device may not record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Revocation {
    /// A 403 to a heartbeat. Later heartbeats keep asking, so an operator reinstating the
    /// device is noticed.
    Heartbeat,
    /// A `4403`, which is also the answer to a role that may not ingest. Holds until
    /// somebody signs in again.
    Ingest,
    /// `stop_capture`. Likewise.
    Command,
}

pub struct Agent {
    spool: SharedSpool,
    pub uplink: Uplink,
    auth: Arc<AuthService>,
    api: Arc<dyn SentinelApi>,
    service: Box<dyn ServiceClient>,
    browser: Arc<dyn BrowserLauncher>,
    audio: Arc<AudioHandle>,
    widget: Box<dyn WidgetShell>,
    /// The ingest socket's bearer token.
    token: Arc<Mutex<String>>,
    clock: Clock,
    waker: Arc<Waker>,
    info: AgentIdentityInfo,

    gate: IdentityGate,
    /// `None` until the server, or the service's copy of its last answer, has said what
    /// to capture. Guessing would mean guessing at the headset.
    policy: Option<Policy>,
    revoked: Option<Revocation>,
    /// Who the capture thread has been told it may record.
    allowed: Option<String>,

    sign_in: Option<std::thread::JoinHandle<Result<Credentials, AuthError>>>,
    sign_in_failed: bool,
    /// The last sign-out was not asked for: nobody was at the PC.
    left_idle: bool,
    /// When to try the stored session. `None` once that has been settled.
    restore_at: Option<u64>,
    refresh_at: u64,
    /// When it was last tried. A server that refuses every token must not turn into a loop
    /// against the IdP.
    refreshed_at: Option<u64>,
    /// The server refused the token in use.
    token_rejected: bool,
    /// `POST /v1/sessions` is still to be done.
    open_session_at: Option<u64>,
    fetch_policy_at: Option<u64>,

    /// `None` until the first heartbeat has been sent; a plain `0` cannot express
    /// "never sent" when the clock also starts at 0.
    last_heartbeat_ms: Option<u64>,
    /// The state the service was last told, whether anybody was signed in, and when.
    last_health: Option<(CallState, bool, u64)>,
    maintain_at: u64,
    /// Calls that looked abandoned at the last look, and when they were last written to.
    suspects: Vec<(String, u64)>,
    signout_deadline: Duration,
    input_idle_ms: Box<dyn Fn() -> u64 + Send>,
    events: Vec<ClientEvent>,
    posted: Option<WidgetState>,
    /// Capture state as of the previous tick, so a change is reported once.
    last_reported_state: Option<CallState>,
    last_reported_signed_in: Option<bool>,
}

/// The parts an [`Agent`] is built from.
pub struct AgentParts {
    pub spool: SharedSpool,
    pub uplink: Uplink,
    pub auth: Arc<AuthService>,
    pub api: Arc<dyn SentinelApi>,
    pub service: Box<dyn ServiceClient>,
    pub browser: Arc<dyn BrowserLauncher>,
    pub audio: Arc<AudioHandle>,
    pub widget: Box<dyn WidgetShell>,
    pub token: Arc<Mutex<String>>,
    pub clock: Clock,
    pub waker: Arc<Waker>,
    /// The service's copy of the last policy, if it ever had one.
    pub policy: Option<Policy>,
    pub info: AgentIdentityInfo,
    /// How long ago the keyboard or the mouse was last used.
    pub input_idle_ms: Box<dyn Fn() -> u64 + Send>,
}

impl Agent {
    pub fn new(p: AgentParts) -> Self {
        let grace = p.policy.as_ref().map_or_else(|| Policy::default().offline_grace_ms(), Policy::offline_grace_ms);
        let mut gate = IdentityGate::new(grace);
        // The capture thread looks for the headset itself and blocks itself without it.
        gate.set_pinned_device_present(true);
        Agent {
            spool: p.spool,
            uplink: p.uplink,
            auth: p.auth,
            api: p.api,
            service: p.service,
            browser: p.browser,
            audio: p.audio,
            widget: p.widget,
            token: p.token,
            clock: p.clock,
            waker: p.waker,
            info: p.info,
            gate,
            policy: p.policy,
            revoked: None,
            allowed: None,
            sign_in: None,
            sign_in_failed: false,
            left_idle: false,
            restore_at: Some(0),
            refresh_at: 0,
            refreshed_at: None,
            token_rejected: false,
            open_session_at: None,
            fetch_policy_at: None,
            last_heartbeat_ms: None,
            last_health: None,
            maintain_at: 0,
            suspects: Vec::new(),
            signout_deadline: SIGNOUT_FLUSH_DEADLINE,
            input_idle_ms: p.input_idle_ms,
            events: Vec::new(),
            posted: None,
            last_reported_state: None,
            last_reported_signed_in: None,
        }
    }

    /// Shorten the sign-out flush deadline. Only tests do this; a real sign-out gives
    /// the spool the full window.
    pub fn with_signout_deadline(mut self, d: Duration) -> Self {
        self.signout_deadline = d;
        self
    }

    /// Run until the user logs off.
    pub fn run(&mut self) {
        loop {
            let r = self.tick(self.clock.now());
            if r.shutdown {
                self.shutdown();
                return;
            }
            if !r.wait.is_zero() {
                self.waker.wait(r.wait);
            }
        }
    }

    /// Attach a client event to the next heartbeat.
    ///
    /// The way anything outside the capture pipeline gets a machine-state fact in front
    /// of an operator. `main` uses it for the start-up failures that block capture
    /// without a pipeline ever existing to report them, because a machine that silently
    /// never records is the product's worst failure mode and the heartbeat is where it
    /// has to show up.
    pub fn record_event(&mut self, event: ClientEvent) {
        // The same trouble again is a count, not another line. Offline for a shift, a
        // failing disk would otherwise fill memory with its own bad news.
        if let Some(e) =
            self.events.iter_mut().find(|e| e.kind == event.kind && e.detail == event.detail)
        {
            e.count = Some(e.count.unwrap_or(1).saturating_add(event.count.unwrap_or(1)));
        } else if self.events.len() < MAX_EVENTS {
            self.events.push(event);
        }
    }

    pub fn identity_status(&self, now_ms: u64) -> IdentityStatus {
        self.gate.status(now_ms)
    }

    /// Advance everything by one step. Waits only on the network.
    pub fn tick(&mut self, now: Now) -> TickResult {
        let t = now.mono_ms;
        let mut result = TickResult::default();

        for call in self.widget.drain_host_calls() {
            match call {
                HostCall::SignIn => self.start_sign_in(t),
                HostCall::SignOut => {
                    self.sign_out();
                    result.signed_out = true;
                }
                HostCall::OpenPortal { path } => self.open_portal(&path),
                HostCall::OpenMicrophoneSettings => {
                    if let Err(e) = self.browser.open_microphone_settings() {
                        tracing::warn!(error = %e, "the microphone settings could not be opened");
                    }
                }
                HostCall::Shutdown => {
                    result.shutdown = true;
                    return result;
                }
            }
        }

        if self.nobody_is_here(now) {
            tracing::info!("signing out: nobody has used this PC for as long as the policy allows");
            self.sign_out();
            self.left_idle = true;
            result.signed_out = true;
        }

        // Identity first. Capture must never run ahead of the decision about whether it
        // is allowed to.
        self.keep_signed_in(t);
        self.sync_capture(t);

        // The uplink. Not while revoked: wire.md makes `4403` terminal until an operator
        // acts, and a client that kept reconnecting would spend a revoked floor's uplink
        // on handshakes the gateway is going to refuse. The spool is left alone; it
        // uploads if the device is reinstated.
        let mut wait = IDLE_WAIT;
        if self.revoked.is_none() && !self.token_rejected {
            let status = self.audio.status();
            self.uplink.set_capture_state(status.reported_state().as_str());
            let o = self.uplink.pump(now);
            result.segments_sent = o.sent;
            result.segments_acked = o.acked;
            // With something outstanding `pump` has just waited for the gateway itself.
            wait = match (o.busy, o.connected) {
                (true, true) => Duration::ZERO,
                (true, false) => OFFLINE_WAIT,
                (false, _) => IDLE_WAIT,
            };
            if o.verified {
                self.gate.observe_verified(t);
            }
            if o.device_revoked {
                self.revoke(Revocation::Ingest);
            }
            self.token_rejected |= o.token_rejected;
            if let Some(version) = o.policy_version {
                self.note_policy_version(version, t);
            }
        }

        // `map_or(true, ..)` rather than `is_none_or`: the workspace MSRV is 1.78 and
        // `Option::is_none_or` only stabilised in 1.82.
        let heartbeat_due = self
            .last_heartbeat_ms
            .map_or(true, |last| t.saturating_sub(last) >= heartbeat::INTERVAL_MS);
        if heartbeat_due && self.auth.state().is_signed_in() {
            self.last_heartbeat_ms = Some(t);
            result.heartbeat_sent = self.send_heartbeat(t);
        }
        for ev in self.audio.take_events().into_iter().chain(self.uplink.take_events()) {
            self.record_event(ev);
        }
        // Again: any of the above may have been the server saying no.
        self.sync_capture(t);

        let status = self.audio.status();
        self.maintain(now, &status);
        self.report_capture_state(t, &status);
        self.report_sign_in_state();
        self.post_widget(t, &status, None);

        self.report_health(t, &status);
        // Whatever is still to be asked of the server or the browser is due soon.
        let settling = self.sign_in.is_some() || self.token_rejected;
        result.wait = if settling { wait.min(OFFLINE_WAIT) } else { wait };
        result
    }

    // ----------------------------------------------------------------- identity

    /// Everything that turns a stored or interactive sign-in into a verified one, and
    /// keeps it that way.
    fn keep_signed_in(&mut self, t: u64) {
        if self.sign_in.as_ref().is_some_and(|h| h.is_finished()) {
            match self.sign_in.take().map(|h| h.join()) {
                Some(Ok(Ok(creds))) => self.on_signed_in(&creds, t),
                Some(Ok(Err(e))) => {
                    tracing::warn!(error = %e, "sign-in did not complete");
                    self.sign_in_failed = true;
                }
                _ => self.sign_in_failed = true,
            }
        }

        if self.restore_at.is_some_and(|at| t >= at) && self.sign_in.is_none() {
            self.restore_at = None;
            match self.auth.restore(t) {
                Ok(Some(creds)) => self.on_signed_in(&creds, t),
                Ok(None) => tracing::info!("no stored session; somebody has to sign in"),
                Err(e) => {
                    // At logon the network is often not up yet. The session is still
                    // good; asking the agent to sign in again would be wrong.
                    tracing::info!(error = %e, "the stored session cannot be checked yet");
                    self.restore_at = Some(t + 5_000);
                }
            }
        }

        // A sign-in just finishing is taken up above, on the next tick.
        if self.sign_in.is_some() || !self.auth.state().is_signed_in() {
            return;
        }
        let may_ask_again = self.refreshed_at.map_or(true, |at| t >= at + RETRY_MS);
        if t >= self.refresh_at || (self.token_rejected && may_ask_again) {
            self.refresh(t);
        }
        if self.open_session_at.is_some_and(|at| t >= at) && self.auth.state().is_signed_in() {
            self.open_session(t);
        }
        if self.fetch_policy_at.is_some_and(|at| t >= at) {
            self.fetch_policy(t);
        }
    }

    /// Whether the policy's idle limit has passed. The next person to sit down would
    /// otherwise be recorded as the last. An agent on a call uses neither keyboard nor
    /// mouse, so a call counts as being here.
    fn nobody_is_here(&self, now: Now) -> bool {
        let limit = self.policy.as_ref().map_or(0, |p| u64::from(p.idle_signout_minutes) * 60_000);
        if limit == 0 || !self.auth.state().is_signed_in() || (self.input_idle_ms)() < limit {
            return false;
        }
        let status = self.audio.status();
        let since_call = status.last_call_unix_ms.map(|at| now.unix_ms.saturating_sub(at));
        status.call_id.is_none() && since_call.map_or(true, |ms| ms >= limit.max(IDLE_AFTER_CALL_MS))
    }

    fn start_sign_in(&mut self, t: u64) {
        if self.auth.state().is_signed_in() || self.info.not_set_up.is_some() {
            return;
        }
        // Asked again while the browser is open: the tab was closed. The new attempt ends
        // the old one, whose thread then has nobody listening to it.
        self.sign_in_failed = false;
        self.left_idle = false;
        self.restore_at = None;
        let (auth, waker) = (self.auth.clone(), self.waker.clone());
        // A thread of its own because it waits for a person.
        let spawned = std::thread::Builder::new()
            .name("sign-in".into())
            .stack_size(512 << 10)
            .spawn(move || {
                let r = auth.sign_in_interactive(t, SIGN_IN_TIMEOUT);
                waker.wake();
                r
            });
        match spawned {
            Ok(h) => self.sign_in = Some(h),
            Err(e) => {
                tracing::error!(error = %e, "sign-in could not start");
                self.sign_in_failed = true;
            }
        }
    }

    /// Record a completed sign-in.
    pub fn on_signed_in(&mut self, creds: &Credentials, t: u64) {
        self.adopt(creds);
        self.gate.set_signed_in(true);
        // A new person is a new question. If the answer is still no, the first request
        // says so.
        self.revoked = None;
        self.gate.set_device_revoked(false);
        self.uplink.set_user(Some(&creds.uid));
        self.open_session_at = Some(t);
        self.last_heartbeat_ms = None;
        self.sign_in_failed = false;
    }

    fn adopt(&mut self, creds: &Credentials) {
        *self.token.lock().unwrap() = creds.id_token.clone();
        self.refresh_at = creds.refresh_at_ms;
        self.token_rejected = false;
    }

    fn refresh(&mut self, t: u64) {
        self.refreshed_at = Some(t);
        match self.auth.refresh_now(t) {
            Ok(creds) => {
                self.adopt(&creds);
                // A provider whose tokens are already dying must not become a loop.
                self.refresh_at = self.refresh_at.max(t + RETRY_MS);
                self.uplink.retry_now();
            }
            Err(e) if self.auth.state().is_signed_in() => {
                tracing::warn!(error = %e, "the ID token could not be refreshed yet");
                self.refresh_at = t + RETRY_MS;
                // Try the old one meanwhile; the server decides whether it is dead.
                self.token_rejected = false;
            }
            Err(e) => {
                tracing::warn!(error = %e, "the session has ended; somebody has to sign in");
                self.stop_capture(BlockReason::SignedOut);
                self.forget_user();
            }
        }
    }

    fn forget_user(&mut self) {
        self.gate.set_signed_in(false);
        self.token.lock().unwrap().clear();
        self.token_rejected = false;
        self.uplink.set_user(None);
        self.open_session_at = None;
        self.fetch_policy_at = None;
    }

    fn id_token(&self) -> Option<String> {
        self.auth.state().id_token().map(str::to_string)
    }

    fn open_session(&mut self, t: u64) {
        let Some(token) = self.id_token() else { return };
        self.open_session_at = None;
        match self.api.open_session(&token) {
            Ok(session) => {
                self.apply_policy(session.policy);
                self.gate.observe_verified(t);
            }
            Err(e) => {
                tracing::warn!(error = %e, "the session could not be opened");
                self.token_rejected |= matches!(e, ApiError::Unauthorized);
                self.open_session_at = Some(t + RETRY_MS);
            }
        }
    }

    fn fetch_policy(&mut self, t: u64) {
        let Some(token) = self.id_token() else { return };
        self.fetch_policy_at = None;
        match self.api.get_policy(&token) {
            Ok(policy) => {
                self.apply_policy(policy);
                self.gate.observe_verified(t);
            }
            Err(e) => {
                tracing::warn!(error = %e, "the policy could not be fetched");
                self.token_rejected |= matches!(e, ApiError::Unauthorized);
                self.fetch_policy_at = Some(t + RETRY_MS);
            }
        }
    }

    fn apply_policy(&mut self, policy: Policy) {
        if self.policy.as_ref() == Some(&policy) {
            return;
        }
        tracing::info!(version = policy.version, "policy applied");
        self.gate.set_grace_ms(policy.offline_grace_ms());
        self.audio.configure(CapturePolicy::from(&policy));
        self.policy = Some(policy);
    }

    fn note_policy_version(&mut self, version: i64, t: u64) {
        if self.policy.as_ref().map(|p| p.version) != Some(version) && self.fetch_policy_at.is_none() {
            self.fetch_policy_at = Some(t);
        }
    }

    // ------------------------------------------------------------------ capture

    /// Bring the capture thread in line with whether, and for whom, it may run.
    fn sync_capture(&mut self, t: u64) {
        let status = self.gate.status(t);
        let may = status.may_capture() && self.policy.is_some() && self.info.cannot_capture.is_none();
        let want = self.auth.state().uid().filter(|_| may).map(str::to_string);
        if want == self.allowed {
            return;
        }
        if self.allowed.is_some() {
            self.stop_capture(status.block_reason().unwrap_or(BlockReason::SignedOut));
        }
        if let Some(user) = want {
            self.audio.allow(&user);
            self.allowed = Some(user);
        }
    }

    /// Returns once an open call has been closed and stored.
    fn stop_capture(&mut self, reason: BlockReason) {
        self.allowed = None;
        if !self.audio.block(reason, BLOCK_TIMEOUT) && self.info.cannot_capture.is_none() {
            // Whatever it still writes carries the user it was captured under, and
            // uploads only when they are signed in.
            tracing::error!("the capture thread did not confirm that it stopped");
        }
    }

    fn revoke(&mut self, by: Revocation) {
        if self.revoked.is_none() {
            tracing::error!(
                target: telemetry::TARGET,
                event = telemetry::event::DEVICE_REVOKED,
                source = ?by,
                "the gateway refused this device; capture stops and the uplink \
                 stops reconnecting until an operator reinstates it"
            );
        }
        self.revoked = Some(by);
        self.gate.set_device_revoked(true);
        self.uplink.close();
    }

    // ---------------------------------------------------------------- heartbeat

    fn send_heartbeat(&mut self, t: u64) -> bool {
        let Some(token) = self.id_token() else { return false };
        let stats = self.uplink.stats();
        let status = self.audio.status();
        let inputs = HeartbeatInputs {
            device_id: self.info.device_id.clone(),
            capture_state: status.reported_state().as_str().to_string(),
            capture_tier: self.tier(&status).map(tier_name),
            os_build: self.info.os_build.clone(),
            agent_version: crate::VERSION.to_string(),
            spool_depth: stats.segments,
            spool_bytes: stats.bytes,
            last_call_at: status.last_call_unix_ms.map(rfc3339),
            dialer_session_active: status.app_on_call,
            signed_in: true,
            agent_restarts: self.info.agent_restarts,
            pinned_device_present: status.device_present,
        };
        let events = std::mem::take(&mut self.events);
        // Sampled here rather than on every change: what matters is the trend, which the
        // heartbeat cadence already captures. Eviction, which is data loss, is reported
        // the moment it happens instead.
        if stats.segments > 0 {
            tracing::info!(
                target: telemetry::TARGET,
                event = telemetry::event::SPOOL_DEPTH,
                spool_depth = stats.segments,
                spool_bytes = stats.bytes,
                capture_state = %inputs.capture_state,
                "spool depth sampled"
            );
        }
        for ev in &events {
            report_client_event(ev);
        }
        let body = heartbeat::build(&inputs, &events, t, time::OffsetDateTime::now_utc());
        match self.api.heartbeat(&token, &body) {
            Ok(ack) => {
                self.gate.observe_verified(t);
                if self.revoked == Some(Revocation::Heartbeat) {
                    tracing::info!("the device has been reinstated");
                    self.revoked = None;
                    self.gate.set_device_revoked(false);
                    self.uplink.retry_now();
                }
                self.note_policy_version(ack.policy_version, t);
                for command in &ack.commands {
                    self.obey(command, t);
                }
                true
            }
            Err(e) => {
                // The events were taken; put them back so they are not lost to a
                // transient network failure. A `spool_eviction` that never reaches the
                // server is silent data loss by another route.
                for ev in events {
                    self.record_event(ev);
                }
                match e {
                    ApiError::Forbidden => self.revoke(Revocation::Heartbeat),
                    ApiError::Unauthorized => self.token_rejected = true,
                    e => tracing::warn!(error = %e, "heartbeat failed"),
                }
                false
            }
        }
    }

    fn obey(&mut self, command: &ServerCommand, t: u64) {
        match command.kind.as_str() {
            "refetch_policy" => self.fetch_policy_at = Some(t),
            "stop_capture" => self.revoke(Revocation::Command),
            "flush_spool" => self.uplink.retry_now(),
            "update_now" => {
                if let Err(e) = self.service.request(Request::RequestUpdateCheck) {
                    tracing::warn!(error = %e, "the service could not be asked to update");
                }
            }
            _ => tracing::warn!("unknown command from the server"),
        }
    }

    // ----------------------------------------------------------------- sign-out

    /// Sign out in the order that does not orphan audio (spec 7.4).
    pub fn sign_out(&mut self) {
        if !self.auth.state().is_signed_in() {
            return;
        }
        let t = self.clock.now().mono_ms;
        let status = self.audio.status();
        self.post_widget(t, &status, Some("Uploading recordings before signing out"));

        self.allowed = None;
        let auth = self.auth.clone();
        let audio = &self.audio;
        let api = &self.api;
        let clock = self.clock;
        let flush = UplinkFlush { uplink: Mutex::new(&mut self.uplink), clock };
        let result = auth.sign_out(
            // Nothing new may enter the spool while it drains, or the flush chases its
            // own tail.
            &|| {
                audio.block(BlockReason::SignedOut, BLOCK_TIMEOUT);
            },
            &flush,
            &|token| {
                if let Err(e) = api.end_session(token) {
                    tracing::info!(error = %e, "the server was not told about the sign-out");
                }
            },
            self.signout_deadline,
        );
        if let Err(e) = result {
            tracing::error!(error = %e, "sign-out did not complete cleanly");
        }
        self.forget_user();
    }

    /// The process is ending. Closes the call being recorded, with that as its reason, and
    /// sends what there is time for.
    pub fn shutdown(&mut self) {
        tracing::info!("shutting down");
        self.stop_capture(BlockReason::Shutdown);
        let clock = self.clock;
        self.uplink.flush(&|| clock.now(), SHUTDOWN_FLUSH_DEADLINE);
        self.uplink.close();
    }

    /// The steps the last sign-out took, in order.
    pub fn last_signout_steps(&self) -> Vec<SignOutStep> {
        self.auth.last_signout_steps()
    }

    // -------------------------------------------------------------- housekeeping

    fn maintain(&mut self, now: Now, status: &AudioStatus) {
        if now.mono_ms < self.maintain_at || status.call_id.is_some() {
            return;
        }
        self.maintain_at = now.mono_ms + MAINTENANCE_MS;
        close_orphans(&self.spool, now, &mut self.suspects);
        // In small bites, letting go of the spool between them.
        for _ in 0..8 {
            let evicted = lock(&self.spool).maintain(now.unix_ms);
            match evicted {
                Ok(None) => {}
                Ok(Some(ev)) => self.record_event(ClientEvent { at_ms: now.mono_ms, ..ev }),
                Err(e) => {
                    tracing::warn!(error = %e, "spool maintenance failed");
                    break;
                }
            }
        }
    }

    /// Tell the service what this agent is doing. It leaves an update until the call is
    /// over, which it can only do if it knows there is one.
    fn report_health(&mut self, t: u64, status: &AudioStatus) {
        let signed_in = self.auth.state().is_signed_in();
        let state = status.reported_state();
        let changed = self.last_health.map_or(true, |(before, who, at)| {
            // Again now and then, for a service that has restarted since.
            before != state || who != signed_in || t >= at + heartbeat::INTERVAL_MS
        });
        if !changed {
            return;
        }
        self.last_health = Some((state, signed_in, t));
        let stats = self.uplink.stats();
        let report = HealthReport {
            capture_state: state.as_str().into(),
            user_signed_in: signed_in,
            spool_depth: stats.segments,
            spool_bytes: stats.bytes,
            pinned_device_present: status.device_present,
            agent_version: crate::VERSION.into(),
            uptime_ms: t,
        };
        if let Err(e) = self.service.request(Request::ReportHealth(report)) {
            tracing::debug!(error = %e, "the service did not take a health report");
        }
    }

    fn open_portal(&self, path: &str) {
        let Some(origin) = self.info.portal_origin.as_deref() else {
            tracing::warn!("no portal address is configured");
            return;
        };
        if validate_portal_path(path).is_err() {
            tracing::warn!("refusing to open a portal path that is not one");
            return;
        }
        if let Err(e) = self.browser.open(&format!("{}{path}", origin.trim_end_matches('/'))) {
            tracing::warn!(error = %e, "the portal could not be opened");
        }
    }

    fn tier(&self, status: &AudioStatus) -> Option<CaptureTier> {
        // A machine with no supported tier has no capture thread to ask.
        self.info.tier.and(status.tier.or(self.info.tier))
    }

    /// Report a capture state change once, with the reason when it is a block.
    ///
    /// This is the instrumentation that matters most on an endpoint. The product's
    /// dangerous failure is not a crash — a crash is visible — it is a machine that
    /// reports itself healthy, has a signed-in user and a live dialer session, and
    /// records nothing. The server-side alert for that needs the client to keep saying
    /// what it is doing and, when it is not recording, **why**.
    fn report_capture_state(&mut self, t: u64, status: &AudioStatus) {
        let state = status.reported_state();
        if self.last_reported_state == Some(state) {
            return;
        }
        let previous = self.last_reported_state;
        self.last_reported_state = Some(state);

        let armed = matches!(state, CallState::Armed | CallState::InCall | CallState::Wrap);
        let was_armed = matches!(
            previous,
            Some(CallState::Armed | CallState::InCall | CallState::Wrap)
        );

        let event = if state == CallState::Blocked {
            telemetry::event::CAPTURE_BLOCKED
        } else if armed && !was_armed {
            telemetry::event::CAPTURE_ARMED
        } else if was_armed && !armed {
            telemetry::event::CAPTURE_DISARMED
        } else {
            // Idle and back: real, uninteresting, and not worth a record per call
            // transition on 200 desktops.
            return;
        };

        let reason = if state != CallState::Blocked {
            ""
        } else if self.info.cannot_capture.is_some() {
            "cannot_capture"
        } else {
            // The gate's reason first: the capture thread only knows what it was told.
            match self.gate.status(t).block_reason().or(status.block_reason) {
                Some(BlockReason::SignedOut) => "signed_out",
                Some(BlockReason::PinnedDeviceMissing) => "pinned_device_missing",
                Some(BlockReason::OfflineGraceExpired) => "offline_grace_expired",
                Some(BlockReason::DeviceRevoked) => "device_revoked",
                Some(BlockReason::Shutdown) => "shutdown",
                None if status.microphone_settings => "microphone_access_denied",
                None if status.problem.is_some() => "capture_problem",
                None => "unknown",
            }
        };

        tracing::info!(
            target: telemetry::TARGET,
            event,
            capture_state = state.as_str(),
            previous_state = previous.map(CallState::as_str).unwrap_or("none"),
            reason,
            dialer_session_active = status.app_on_call,
            pinned_device_present = status.device_present,
            signed_in = self.auth.state().is_signed_in(),
            capture_tier = self.tier(status).map(tier_name).unwrap_or_else(|| "none".into()),
            uptime_ms = t,
            "capture state changed"
        );
    }

    /// Report a change in sign-in state once.
    ///
    /// Read from `AuthService` rather than emitted from `on_signed_in` and `sign_out`,
    /// because those are not the only ways the state changes: a refresh token the IdP
    /// refuses ends the session from inside the auth service, and that is precisely the
    /// case an operator needs to see — an agent sitting at a locked widget for a whole
    /// shift.
    fn report_sign_in_state(&mut self) {
        let signed_in = self.auth.state().is_signed_in();
        if self.last_reported_signed_in.replace(signed_in) == Some(signed_in) {
            return;
        }
        // No UID. The server already knows who signed in, from the bearer token it
        // verified; putting one in a telemetry backend would be gratuitous as well as
        // forbidden (spec 12.10).
        tracing::info!(
            target: telemetry::TARGET,
            event = telemetry::event::SIGN_IN_STATE,
            signed_in,
            "sign-in state changed"
        );
    }

    fn post_widget(&mut self, t: u64, status: &AudioStatus, saying: Option<&str>) {
        let state = self.widget_state(t, status, saying);
        if self.posted.as_ref() == Some(&state) {
            return;
        }
        match self.widget.post_state(&state) {
            Ok(()) => self.posted = Some(state),
            Err(e) => tracing::warn!(error = %e, "the widget could not be updated"),
        }
    }

    fn widget_state(&self, t: u64, status: &AudioStatus, saying: Option<&str>) -> WidgetState {
        let signed_in = self.auth.state().is_signed_in();
        let identity = self.gate.status(t);
        let trouble = status.problem.or(status.last_call_problem);
        // The first that applies: what is being done, what cannot be fixed by waiting,
        // then what the agent can act on.
        let message = saying
            .or(self.info.not_set_up.as_deref())
            .or(self.info.cannot_capture)
            .or(match identity {
                _ if self.sign_in.is_some() => Some("Finish signing in in your browser"),
                IdentityStatus::Blocked(BlockReason::SignedOut) if self.sign_in_failed => {
                    Some("Sign-in did not complete. Try again")
                }
                IdentityStatus::Blocked(BlockReason::SignedOut) if self.left_idle => {
                    Some("Signed out because nobody was using this PC. Sign in before your next call")
                }
                IdentityStatus::Blocked(BlockReason::SignedOut) if self.restore_at.is_some() => {
                    Some("Waiting for the network to sign you in")
                }
                IdentityStatus::Blocked(_) => identity.widget_message(),
                IdentityStatus::Expired if self.open_session_at.is_some() => {
                    Some("Connecting to the server")
                }
                IdentityStatus::Expired => identity.widget_message(),
                IdentityStatus::Online | IdentityStatus::Grace { .. } => None,
            })
            .or(status.problem)
            .or(match status.block_reason {
                Some(r @ BlockReason::PinnedDeviceMissing) => {
                    IdentityStatus::Blocked(r).widget_message()
                }
                _ => None,
            })
            // Behind anything that would spoil the next call as well.
            .or(status.last_call_problem)
            .or(match (&self.policy, identity) {
                (Some(p), IdentityStatus::Grace { remaining_ms })
                    if p.offline_grace_ms().saturating_sub(remaining_ms) >= OFFLINE_NOTICE_MS =>
                {
                    identity.widget_message()
                }
                _ => None,
            });
        WidgetState {
            auth_state: match (signed_in, &self.sign_in) {
                (true, _) => "signed_in",
                (false, _) if self.info.not_set_up.is_some() => "unavailable",
                (false, Some(_)) => "signing_in",
                (false, None) => "signed_out",
            }
            .into(),
            // Of the person's two questions the first is "am I being recorded", and an
            // agent that is ready but cannot open the microphone is not.
            capture_state: match status.state {
                CallState::Idle | CallState::Armed if trouble.or(saying).is_some() => {
                    CallState::Blocked
                }
                state => state,
            }
            .as_str()
            .into(),
            tier: self.tier(status).map(tier_name),
            coverage: None,
            call_id: status.call_id.clone(),
            message: message.map(str::to_string),
            microphone_settings: status.microphone_settings && trouble.is_some() && message == trouble,
            // Non-dismissible while capture is live (spec 12.4).
            recording: matches!(status.state, CallState::InCall | CallState::Wrap),
            spool_depth: self.uplink.stats().segments,
        }
    }
}

/// Lets sign-out drain the uplink.
struct UplinkFlush<'a> {
    uplink: Mutex<&'a mut Uplink>,
    clock: Clock,
}

impl SpoolFlush for UplinkFlush<'_> {
    fn flush(&self, deadline: Duration) -> anyhow::Result<u64> {
        Ok(self.uplink.lock().unwrap().flush(&|| self.clock.now(), deadline))
    }
}

/// Give every call left open by a process that died an end, so that the server can finish
/// with it. Its audio was already safe; without this it would wait for ever.
///
/// Only calls nothing has been written to for a minute. A live one is written to every
/// second, and with fast user switching it may be another session's agent doing it.
fn close_orphans(spool: &SharedSpool, now: Now, suspects: &mut Vec<(String, u64)>) {
    let spool = lock(spool);
    let found = spool.orphans(None, now.unix_ms.saturating_sub(60_000)).unwrap_or_default();
    // Twice, a minute apart, with nothing written between. When the computer wakes, the
    // call an agent in another session is still recording looks as old as the sleep.
    let seen = std::mem::take(suspects);
    for call in found {
        let suspect = (call.call_id.clone(), call.last_ms);
        if !seen.contains(&suspect) {
            suspects.push(suspect);
            continue;
        }
        let end = ControlMessage::CallEnd(CallEnd {
            call_id: call.call_id.clone(),
            ended_at: rfc3339(call.last_ms),
            reason: EndReason::Error,
            last_seq: call.last_seq.iter().map(|(ch, s)| (ch.as_u8().to_string(), *s)).collect(),
        });
        let stored = end.to_json().map(|json| spool.end_call(&call.call_id, &json));
        match stored {
            Ok(Ok(())) => tracing::warn!("closed a call the previous process left open"),
            _ => tracing::error!("a call the previous process left open could not be closed"),
        }
    }
}

/// Mirror a client event into telemetry.
///
/// The same events the heartbeat carries, so a floor that has telemetry on and a floor
/// that does not both surface them — the heartbeat stays the authoritative signal and
/// this is the one an operator can graph. Eviction is separated out because it is data
/// loss and deserves its own name and its own severity.
fn report_client_event(ev: &ClientEvent) {
    use sentinel_core::events::EventKind;
    match ev.kind {
        EventKind::SpoolEviction => tracing::error!(
            target: telemetry::TARGET,
            event = telemetry::event::SPOOL_EVICTED,
            // The count is the number of segments of borrower audio that will never
            // reach the server. It is the reason this event exists.
            evicted = ev.count.unwrap_or(0),
            "the spool evicted audio that was never acknowledged"
        ),
        other => tracing::warn!(
            target: telemetry::TARGET,
            event = "client.event",
            // `detail` is machine state by construction — `sentinel_core::events`
            // states the rule and the enum shape enforces it.
            kind = ?other,
            count = ev.count.unwrap_or(0),
            detail = ev.detail.as_deref().unwrap_or(""),
            "client event"
        ),
    }
}

/// The tier as it appears in the heartbeat and the widget: `"A"` or `"B"`, matching
/// the `CaptureTier` enum in `contracts/openapi.yaml`.
fn tier_name(t: CaptureTier) -> String {
    match t {
        CaptureTier::A => "A".into(),
        CaptureTier::B => "B".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HeartbeatAck, SessionResponse};
    use crate::audio::Command;
    use crate::auth::browser::RecordingLauncher;
    use crate::auth::pkce::OidcConfig;
    use crate::auth::store::MemoryTokenStore;
    use crate::auth::{TokenEndpoint, TokenSet, TokenStore};
    use crate::heartbeat::Heartbeat;
    use crate::ipc::NullServiceClient;
    use crate::uplink::{Transport, TransportError, TransportFactory};
    use sentinel_core::config::SpoolLimits;
    use sentinel_core::events::EventKind;
    use sentinel_core::spool::{CallBatch, SegmentRow, Spool};
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, AtomicU64, Ordering};

    const CALL: &str = "01J8ZQ8H2Q7X9K3M4N5P6R7S8T";
    const DAY: u64 = 1_788_000_000_000;

    /// Everything the agent did that has an order, in order.
    type Log = Arc<Mutex<Vec<String>>>;

    #[derive(Default)]
    struct FakeApi {
        log: Log,
        heartbeats: Mutex<Vec<Heartbeat>>,
        sessions: AtomicUsize,
        policies: AtomicUsize,
        forbid: AtomicBool,
        unauthorized: AtomicUsize,
        offline: AtomicBool,
        failures: AtomicUsize,
        policy_version: AtomicI64,
        commands: Mutex<Vec<ServerCommand>>,
    }

    impl FakeApi {
        fn reachable(&self) -> Result<(), ApiError> {
            if self.offline.load(Ordering::SeqCst) {
                return Err(ApiError::Transport("offline".into()));
            }
            Ok(())
        }
        fn policy(&self) -> Policy {
            Policy { version: self.policy_version.load(Ordering::SeqCst), ..Policy::default() }
        }
    }

    impl SentinelApi for FakeApi {
        fn open_session(&self, _t: &str) -> Result<SessionResponse, ApiError> {
            self.reachable()?;
            self.sessions.fetch_add(1, Ordering::SeqCst);
            Ok(SessionResponse {
                user: crate::api::SessionUser { firebase_uid: Default::default(), tenant_id: Default::default(), role: Default::default(), display_name: Default::default(), status: Default::default() },
                policy: self.policy(),
                server_time: "2026-09-01T10:00:00.000Z".into(),
            })
        }
        fn get_policy(&self, _t: &str) -> Result<Policy, ApiError> {
            self.reachable()?;
            self.policies.fetch_add(1, Ordering::SeqCst);
            Ok(self.policy())
        }
        fn heartbeat(&self, _t: &str, body: &Heartbeat) -> Result<HeartbeatAck, ApiError> {
            self.reachable()?;
            if self.forbid.load(Ordering::SeqCst) {
                return Err(ApiError::Forbidden);
            }
            for (n, e) in [
                (&self.failures, ApiError::Transport("lost".into())),
                (&self.unauthorized, ApiError::Unauthorized),
            ] {
                if n.load(Ordering::SeqCst) > 0 {
                    n.fetch_sub(1, Ordering::SeqCst);
                    return Err(e);
                }
            }
            self.heartbeats.lock().unwrap().push(body.clone());
            Ok(HeartbeatAck {
                policy_version: self.policy_version.load(Ordering::SeqCst),
                server_time: "2026-09-01T10:00:00.000Z".into(),
                commands: std::mem::take(&mut self.commands.lock().unwrap()),
            })
        }
        fn end_session(&self, _t: &str) -> Result<(), ApiError> {
            self.log.lock().unwrap().push("end session".into());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeTokens {
        refreshes: AtomicUsize,
        refuse: AtomicBool,
        offline: AtomicBool,
    }

    impl TokenEndpoint for FakeTokens {
        fn exchange_code(
            &self,
            _c: &OidcConfig,
            _code: &str,
            _v: &str,
            _r: &str,
        ) -> Result<TokenSet, AuthError> {
            unreachable!("nobody finishes the browser sign-in in these tests")
        }
        fn refresh(&self, _c: &OidcConfig, _rt: &str) -> Result<TokenSet, AuthError> {
            if self.offline.load(Ordering::SeqCst) {
                return Err(AuthError::Unreachable("offline".into()));
            }
            if self.refuse.load(Ordering::SeqCst) {
                return Err(AuthError::Token("invalid_grant".into()));
            }
            let n = self.refreshes.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(TokenSet {
                id_token: format!("id-{n}"),
                refresh_token: Some("rt".into()),
                expires_in_s: 3600,
                uid: "uid-agent-a".into(),
            })
        }
    }

    struct Store {
        log: Log,
        inner: MemoryTokenStore,
    }

    impl TokenStore for Store {
        fn save_refresh_token(&self, t: &str) -> Result<(), crate::auth::store::StoreError> {
            self.inner.save_refresh_token(t)
        }
        fn load_refresh_token(&self) -> Result<Option<String>, crate::auth::store::StoreError> {
            self.inner.load_refresh_token()
        }
        fn clear(&self) -> Result<(), crate::auth::store::StoreError> {
            self.log.lock().unwrap().push("clear tokens".into());
            self.inner.clear()
        }
    }

    /// No route to the gateway. Logs the attempts.
    struct NoRoute {
        log: Log,
        code: Option<u16>,
    }

    impl TransportFactory for NoRoute {
        fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError> {
            self.log.lock().unwrap().push("connect".into());
            Err(match self.code {
                Some(c) => TransportError::Closed(Some(c)),
                None => TransportError::Connect("offline".into()),
            })
        }
    }

    #[derive(Clone, Default)]
    struct Widget {
        posted: Arc<Mutex<Vec<WidgetState>>>,
        calls: Arc<Mutex<Vec<HostCall>>>,
    }

    impl WidgetShell for Widget {
        fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()> {
            self.posted.lock().unwrap().push(state.clone());
            Ok(())
        }
        fn drain_host_calls(&mut self) -> Vec<HostCall> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }
        fn set_position(&mut self, _: crate::widget::Rect) -> anyhow::Result<()> {
            Ok(())
        }
        fn position(&self) -> crate::widget::Rect {
            crate::widget::position::DEFAULT_RECT
        }
        fn show(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        fn hide(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct Rig {
        a: Agent,
        log: Log,
        api: Arc<FakeApi>,
        tokens: Arc<FakeTokens>,
        store: Arc<Store>,
        widget: Widget,
        opened: Arc<RecordingLauncher>,
        set_audio: Box<dyn Fn(AudioStatus)>,
        input_idle_ms: Arc<AtomicU64>,
        spool: SharedSpool,
    }

    /// An agent with a session stored from yesterday.
    fn rig() -> Rig {
        rig_with(None, Some(Policy::default()))
    }

    fn rig_with(refuse_ingest: Option<u16>, policy: Option<Policy>) -> Rig {
        let log = Log::default();
        let (audio, commands, set_audio) = AudioHandle::scripted();
        // The capture thread, as far as this one can tell.
        let heard = log.clone();
        std::thread::spawn(move || {
            for cmd in commands {
                let line = match &cmd {
                    Command::Configure(_) => "configure".to_string(),
                    Command::Allow { user_uid } => format!("allow {user_uid}"),
                    Command::Block { reason, .. } => format!("block {reason:?}"),
                };
                heard.lock().unwrap().push(line);
                if let Command::Block { done, .. } = cmd {
                    let _ = done.send(());
                }
            }
        });
        let api = Arc::new(FakeApi { log: log.clone(), ..FakeApi::default() });
        let tokens = Arc::new(FakeTokens::default());
        let store = Arc::new(Store { log: log.clone(), inner: MemoryTokenStore::new() });
        store.save_refresh_token("rt").unwrap();
        let spool = Arc::new(Mutex::new(Spool::open_in_memory(SpoolLimits::default()).unwrap()));
        let widget = Widget::default();
        let opened = Arc::new(RecordingLauncher::default());
        let input_idle_ms = Arc::new(AtomicU64::new(0));
        let a = Agent::new(AgentParts {
            spool: spool.clone(),
            uplink: Uplink::new(
                spool.clone(),
                Box::new(NoRoute { log: log.clone(), code: refuse_ingest }),
            ),
            auth: Arc::new(AuthService::new(
                OidcConfig {
                    authorize_endpoint: "https://idp/auth".into(),
                    token_endpoint: "https://idp/token".into(),
                    client_id: "sentinel-desktop".into(),
                    tenant_id: None,
                    scopes: vec![],
                },
                store.clone(),
                tokens.clone(),
                Arc::new(RecordingLauncher::default()),
            )),
            api: api.clone(),
            service: Box::new(NullServiceClient),
            browser: opened.clone(),
            audio: Arc::new(audio),
            widget: Box::new(widget.clone()),
            token: Arc::default(),
            clock: Clock::start(),
            waker: Arc::default(),
            policy,
            info: AgentIdentityInfo {
                device_id: "1b4e28ba-2fa1-11d2-883f-0016d3cca427".into(),
                os_build: "10.0.22631".into(),
                tier: Some(CaptureTier::A),
                agent_restarts: 2,
                portal_origin: Some("https://portal.example.com/".into()),
                cannot_capture: None,
                not_set_up: None,
            },
            input_idle_ms: {
                let idle = input_idle_ms.clone();
                Box::new(move || idle.load(Ordering::SeqCst))
            },
        })
        .with_signout_deadline(Duration::from_millis(50));
        Rig { a, log, api, tokens, store, widget, opened, set_audio: Box::new(set_audio), input_idle_ms, spool }
    }

    impl Rig {
        fn tick(&mut self, t: u64) -> TickResult {
            self.a.tick(Now { mono_ms: t, unix_ms: DAY + t })
        }
        /// The log without the capture thread's delay in reading its commands.
        fn log(&self) -> Vec<String> {
            std::thread::sleep(Duration::from_millis(20));
            self.log.lock().unwrap().clone()
        }
        fn count(&self, line: &str) -> usize {
            self.log().iter().filter(|l| *l == line).count()
        }
        fn shown(&self) -> WidgetState {
            self.widget.posted.lock().unwrap().last().unwrap().clone()
        }
        fn spool_a_segment(&self) {
            let start = ControlMessage::CallStart(sentinel_core::protocol::CallStart {
                call_id: CALL.into(),
                started_at: "2026-09-01T10:14:02.113Z".into(),
                user_uid: "uid-agent-a".into(),
                device_id: "dev".into(),
                tier: CaptureTier::A,
                account_ref: None,
                dialer_call_id: None,
                continues_call_id: None,
                direction: sentinel_core::protocol::Direction::Outbound,
                codec: "opus".into(),
                rate: 16_000,
            });
            let row = SegmentRow {
                call_id: CALL.into(),
                channel: sentinel_core::protocol::Channel::Far,
                seq: 0,
                timestamp_ms: 0,
                flags: Default::default(),
                payload: vec![7; 100],
                created_ms: DAY,
            };
            lock(&self.spool)
                .store(
                    &CallBatch {
                        call_id: CALL,
                        start: Some(&start.to_json().unwrap()),
                        segments: &[row],
                        end: None,
                    },
                    DAY,
                )
                .unwrap();
        }
    }

    #[test]
    fn a_stored_session_is_restored_verified_and_then_captured_for() {
        let mut r = rig();
        r.tick(0);
        assert_eq!(r.api.sessions.load(Ordering::SeqCst), 1);
        assert_eq!(r.log(), ["allow uid-agent-a"]);
        assert_eq!(r.shown().auth_state, "signed_in");
        for t in 1..100 {
            r.tick(t * 500);
        }
        assert_eq!(r.count("allow uid-agent-a"), 1, "said once, not on every tick");
    }

    #[test]
    fn nothing_is_captured_until_the_server_has_been_heard_from() {
        // A cached token proves nothing. The person may have been removed overnight.
        let mut r = rig();
        r.api.offline.store(true, Ordering::SeqCst);
        for t in 0..20 {
            r.tick(t * 1_000);
        }
        assert_eq!(r.count("allow uid-agent-a"), 0);
        r.api.offline.store(false, Ordering::SeqCst);
        r.tick(60_000);
        assert_eq!(r.count("allow uid-agent-a"), 1);
    }

    #[test]
    fn no_policy_means_no_capture() {
        let mut r = rig_with(None, None);
        r.api.offline.store(true, Ordering::SeqCst);
        r.tick(0);
        r.a.gate.observe_verified(0);
        r.tick(500);
        assert_eq!(r.count("allow uid-agent-a"), 0, "which headset is the tenant's to say");
    }

    #[test]
    fn no_network_at_logon_waits_instead_of_asking_for_a_sign_in() {
        let mut r = rig();
        r.tokens.offline.store(true, Ordering::SeqCst);
        r.tick(0);
        assert_eq!(r.shown().message.as_deref(), Some("Waiting for the network to sign you in"));
        r.tokens.offline.store(false, Ordering::SeqCst);
        r.tick(5_000);
        assert_eq!(r.shown().auth_state, "signed_in");
    }

    #[test]
    fn the_first_tick_sends_a_heartbeat_matching_the_contract() {
        let mut r = rig();
        assert!(r.tick(0).heartbeat_sent);
        let hbs = r.api.heartbeats.lock().unwrap();
        assert_eq!(hbs.len(), 1);
        let v = serde_json::to_value(&hbs[0]).unwrap();
        assert_eq!(v["capture_tier"], "A");
        assert_eq!(v["os_build"], "10.0.22631");
        assert_eq!(v["agent_restarts"], 2);
        assert_eq!(v["signed_in"], true);
        assert_eq!(v["capture_state"], "BLOCKED", "no capture opened yet");
    }

    #[test]
    fn heartbeats_are_thirty_seconds_apart() {
        let mut r = rig();
        r.tick(0);
        for t in [1_000u64, 10_000, 29_999] {
            assert!(!r.tick(t).heartbeat_sent, "too early at {t} ms");
        }
        assert!(r.tick(30_000).heartbeat_sent);
        assert_eq!(r.api.heartbeats.lock().unwrap().len(), 2);
    }

    #[test]
    fn events_survive_a_failed_heartbeat_rather_than_being_dropped() {
        // A `spool_eviction` that never reaches the server is silent data loss by
        // another route.
        let mut r = rig();
        r.a.record_event(ClientEvent::new(EventKind::SpoolEviction, 0).with_count(11));
        r.api.failures.store(1, Ordering::SeqCst);

        assert!(!r.tick(0).heartbeat_sent);
        assert!(r.tick(30_000).heartbeat_sent);

        let hbs = r.api.heartbeats.lock().unwrap();
        assert_eq!(hbs.len(), 1);
        assert_eq!(hbs[0].events.len(), 1, "the event was retried, not lost");
        assert_eq!(hbs[0].events[0].kind, "spool_eviction");
        assert_eq!(hbs[0].events[0].count, Some(11));
    }

    #[test]
    fn a_shift_offline_does_not_fill_memory_with_events() {
        let mut r = rig();
        r.api.failures.store(usize::MAX, Ordering::SeqCst);
        for t in 0..5_000u64 {
            r.a.record_event(ClientEvent::new(EventKind::SpoolEviction, t).with_count(2));
            r.a.record_event(
                ClientEvent::new(EventKind::CaptureError, t).with_detail(format!("{t}")),
            );
        }
        assert!(r.a.events.len() <= MAX_EVENTS);
        assert_eq!(r.a.events[0].count, Some(10_000), "and the loss is still counted in full");
    }

    #[test]
    fn a_403_heartbeat_revokes_the_device_and_stops_capture() {
        // Spec 7.2: revoking a device MUST terminate its capture within 60 s. The
        // heartbeat is every 30 s, so this is the path that guarantees the bound.
        let mut r = rig();
        r.tick(0);
        r.api.forbid.store(true, Ordering::SeqCst);
        r.tick(30_000);
        assert_eq!(
            r.a.identity_status(30_000),
            IdentityStatus::Blocked(BlockReason::DeviceRevoked)
        );
        // Without another tick: it had stopped by the time that one returned.
        assert_eq!(r.log.lock().unwrap().last().unwrap(), "block DeviceRevoked");

        r.api.forbid.store(false, Ordering::SeqCst);
        r.tick(60_000);
        r.tick(60_500);
        assert_eq!(r.count("allow uid-agent-a"), 2, "and it recovers once reinstated");
    }

    #[test]
    fn a_4403_on_the_ingest_socket_stops_capture() {
        let mut r = rig_with(Some(4403), Some(Policy::default()));
        r.spool_a_segment();
        r.tick(0);
        r.tick(500);
        assert_eq!(r.count("block DeviceRevoked"), 1);
        let hb = |r: &Rig| r.api.heartbeats.lock().unwrap().len();
        let before = hb(&r);
        r.tick(31_000);
        assert_eq!(hb(&r), before + 1, "still reporting");
        assert!(!r.a.identity_status(31_000).may_capture(), "a healthy heartbeat is no pardon");
    }

    #[test]
    fn a_stop_capture_command_is_obeyed() {
        let mut r = rig();
        r.tick(0);
        *r.api.commands.lock().unwrap() =
            vec![ServerCommand { kind: "stop_capture".into(), detail: None }];
        r.tick(30_000);
        assert_eq!(r.log.lock().unwrap().last().unwrap(), "block DeviceRevoked");
    }

    #[test]
    fn a_revoked_device_stops_reconnecting_but_keeps_its_spooled_audio() {
        // wire.md: `4403` is terminal until an operator acts. A client that kept
        // reconnecting would spend a revoked floor's uplink on handshakes the gateway
        // is going to refuse. The spool is a separate question and the answer is that
        // nothing is deleted: the audio uploads if the device is reinstated.
        let mut r = rig();
        r.spool_a_segment();
        r.tick(0);
        assert!(r.count("connect") > 0, "the uplink tries while the device is good");

        r.api.forbid.store(true, Ordering::SeqCst);
        r.tick(30_000);
        let at_revocation = r.count("connect");
        for t in 1..20 {
            r.tick(30_000 + t * 1_000_000);
        }
        assert_eq!(r.count("connect"), at_revocation);
        assert_eq!(r.a.uplink.stats().segments, 1, "revocation is no reason to delete audio");
    }

    #[test]
    fn a_recorded_event_reaches_the_next_heartbeat() {
        // How `main` reports the two start-up failures that block capture before a
        // pipeline exists to report them: no spool key, and no device certificate.
        // Both must be visible in the fleet view, because a machine that silently
        // never records is this product's worst failure.
        let mut r = rig();
        r.a.record_event(
            ClientEvent::new(EventKind::CaptureError, 0)
                .with_detail("spool_key_unavailable".into()),
        );
        r.tick(0);

        let sent = r.api.heartbeats.lock().unwrap();
        let hb = sent.last().expect("a heartbeat was sent");
        assert_eq!(hb.events.len(), 1);
        assert_eq!(hb.events[0].kind, "capture_error");
        assert_eq!(hb.events[0].detail.as_deref(), Some("spool_key_unavailable"));
    }

    #[test]
    fn capture_stops_when_the_offline_grace_window_expires() {
        // Spec 7.5. Never silently record with no verifiable identity attached.
        let mut r = rig();
        r.tick(0);
        r.api.offline.store(true, Ordering::SeqCst);
        r.tokens.offline.store(true, Ordering::SeqCst);

        let grace = Policy::default().offline_grace_ms();
        r.tick(grace - 1);
        assert!(r.a.identity_status(grace - 1).may_capture(), "inside grace, capture continues");
        assert!(r.shown().message.unwrap().contains("offline"));

        r.tick(grace);
        assert_eq!(r.a.identity_status(grace), IdentityStatus::Expired);
        assert_eq!(r.count("block OfflineGraceExpired"), 1);
        assert_eq!(r.shown().message.as_deref(), Some("Reconnect to continue recording"));
    }

    #[test]
    fn the_id_token_is_refreshed_before_it_expires() {
        let mut r = rig();
        r.tick(0);
        assert_eq!(*r.a.token.lock().unwrap(), "id-1");
        r.tick(49 * 60_000);
        assert_eq!(*r.a.token.lock().unwrap(), "id-1");
        r.tick(50 * 60_000);
        assert_eq!(*r.a.token.lock().unwrap(), "id-2", "the ingest socket uses the new one");
        assert_eq!(r.count("block SignedOut"), 0);
    }

    #[test]
    fn a_rejected_token_is_replaced_without_hammering_the_idp() {
        let mut r = rig();
        r.tick(0);
        r.api.unauthorized.store(usize::MAX, Ordering::SeqCst);
        for t in 60..180 {
            r.tick(t * 500);
        }
        let n = r.tokens.refreshes.load(Ordering::SeqCst);
        assert!((2..=4).contains(&n), "{n} refreshes in a minute");
    }

    #[test]
    fn a_4401_on_the_ingest_socket_gets_a_new_token() {
        let mut r = rig_with(Some(4401), Some(Policy::default()));
        r.spool_a_segment();
        r.tick(0);
        r.tick(500);
        assert_eq!(*r.a.token.lock().unwrap(), "id-2");
        assert_eq!(r.count("block DeviceRevoked"), 0);
    }

    #[test]
    fn a_refused_refresh_stops_capture_and_asks_for_a_sign_in() {
        let mut r = rig();
        r.tick(0);
        r.tokens.refuse.store(true, Ordering::SeqCst);
        r.tick(50 * 60_000);
        assert_eq!(r.count("block SignedOut"), 1);
        assert_eq!(r.shown().auth_state, "signed_out");
        assert!(!r.a.identity_status(50 * 60_000).may_capture());
    }

    #[test]
    fn a_new_policy_version_is_fetched_once_and_applied() {
        let mut r = rig();
        r.tick(0);
        assert_eq!(r.count("configure"), 0, "nothing changed");
        r.api.policy_version.store(7, Ordering::SeqCst);
        r.tick(30_000);
        r.tick(30_500);
        r.tick(60_000);
        r.tick(60_500);
        assert_eq!(r.api.policies.load(Ordering::SeqCst), 1);
        assert_eq!(r.count("configure"), 1);
    }

    #[test]
    fn sign_out_stops_capture_flushes_clears_and_ends_the_session_in_that_order() {
        // Spec 7.4, through the real Uplink rather than a stand-in: the spooled audio
        // uploads on a socket authenticated with this user's bearer token.
        let mut r = rig();
        r.tick(0);
        r.spool_a_segment();
        // The stand-in for the capture thread writes to the log from its own thread.
        while r.count("allow uid-agent-a") == 0 {
            std::thread::yield_now();
        }
        r.log.lock().unwrap().clear();
        assert!(r.store.load_refresh_token().unwrap().is_some());

        r.widget.calls.lock().unwrap().push(HostCall::SignOut);
        assert!(r.tick(1_000).signed_out);

        let mut log = r.log();
        log.dedup();
        assert_eq!(log, ["block SignedOut", "connect", "clear tokens", "end session"]);
        assert_eq!(
            r.a.last_signout_steps(),
            vec![
                SignOutStep::StopCapture,
                SignOutStep::FlushSpool,
                SignOutStep::ClearTokens,
                SignOutStep::EndServerSession
            ]
        );
        assert!(r.store.load_refresh_token().unwrap().is_none());
        assert!(r.a.token.lock().unwrap().is_empty());
        // The uplink could not connect, so the audio is still on disk — which is the
        // correct outcome. It uploads at the next sign-in; what must not happen is the
        // token being cleared before the attempt.
        assert_eq!(r.a.uplink.stats().segments, 1);
        assert!(!r.a.identity_status(1_000).may_capture());
        assert!(r.widget.posted.lock().unwrap().iter().any(|s| s
            .message
            .as_deref()
            .is_some_and(|m| m.starts_with("Uploading"))));
    }

    #[test]
    fn sign_in_waits_for_the_browser_without_stopping_the_agent() {
        let mut r = rig();
        r.store.inner.clear().unwrap();
        r.tick(0);
        assert_eq!(r.shown().auth_state, "signed_out");
        r.widget.calls.lock().unwrap().push(HostCall::SignIn);
        let began = std::time::Instant::now();
        r.tick(500);
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(r.shown().auth_state, "signing_in");
        assert!(!r.a.identity_status(500).may_capture());
    }

    #[test]
    fn the_portal_opens_at_the_configured_origin_only() {
        let mut r = rig();
        r.widget.calls.lock().unwrap().extend([
            HostCall::OpenPortal { path: "/calls".into() },
            HostCall::OpenPortal { path: "//evil.example".into() },
        ]);
        r.tick(0);
        assert_eq!(*r.opened.opened.lock().unwrap(), ["https://portal.example.com/calls"]);
    }

    #[test]
    fn the_widget_is_told_only_what_changed() {
        let mut r = rig();
        for t in 0..50 {
            r.tick(t * 500);
        }
        let before = r.widget.posted.lock().unwrap().len();
        assert!(before <= 3, "{before} posts with nothing happening");
        (r.set_audio)(AudioStatus {
            state: CallState::InCall,
            block_reason: None,
            call_id: Some(CALL.into()),
            ..AudioStatus::default()
        });
        r.tick(26_000);
        assert!(r.shown().recording);
        assert_eq!(r.widget.posted.lock().unwrap().len(), before + 1);
    }

    #[test]
    fn a_pc_nobody_uses_is_signed_out_but_never_during_a_call_or_right_after_one() {
        const MIN: u64 = 60_000;
        let policy = |minutes| Policy { idle_signout_minutes: minutes, ..Policy::default() };
        let status = |call: Option<&str>, last: Option<u64>| AudioStatus {
            state: if call.is_some() { CallState::InCall } else { CallState::Idle },
            block_reason: None,
            call_id: call.map(str::to_string),
            last_call_unix_ms: last,
            ..AudioStatus::default()
        };
        let mut r = rig_with(None, Some(policy(30)));
        r.tick(0);
        // Whatever the server said meanwhile.
        r.a.policy = Some(policy(30));
        r.input_idle_ms.store(29 * MIN, Ordering::SeqCst);
        assert!(!r.tick(1_000).signed_out);

        r.input_idle_ms.store(300 * MIN, Ordering::SeqCst);
        (r.set_audio)(status(Some(CALL), None));
        assert!(!r.tick(2_000).signed_out, "on a call");
        (r.set_audio)(status(None, Some(DAY + 3_000)));
        assert!(!r.tick(29 * MIN).signed_out, "it ended less than half an hour ago");
        r.a.policy = Some(policy(0));
        assert!(!r.tick(299 * MIN).signed_out, "the tenant does not want this");
        // The borrower alone has been talking since that record.
        r.a.policy = Some(policy(1));
        (r.set_audio)(status(None, Some(DAY + 295 * MIN)));
        assert!(!r.tick(299 * MIN + 1).signed_out);

        r.a.policy = Some(policy(30));
        assert!(r.tick(326 * MIN).signed_out);
        r.tick(326 * MIN + 500);
        assert_eq!(r.shown().auth_state, "signed_out");
        assert!(r.shown().message.unwrap().contains("nobody was using this PC"));
        assert_eq!(r.count("block SignedOut"), 1);
    }

    #[test]
    fn a_pc_that_cannot_record_says_so_and_reports_it_instead_of_being_ready() {
        let idle = AudioStatus {
            state: CallState::Idle,
            block_reason: None,
            ..AudioStatus::default()
        };
        let mut r = rig();
        (r.set_audio)(AudioStatus {
            problem: Some("Windows says no"),
            microphone_settings: true,
            ..idle.clone()
        });
        r.tick(0);
        r.tick(500);
        let shown = r.shown();
        assert_eq!((shown.auth_state.as_str(), shown.capture_state.as_str()), ("signed_in", "BLOCKED"));
        assert_eq!(shown.message.as_deref(), Some("Windows says no"));
        assert!(shown.microphone_settings);
        r.tick(30_500);
        assert_eq!(r.api.heartbeats.lock().unwrap().last().unwrap().capture_state, "BLOCKED");
        r.widget.calls.lock().unwrap().push(HostCall::OpenMicrophoneSettings);
        r.tick(31_000);
        assert_eq!(*r.opened.opened.lock().unwrap(), ["ms-settings:privacy-microphone"]);

        // What happened to the last call is for the person, and says nothing of the next.
        (r.set_audio)(AudioStatus { last_call_problem: Some("The last call…"), ..idle.clone() });
        r.tick(61_500);
        assert_eq!(r.shown().capture_state, "BLOCKED");
        assert_eq!(r.shown().message.as_deref(), Some("The last call…"));
        assert!(!r.shown().microphone_settings);
        assert_eq!(r.api.heartbeats.lock().unwrap().last().unwrap().capture_state, "IDLE");

        (r.set_audio)(idle);
        r.tick(62_000);
        assert_eq!((r.shown().capture_state.as_str(), r.shown().message), ("IDLE", None));
    }

    #[test]
    fn a_pc_that_is_not_set_up_says_so_and_offers_no_dead_end() {
        let mut r = rig_with(None, None);
        r.store.clear().unwrap();
        r.a.info.not_set_up = Some("This PC is not set up: no OAuth client id".into());
        r.widget.calls.lock().unwrap().push(HostCall::SignIn);
        r.tick(0);
        r.tick(1_000);
        let shown = r.shown();
        assert_eq!(shown.message.as_deref(), Some("This PC is not set up: no OAuth client id"));
        assert_eq!(shown.auth_state, "unavailable", "and no browser opened on an empty address");
    }

    #[test]
    fn a_call_left_open_by_a_dead_process_is_ended() {
        let mut r = rig();
        r.spool_a_segment();
        r.tick(0);
        assert!(lock(&r.spool).call_end_json(CALL).unwrap().is_none(), "may still be live");
        // It looks abandoned, as another session's live call does just after a sleep.
        r.tick(120_000);
        assert!(lock(&r.spool).call_end_json(CALL).unwrap().is_none(), "not on one look");
        r.tick(240_000);
        let end = lock(&r.spool).call_end_json(CALL).unwrap().expect("ended");
        let ControlMessage::CallEnd(end) = ControlMessage::from_json(&end).unwrap() else {
            panic!("{end}")
        };
        assert_eq!(end.reason, EndReason::Error);
        assert_eq!(end.last_seq.get("0"), Some(&0));
    }

    #[test]
    fn shutting_down_closes_the_call_as_a_shutdown() {
        let mut r = rig();
        r.tick(0);
        r.a.shutdown();
        assert_eq!(r.count("block Shutdown"), 1);
        assert!(r.store.load_refresh_token().unwrap().is_some(), "logging off is not signing out");
    }
}
