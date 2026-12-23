//! The uplink: spool → `WSS /v1/ingest` (spec 6.6, wire.md).
//!
//! Invariants this module exists to hold:
//!
//! * **A segment is deleted only after the server acks it.** Not on `call.end`, not
//!   on shutdown, not on sign-out.
//! * **`call_id` is client-generated and re-sent verbatim.** That is what makes
//!   retry-after-reconnect idempotent, and it is why a reconnect replays the stored
//!   `call.start` rather than minting a new one.
//! * **A call is forgotten only once the server has confirmed its `call.end`.** That
//!   frame has no ack of its own. The gateway handles frames in order, so the answer to a
//!   `heartbeat` sent after it shows it was handled; see [`Uplink::confirm_ends`].
//! * **Only the signed-in agent's calls are offered.** The gateway rejects a call whose
//!   `user_uid` is not the token's, fatally, and a fatal rejection deletes the audio.
//! * **A fatal `call.error` seals the call and reports the loss.** The audio can never
//!   be accepted, so holding it just fills the disk — but silent data loss is
//!   unacceptable in a compliance product, so the eviction emits an event.
//!
//! The spool is the only record of what is owed. Everything remembered here belongs to
//! one connection and is bounded by [`CALLS_PER_CONNECTION`].

pub mod resume;
pub mod transport;

use crate::clock::Now;
use crate::pipeline::{lock, SharedSpool};
use sentinel_core::backoff::Backoff;
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::{
    pack_segment, Channel, ControlMessage, MediaFlags, MediaRecord, FRAMES_PER_SEGMENT,
    SEGMENTS_PER_MESSAGE,
};
use sentinel_core::spool::{PendingCall, SpoolStats};
use sentinel_service::telemetry;
use std::collections::BTreeMap;
use std::time::Duration;
pub use transport::{Incoming, Transport, TransportError};

/// How long a replayed call holds its media waiting for the gateway's `resume`
/// before giving up and restarting from our own ack watermark. A gateway that does
/// not answer must not be able to stall the upload indefinitely.
const RESUME_TIMEOUT_MS: u64 = 5_000;

/// How long `pump` waits for the gateway while something is outstanding.
pub const RECV_SLICE: Duration = Duration::from_millis(250);

/// Segments sent per channel of a call per `pump` pass: a reconnect drains a backlog
/// briskly without holding a shift's audio in memory.
const SEGMENTS_PER_PASS: usize = SEGMENTS_PER_MESSAGE * 2;

/// Calls worked on together. The live call is always first.
const CALLS_AT_ONCE: usize = 4;

/// `call.start`s sent on one connection before opening another, so that neither side
/// remembers finished calls for ever. The gateway's own limit is on calls that are open
/// at once, and [`CALLS_AT_ONCE`] is far below it. Lower than a day's backlog and the
/// backlog would wait for the live call to end.
const CALLS_PER_CONNECTION: usize = 1_000;

/// With something outstanding and nothing heard for this long, ask.
const PROBE_AFTER_MS: u64 = 20_000;
/// And after this long, the connection is dead whatever TCP thinks.
const DEAD_AFTER_MS: u64 = 45_000;

/// Keep an idle connection this long, in case another call starts. The gateway drops it
/// at 120 s.
const IDLE_CLOSE_MS: u64 = 60_000;

/// How often to renew the claim on this person's uploads, well inside
/// [`sentinel_core::spool::UPLOAD_LEASE_MS`].
const CLAIM_EVERY_MS: u64 = 15_000;

/// Opens connections to the ingest endpoint. A trait so the uplink can be driven
/// against an in-process gateway in CI.
pub trait TransportFactory: Send {
    fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError>;
}

/// What one `pump` pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PumpOutcome {
    pub connected: bool,
    /// The spool still owes the server something for this user.
    pub busy: bool,
    /// Segments handed to the socket this pass.
    pub sent: usize,
    /// Segments the server acked (and the spool therefore deleted) this pass.
    pub acked: usize,
    /// The server accepted something from us, so the user token verified server-side
    /// just now. Feeds the offline-grace clock.
    pub verified: bool,
    /// A `4403` arrived. Terminal until an operator acts: capture MUST stop.
    pub device_revoked: bool,
    /// A `4401` arrived: refresh the ID token before reconnecting.
    pub token_rejected: bool,
    /// The newest `policy_version` the server reported, if it differs from ours.
    pub policy_version: Option<i64>,
}

/// How far one call has got on the current connection.
#[derive(Debug, Default)]
struct Progress {
    /// Holding media until `resume` arrives, or this time passes.
    resume_by: Option<u64>,
    /// Next sequence to send, per channel.
    next: [u32; 2],
    /// When each channel was last sent something. Only for the ack-lag telemetry.
    sent_at_ms: [Option<u64>; 2],
    /// `call.end` has been sent, and is proved handled by this many heartbeat answers.
    end_proved_by: Option<u64>,
}

struct Connection {
    transport: Box<dyn Transport>,
    calls: BTreeMap<String, Progress>,
    /// `call.start`s sent.
    starts: usize,
    heartbeats_sent: u64,
    heartbeats_answered: u64,
    last_heard_ms: u64,
    last_busy_ms: u64,
    probed: bool,
}

pub struct Uplink {
    spool: SharedSpool,
    factory: Box<dyn TransportFactory>,
    connection: Option<Connection>,
    backoff: Backoff,
    /// Earliest clock reading at which a reconnect may be attempted.
    next_attempt_ms: u64,
    /// Whose calls may be sent. `None` while nobody is signed in: nothing is.
    user: Option<String>,
    events: Vec<ClientEvent>,
    policy_version: i64,
    /// Successful connects since the process started. Zero distinguishes the first
    /// connect from a reconnect, which is the difference between "the agent started"
    /// and "the floor's internet dropped again".
    connects: u64,
    capture_state: &'static str,
    /// The last connect failed. Reported once per outage, not once per attempt.
    failing: bool,
    recv_slice: Duration,
    /// The Windows session this agent serves.
    session: u32,
    /// The claim on this person's uploads is good until this time, if there is one.
    claimed_until: Option<u64>,
}

