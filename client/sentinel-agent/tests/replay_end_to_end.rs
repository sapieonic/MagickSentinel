//! Spec section 14, integration: the agent as it ships, threads and all, against a test
//! gateway, with no audio hardware.
//!
//! The gateway here is a real WebSocket server speaking the real wire protocol from
//! `contracts/wire.md`: it decodes the media records byte for byte, acks cumulatively
//! per `(call_id, channel)` the way the contract requires, and can be told to stall a
//! connection or to drop it mid-call.
//!
//! These run in real time, so the policy ends calls sooner than a real one would. The
//! rules themselves are tested on a simulated clock, in `capture_loop.rs`.

mod common;

use common::{app, world, Call, FakeFactory, Shared, Time, MIC, SPEAKER};
use sentinel_agent::agent::{Agent, AgentIdentityInfo, AgentParts};
use sentinel_agent::api::{
    ApiError, HeartbeatAck, SentinelApi, SessionResponse, SessionUser,
};
use sentinel_agent::audio::{self, AudioHandle, CaptureFactory, CapturePolicy, Waker};
use sentinel_agent::auth::browser::RecordingLauncher;
use sentinel_agent::auth::pkce::OidcConfig;
use sentinel_agent::auth::store::MemoryTokenStore;
use sentinel_agent::auth::{AuthError, AuthService, TokenEndpoint, TokenSet, TokenStore};
use sentinel_agent::clock::{Clock, Now};
use sentinel_agent::heartbeat::Heartbeat;
use sentinel_agent::ipc::NullServiceClient;
use sentinel_agent::pipeline::{lock, SharedSpool};
use sentinel_agent::ui::{self, WidgetLink};
use sentinel_agent::uplink::transport::{ConnectParams, WsTransport};
use sentinel_agent::uplink::{Transport, TransportError, TransportFactory, Uplink};
use sentinel_agent::widget::{HostCall, Rect, WidgetShell, WidgetState};
use sentinel_capture::call::{CallMonitor, CallSignal};
use sentinel_capture::device::Direction;
use sentinel_capture::replay::WavReplaySource;
use sentinel_capture::source::CaptureSource;
use sentinel_capture::SAMPLE_RATE;
use sentinel_core::config::{Policy, SoftphoneConfig, SpoolLimits, VadConfig};
use sentinel_core::protocol::{CaptureTier, Channel, ControlMessage, EndReason, MediaRecord};
use sentinel_core::spool::{CallBatch, SegmentRow, Spool};
use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- fake gateway

/// What the gateway saw, for the test to assert on.
#[derive(Default)]
struct Received {
    starts: Vec<ControlMessage>,
    ends: Vec<ControlMessage>,
    /// Every `(channel, seq)` the gateway durably "stored", in arrival order.
    stored: Vec<(u8, u32)>,
    /// Highest contiguous sequence per `(call_id, channel)` — what a cumulative ack
    /// is allowed to claim.
    watermark: BTreeMap<(String, u8), u32>,
    /// Payload bytes per `(call_id, channel, seq)`, so the test can prove the audio survived
    /// the round trip rather than just the headers.
    payloads: BTreeMap<(String, u8, u32), Vec<u8>>,
    heartbeats: u32,
    connections: u32,
}

struct Gateway {
    port: u16,
    received: Arc<Mutex<Received>>,
    /// When set, the gateway closes the connection after storing this many segments,
    /// then serves the next connection normally.
    drop_after: Arc<AtomicU64>,
    /// The next connection's upgrade is answered only after this many milliseconds.
    stall_ms: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl Gateway {
    fn start() -> Gateway {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gateway");
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Received::default()));
        let drop_after = Arc::new(AtomicU64::new(u64::MAX));
        let stall_ms = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let g = Gateway {
            port,
            received: received.clone(),
            drop_after: drop_after.clone(),
            stall_ms: stall_ms.clone(),
            stop: stop.clone(),
        };

