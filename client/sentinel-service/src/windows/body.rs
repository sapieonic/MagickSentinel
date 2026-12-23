//! What the service does between start and stop.
//!
//! One thread that sleeps until something happens, one blocked in the pipe's accept, and
//! short-lived ones for a pipe client or a credential check. An idle service uses no CPU.

use super::launcher::{self, AgentProcess, LaunchError};
use super::pipe::{self, RequestHandler};
use super::scm::{self, Events, ServiceEvent};
use super::{machine, storage};
use crate::enroll::{self, EnsureOutcome};
use crate::ipc::{ConfigSnapshot, Request, Response, UpdateStatus};
use crate::restart::PendingRestarts;
use crate::supervisor::{Action, Supervisor};
use crate::{machine_config, telemetry};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long agents get, together, to close the calls they are recording when the service
/// stops. An MSI upgrade waits for this.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// How often to look again while an agent has to be restarted and is in a call. Nothing wakes
/// the service when a call ends.
const RESTART_POLL: Duration = Duration::from_secs(5);

/// What the pipe serves from.
pub struct ServiceState {
    tier: Option<String>,
    os_build: String,
    restarts: AtomicU32,
    restarts_pending: Mutex<PendingRestarts>,
}

impl ServiceState {
    pub fn detect() -> Self {
        // On every start: an in-place Windows upgrade changes the answer.
        let (tier, os_build) = machine::tier_and_build();
        tracing::info!(
            target: telemetry::TARGET,
            event = telemetry::event::TIER_DETECTED,
            capture_tier = tier.as_deref().unwrap_or("none"),
            os_build = %os_build,
            supported = tier.is_some(),
            "capture tier detected"
        );
        ServiceState { tier, os_build, restarts: AtomicU32::new(0), restarts_pending: Mutex::default() }
    }

    fn restarts_pending(&self) -> MutexGuard<'_, PendingRestarts> {
        self.restarts_pending.lock().unwrap()
    }
}

impl RequestHandler for ServiceState {
    fn handle(&self, client_pid: Option<u32>, req: Request) -> Response {
        match req {
            Request::GetConfig => Response::Config(Box::new(ConfigSnapshot {
                local: machine_config::load(&crate::data_dir()),
                // The agent fetches policy; see `machine_config`.
                policy: None,
                capture_tier: self.tier.clone(),
                os_build: self.os_build.clone(),
                service_version: crate::VERSION.into(),
                agent_restarts: self.restarts.load(Ordering::Relaxed),
            })),
            Request::ReportHealth(h) => {
                if let Some(pid) = client_pid {
                    self.restarts_pending().reported(pid, &h.capture_state, Instant::now());
                }
                Response::Ok
            }
            // Updates are deployed by the customer's tooling; nothing here fetches one.
            Request::RequestUpdateCheck => Response::UpdateStatus(UpdateStatus {
                current_version: crate::VERSION.into(),
                staged_version: None,
                checking: false,
            }),
            Request::LogEvent(ev) => {
                tracing::info!(kind = ?ev.kind, count = ?ev.count, "client event");
                Response::Ok
            }
        }
    }
}