impl Uplink {
    pub fn new(spool: SharedSpool, factory: Box<dyn TransportFactory>) -> Self {
        Uplink {
            spool,
            factory,
            connection: None,
            backoff: Backoff::uplink(),
            next_attempt_ms: 0,
            user: None,
            events: Vec::new(),
            policy_version: 0,
            connects: 0,
            capture_state: "IDLE",
            failing: false,
            recv_slice: RECV_SLICE,
            session: 0,
            claimed_until: None,
        }
    }

    /// Which Windows session this is. Agents in different sessions share the spool.
    pub fn for_session(mut self, session: u32) -> Self {
        self.session = session;
        self
    }

    /// Override the per-pass receive timeout, for tests that drive thousands of passes.
    pub fn with_recv_slice(mut self, slice: Duration) -> Self {
        self.recv_slice = slice;
        self
    }

    /// Whose calls to send from now on. The connection authenticated as somebody else is
    /// closed.
    pub fn set_user(&mut self, user: Option<&str>) {
        if self.user.as_deref() == user {
            return;
        }
        self.close();
        self.user = user.map(str::to_string);
        self.retry_now();
    }

    /// Forget the current backoff: something has changed, or somebody asked.
    pub fn retry_now(&mut self) {
        self.backoff.reset();
        self.next_attempt_ms = 0;
    }

    /// What the heartbeats on the socket report.
    pub fn set_capture_state(&mut self, state: &'static str) {
        self.capture_state = state;
    }

    pub fn close(&mut self) {
        if let Some(mut c) = self.connection.take() {
            let _ = c.transport.close();
        }
        if self.claimed_until.take().is_some() {
            let _ = lock(&self.spool).release_upload(self.session);
        }
    }

    /// Whether this agent, rather than one in another Windows session, uploads this
    /// person's calls.
    fn may_upload(&mut self, now: Now) -> bool {
        if self.claimed_until.is_some_and(|until| now.mono_ms < until) {
            return true;
        }
        let Some(user) = self.user.as_deref() else { return false };
        let had = self.claimed_until.is_some();
        match lock(&self.spool).claim_upload(user, self.session, now.unix_ms) {
            Ok(true) => {
                self.claimed_until = Some(now.mono_ms + CLAIM_EVERY_MS);
                return true;
            }
            Ok(false) => {}
            // As for any other database error: nothing is sent, and it is tried again.
            Err(e) => tracing::warn!(error = %e, "the right to upload could not be claimed"),
        }
        if had {
            tracing::info!("an agent in another session has taken over the upload");
            self.claimed_until = None;
            self.close();
        }
        false
    }

    pub fn is_connected(&self) -> bool {
        self.connection.is_some()
    }

    pub fn stats(&self) -> SpoolStats {
        lock(&self.spool).stats().unwrap_or_default()
    }

    /// Client events accumulated since the last call, for the next heartbeat.
    pub fn take_events(&mut self) -> Vec<ClientEvent> {
        std::mem::take(&mut self.events)
    }

    fn work(&self) -> Vec<PendingCall> {
        let Some(user) = self.user.as_deref() else { return Vec::new() };
        // A call that is only waiting for the gateway does not take up a place.
        let waiting = self.connection.as_ref().map_or(0, |c| {
            c.calls.values().filter(|p| p.end_proved_by.is_some()).count()
        });
        lock(&self.spool).pending_work(Some(user), CALLS_AT_ONCE + waiting).unwrap_or_default()
    }

    /// Drive one pass: connect if there is something to send, send it, and read what has
    /// arrived.
    pub fn pump(&mut self, now: Now) -> PumpOutcome {
        let t = now.mono_ms;
        let mut outcome = PumpOutcome::default();
        let mut work = self.work();
        if !work.is_empty() && !self.may_upload(now) {
            work.clear();
        }
        outcome.busy = !work.is_empty();

        if self.connection.is_none() {
            let due = !work.is_empty() && t >= self.next_attempt_ms;
            if !due || !self.connect(t, &mut outcome) {
                return outcome;
            }
        } else if work.is_empty() {
            let idle = self.connection.as_ref().map_or(0, |c| t.saturating_sub(c.last_busy_ms));
            if idle >= IDLE_CLOSE_MS {
                tracing::debug!("closing the idle ingest connection");
                self.close();
                return outcome;
            }
        }
        outcome.connected = true;

        let result = self
            .send(&work, now, &mut outcome)
            .and_then(|()| self.read_incoming(now, !work.is_empty(), &mut outcome))
            .and_then(|()| self.check_alive(now, !work.is_empty()));
        if let Err(e) = result {
            self.drop_connection(t, !work.is_empty(), &e);
            outcome.connected = false;
        } else {
            self.confirm_ends(&work);
            outcome.connected = self.is_connected();
        }
        outcome
    }

    fn connect(&mut self, t: u64, outcome: &mut PumpOutcome) -> bool {
        let reconnect = self.connects > 0;
        match self.factory.connect() {
            Ok(transport) => {
                self.connects += 1;
                self.failing = false;
                tracing::info!(
                    target: telemetry::TARGET,
                    event = telemetry::event::UPLINK_CONNECTED,
                    reconnect,
                    connects = self.connects,
                    spool_depth = self.stats().segments,
                    "ingest connected"
                );
                self.connection = Some(Connection {
                    transport,
                    calls: BTreeMap::new(),
                    starts: 0,
                    heartbeats_sent: 0,
                    heartbeats_answered: 0,
                    last_heard_ms: t,
                    last_busy_ms: t,
                    probed: false,
                });
                true
            }
            Err(e) => {
                if let TransportError::Closed(code) = e {
                    self.refused(code, outcome);
                }
                let delay = self.backoff.next_delay();
                self.next_attempt_ms = t.saturating_add(delay.as_millis() as u64);
                // The error text is ours, from the transport; it carries a host and
                // a TLS or socket reason and no call content.
                if !std::mem::replace(&mut self.failing, true) {
                    tracing::warn!(
                        target: telemetry::TARGET,
                        event = telemetry::event::UPLINK_CONNECT_FAILED,
                        error = %e,
                        retry_in_ms = delay.as_millis() as u64,
                        spool_depth = self.stats().segments,
                        "ingest connect failed; retrying"
                    );
                } else {
                    tracing::debug!(error = %e, "ingest connect failed again");
                }
                false
            }
        }
    }

