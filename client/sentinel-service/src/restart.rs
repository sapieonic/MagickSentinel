//! Which agents still have to be restarted for a new certificate, and which of them can
//! be restarted now.
//!
//! An agent reads the certificate once, when it starts. Each session has an agent of its
//! own, and one of them being idle says nothing about the others: with fast user switching
//! the user in front is idle while the one behind is still on the phone. So every agent
//! waits for its own call only, and nobody's call for somebody else's.

use sentinel_core::state::CallState;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// An agent repeats itself every thirty seconds, in a call too. One not heard from for this
/// long is stuck, and what it said last no longer counts.
pub const SILENT_AFTER: Duration = Duration::from_secs(300);

#[derive(Debug)]
struct Agent {
    pid: u32,
    /// `None` until it has said. It may have been in a call since before this service
    /// started.
    in_call: Option<bool>,
    heard_at: Instant,
    outdated: bool,
}

/// The running agents, by Windows session.
#[derive(Debug, Default)]
pub struct PendingRestarts {
    by_session: BTreeMap<u32, Agent>,
}

impl PendingRestarts {
    /// An agent runs in this session: a new one, or one an earlier service left behind.
    pub fn started(&mut self, session: u32, pid: u32, now: Instant) {
        self.by_session.insert(session, Agent { pid, in_call: None, heard_at: now, outdated: false });
    }

    /// It exited, or its session ended.
    pub fn gone(&mut self, session: u32) {
        self.by_session.remove(&session);
    }

    /// A health report. `pid` is what Windows says about the sender, never what the message
    /// says: any program of any user can send one, and only the agent itself is believed.
    pub fn reported(&mut self, pid: u32, capture_state: &str, now: Instant) {
        let Some(agent) = self.by_session.values_mut().find(|a| a.pid == pid) else { return };
        // Not `Armed`: a dialer that holds the microphone all shift keeps it there.
        let in_call = [CallState::InCall, CallState::Wrap];
        agent.in_call = Some(in_call.iter().any(|s| s.as_str() == capture_state));
        agent.heard_at = now;
    }

    /// There is a new certificate, which none of the running agents has read.
    pub fn certificate_changed(&mut self) {
        for agent in self.by_session.values_mut() {
            agent.outdated = true;
        }
    }

    pub fn any_outdated(&self) -> bool {
        self.by_session.values().any(|a| a.outdated)
    }

    /// Sessions whose agent can be restarted for the new certificate now.
    pub fn restartable(&self, now: Instant) -> Vec<u32> {
        self.by_session
            .iter()
            .filter(|(_, a)| a.outdated)
            .filter(|(_, a)| {
                a.in_call == Some(false)
                    || now.saturating_duration_since(a.heard_at) >= SILENT_AFTER
            })
            .map(|(&session, _)| session)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: (u32, u32) = (1, 100);
    const B: (u32, u32) = (2, 200);

    /// Agents in two sessions, and a certificate neither has read.
    fn two_outdated(now: Instant) -> PendingRestarts {
        let mut agents = PendingRestarts::default();
        agents.started(A.0, A.1, now);
        agents.started(B.0, B.1, now);
        agents.certificate_changed();
        agents
    }

    #[test]
    fn an_idle_agent_does_not_end_the_call_in_another_session() {
        let now = Instant::now();
        let mut agents = two_outdated(now);
        for state in ["IN_CALL", "WRAP"] {
            agents.reported(B.1, state, now);
            agents.reported(A.1, "IDLE", now);
            assert_eq!(agents.restartable(now), [A.0], "{state}");
        }

        // Nor does the idle one wait for it.
        agents.started(A.0, 101, now);
        assert_eq!(agents.restartable(now), [0; 0]);
        assert!(agents.any_outdated());

        agents.reported(B.1, "IDLE", now);
        assert_eq!(agents.restartable(now), [B.0]);
        agents.started(B.0, 201, now);
        assert!(!agents.any_outdated());
    }

    #[test]
    fn only_the_agent_itself_is_believed() {
        let now = Instant::now();
        let mut agents = two_outdated(now);
        agents.reported(B.1, "IN_CALL", now);
        agents.reported(999, "IDLE", now);
        assert_eq!(agents.restartable(now), [0; 0]);

        // Nor an agent that has since been replaced.
        agents.started(B.0, 201, now);
        agents.certificate_changed();
        agents.reported(201, "IN_CALL", now);
        agents.reported(B.1, "IDLE", now);
        assert_eq!(agents.restartable(now), [0; 0]);
    }

    #[test]
    fn an_agent_that_has_not_said_may_be_in_a_call() {
        let now = Instant::now();
        let mut agents = two_outdated(now);
        assert_eq!(agents.restartable(now), [0; 0]);
        agents.reported(A.1, "ARMED", now);
        agents.reported(B.1, "BLOCKED", now);
        assert_eq!(agents.restartable(now), [A.0, B.0]);
    }

    #[test]
    fn a_call_whose_agent_died_or_logged_off_holds_nothing_up() {
        let now = Instant::now();
        let mut agents = two_outdated(now);
        agents.reported(A.1, "IDLE", now);
        agents.reported(B.1, "IN_CALL", now);
        agents.gone(B.0);
        assert_eq!(agents.restartable(now), [A.0]);
        agents.gone(A.0);
        assert!(!agents.any_outdated());
    }

    #[test]
    fn a_long_call_is_waited_for_and_a_stuck_agent_is_not() {
        let start = Instant::now();
        let mut agents = two_outdated(start);
        let mut now = start;
        for _ in 0..240 {
            agents.reported(B.1, "IN_CALL", now);
            now += Duration::from_secs(30);
        }
        // A never said a word, and B is two hours into a call.
        assert_eq!(agents.restartable(now), [A.0]);
        assert_eq!(agents.restartable(now + SILENT_AFTER), [A.0, B.0]);
    }

    #[test]
    fn without_a_new_certificate_nobody_is_restarted() {
        let now = Instant::now();
        let mut agents = PendingRestarts::default();
        agents.certificate_changed();
        agents.started(A.0, A.1, now);
        agents.reported(A.1, "IDLE", now);
        assert!(!agents.any_outdated());
        assert_eq!(agents.restartable(now + SILENT_AFTER), [0; 0]);
    }
}