        std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let received = received.clone();
                        let drop_after = drop_after.clone();
                        let stall = stall_ms.swap(0, Ordering::SeqCst);
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(stall));
                            serve(stream, received, drop_after)
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        g
    }

    fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/v1/ingest", self.port)
    }

    /// Every call, put back together from what was stored.
    fn calls(&self) -> Vec<Call> {
        let r = self.snapshot();
        let mut calls: BTreeMap<String, Call> = BTreeMap::new();
        for start in &r.starts {
            let ControlMessage::CallStart(start) = start else { unreachable!() };
            let packets = [0u8, 1].map(|ch| {
                let rows = r.payloads.iter().filter(|((id, c, _), _)| *id == start.call_id && *c == ch);
                rows.enumerate()
                    .flat_map(|(i, ((_, _, seq), payload))| {
                        assert_eq!(*seq, i as u32, "channel {ch} runs from 0 without a hole");
                        sentinel_core::protocol::unpack_segment(payload).unwrap()
                    })
                    .map(|p| p.to_vec())
                    .collect()
            });
            let end = r.ends.iter().find_map(|e| match e {
                ControlMessage::CallEnd(e) if e.call_id == start.call_id => Some(e.clone()),
                _ => None,
            });
            calls.insert(start.call_id.clone(), Call { start: start.clone(), end, packets });
        }
        calls.into_values().collect()
    }

    fn snapshot(&self) -> std::sync::MutexGuard<'_, Received> {
        self.received.lock().unwrap()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[allow(clippy::result_large_err)] // the handshake callback's error type is tungstenite's