    /// Send `call.start`, then media, then `call.end`, for each call in `work`.
    fn send(
        &mut self,
        work: &[PendingCall],
        now: Now,
        outcome: &mut PumpOutcome,
    ) -> Result<(), TransportError> {
        let Some(conn) = self.connection.as_mut() else { return Ok(()) };
        // What is no longer owed needs no memory of it.
        conn.calls.retain(|id, _| work.iter().any(|c| c.call_id == *id));
        if work.is_empty() {
            return Ok(());
        }
        conn.last_busy_ms = now.mono_ms;

        let mut end_sent = false;
        for call in work {
            if !conn.calls.contains_key(&call.call_id) {
                if conn.starts >= CALLS_PER_CONNECTION {
                    let answered = conn.heartbeats_answered;
                    if conn.calls.values().all(|p| p.end_proved_by.is_some_and(|n| answered >= n)) {
                        // The gateway has everything this connection had to say. Start
                        // another.
                        let _ = conn.transport.close();
                        self.connection = None;
                        return Ok(());
                    }
                    continue;
                }
                // Verbatim: re-sending the original frame is what lets the server
                // recognise the call and answer with `resume` instead of creating a
                // second row for the same conversation.
                let (json, acked) = {
                    let spool = lock(&self.spool);
                    (
                        spool.call_start_json(&call.call_id).ok().flatten(),
                        spool.acked_through(&call.call_id).unwrap_or_default(),
                    )
                };
                let Some(json) = json else { continue };
                conn.transport.send_text(&json)?;
                conn.starts += 1;
                if !call.started {
                    let _ = lock(&self.spool).mark_started(&call.call_id);
                }
                let point = resume::plan(&acked, &BTreeMap::new());
                conn.calls.insert(
                    call.call_id.clone(),
                    Progress {
                        // wire.md section 6: a call the server has heard of is answered
                        // with `resume`, and media waits for it. Sending first would put
                        // the whole backlog of an outage on the wire twice. A new call
                        // gets no answer.
                        resume_by: call.started.then_some(now.mono_ms + RESUME_TIMEOUT_MS),
                        next: Channel::ALL.map(|ch| point.from_seq(ch)),
                        ..Progress::default()
                    },
                );
            }
            let Some(progress) = conn.calls.get_mut(&call.call_id) else { continue };
            if let Some(by) = progress.resume_by {
                if now.mono_ms < by {
                    continue;
                }
                tracing::warn!("no resume from the gateway; restarting from our own ack mark");
                progress.resume_by = None;
            }

            let mut more = false;
            for ch in Channel::ALL {
                let i = ch.as_u8() as usize;
                let rows = lock(&self.spool)
                    .next_segments(&call.call_id, ch, progress.next[i], SEGMENTS_PER_PASS)
                    .unwrap_or_default();
                more |= rows.len() == SEGMENTS_PER_PASS;
                for chunk in rows.chunks(SEGMENTS_PER_MESSAGE) {
                    let mut message = Vec::new();
                    for row in chunk {
                        let mut record = row.to_record(call_id_bytes(&call.call_id));
                        // Our encoder cannot make a segment too long for the length field,
                        // so this is a spool that was damaged. It will be no shorter next
                        // time, and the gateway waits for every sequence number: the second
                        // goes out as the silence it now is, marked as such, and is reported.
                        if record.encode_into(&mut message).is_err() {
                            tracing::error!(seq = row.seq, "a segment cannot be sent; silence takes its place");
                            record.payload = pack_segment(&vec![Vec::new(); FRAMES_PER_SEGMENT]);
                            record.flags =
                                MediaFlags { silence_inserted: true, ..record.flags };
                            record.encode_into(&mut message).expect("a hundred bytes");
                            self.events.push(
                                ClientEvent::new(EventKind::SpoolEviction, now.mono_ms)
                                    .with_count(1)
                                    .with_detail("segment_unsendable".into()),
                            );
                        }
                        progress.next[i] = row.seq + 1;
                    }
                    conn.transport.send_binary(&message)?;
                    progress.sent_at_ms[i] = Some(now.mono_ms);
                    outcome.sent += chunk.len();
                }
            }

            // `call.end` last: it carries `last_seq`, and the server holds finalization
            // open until every sequence below it arrives.
            if call.ended && !more && progress.end_proved_by.is_none() {
                let json = lock(&self.spool).call_end_json(&call.call_id).ok().flatten();
                if let Some(json) = json {
                    conn.transport.send_text(&json)?;
                    progress.end_proved_by = Some(conn.heartbeats_sent + 1);
                    end_sent = true;
                }
            }
        }
        if end_sent {
            self.send_heartbeat(now)?;
        }
        Ok(())
    }

    /// The liveness probe on the ingest socket (wire.md 3.6). The authoritative
    /// heartbeat is `POST /v1/heartbeat`; what this one is for is its answer.
    fn send_heartbeat(&mut self, now: Now) -> Result<(), TransportError> {
        let spool_depth = self.stats().segments;
        let Some(conn) = self.connection.as_mut() else { return Ok(()) };
        let msg = ControlMessage::Heartbeat {
            sent_at: crate::clock::rfc3339(now.unix_ms),
            capture_state: self.capture_state.into(),
            spool_depth,
        };
        if let Ok(json) = msg.to_json() {
            conn.transport.send_text(&json)?;
            conn.heartbeats_sent += 1;
        }
        Ok(())
    }

    /// Forget the calls whose `call.end` the gateway has certainly handled and whose
    /// audio is all acked.
    fn confirm_ends(&mut self, work: &[PendingCall]) {
        let Some(conn) = self.connection.as_mut() else { return };
        for call in work.iter().filter(|c| c.ended) {
            let proved = conn
                .calls
                .get(&call.call_id)
                .and_then(|p| p.end_proved_by)
                .is_some_and(|n| conn.heartbeats_answered >= n);
            if proved && lock(&self.spool).finish_call(&call.call_id).unwrap_or(false) {
                conn.calls.remove(&call.call_id);
            }
        }
    }

    fn check_alive(&mut self, now: Now, busy: bool) -> Result<(), TransportError> {
        let Some(conn) = self.connection.as_mut() else { return Ok(()) };
        if !busy {
            conn.last_heard_ms = now.mono_ms;
            return Ok(());
        }
        let quiet = now.mono_ms.saturating_sub(conn.last_heard_ms);
        if quiet >= DEAD_AFTER_MS {
            return Err(TransportError::Io("the gateway stopped answering".into()));
        }
        if quiet >= PROBE_AFTER_MS && !std::mem::replace(&mut conn.probed, true) {
            self.send_heartbeat(now)?;
        }
        Ok(())
    }