/// Create the data directory and the spool key. Both have to be in place before an agent
/// starts: one without a spool key refuses to capture for as long as it runs.
pub fn prepare_machine() {
    let data = crate::data_dir();
    if let Err(e) = storage::prepare(&data) {
        tracing::error!(error = %e, "the data directory could not be secured");
    }
    crate::crashdump::purge(&data.join(storage::DUMPS_DIR));

    let spool = machine_config::load(&data).spool_path;
    let wrapper = crate::spoolkey::wrapper();
    // More than once because DPAPI is a call into LSA, and at boot we may be early.
    for attempt in 1..=3 {
        match crate::spoolkey::ensure(
            &crate::device::credential_dir(),
            std::path::Path::new(&spool),
            wrapper.as_ref(),
        ) {
            Ok(crate::spoolkey::EnsuredKey::Replaced) => {
                tracing::error!(
                    target: telemetry::TARGET,
                    event = "spool_key.replaced",
                    "the spool key on this disk belongs to another Windows installation; it \
                     and its database were renamed aside and a new key was made"
                );
                return;
            }
            Ok(_) => return,
            Err(e) => {
                tracing::error!(error = %e, attempt, "no spool key: this machine cannot record");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// Runs on the SCM's `ServiceMain` thread until it is told to stop.
pub fn run(events: &'static Events) {
    tracing::info!(version = crate::VERSION, "sentinel service running");
    prepare_machine();
    let state = Arc::new(ServiceState::detect());

    let pipe_state = state.clone();
    std::thread::spawn(move || pipe::serve(pipe_state));

    let mut credential = CredentialCheck::new(state.clone(), events);
    let mut agents = Agents::new(state.clone());
    for session in launcher::existing_sessions() {
        agents.session_active(session);
    }

    loop {
        credential.start_if_due();
        let agent_deadline = agents.advance();
        let timeout = [agent_deadline, credential.due_in()].into_iter().flatten().min();
        for event in events.wait(&agents.handles(), timeout) {
            match event {
                ServiceEvent::SessionActive(session) => agents.session_active(session),
                ServiceEvent::SessionLogoff(session) => agents.session_ended(session),
                ServiceEvent::CredentialChecked { newly_enrolled, next_check } => {
                    credential.finished(next_check);
                    if newly_enrolled {
                        state.restarts_pending().certificate_changed();
                    }
                }
                ServiceEvent::Stop => {
                    tracing::info!("sentinel service stopping");
                    agents.stop_all();
                    return;
                }
            }
        }
    }
}

/// One agent per signed-in session, relaunched when it dies.
struct Agents {
    exe: String,
    state: Arc<ServiceState>,
    supervisor: Supervisor,
    running: HashMap<u32, AgentProcess>,
    started: Instant,
}

impl Agents {
    fn new(state: Arc<ServiceState>) -> Self {
        // Beside this executable, wherever the MSI was told to install.
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("SentinelAgent.exe")))
            .map_or_else(|| "SentinelAgent.exe".into(), |p| p.to_string_lossy().into_owned());
        Agents {
            exe,
            state,
            supervisor: Supervisor::new(0),
            running: HashMap::new(),
            started: Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn handles(&self) -> Vec<windows::Win32::Foundation::HANDLE> {
        self.running.values().map(AgentProcess::handle).collect()
    }

    fn session_active(&mut self, session: u32) {
        let now = self.now_ms();
        self.supervisor.on_logon(session, now);
    }

    fn session_ended(&mut self, session: u32) {
        self.supervisor.on_logoff(session);
        self.forget(session);
    }

    fn forget(&mut self, session: u32) {
        self.running.remove(&session);
        self.state.restarts_pending().gone(session);
    }

    /// Reap what exited, start what is due, and say how long until something is next due.
    fn advance(&mut self) -> Option<Duration> {
        let now = self.now_ms();
        let exited: Vec<u32> =
            self.running.iter().filter(|(_, p)| p.has_exited()).map(|(&s, _)| s).collect();
        for session in exited {
            self.forget(session);
            self.supervisor.on_exited(session, now, false);
            tracing::warn!(session, restarts = self.supervisor.restarts(), "agent exited");
        }

        let restartable = self.state.restarts_pending().restartable(Instant::now());
        if !restartable.is_empty() {
            tracing::info!(sessions = ?restartable, "restarting agents so that they use the new certificate");
            self.finish(&restartable, || {});
            let now = self.now_ms();
            for session in restartable {
                self.forget(session);
                self.supervisor.on_exited(session, now, true);
            }
        }

        let next = loop {
            let now = self.now_ms();
            match self.supervisor.poll(now) {
                Action::Launch { session_id } => self.launch(session_id, now),
                Action::Idle { next_deadline_ms } => {
                    break next_deadline_ms.map(|d| Duration::from_millis(d.saturating_sub(now)))
                }
            }
        };
        self.state.restarts.store(self.supervisor.restarts(), Ordering::Relaxed);
        if self.state.restarts_pending().any_outdated() {
            return Some(next.unwrap_or(Duration::MAX).min(RESTART_POLL));
        }
        next
    }

    fn launch(&mut self, session: u32, now: u64) {
        match launcher::adopt_or_launch(session, &self.exe) {
            Ok(process) => {
                tracing::info!(session, pid = process.pid, "agent running");
                self.state.restarts_pending().started(session, process.pid, Instant::now());
                self.running.insert(session, process);
                self.supervisor.on_launched(session, now);
            }
            // Not a failure. The logon that ends it arrives as an event of its own.
            Err(LaunchError::NoUser) => self.supervisor.on_logoff(session),
            Err(LaunchError::Windows(e)) => {
                // The same path as a crash, so that it backs off instead of spinning.
                tracing::error!(session, error = %e, "agent launch failed");
                self.supervisor.on_launched(session, now);
                self.supervisor.on_exited(session, now, false);
            }
        }
    }

    /// Ask these sessions' agents to finish, and terminate those that have not by the
    /// deadline.
    fn finish(&self, sessions: &[u32], progress: impl Fn()) {
        let agents = || sessions.iter().filter_map(|session| self.running.get(session));
        for agent in agents() {
            agent.request_stop();
        }
        let deadline = Instant::now() + STOP_GRACE;
        for agent in agents() {
            while agent.can_be_asked() && Instant::now() < deadline {
                progress();
                if agent.wait(500) {
                    break;
                }
            }
            if !agent.has_exited() {
                tracing::warn!(pid = agent.pid, "an agent did not exit when asked; terminating it");
                agent.terminate();
                // The file stays locked, and an upgrade fails, until it is really gone.
                agent.wait(2_000);
            }
        }
    }

    fn stop_all(&self) {
        let all: Vec<u32> = self.running.keys().copied().collect();
        self.finish(&all, scm::report_stopping);
    }
}

/// Enrollment and renewal, on a thread of its own: an unreachable gateway takes thirty
/// seconds to say so, which must not hold up launching an agent or stopping the service.
struct CredentialCheck {
    state: Arc<ServiceState>,
    events: &'static Events,
    /// `None` while a check is running.
    due: Option<Instant>,
    failures: Arc<AtomicU32>,
}

impl CredentialCheck {
    fn new(state: Arc<ServiceState>, events: &'static Events) -> Self {
        CredentialCheck { state, events, due: Some(Instant::now()), failures: Arc::default() }
    }

    fn due_in(&self) -> Option<Duration> {
        self.due.map(|at| at.saturating_duration_since(Instant::now()))
    }

    fn start_if_due(&mut self) {
        if self.due.map_or(true, |at| at > Instant::now()) {
            return;
        }
        self.due = None;
        let (state, events, failures) = (self.state.clone(), self.events, self.failures.clone());
        std::thread::spawn(move || {
            let outcome = check_credential(&state);
            let consecutive = match outcome {
                EnsureOutcome::Failed { .. } => failures.fetch_add(1, Ordering::Relaxed) + 1,
                _ => {
                    failures.store(0, Ordering::Relaxed);
                    0
                }
            };
            events.post(ServiceEvent::CredentialChecked {
                newly_enrolled: matches!(outcome, EnsureOutcome::Enrolled { .. }),
                next_check: enroll::next_check(&outcome, consecutive),
            });
        });
    }

    fn finished(&mut self, next_check: Duration) {
        self.due = Some(Instant::now() + next_check);
    }
}

/// Enroll this machine, renew its certificate, or say why neither happened.
///
/// Here and not in the agent because it takes LocalSystem to create a machine key, and
/// because a process an ordinary user runs must not be able to mint machine identity.
fn check_credential(state: &ServiceState) -> EnsureOutcome {
    let dir = crate::device::credential_dir();
    // The key before the token, so that a machine whose key store refuses fails without
    // spending one.
    let key = match crate::devicekey::open_or_create(&dir) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(
                target: telemetry::TARGET,
                event = "device_key.unavailable",
                error = %e,
                "no device key: this machine cannot enroll, so it will record and never upload"
            );
            return EnsureOutcome::Failed { reason: e.to_string(), retryable: true };
        }
    };

    // The file first: on an enrolled machine a token in the registry is left over from the
    // install and certainly spent, while the file is what an operator just put there.
    let renewal = enroll::read_renewal_token(&dir);
    let token = renewal.clone().or_else(machine::enrollment_token);
    let outcome = enroll::ensure_enrolled(
        &dir,
        &machine_config::load(&crate::data_dir()).api_base_url,
        &machine::machine_facts(state.tier.clone(), state.os_build.clone()),
        time::OffsetDateTime::now_utc().unix_timestamp() * 1000,
        token.as_deref(),
        key.as_ref(),
        &crate::http::HttpEnrollTransport::new(),
    );

    match &outcome {
        EnsureOutcome::Enrolled { device_id, not_after, renewed, key_kind } => {
            tracing::info!(
                target: telemetry::TARGET,
                event = "device.enrolled",
                device_id = %device_id,
                not_after = %not_after,
                renewed,
                key_kind = key_kind.as_str(),
                meets_non_exportable_requirement = key_kind.meets_non_exportable_requirement(),
                "device enrolled"
            );
            // Only now: a token removed before the exchange worked could not be retried.
            if renewal.is_some() {
                if let Err(e) = enroll::clear_renewal_token(&dir) {
                    tracing::warn!(error = %e, "the renewal token could not be removed");
                }
            }
            machine::clear_enrollment_token();
        }
        EnsureOutcome::AlreadyEnrolled { device_id, not_after } => {
            tracing::info!(device_id = %device_id, not_after = %not_after, "device credential is current");
        }
        EnsureOutcome::NotEnrolledNoToken => tracing::error!(
            target: telemetry::TARGET,
            event = "device.not_enrolled",
            "this machine has no device certificate and no enrollment token, so it will \
             record and never upload. Install with ENROLLMENTTOKEN, or put a token in \
             device\\renewal-token and restart the service."
        ),
        // Reported, with the reason, by `ensure_enrolled`.
        EnsureOutcome::RenewalBlockedNoToken { .. } | EnsureOutcome::Failed { .. } => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::HealthReport;

    #[test]
    fn health_reports_are_told_apart_by_who_sent_them() {
        let state = ServiceState {
            tier: None,
            os_build: String::new(),
            restarts: AtomicU32::new(0),
            restarts_pending: Mutex::default(),
        };
        let report = |pid, capture_state: &str| {
            let health = HealthReport {
                capture_state: capture_state.into(),
                user_signed_in: true,
                spool_depth: 0,
                spool_bytes: 0,
                pinned_device_present: true,
                agent_version: String::new(),
                uptime_ms: 0,
            };
            assert_eq!(state.handle(pid, Request::ReportHealth(health)), Response::Ok);
        };
        let now = Instant::now();
        state.restarts_pending().started(1, 100, now);
        state.restarts_pending().started(2, 200, now);
        state.restarts_pending().certificate_changed();

        report(Some(200), "IN_CALL");
        report(Some(100), "IDLE");
        report(None, "IDLE");
        assert_eq!(state.restarts_pending().restartable(now), [1]);
    }
}