fn serve(stream: TcpStream, received: Arc<Mutex<Received>>, drop_after: Arc<AtomicU64>) {
    // The real gateway requires the bearer token and the sub-protocol; check both, so
    // a client that stops sending them fails the test rather than passing quietly.
    let mut saw_auth = false;
    let mut saw_protocol = false;
    let callback = |req: &tungstenite::handshake::server::Request,
                    mut resp: tungstenite::handshake::server::Response| {
        saw_auth = req
            .headers()
            .get("Authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("Bearer "));
        saw_protocol = req
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|v| v.to_str().ok())
            == Some("sentinel.v1");
        resp.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            "sentinel.v1".parse().unwrap(),
        );
        Ok(resp)
    };

    let Ok(mut ws) = tungstenite::accept_hdr(stream, callback) else { return };
    assert!(saw_auth, "the gateway requires Authorization: Bearer");
    assert!(saw_protocol, "the gateway requires the sentinel.v1 sub-protocol");

    {
        let mut r = received.lock().unwrap();
        r.connections += 1;
    }

    let mut stored_this_connection = 0u64;
    let mut resumed: std::collections::BTreeSet<String> = Default::default();

    loop {
        let Ok(msg) = ws.read() else { return };
        match msg {
            tungstenite::Message::Text(text) => {
                let Ok(control) = ControlMessage::from_json(&text) else { continue };
                match &control {
                    ControlMessage::CallStart(start) => {
                        let known = {
                            let mut r = received.lock().unwrap();
                            let known = r
                                .starts
                                .iter()
                                .any(|s| matches!(s, ControlMessage::CallStart(p) if p.call_id == start.call_id));
                            r.starts.push(control.clone());
                            known
                        };
                        // wire.md 3.1: a repeated call.start is the reconnect path;
                        // reply with `resume`, not a new call row.
                        if known && resumed.insert(start.call_id.clone()) {
                            let acked: BTreeMap<String, u32> = {
                                let r = received.lock().unwrap();
                                r.watermark
                                    .iter()
                                    .filter(|((c, _), _)| c == &start.call_id)
                                    .map(|((_, ch), v)| (ch.to_string(), *v))
                                    .collect()
                            };
                            let resume = ControlMessage::Resume {
                                call_id: start.call_id.clone(),
                                acked,
                            };
                            let _ = ws.send(tungstenite::Message::Text(
                                resume.to_json().unwrap().into(),
                            ));
                        }
                    }
                    ControlMessage::CallEnd(_) => {
                        received.lock().unwrap().ends.push(control.clone());
                    }
                    ControlMessage::Heartbeat { .. } => {
                        received.lock().unwrap().heartbeats += 1;
                        let ack = ControlMessage::HeartbeatAck {
                            server_time: "2026-09-01T10:00:00.000Z".into(),
                            policy_version: 0,
                        };
                        let _ = ws.send(tungstenite::Message::Text(ack.to_json().unwrap().into()));
                    }
                    _ => {}
                }
            }
            tungstenite::Message::Binary(bytes) => {
                let records = MediaRecord::decode_all(&bytes).expect("well-formed media message");
                let mut acks: Vec<ControlMessage> = Vec::new();
                {
                    let mut r = received.lock().unwrap();
                    for rec in &records {
                        let call_id = ulid::Ulid::from_bytes(rec.call_id).to_string();
                        let ch = rec.channel.as_u8();
                        r.stored.push((ch, rec.seq));
                        r.payloads.insert((call_id.clone(), ch, rec.seq), rec.payload.clone());
                        // Cumulative, and only over a contiguous run from 0: the contract
                        // lets an ack claim everything at or below `through_seq`, so a
                        // gateway that advanced over a hole would tell the client to
                        // delete audio it never received.
                        let mark = r.watermark.get(&(call_id.clone(), ch)).copied();
                        if rec.seq == mark.map_or(0, |m| m + 1) {
                            r.watermark.insert((call_id.clone(), ch), rec.seq);
                        }
                        if let Some(&through_seq) = r.watermark.get(&(call_id.clone(), ch)) {
                            acks.push(ControlMessage::Ack { call_id, channel: ch, through_seq });
                        }
                    }
                    stored_this_connection += records.len() as u64;
                }
                if stored_this_connection >= drop_after.load(Ordering::SeqCst) {
                    // Sever the link mid-call without a close frame, the way a dropped
                    // Wi-Fi link does.
                    drop_after.store(u64::MAX, Ordering::SeqCst);
                    return;
                }
                for ack in acks {
                    let _ = ws.send(tungstenite::Message::Text(ack.to_json().unwrap().into()));
                }
            }
            tungstenite::Message::Close(_) => return,
            _ => {}
        }
    }
}

// ----------------------------------------------------------------- the runtime

struct WsFactory {
    url: String,
}

impl TransportFactory for WsFactory {
    fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        Ok(Box::new(WsTransport::connect(&ConnectParams {
            url: self.url.clone(),
            bearer_token: "test-id-token".into(),
            // The loopback test gateway does not do TLS, and `validate_url` only permits
            // ws:// to loopback for exactly this reason.
            tls: None,
        })?))
    }
}

fn policy() -> Policy {
    Policy {
        vad: VadConfig {
            hangup_silence_ms: 2_000,
            wrap_ms: 500,
            debounce_ms: 300,
            ..VadConfig::default()
        },
        ..Policy::default()
    }
}

#[derive(Default)]
struct Api {
    ended: AtomicBool,
}