    fn read_incoming(
        &mut self,
        now: Now,
        busy: bool,
        outcome: &mut PumpOutcome,
    ) -> Result<(), TransportError> {
        let mut acks = Vec::new();
        // Wait only if an answer is due. An idle connection is just checked for a close.
        let mut wait = if busy { self.recv_slice } else { Duration::from_millis(1) };
        let result = loop {
            let Some(conn) = self.connection.as_mut() else { break Ok(()) };
            let msg = match conn.transport.recv(wait) {
                Ok(Some(msg)) => msg,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            // Then take what else is already here, without waiting for more.
            wait = Duration::from_millis(1);
            conn.last_heard_ms = now.mono_ms;
            conn.probed = false;
            match msg {
                Incoming::Text(text) => {
                    if let Err(e) = self.handle_control(&text, now, &mut acks, outcome) {
                        break Err(e);
                    }
                }
                Incoming::Binary(_) => {
                    // The gateway never sends binary on this socket.
                    tracing::debug!("ignoring unexpected binary frame from the gateway");
                }
                Incoming::Closed { code } => {
                    self.refused(code, outcome);
                    break Err(TransportError::Closed(code));
                }
            }
        };
        // Whatever ended the loop, an ack that arrived is an ack.
        if !acks.is_empty() {
            match lock(&self.spool).ack_all(&acks) {
                Ok(deleted) => outcome.acked += deleted,
                Err(e) => tracing::warn!(error = %e, "acks could not be applied"),
            }
        }
        result
    }

    /// The gateway turned us away, at the upgrade or later.
    fn refused(&self, code: Option<u16>, outcome: &mut PumpOutcome) {
        match code {
            Some(transport::close::FORBIDDEN) => {
                // Terminal until an operator acts: revoked device, tenant
                // mismatch, or a role that may not ingest.
                outcome.device_revoked = true;
                tracing::error!(
                    target: telemetry::TARGET,
                    event = telemetry::event::DEVICE_REVOKED,
                    close_code = transport::close::FORBIDDEN as u64,
                    source = "ingest_close",
                    "ingest refused: device revoked or not permitted"
                );
            }
            Some(transport::close::TOKEN_INVALID) => {
                outcome.token_rejected = true;
            }
            Some(transport::close::TOO_MANY) => {
                // Another agent instance holds the device's connection.
                // Backing off is the whole remedy; retrying immediately
                // would spin against a limit that is not about us.
                tracing::warn!("ingest refused: too many connections for this device");
            }
            _ => {}
        }
    }

    fn handle_control(
        &mut self,
        text: &str,
        now: Now,
        acks: &mut Vec<(String, Channel, u32)>,
        outcome: &mut PumpOutcome,
    ) -> Result<(), TransportError> {
        let Some(conn) = self.connection.as_mut() else { return Ok(()) };
        let Ok(msg) = ControlMessage::from_json(text) else {
            tracing::warn!("undecodable control frame from the gateway");
            return Ok(());
        };
        match msg {
            ControlMessage::Ack { call_id, channel, through_seq } => {
                let Ok(ch) = Channel::from_u8(channel) else { return Ok(()) };
                let sent_at =
                    conn.calls.get(&call_id).and_then(|p| p.sent_at_ms[ch.as_u8() as usize]);
                if let Some(sent_at) = sent_at {
                    // From the last thing sent on the channel to this. The ack may be for
                    // something earlier; what an operator wants is how far behind the
                    // server is, and that is the gap between the two. No call_id: a
                    // telemetry backend is not where per-call identifiers belong.
                    tracing::debug!(
                        target: telemetry::TARGET,
                        event = telemetry::event::UPLINK_ACK_LAG,
                        lag_ms = now.mono_ms.saturating_sub(sent_at),
                        channel = u64::from(channel),
                        "ingest acknowledged"
                    );
                }
                acks.push((call_id, ch, through_seq));
                outcome.verified = true;
                self.backoff.reset();
            }
            ControlMessage::Resume { call_id, acked } => {
                let local = lock(&self.spool).acked_through(&call_id).unwrap_or_default();
                let point = resume::plan(&local, &acked);
                tracing::info!(
                    far_from = point.from_seq(Channel::Far),
                    near_from = point.from_seq(Channel::Near),
                    "resuming a call after reconnect"
                );
                if let Some(p) = conn.calls.get_mut(&call_id) {
                    p.resume_by = None;
                    p.next = Channel::ALL.map(|ch| point.from_seq(ch));
                }
                // An ack as good as any other, and the only one there will be: the
                // gateway does not ack again what it already holds.
                for ch in Channel::ALL {
                    if let Some(&through) = acked.get(&ch.as_u8().to_string()) {
                        acks.push((call_id.clone(), ch, through));
                    }
                }
                outcome.verified = true;
            }
            ControlMessage::CallError { call_id, code, fatal, .. } => {
                // No PII: the gateway's `message` could in principle echo something from
                // the frame, so only the code is logged.
                if !fatal {
                    // Something on the gateway's side did not take. Everything we send is
                    // idempotent, so start over rather than work out what.
                    tracing::warn!(code = %code, "recoverable call error; reconnecting");
                    return Err(TransportError::Io(format!("call error: {code}")));
                }
                // The audio can never be accepted. Seal it, and say how much was
                // lost: a compliance product that quietly drops audio is worse
                // than one that admits it did.
                conn.calls.remove(&call_id);
                match lock(&self.spool).seal(&call_id, &code, now.mono_ms) {
                    Ok(ev) => {
                        tracing::error!(code = %code, "call rejected fatally; spool sealed");
                        self.events.push(ev);
                    }
                    Err(e) => tracing::error!(error = %e, "sealing the spool failed"),
                }
            }
            ControlMessage::HeartbeatAck { policy_version, .. } => {
                conn.heartbeats_answered += 1;
                outcome.verified = true;
                if policy_version != self.policy_version {
                    self.policy_version = policy_version;
                    outcome.policy_version = Some(policy_version);
                }
            }
            _ => tracing::debug!("unexpected control frame direction"),
        }
        Ok(())
    }

    /// Drain everything outstanding, or give up at the deadline.
    ///
    /// Used by sign-out, which must flush before tokens are cleared. Returns the
    /// number of segments still unacked.
    pub fn flush(&mut self, clock: &dyn Fn() -> Now, deadline: Duration) -> u64 {
        let started = std::time::Instant::now();
        self.retry_now();
        while started.elapsed() < deadline {
            let outcome = self.pump(clock());
            if !outcome.busy {
                return 0;
            }
            if outcome.device_revoked || outcome.token_rejected {
                break;
            }
            if !outcome.connected {
                // Not due to reconnect yet.
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.stats().segments
    }

    fn drop_connection(&mut self, t: u64, busy: bool, why: &TransportError) {
        self.close();
        if !busy {
            // The gateway tidying up an idle connection. Nothing is owed, so nothing is
            // wrong; the next call opens another.
            tracing::debug!(reason = %why, "idle ingest connection closed");
            return;
        }
        let delay = self.backoff.next_delay();
        self.next_attempt_ms = t.saturating_add(delay.as_millis() as u64);
        tracing::warn!(
            target: telemetry::TARGET,
            event = telemetry::event::UPLINK_DISCONNECTED,
            reason = %why,
            retry_in_ms = delay.as_millis() as u64,
            spool_depth = self.stats().segments,
            "ingest disconnected"
        );
        self.events
            .push(ClientEvent::new(EventKind::CaptureError, t).with_detail("uplink_reconnect".into()));
    }
}

/// A ULID's 16 binary bytes, for the media record header.
///
/// A `call_id` that is not a ULID cannot happen — the agent mints them — but a
/// zero-filled fallback is better than a panic in the upload path, and the server
/// will reject it visibly with `unknown_call`.
pub fn call_id_bytes(call_id: &str) -> [u8; 16] {
    match call_id.parse::<ulid::Ulid>() {
        Ok(u) => u.to_bytes(),
        Err(_) => {
            tracing::error!("call_id is not a ULID; media records will be rejected");
            [0u8; 16]
        }
    }
}

/// Decode media records the way the gateway does. Used by the integration test's fake
/// gateway and by anything verifying what went out.
pub fn decode_records(bytes: &[u8]) -> Result<Vec<MediaRecord>, sentinel_core::protocol::ProtocolError> {
    MediaRecord::decode_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_core::config::SpoolLimits;
    use sentinel_core::protocol::{
        CallEnd, CallStart, CaptureTier, Direction, EndReason, MediaFlags,
    };
    use sentinel_core::spool::{CallBatch, SegmentRow, Spool};
    use std::sync::{Arc, Mutex};

    /// A transport that records what was sent and replays a scripted inbox.
    #[derive(Default)]
    struct FakeWire {
        sent_text: Vec<String>,
        sent_binary: Vec<Vec<u8>>,
        inbox: std::collections::VecDeque<Incoming>,
        closed: bool,
    }

    #[derive(Clone, Default)]
    struct FakeHandle(Arc<Mutex<FakeWire>>);

    struct FakeTransport(FakeHandle);

    impl Transport for FakeTransport {
        fn send_text(&mut self, s: &str) -> Result<(), TransportError> {
            self.0 .0.lock().unwrap().sent_text.push(s.to_string());
            Ok(())
        }
        fn send_binary(&mut self, b: &[u8]) -> Result<(), TransportError> {
            self.0 .0.lock().unwrap().sent_binary.push(b.to_vec());
            Ok(())
        }
        fn recv(&mut self, _t: Duration) -> Result<Option<Incoming>, TransportError> {
            Ok(self.0 .0.lock().unwrap().inbox.pop_front())
        }
        fn close(&mut self) -> Result<(), TransportError> {
            self.0 .0.lock().unwrap().closed = true;
            Ok(())
        }
    }

    struct FakeFactory {
        handle: FakeHandle,
        fail_next: Arc<Mutex<usize>>,
        connects: Arc<Mutex<usize>>,
    }

    impl TransportFactory for FakeFactory {
        fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError> {
            let mut fail = self.fail_next.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(TransportError::Connect("no route".into()));
            }
            *self.connects.lock().unwrap() += 1;
            Ok(Box::new(FakeTransport(self.handle.clone())))
        }
    }

    struct Rig {
        spool: SharedSpool,
        uplink: Uplink,
        wire: FakeHandle,
        fail_next: Arc<Mutex<usize>>,
        connects: Arc<Mutex<usize>>,
    }

    fn rig() -> Rig {
        let handle = FakeHandle::default();
        let fail_next = Arc::new(Mutex::new(0));
        let connects = Arc::new(Mutex::new(0));
        let factory = FakeFactory {
            handle: handle.clone(),
            fail_next: fail_next.clone(),
            connects: connects.clone(),
        };
        let spool = Arc::new(Mutex::new(Spool::open_in_memory(SpoolLimits::default()).unwrap()));
        let mut uplink = Uplink::new(spool.clone(), Box::new(factory));
        uplink.set_user(Some("uid-a"));
        Rig { spool, uplink, wire: handle, fail_next, connects }
    }

    impl Rig {
        fn begin(&self, call_id: &str, user: &str) {
            let start = call_start(call_id, user).to_json().unwrap();
            lock(&self.spool).begin_call(call_id, &start, 0).unwrap();
        }
        fn push(&self, call_id: &str, ch: Channel, seq: u32) {
            lock(&self.spool)
                .store(
                    &CallBatch {
                        call_id,
                        start: None,
                        segments: &[segment(call_id, ch, seq)],
                        end: None,
                    },
                    0,
                )
                .unwrap();
        }
        fn end(&self, call_id: &str, last_seq: u32) {
            let end = ControlMessage::CallEnd(CallEnd {
                call_id: call_id.into(),
                ended_at: "2026-09-01T10:19:44.802Z".into(),
                reason: EndReason::Hangup,
                last_seq: [("0".to_string(), last_seq)].into_iter().collect(),
            });
            lock(&self.spool).end_call(call_id, &end.to_json().unwrap()).unwrap();
        }
        /// A call in progress with `n` seconds of the borrower.
        fn call(&self, n: u32) {
            self.begin(CALL, "uid-a");
            for seq in 0..n {
                self.push(CALL, Channel::Far, seq);
            }
        }
        fn pump(&mut self, t: u64) -> PumpOutcome {
            self.uplink.pump(Now { mono_ms: t, unix_ms: 1_788_000_000_000 + t })
        }
        fn depth(&self) -> u64 {
            self.uplink.stats().segments
        }
        fn receive(&self, frame: serde_json::Value) {
            self.wire.0.lock().unwrap().inbox.push_back(Incoming::Text(frame.to_string()));
        }
        fn hang_up(&self, code: u16) {
            self.wire.0.lock().unwrap().inbox.push_back(Incoming::Closed { code: Some(code) });
        }
        fn texts(&self) -> Vec<String> {
            self.wire.0.lock().unwrap().sent_text.clone()
        }
        fn forget_sent(&self) {
            let mut w = self.wire.0.lock().unwrap();
            w.sent_text.clear();
            w.sent_binary.clear();
        }
        fn heartbeat_ack(&self) {
            self.receive(serde_json::json!({
                "t":"heartbeat.ack","server_time":"2026-09-01T10:00:00Z","policy_version":0
            }));
        }
    }

    const CALL: &str = "01J8ZQ8H2Q7X9K3M4N5P6R7S8T";

    fn call_start(call_id: &str, user: &str) -> ControlMessage {
        ControlMessage::CallStart(CallStart {
            call_id: call_id.into(),
            started_at: "2026-09-01T10:14:02.113Z".into(),
            user_uid: user.into(),
            device_id: "dev-1".into(),
            tier: CaptureTier::A,
            account_ref: None,
            dialer_call_id: None, continues_call_id: None,
            direction: Direction::Outbound,
            codec: "opus".into(),
            rate: 16000,
        })
    }

    fn segment(call_id: &str, ch: Channel, seq: u32) -> SegmentRow {
        SegmentRow {
            call_id: call_id.into(),
            channel: ch,
            seq,
            timestamp_ms: seq as u64 * 1000,
            flags: MediaFlags::default(),
            payload: vec![seq as u8; 60],
            created_ms: seq as u64 * 1000,
        }
    }

    fn sent_records(wire: &FakeHandle) -> Vec<MediaRecord> {
        wire.0
            .lock()
            .unwrap()
            .sent_binary
            .iter()
            .flat_map(|m| decode_records(m).unwrap())
            .collect()
    }

    #[test]
    fn a_call_sends_its_start_frame_then_its_media() {
        let mut r = rig();
        r.call(3);
        let out = r.pump(0);
        assert!(out.connected);
        assert_eq!(out.sent, 3);

        let wire = r.wire.0.lock().unwrap();
        assert_eq!(wire.sent_text.len(), 1);
        assert!(wire.sent_text[0].contains("\"t\":\"call.start\""));
        assert!(wire.sent_text[0].contains(CALL));
        drop(wire);

        let records = sent_records(&r.wire);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].call_id, call_id_bytes(CALL));
        assert_eq!(records.iter().map(|r| r.seq).collect::<Vec<_>>(), [0, 1, 2]);
    }

    #[test]
    fn segments_are_deleted_only_when_the_server_acks_them() {
        let mut r = rig();
        r.call(5);
        r.pump(0);
        assert_eq!(r.depth(), 5, "sending is not acking");

        // Ending the call must not delete anything either.
        r.end(CALL, 4);
        r.pump(10);
        assert_eq!(r.depth(), 5, "call.end is not an ack");

        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":2}));
        let out = r.pump(20);
        assert_eq!(out.acked, 3);
        assert!(out.verified, "an ack proves the token verified server-side");
        assert_eq!(r.depth(), 2);
    }

    #[test]
    fn a_reconnect_replays_call_start_verbatim_and_resumes_past_the_ack() {
        let mut r = rig();
        r.call(6);
        r.pump(0);
        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":1}));
        r.pump(10);
        assert_eq!(r.depth(), 4);

        // Sever the link.
        r.hang_up(1011);
        let out = r.pump(20);
        assert!(!out.connected);
        assert!(!r.uplink.is_connected());

        // Reconnect. The server reports it actually holds one more than we recorded —
        // our ack write was lost when the link went — so the resume point is its
        // number, not ours.
        r.forget_sent();
        r.receive(serde_json::json!({"t":"resume","call_id":CALL,"acked":{"0":2}}));
        let out = r.pump(200_000);
        assert!(out.connected);

        let texts = r.wire.0.lock().unwrap().sent_text.clone();
        assert!(
            texts.iter().any(|t| t.contains("\"t\":\"call.start\"") && t.contains(CALL)),
            "the original call.start is re-sent verbatim so the server replies with resume"
        );
        assert!(
            sent_records(&r.wire).is_empty(),
            "media waits for the resume reply rather than replaying the whole backlog"
        );

        // The resume arrived during that pass; the next one honours it.
        r.pump(200_100);
        let seqs: Vec<u32> = sent_records(&r.wire).iter().map(|x| x.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5], "resume from acked + 1, using the server's higher mark");