impl SentinelApi for Api {
    fn open_session(&self, _: &str) -> Result<SessionResponse, ApiError> {
        Ok(SessionResponse {
            user: SessionUser {
                firebase_uid: "uid-agent-a".into(),
                tenant_id: "t".into(),
                role: "agent".into(),
                display_name: "A".into(),
                status: "active".into(),
            },
            policy: policy(),
            server_time: "2026-09-01T10:00:00.000Z".into(),
        })
    }
    fn get_policy(&self, _: &str) -> Result<Policy, ApiError> {
        Ok(policy())
    }
    fn heartbeat(&self, _: &str, _: &Heartbeat) -> Result<HeartbeatAck, ApiError> {
        Ok(HeartbeatAck {
            policy_version: 0,
            server_time: "2026-09-01T10:00:00.000Z".into(),
            commands: vec![],
        })
    }
    fn end_session(&self, _: &str) -> Result<(), ApiError> {
        self.ended.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct Tokens;

impl TokenEndpoint for Tokens {
    fn exchange_code(
        &self,
        _: &OidcConfig,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<TokenSet, AuthError> {
        unreachable!()
    }
    fn refresh(&self, _: &OidcConfig, _: &str) -> Result<TokenSet, AuthError> {
        Ok(TokenSet {
            id_token: "test-id-token".into(),
            refresh_token: Some("rt".into()),
            expires_in_s: 3600,
            uid: "uid-agent-a".into(),
        })
    }
}

#[derive(Clone, Default)]
struct Widget {
    shown: Arc<Mutex<Option<WidgetState>>>,
    clicks: Arc<Mutex<Vec<HostCall>>>,
}

impl WidgetShell for Widget {
    fn post_state(&mut self, state: &WidgetState) -> anyhow::Result<()> {
        *self.shown.lock().unwrap() = Some(state.clone());
        Ok(())
    }
    fn drain_host_calls(&mut self) -> Vec<HostCall> {
        std::mem::take(&mut self.clicks.lock().unwrap())
    }
    fn set_position(&mut self, _: Rect) -> anyhow::Result<()> {
        Ok(())
    }
    fn position(&self) -> Rect {
        sentinel_agent::widget::position::DEFAULT_RECT
    }
    fn show(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    fn hide(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The agent, wired the way `main` does it.
struct Runtime {
    clock: Clock,
    world: Shared,
    spool: SharedSpool,
    store: Arc<MemoryTokenStore>,
    api: Arc<Api>,
    widget: Widget,
    ui: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl Runtime {
    fn start(gateway: &Gateway) -> Runtime {
        let clock = Clock::start();
        let world = world();
        let theirs = FakeFactory { world: world.clone(), time: Time::Real(clock) };
        Runtime::start_with(gateway, clock, world, move || Box::new(theirs))
    }

    fn start_with(
        gateway: &Gateway,
        clock: Clock,
        world: Shared,
        make: impl FnOnce() -> Box<dyn CaptureFactory> + Send + 'static,
    ) -> Runtime {
        let spool: SharedSpool =
            Arc::new(Mutex::new(Spool::open_in_memory(SpoolLimits::default()).unwrap()));
        let waker = Arc::new(Waker::default());
        let audio: Arc<AudioHandle> = Arc::new(
            audio::spawn(
                make,
                spool.clone(),
                "device-1".into(),
                CaptureTier::A,
                CapturePolicy::from(&policy()),
                clock,
                waker.clone(),
            )
            .unwrap(),
        );
        let store = Arc::new(MemoryTokenStore::new());
        store.save_refresh_token("rt").unwrap();
        let api = Arc::new(Api::default());
        let widget = Widget::default();
        let link = WidgetLink::default();
        let mut agent = Agent::new(AgentParts {
            spool: spool.clone(),
            uplink: Uplink::new(spool.clone(), Box::new(WsFactory { url: gateway.url() })),
            auth: Arc::new(AuthService::new(
                OidcConfig {
                    authorize_endpoint: "https://idp/auth".into(),
                    token_endpoint: "https://idp/token".into(),
                    client_id: "sentinel-desktop".into(),
                    tenant_id: None,
                    scopes: vec![],
                },
                store.clone(),
                Arc::new(Tokens),
                Arc::new(RecordingLauncher::default()),
            )),
            api: api.clone(),
            service: Box::new(NullServiceClient),
            browser: Arc::new(RecordingLauncher::default()),
            audio: audio.clone(),
            widget: Box::new(link.clone()),
            token: Arc::default(),
            clock,
            waker: waker.clone(),
            policy: None,
            info: AgentIdentityInfo {
                device_id: "device-1".into(),
                tier: Some(CaptureTier::A),
                ..AgentIdentityInfo::default()
            },
            input_idle_ms: Box::new(|| 0),
        });
        let agent = std::thread::spawn(move || agent.run());
        let mut shell = widget.clone();
        let ui = std::thread::spawn(move || ui::run(&mut shell, &link, &audio, &waker, agent));
        Runtime { clock, world, spool, store, api, widget, ui: Some(ui) }
    }

    fn ms(&self) -> u64 {
        self.clock.now().mono_ms
    }

    /// `ms` on this process's clock, as a wall clock reads it.
    fn unix(&self, ms: u64) -> u64 {
        let now = self.clock.now();
        now.unix_ms + ms - now.mono_ms
    }

    fn pick_up(&self) {
        let mut w = self.world.lock().unwrap();
        w.app = Some(app("chrome.exe", 100));
        w.rendering = true;
    }

    fn hang_up(&self) {
        self.world.lock().unwrap().app = None;
    }

    /// Both sides speak for `ms`, `after` ms from now. Returns when that starts.
    fn speech(&self, after: u64, ms: u64) -> u64 {
        let from = self.ms() + after;
        let mut w = self.world.lock().unwrap();
        w.near.push((from, from + ms));
        w.far.push((from, from + ms));
        from
    }

    fn click(&self, call: HostCall) {
        self.widget.clicks.lock().unwrap().push(call);
    }

    /// Nothing left to send, call ends included.
    fn drained(&self) -> bool {
        lock(&self.spool).pending_calls().unwrap().is_empty()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.click(HostCall::Shutdown);
        if let Some(ui) = self.ui.take() {
            let _ = ui.join();
        }
    }
}

#[track_caller]
fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const A_WHILE: Duration = Duration::from_secs(20);

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Every packet between two moments was really captured, not filled in.
#[track_caller]
fn unbroken(call: &Call, from: u64, to: u64) {
    let at = |t: u64| (t.saturating_sub(call.started_ms()) / 20) as usize;
    for (ch, packets) in call.packets.iter().enumerate() {
        let missing = packets[at(from)..at(to)].iter().filter(|p| p.is_empty()).count();
        assert_eq!(missing, 0, "channel {ch} lost {missing} packets");
    }
}

// ----------------------------------------------------------------------- tests

#[test]
fn a_call_reaches_the_gateway_whole_although_connecting_takes_seconds() {
    let gateway = Gateway::start();
    gateway.stall_ms.store(3_000, Ordering::SeqCst);
    let rt = Runtime::start(&gateway);
    sleep(300);
    rt.pick_up();
    let spoke = rt.speech(1_500, 4_000);
    wait_for("recording to show", A_WHILE, || {
        rt.widget.shown.lock().unwrap().as_ref().is_some_and(|s| s.recording)
    });
    sleep((spoke + 4_200).saturating_sub(rt.ms()));
    let released = rt.unix(rt.ms());
    rt.hang_up();
    wait_for("the spool to drain", A_WHILE, || {
        rt.drained() && !gateway.snapshot().ends.is_empty()
    });

    let calls = gateway.calls();
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    let (spoke, start) = (rt.unix(spoke), &call.start);
    let lead = spoke.saturating_sub(call.started_ms());
    assert!((700..=1_200).contains(&lead), "starts {lead} ms before the first word");
    for ch in Channel::ALL {
        let heard = call.speech_from(ch, 0).unwrap();
        assert!(heard.abs_diff(spoke) <= 100, "{ch:?} is {} ms out", heard as i64 - spoke as i64);
    }
    unbroken(call, spoke, released - 200);
    assert_eq!(call.end.as_ref().unwrap().reason, EndReason::Hangup);
    assert_eq!(start.user_uid, "uid-agent-a", "attribution is stamped at call.start");
    assert_eq!(start.device_id, "device-1");
    assert_eq!((start.codec.as_str(), start.rate), ("opus", 16_000));
    assert_eq!(start.tier, CaptureTier::A);
    // wire.md: a client-generated ULID, 26 Crockford base32 characters.
    assert_eq!(start.call_id.len(), 26);
    assert!(start.call_id.parse::<ulid::Ulid>().is_ok());
    assert!(gateway.snapshot().payloads.values().all(|p| {
        sentinel_core::protocol::unpack_segment(p).unwrap().len() == 50
    }));
    assert_eq!(rt.world.lock().unwrap().open_now, 0);
}

#[test]
fn a_connection_dropped_mid_call_resumes_without_losing_or_repeating_audio() {
    // Spec 14, chaos: sever the network mid-call; verify no data loss and correct
    // resume.
    let gateway = Gateway::start();
    gateway.drop_after.store(4, Ordering::SeqCst);
    let rt = Runtime::start(&gateway);
    rt.pick_up();
    let spoke = rt.speech(1_200, 6_000);
    sleep(7_300);
    rt.hang_up();
    wait_for("the spool to drain", Duration::from_secs(40), || {
        rt.drained() && !gateway.snapshot().ends.is_empty()
    });

    let calls = gateway.calls();
    assert_eq!(calls.len(), 1, "the same client-generated call_id, which makes retry idempotent");
    unbroken(&calls[0], rt.unix(spoke), rt.unix(spoke + 5_800));
    let seen = gateway.snapshot();
    assert!(seen.connections >= 2, "the drop forced a reconnect");
    assert!(seen.starts.len() >= 2, "call.start is replayed so that the gateway answers resume");
    assert!(seen.starts.windows(2).all(|p| p[0] == p[1]), "verbatim");
}

#[test]
fn a_browser_that_never_lets_go_gives_linked_records_and_no_pii() {
    let gateway = Gateway::start();
    let rt = Runtime::start(&gateway);
    rt.pick_up();
    rt.speech(1_000, 1_500);
    // Quiet for longer than `hangup_silence_ms`, then more of the same conversation.
    rt.speech(6_000, 1_500);
    wait_for("both records", A_WHILE, || gateway.snapshot().ends.len() == 2 && rt.drained());

    let calls = gateway.calls();
    assert_eq!(calls.len(), 2);
    for c in &calls {
        assert_eq!(c.end.as_ref().unwrap().reason, EndReason::Silence);
        // Spec 12.10. `account_ref` is a borrower's loan reference and part of the
        // contract; with no UIA scrape configured it is null rather than a guess.
        assert_eq!(c.start.account_ref, None);
    }
    assert_eq!(calls[1].start.continues_call_id.as_ref(), Some(&calls[0].start.call_id));
    let seen = gateway.snapshot();
    for msg in seen.starts.iter().chain(seen.ends.iter()) {
        let json = msg.to_json().unwrap();
        for forbidden in ["borrower", "transcript", "amount", "display_name", "email", "chrome"] {
            assert!(!json.contains(forbidden), "control frame leaked {forbidden}: {json}");
        }
    }
    let w = rt.world.lock().unwrap();
    let ids: Vec<&str> = w.opened.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, [MIC, SPEAKER], "the streams stayed open throughout");
}

#[test]
fn signing_out_mid_call_uploads_what_was_said_and_records_nothing_more() {
    let gateway = Gateway::start();
    let rt = Runtime::start(&gateway);
    rt.pick_up();
    rt.speech(1_000, 20_000);
    sleep(3_000);
    rt.click(HostCall::SignOut);
    wait_for("the session to end", A_WHILE, || rt.api.ended.load(Ordering::SeqCst));

    // Everything had been sent and confirmed before the token went.
    assert!(rt.drained());
    assert!(rt.store.load_refresh_token().unwrap().is_none());
    let calls = gateway.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].end.as_ref().unwrap().reason, EndReason::SignedOut);
    let stored = gateway.snapshot().stored.len();
    sleep(2_000);
    assert_eq!(gateway.snapshot().stored.len(), stored);
    assert_eq!(rt.world.lock().unwrap().open_now, 0);
    assert_eq!(rt.widget.shown.lock().unwrap().as_ref().unwrap().auth_state, "signed_out");
}

#[test]
fn logging_off_mid_call_closes_the_record_in_time() {
    // At the worst moment: the agent's thread is stuck in a connect.
    let gateway = Gateway::start();
    gateway.stall_ms.store(60_000, Ordering::SeqCst);
    let mut rt = Runtime::start(&gateway);
    rt.pick_up();
    rt.speech(500, 20_000);
    sleep(3_000);
    let asked = Instant::now();
    rt.click(HostCall::Shutdown);
    rt.ui.take().unwrap().join().unwrap().unwrap();
    assert!(asked.elapsed() < Duration::from_millis(3_800), "{:?}", asked.elapsed());
    let calls = common::calls_of(&rt.spool);
    assert_eq!(calls.len(), 1, "still in the spool, for the next start");
    assert_eq!(calls[0].end.as_ref().unwrap().reason, EndReason::Shutdown);
}

/// A recording played back through the devices of an application that is on a call.
struct Replayed {
    far: std::path::PathBuf,
    near: std::path::PathBuf,
}

struct Always;

impl CallMonitor for Always {
    fn poll(&mut self) -> sentinel_capture::source::Result<CallSignal> {
        Ok(CallSignal { app: Some(app("zoiper.exe", 7)), rendering: true, plays_itself: true })
    }
}

impl CaptureFactory for Replayed {
    fn monitor(&mut self, _: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>> {
        Ok(Box::new(Always))
    }
    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>> {
        let mut s = WavReplaySource::new();
        s.add_wav(SPEAKER, "cont", "Headset", Direction::Render, &self.far)?;
        s.add_wav(MIC, "cont", "Headset", Direction::Capture, &self.near)?;
        Ok(Box::new(s))
    }
}

#[test]
fn a_wav_recording_replayed_through_the_whole_agent_arrives_as_a_call() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, quiet_ms: usize| {
        let path = dir.path().join(name);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        // The VAD's noise floor starts from the first frame it sees, so the recording
        // opens with a moment of silence, as real capture does.
        for i in 0..6 * SAMPLE_RATE as usize {
            let ms = i / 16;
            let speaking = (quiet_ms..3_500).contains(&ms) && (ms - quiet_ms) % 800 < 600;
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = if speaking { 0.4 * (TAU * 250.0 * t).sin() } else { 0.0 };
            w.write_sample((s * i16::MAX as f32) as i16).unwrap();
        }
        w.finalize().unwrap();
        path
    };
    let factory = Replayed { far: write("far.wav", 500), near: write("near.wav", 900) };
    let gateway = Gateway::start();
    let rt = Runtime::start_with(&gateway, Clock::start(), world(), move || Box::new(factory));
    wait_for("the call", A_WHILE, || !gateway.snapshot().ends.is_empty() && rt.drained());

    let calls = gateway.calls();
    assert_eq!(calls[0].end.as_ref().unwrap().reason, EndReason::Silence);
    let [far, near] = Channel::ALL.map(|ch| calls[0].speech_from(ch, 0).unwrap());
    assert!((near - far).abs_diff(400) <= 60, "the agent answers {} ms later", near - far);
}

#[test]
fn a_crashed_agents_spool_uploads_when_it_restarts() {
    // Spec 14, chaos: kill the agent mid-call; verify spooled segments upload on
    // restart. The spool is the only thing that survives, so the restarted agent has
    // to rebuild its work list from it.
    let dir = tempfile::tempdir().unwrap();
    let spool_path = dir.path().join("spool.db");
    let call_id = ulid::Ulid::new().to_string();
    let unix = 1_788_000_000_000;

    // First "process": capture, spool, and gone.
    {
        let start = ControlMessage::CallStart(sentinel_core::protocol::CallStart {
            call_id: call_id.clone(),
            started_at: "2026-09-01T10:14:02.113Z".into(),
            user_uid: "uid-agent-a".into(),
            device_id: "device-1".into(),
            tier: CaptureTier::A,
            account_ref: None,
            dialer_call_id: None,
            continues_call_id: None,
            direction: sentinel_core::protocol::Direction::Outbound,
            codec: "opus".into(),
            rate: 16_000,
        });
        let rows: Vec<SegmentRow> = (0..5u32)
            .flat_map(|seq| Channel::ALL.map(|channel| (seq, channel)))
            .map(|(seq, channel)| SegmentRow {
                call_id: call_id.clone(),
                channel,
                seq,
                timestamp_ms: seq as u64 * 1000,
                flags: Default::default(),
                payload: vec![seq as u8; 120],
                created_ms: unix,
            })
            .collect();
        let mut spool = Spool::open(&spool_path, "test", SpoolLimits::default(), unix).unwrap();
        let batch = CallBatch {
            call_id: &call_id,
            start: Some(&start.to_json().unwrap()),
            segments: &rows,
            end: None,
        };
        spool.store(&batch, unix).unwrap();
        assert_eq!(spool.stats().unwrap().segments, 10);
    }

    // Second "process": a fresh Uplink over the same database, nothing in memory.
    let gateway = Gateway::start();
    let spool = Spool::open(&spool_path, "test", SpoolLimits::default(), unix + 60_000).unwrap();
    let mut uplink =
        Uplink::new(Arc::new(Mutex::new(spool)), Box::new(WsFactory { url: gateway.url() }))
            .with_recv_slice(Duration::from_millis(2));
    uplink.set_user(Some("uid-agent-a"));
    for i in 0..200 {
        uplink.pump(Now { mono_ms: i * 50, unix_ms: unix + 60_000 + i * 50 });
        if uplink.stats().segments == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    assert_eq!(uplink.stats().segments, 0, "the recovered spool drained");
    let seen = gateway.snapshot();
    assert_eq!(seen.starts.len(), 1, "the stored call.start was replayed verbatim");
    match &seen.starts[0] {
        ControlMessage::CallStart(s) => {
            assert_eq!(s.call_id, call_id);
            assert_eq!(s.user_uid, "uid-agent-a", "attribution survived the crash");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(seen.stored.len(), 10, "both channels, all five seconds");
}

/// Prints what the agent costs. The figures include the test gateway and the synthetic
/// audio, so they are an upper bound:
/// `cargo test --release --features sentinel-core/allow-unencrypted-spool --test
/// replay_end_to_end -- --ignored --nocapture footprint`
#[test]
#[ignore = "a measurement"]
#[cfg(target_os = "linux")]
fn footprint() {
    let status = |key: &str| -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = s.lines().find(|l| l.starts_with(key)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    // User and system time, in 10 ms ticks.
    let cpu = || -> u64 {
        let s = std::fs::read_to_string("/proc/self/stat").unwrap();
        let f: Vec<&str> = s.rsplit(')').next().unwrap().split_whitespace().collect();
        f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
    };
    let measure = |what: &str, seconds: u64| {
        let before = cpu();
        sleep(seconds * 1_000);
        println!(
            "{what}: RSS {} KB (anonymous {} KB), CPU {:.2} %",
            status("VmRSS"),
            status("RssAnon"),
            (cpu() - before) as f64 / seconds as f64
        );
    };
    let gateway = Gateway::start();
    let rt = Runtime::start(&gateway);
    sleep(1_000);
    measure("idle", 10);
    rt.pick_up();
    rt.speech(1_000, 40_000);
    sleep(5_000);
    measure("in a call", 20);
    rt.hang_up();
    wait_for("the spool to drain", A_WHILE, || rt.drained());
    measure("idle again", 10);
}