        // And a further pass re-sends nothing: an unacked segment is not a reason to
        // put the same seconds on the wire again on every tick.
        r.wire.0.lock().unwrap().sent_binary.clear();
        r.pump(200_200);
        assert!(sent_records(&r.wire).is_empty(), "no duplicate sends within a connection");
    }

    #[test]
    fn a_gateway_that_never_answers_with_resume_does_not_stall_the_upload_forever() {
        let mut r = rig();
        r.call(3);
        r.pump(0);
        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":0}));
        r.pump(10);
        r.hang_up(1011);
        r.pump(20);

        // Reconnect with a silent gateway.
        r.wire.0.lock().unwrap().sent_binary.clear();
        r.pump(200_000);
        assert!(sent_records(&r.wire).is_empty(), "held, waiting for resume");
        r.pump(200_000 + RESUME_TIMEOUT_MS);
        let seqs: Vec<u32> = sent_records(&r.wire).iter().map(|x| x.seq).collect();
        assert_eq!(seqs, vec![1, 2], "past the timeout, restart from our own ack mark");
    }

    #[test]
    fn a_fatal_call_error_seals_the_call_and_reports_the_loss() {
        let mut r = rig();
        r.call(4);
        r.pump(0);
        r.receive(serde_json::json!({
                "t":"call.error","call_id":CALL,"code":"tenant_mismatch",
                "message":"certificate tenant does not match token","fatal":true
            }));
        r.pump(10);

        assert_eq!(r.depth(), 0, "audio that can never be accepted is dropped");
        let events = r.uplink.take_events();
        let eviction = events
            .iter()
            .find(|e| e.kind == EventKind::SpoolEviction)
            .expect("the loss is reported, not swallowed");
        assert_eq!(eviction.count, Some(4));
        assert!(lock(&r.spool).is_sealed(CALL).unwrap());
    }

    #[test]
    fn a_segment_that_cannot_be_sent_is_replaced_by_marked_silence_and_reported() {
        let mut r = rig();
        r.call(3);
        // No encoder of ours makes one, but a damaged spool might hold it.
        let row = SegmentRow {
            call_id: CALL.into(),
            channel: Channel::Far,
            seq: 3,
            timestamp_ms: 3_000,
            flags: MediaFlags { foreign: true, silence_inserted: false },
            payload: vec![1; usize::from(u16::MAX) + 1],
            created_ms: 0,
        };
        lock(&r.spool).push(&row).unwrap();
        r.end(CALL, 3);
        r.pump(0);

        let sent = sent_records(&r.wire);
        assert_eq!(sent.iter().map(|x| x.seq).collect::<Vec<_>>(), [0, 1, 2, 3], "no hole");
        assert_eq!(sent[3].flags, MediaFlags { foreign: true, silence_inserted: true });
        assert_eq!(sent[3].timestamp_ms, 3_000);
        let packets = sentinel_core::protocol::unpack_segment(&sent[3].payload).unwrap();
        assert_eq!(packets, vec![Vec::<u8>::new(); FRAMES_PER_SEGMENT], "a second of silence");
        let events = r.uplink.take_events();
        let lost: Vec<_> = events.iter().filter(|e| e.kind == EventKind::SpoolEviction).collect();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].detail.as_deref(), Some("segment_unsendable"));

        r.pump(10);
        assert_eq!(sent_records(&r.wire).len(), 4, "and not tried again");
        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":3}));
        r.heartbeat_ack();
        r.pump(20);
        assert_eq!(r.depth(), 0);
        assert!(lock(&r.spool).pending_calls().unwrap().is_empty(), "the call is finished");
    }

    #[test]
    fn a_non_fatal_call_error_keeps_the_audio() {
        let mut r = rig();
        r.call(1);
        r.pump(0);
        r.receive(serde_json::json!({"t":"call.error","call_id":CALL,"code":"internal","message":"x","fatal":false}));
        assert!(!r.pump(10).connected, "sending it all again is how it is put right");
        assert_eq!(r.depth(), 1);
    }

    #[test]
    fn a_4403_close_reports_revocation_so_capture_can_stop() {
        let mut r = rig();
        r.call(0);
        r.pump(0);
        r.hang_up(4403);
        let out = r.pump(10);
        assert!(out.device_revoked);
        assert!(!out.connected);
    }

    #[test]
    fn a_4401_close_asks_for_a_token_refresh_rather_than_a_stop() {
        let mut r = rig();
        r.call(1);
        r.pump(0);
        r.hang_up(4401);
        let out = r.pump(10);
        assert!(out.token_rejected);
        assert!(!out.device_revoked, "an expired token is not a revoked device");
    }

    #[test]
    fn a_failed_connect_backs_off_instead_of_spinning() {
        let mut r = rig();
        r.call(1);
        *r.fail_next.lock().unwrap() = 3;
        let mut attempts = 0;
        let mut now = 0u64;
        for _ in 0..200 {
            let out = r.pump(now);
            if out.connected {
                break;
            }
            attempts += 1;
            now += 100;
        }
        assert!(r.uplink.is_connected());
        assert!(
            attempts > 3,
            "the backoff must delay retries; a spin would connect on the fourth pass"
        );
        assert_eq!(*r.connects.lock().unwrap(), 1);
    }

    #[test]
    fn segments_are_batched_ten_to_a_message() {
        let mut r = rig();
        r.call(25);
        r.pump(0);
        r.pump(10);
        let sizes: Vec<usize> = r
            .wire
            .0
            .lock()
            .unwrap()
            .sent_binary
            .iter()
            .map(|m| decode_records(m).unwrap().len())
            .collect();
        assert_eq!(sizes, vec![10, 10, 5], "10 segments per message, remainder last");
    }

    #[test]
    fn both_channels_upload_and_are_acked_independently() {
        let mut r = rig();
        r.call(3);
        for seq in 0..3 {
            r.push(CALL, Channel::Near, seq);
        }
        r.pump(0);
        assert_eq!(sent_records(&r.wire).len(), 6);

        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":1,"through_seq":2}));
        r.pump(10);
        assert_eq!(r.depth(), 3, "only the near channel was acked");
    }

    #[test]
    fn a_heartbeat_ack_with_a_new_policy_version_is_surfaced() {
        let mut r = rig();
        r.call(1);
        r.pump(0);
        r.receive(serde_json::json!({"t":"heartbeat.ack","server_time":"2026-09-01T10:00:00Z","policy_version":7}));
        let out = r.pump(10);
        assert_eq!(out.policy_version, Some(7));
        assert!(out.verified);

        // The same version again is not a change and must not trigger a re-fetch.
        r.receive(serde_json::json!({"t":"heartbeat.ack","server_time":"2026-09-01T10:00:30Z","policy_version":7}));
        assert_eq!(r.pump(20).policy_version, None);
    }

    #[test]
    fn an_undecodable_control_frame_does_not_kill_the_connection() {
        let mut r = rig();
        r.call(1);
        r.pump(0);
        r.wire
            .0
            .lock()
            .unwrap()
            .inbox
            .push_back(Incoming::Text("{not json".into()));
        assert!(r.pump(10).connected);
    }

    #[test]
    fn a_call_recovered_from_the_spool_at_startup_is_uploaded() {
        // The agent was killed mid-call; the service relaunched it. Nothing in memory
        // knows about the call, so the spool has to be the source of truth.
        let mut r = rig();
        r.call(2);
        assert_eq!(r.pump(0).sent, 2);
        assert!(r.texts()[0].contains("call.start"));
    }

    #[test]
    fn nothing_to_send_means_no_connection() {
        let mut r = rig();
        for t in 0..100 {
            assert!(!r.pump(t * 1_000).connected);
        }
        assert_eq!(*r.connects.lock().unwrap(), 0);
    }

    #[test]
    fn an_idle_connection_is_closed_after_a_minute() {
        let mut r = rig();
        r.call(1);
        r.end(CALL, 0);
        r.pump(0);
        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":0}));
        r.heartbeat_ack();
        r.pump(10);
        assert!(r.pump(59_000).connected);
        assert!(!r.pump(61_000).connected);
        assert!(r.wire.0.lock().unwrap().closed);
    }

    #[test]
    fn a_call_is_forgotten_only_once_the_gateway_has_seen_its_end() {
        let mut r = rig();
        r.call(1);
        r.end(CALL, 0);
        r.pump(0);
        r.receive(serde_json::json!({"t":"ack","call_id":CALL,"channel":0,"through_seq":0}));
        r.pump(10);
        assert_eq!(r.depth(), 0);
        // Every second of audio is safe, but if the link dropped now the server might
        // never have been told that the call ended.
        assert!(r.pump(20).busy, "call.end is still unconfirmed");

        r.hang_up(1006);
        r.pump(30);
        r.forget_sent();
        r.pump(200_000);
        r.receive(serde_json::json!({"t":"resume","call_id":CALL,"acked":{"0":0}}));
        r.pump(200_010);
        r.pump(200_020);
        assert!(r.texts().iter().any(|t| t.contains("call.end")), "sent again");
        r.heartbeat_ack();
        r.pump(200_030);
        assert!(!r.pump(200_040).busy);
        assert!(lock(&r.spool).pending_calls().unwrap().is_empty());
    }

    #[test]
    fn a_resume_deletes_what_the_server_already_holds() {
        // It will not ack those again, so without this they would sit in the spool until
        // they aged out, and be reported as lost.
        let mut r = rig();
        r.call(3);
        r.pump(0);
        r.hang_up(1006);
        r.pump(10);
        r.pump(200_000);
        r.receive(serde_json::json!({"t":"resume","call_id":CALL,"acked":{"0":2}}));
        assert_eq!(r.pump(200_010).acked, 3);
        assert_eq!(r.depth(), 0);
    }

    #[test]
    fn another_agents_calls_wait_for_that_agent() {
        // Shift change on a shared desktop, with the first agent's backlog still here.
        // Offered under the second agent's token the gateway would reject them fatally,
        // and a fatal rejection deletes the audio.
        let mut r = rig();
        let theirs = ulid::Ulid::new().to_string();
        r.begin(&theirs, "uid-b");
        r.push(&theirs, Channel::Far, 0);
        assert!(!r.pump(0).busy);
        r.call(1);
        r.pump(10);
        assert!(r.texts().iter().all(|t| !t.contains(&theirs)));

        r.uplink.set_user(Some("uid-b"));
        r.forget_sent();
        r.pump(20);
        assert!(r.texts().iter().any(|t| t.contains(&theirs)));
        assert!(r.texts().iter().all(|t| !t.contains(CALL)));
    }

    #[test]
    fn two_windows_sessions_never_send_the_same_call_or_each_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spool.db");
        // An agent process: its own connection to the shared file, its own socket.
        let agent = |session: u32, uid: &str| {
            let mut r = rig();
            *lock(&r.spool) = Spool::open(&path, "k", SpoolLimits::default(), 1).unwrap();
            r.uplink.session = session;
            r.uplink.set_user(Some(uid));
            r
        };
        let mut a = agent(1, "uid-a");
        let mut b = agent(2, "uid-b");
        let mut a_again = agent(3, "uid-a");
        let calls: Vec<String> = (0..2).map(|_| ulid::Ulid::new().to_string()).collect();
        for (id, uid) in calls.iter().zip(["uid-a", "uid-b"]) {
            a.begin(id, uid);
            a.push(id, Channel::Far, 0);
        }
        let sent = |r: &Rig, id: &String| r.texts().iter().any(|t| t.contains(id));
        for t in 0..40 {
            for r in [&mut a, &mut b, &mut a_again] {
                r.pump(t * 1_000);
            }
        }
        assert!(sent(&a, &calls[0]) && !sent(&a, &calls[1]));
        assert!(sent(&b, &calls[1]) && !sent(&b, &calls[0]));
        assert!(a_again.texts().is_empty(), "the first session is already sending it");
        assert!(!a_again.uplink.is_connected());

        a.uplink.set_user(None);
        a_again.pump(41_000);
        assert!(sent(&a_again, &calls[0]), "and when that signs out, this one goes on");
    }

    #[test]
    fn a_large_backlog_never_has_more_calls_open_than_the_gateway_allows() {
        let mut r = rig();
        let calls: Vec<String> = (0..150).map(|_| ulid::Ulid::new().to_string()).collect();
        for id in &calls {
            r.begin(id, "uid-a");
            r.push(id, Channel::Far, 0);
            r.end(id, 0);
        }
        let (mut open, mut most) = (0_usize, 0);
        for t in 0..2_000 {
            let out = r.pump(t * 10);
            for text in r.texts() {
                let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                match v["t"].as_str().unwrap() {
                    "call.start" => {
                        open += 1;
                        most = most.max(open);
                        r.receive(serde_json::json!({
                            "t":"ack","call_id":v["call_id"],"channel":0,"through_seq":0
                        }));
                    }
                    "call.end" => open -= 1,
                    "heartbeat" => r.heartbeat_ack(),
                    _ => {}
                }
            }
            r.forget_sent();
            if !out.busy && t > 0 {
                break;
            }
        }
        assert_eq!(r.depth(), 0);
        assert!(lock(&r.spool).pending_calls().unwrap().is_empty());
        assert!(most <= 64, "{most} calls open at once");
        assert_eq!(*r.connects.lock().unwrap(), 1, "one connection for all of it");
    }

    #[test]
    fn a_dead_link_is_noticed_without_waiting_for_tcp() {
        let mut r = rig();
        r.call(1);
        r.pump(0);
        r.pump(21_000);
        assert!(r.texts().iter().any(|t| t.contains("heartbeat")), "asks first");
        assert!(r.pump(44_000).connected);
        assert!(!r.pump(46_000).connected);
        assert_eq!(r.depth(), 1);
    }

    #[test]
    fn a_refusal_at_the_upgrade_means_what_it_means_later() {
        struct Refusing(u16);
        impl TransportFactory for Refusing {
            fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError> {
                Err(TransportError::Closed(Some(self.0)))
            }
        }
        for code in [4401, 4403] {
            let mut r = rig();
            r.call(1);
            r.uplink = Uplink::new(r.spool.clone(), Box::new(Refusing(code)));
            r.uplink.set_user(Some("uid-a"));
            let out = r.pump(0);
            assert_eq!((out.token_rejected, out.device_revoked), (code == 4401, code == 4403));
        }
    }
}
