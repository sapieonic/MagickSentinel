//! `SentinelAgent.exe` — the user-session process.
//!
//! Launched by the service at logon (never from a `Run` key, which the user can
//! delete). One instance per interactive session, guarded by a session-local named
//! mutex.
//!
//! This file is deliberately thin: it resolves configuration, builds the concrete
//! implementations, starts the capture thread ([`sentinel_agent::audio`]) and becomes the
//! widget's ([`sentinel_agent::ui`]). A third runs [`sentinel_agent::agent::Agent`], which
//! talks to the network and owns the ordering. Everything worth testing lives in the library.
//!
//! Three things it resolves are worth naming, because each one used to be a `TODO`
//! here and each one is a security property rather than a wiring detail:
//!
//! * **The device certificate** ([`device_certificate`]) is loaded from the credential
//!   the service enrolled, and its private key is a non-exportable CNG key that this
//!   process signs with and cannot read.
//! * **The spool key** ([`spool_key`]) is unwrapped from a DPAPI machine-scope blob.
//!   There is no fallback: no key means no capture, not plaintext audio.
//! * **The OIDC endpoints** come from `LocalConfig`, written per tenant by the
//!   installer, rather than from constants compiled into a binary shipped to every
//!   customer.

// Without this a console window opens on the desktop at every logon.
#![cfg_attr(windows, windows_subsystem = "windows")]

use sentinel_agent::agent::{Agent, AgentIdentityInfo, AgentParts};
use sentinel_agent::api::{HttpApi, HttpTokenEndpoint, SentinelApi};
use sentinel_agent::audio::{AudioHandle, CapturePolicy, Waker};
use sentinel_agent::auth::pkce::OidcConfig;
use sentinel_agent::auth::{AuthService, TokenStore};
use sentinel_agent::clock::Clock;
use sentinel_agent::device::DeviceCredential;
use sentinel_agent::ipc::ServiceClient;
use sentinel_agent::pipeline::SharedSpool;
use sentinel_agent::uplink::transport::{
    tls_config, ClientCertificate, ConnectParams, Transport, TransportError, WsTransport,
};
use sentinel_agent::uplink::{TransportFactory, Uplink};
use sentinel_agent::ui::{self, WidgetLink};
use sentinel_agent::widget::{HostCall, WidgetShell, WidgetState};
use sentinel_core::config::LocalConfig;
use sentinel_core::events::{ClientEvent, EventKind};
use sentinel_core::protocol::CaptureTier;
use sentinel_core::spool::Spool;
use sentinel_service::ipc::{ConfigSnapshot, Request, Response};
use sentinel_service::telemetry;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long the service gets to answer at start-up.
const CONFIG_ATTEMPTS: u32 = 10;

fn main() -> anyhow::Result<()> {
    // Before anything else, the log file included, so that a second agent disturbs
    // nothing the first one is using. Not a non-zero exit: the service can legitimately
    // race a relaunch against an agent that has not finished exiting, and an error here
    // would be counted as a crash and backed off.
    let Ok(_instance) = sentinel_agent::instance::acquire() else { return Ok(()) };

    // Configuration is read before logging is installed, because whether telemetry is
    // exported at all — and where to — is part of that configuration, and a
    // `tracing` subscriber can only be installed once.
    let snapshot = load_config();
    let _telemetry = init_logging(snapshot.as_ref().map(|s| &s.local));
    let Some(snapshot) = snapshot else {
        return wait_for_service();
    };

    tracing::info!(
        tier = ?snapshot.capture_tier,
        os_build = %snapshot.os_build,
        version = sentinel_agent::VERSION,
        "sentinel agent starting"
    );
    // Tier detection is the service's answer, re-detected on every service start
    // because an in-place OS upgrade changes it. Reported here because a floor that
    // silently came out tier B — or tier C, which cannot capture at all — is a
    // coverage problem an operator has to see before the calls are missed.
    tracing::info!(
        target: telemetry::TARGET,
        event = telemetry::event::TIER_DETECTED,
        capture_tier = snapshot.capture_tier.as_deref().unwrap_or("none"),
        os_build = %snapshot.os_build,
        supported = snapshot.capture_tier.is_some(),
        "capture tier detected"
    );

    run(snapshot).inspect_err(|e| tracing::error!(error = %e, "the agent cannot go on; exiting"))
}

/// Install logging, and OTLP export if this tenant turned it on.
///
/// The returned handle owns the exporter thread; dropping it stops the thread, so
/// `main` holds it for the life of the process.
fn init_logging(local: Option<&LocalConfig>) -> Option<telemetry::TelemetryHandle> {
    let file = log_file();
    let Some((local, url)) = local.and_then(|l| Some((l, l.otlp_logs_url()?))) else {
        // The default. Nothing is sent and no thread is started.
        sentinel_agent::init_logging(file.as_deref(), None);
        return None;
    };
    let via_gateway = local.otlp_goes_via_gateway(&url);
    let resource = telemetry::Resource {
        service_name: "sentinel-agent".into(),
        service_version: sentinel_agent::VERSION.into(),
        tenant_id: local.tenant_hint.clone(),
        device_id: local.device_id.clone(),
    };
    let (layer, handle) = telemetry::OtlpLayer::new(
        resource,
        Box::new(sentinel_service::http::HttpOtlpShipper::new(url.clone())),
    );
    sentinel_agent::init_logging(file.as_deref(), Some(layer));
    if via_gateway {
        tracing::info!(endpoint = %url, "telemetry export enabled, relayed by the gateway");
    } else {
        // Loud, because it is a second egress from a desktop on a bank's network and
        // that is a decision somebody has to have made on purpose.
        tracing::warn!(
            endpoint = %url,
            "telemetry is being sent DIRECTLY to a collector rather than through the \
             gateway. This opens a second egress from this endpoint and is intended \
             for development only."
        );
    }
    Some(handle)
}

/// `%LOCALAPPDATA%\MagickVoice\Sentinel\logs\agent.log`. Per user: the machine-wide
/// directory belongs to the service, and an ordinary user cannot write there. Elsewhere
/// the log goes to stderr.
fn log_file() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let base = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    Some(base.join("MagickVoice").join("Sentinel").join("logs").join("agent.log"))
}

/// Ask the service for machine config.
///
/// The service launches this process, so it is there; but at logon everything is slow,
/// and an answer that comes a few seconds late is still the answer. Off Windows there is
/// no service and the defaults do.
fn load_config() -> Option<ConfigSnapshot> {
    let client = service_client();
    for attempt in 0..CONFIG_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        if let Ok(Response::Config(c)) = client.request(Request::GetConfig) {
            return Some(*c);
        }
        if !cfg!(windows) {
            return Some(ConfigSnapshot {
                local: LocalConfig::default(),
                policy: None,
                capture_tier: None,
                os_build: "0.0.0".into(),
                service_version: "unknown".into(),
                agent_restarts: 0,
            });
        }
    }
    None
}

/// No service, so no configuration: nothing to sign in to and nowhere to send anything.
/// Say so in the widget rather than showing nothing at all, and exit as soon as the
/// service answers, so that it starts an agent that can work.
fn wait_for_service() -> anyhow::Result<()> {
    tracing::error!("the Sentinel service is not answering");
    let mut widget = create_widget()?;
    widget.post_state(&WidgetState::unavailable(
        "Calls are not recorded: the Sentinel service is not running. Restart this PC. If this \
         message is still here after that, contact your administrator.",
    ))?;
    let client = service_client();
    for quarter in 1u32.. {
        std::thread::sleep(Duration::from_millis(250));
        if widget.drain_host_calls().contains(&HostCall::Shutdown) {
            break;
        }
        if quarter % 60 == 0 && client.request(Request::GetConfig).is_ok() {
            tracing::info!("the service is back; restarting");
            break;
        }
    }
    Ok(())
}

/// The recording indicator. Without one nothing may be recorded, so a window that cannot
/// be created ends the process, and the service tries again.
#[cfg(windows)]
fn create_widget() -> anyhow::Result<Box<dyn WidgetShell>> {
    use sentinel_agent::widget::{native::NativeWidget, position::DEFAULT_RECT};
    Ok(Box::new(NativeWidget::create(DEFAULT_RECT)?))
}

#[cfg(not(windows))]
fn create_widget() -> anyhow::Result<Box<dyn WidgetShell>> {
    Ok(Box::<sentinel_agent::widget::HeadlessWidget>::default())
}

fn service_client() -> Box<dyn ServiceClient> {
    #[cfg(windows)]
    {
        Box::new(sentinel_agent::ipc::PipeServiceClient)
    }
    #[cfg(not(windows))]
    {
        Box::new(sentinel_agent::ipc::NullServiceClient)
    }
}

/// Opens ingest sockets on demand.
struct WssFactory {
    url: String,
    /// Read fresh on every connect: the ID token is refreshed every 50 minutes, and a
    /// reconnect after that must not present the old one.
    token: Arc<Mutex<String>>,
    cert: Option<ClientCertificate>,
    /// Built on the first connect and kept.
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl TransportFactory for WssFactory {
    fn connect(&mut self) -> Result<Box<dyn Transport>, TransportError> {
        if self.tls.is_none() {
            self.tls = Some(tls_config(self.cert.as_ref())?);
        }
        let bearer_token = self.token.lock().unwrap().clone();
        Ok(Box::new(WsTransport::connect(&ConnectParams {
            url: self.url.clone(),
            bearer_token,
            tls: self.tls.clone(),
        })?))
    }
}

fn run(snapshot: ConfigSnapshot) -> anyhow::Result<()> {
    let mut widget = create_widget()?;
    let clock = Clock::start();
    let waker = Arc::new(Waker::default());
    let token: Arc<Mutex<String>> = Arc::default();
    let device_dir = device_dir(&snapshot.local);
    let credential = device_certificate(&device_dir);
    let mut events: Vec<ClientEvent> = Vec::new();
    let mut trouble = |detail: &str| {
        events.push(ClientEvent::new(EventKind::CaptureError, 0).with_detail(detail.into()));
    };

    let tier = match snapshot.capture_tier.as_deref() {
        Some("A") => Some(CaptureTier::A),
        Some("B") => Some(CaptureTier::B),
        // Tier C. The installer blocks these machines, so reaching here means an
        // in-place OS downgrade or a hand-copied binary. Capture stays blocked.
        _ => None,
    };
    let mut cannot_capture =
        tier.is_none().then_some("This version of Windows is not supported for recording");

    // The spool. A failure to resolve the key is NOT a reason to open a plaintext
    // database: the whole requirement (spec 6.5, 12.3) is that call audio at rest is
    // encrypted, and a spool that quietly holds unencrypted borrower audio is worse
    // than a spool that holds nothing. So the key failure blocks capture, and the
    // in-memory database below exists only because the uplink needs one — with capture
    // blocked nothing can write to it. A spool that will not open is the same case.
    let limits = snapshot.local.spool_limits;
    let opened = spool_key(&device_dir)
        .map_err(|e| ("spool_key_unavailable", e.to_string()))
        .and_then(|key| {
            Spool::open(Path::new(&snapshot.local.spool_path), &key, limits, clock.now().unix_ms)
                .map_err(|e| ("spool_open_failed", e.to_string()))
        });
    let spool = match opened {
        Ok(spool) => spool,
        Err((what, error)) => {
            tracing::error!(
                target: telemetry::TARGET,
                event = telemetry::event::SPOOL_KEY_UNAVAILABLE,
                reason = what,
                error,
                "no encrypted spool: CAPTURE IS BLOCKED. The agent will keep \
                 heartbeating so this is visible in the fleet view, but it will not \
                 record, because recording would mean writing unencrypted call audio \
                 to disk."
            );
            trouble(what);
            cannot_capture = Some("Recordings cannot be stored securely on this computer");
            Spool::open_in_memory(limits)?
        }
    };
    let spool: SharedSpool = Arc::new(Mutex::new(spool));

    if credential.is_none() {
        trouble("device_certificate_missing");
    }
    // The certificate is authoritative for the device id: the gateway derives it from the
    // certificate, and a `LocalConfig` value that disagreed would put a heartbeat's
    // `device_id` at odds with the connection it arrived on.
    let device_id = credential
        .as_ref()
        .map(|c| c.device_id.clone())
        .or_else(|| snapshot.local.device_id.clone())
        .unwrap_or_default();

    let audio = Arc::new(match (tier, cannot_capture) {
        (Some(tier), None) => start_capture(
            spool.clone(),
            device_id.clone(),
            tier,
            CapturePolicy::from(&snapshot.policy.clone().unwrap_or_default()),
            clock,
            waker.clone(),
        )?,
        _ => AudioHandle::detached(),
    });

    let api: Arc<dyn SentinelApi> = Arc::new(match &credential {
        Some(c) => HttpApi::with_device(&snapshot.local.api_base_url, c)?,
        None => HttpApi::new(&snapshot.local.api_base_url)?,
    });

    let problem = snapshot.local.oidc_problem();
    if let Some(problem) = problem {
        // Named rather than generic: an agent who is told "sign-in failed" restarts
        // the machine, and a support engineer who is told which installer property is
        // empty fixes it. The message is a static string, so nothing tenant-specific
        // reaches the log.
        tracing::error!(problem, "sign-in cannot start: the tenant's OIDC settings are incomplete");
    }
    let browser = browser_launcher();
    let uplink = Uplink::new(
        spool.clone(),
        Box::new(WssFactory {
            url: ingest_url(&snapshot.local),
            token: token.clone(),
            cert: credential.as_ref().map(|c| ClientCertificate { certified_key: c.certified_key() }),
            tls: None,
        }),
    )
    .for_session(windows_session());

    let link = WidgetLink::default();
    let mut agent = Agent::new(AgentParts {
        spool,
        uplink,
        auth: Arc::new(AuthService::new(
            OidcConfig::from_local(&snapshot.local),
            token_store(),
            Arc::new(HttpTokenEndpoint::new()),
            browser.clone(),
        )),
        api,
        service: service_client(),
        browser,
        audio: audio.clone(),
        widget: Box::new(link.clone()),
        token,
        clock,
        waker: waker.clone(),
        policy: snapshot.policy,
        info: AgentIdentityInfo {
            device_id,
            os_build: snapshot.os_build,
            tier,
            agent_restarts: snapshot.agent_restarts,
            portal_origin: snapshot.local.portal_origin(),
            cannot_capture,
            not_set_up: problem.map(|p| {
                format!(
                    "This PC is not set up: {p}. Ask your administrator to install Sentinel \
                     again with its settings."
                )
            }),
        },
        input_idle_ms: Box::new(input_idle_ms),
    });
    for event in events {
        agent.record_event(event);
    }
    let agent =
        std::thread::Builder::new().name("network".into()).stack_size(1 << 20).spawn(move || {
            agent.run();
        })?;
    // Dropped after this returns, so the indicator stays up until the call is closed. The
    // agent's thread may still be waiting for the network; it goes with the process.
    ui::run(widget.as_mut(), &link, &audio, &waker, agent)
}

/// How long ago this session's keyboard or mouse was last used.
fn input_idle_ms() -> u64 {
    #[cfg(windows)]
    {
        sentinel_agent::windows::process::input_idle_ms()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Agents in different Windows sessions share the spool.
fn windows_session() -> u32 {
    #[cfg(windows)]
    {
        sentinel_agent::windows::process::session_id()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

#[cfg(windows)]
fn start_capture(
    spool: SharedSpool,
    device_id: String,
    tier: CaptureTier,
    policy: CapturePolicy,
    clock: Clock,
    waker: Arc<Waker>,
) -> std::io::Result<AudioHandle> {
    let wanted = match tier {
        CaptureTier::A => sentinel_capture::tier::CaptureTier::A,
        CaptureTier::B => sentinel_capture::tier::CaptureTier::B,
    };
    let make = move || -> Box<dyn sentinel_agent::audio::CaptureFactory> {
        Box::new(sentinel_agent::windows::factory::WindowsCapture { tier: wanted })
    };
    sentinel_agent::audio::spawn(make, spool, device_id, tier, policy, clock, waker)
}

/// Off Windows there is no capture source at all: the shipping client is Windows-only,
/// and the agent still runs so the loop, the uplink and the widget can be exercised.
#[cfg(not(windows))]
fn start_capture(
    _: SharedSpool,
    _: String,
    _: CaptureTier,
    _: CapturePolicy,
    _: Clock,
    _: Arc<Waker>,
) -> std::io::Result<AudioHandle> {
    Ok(AudioHandle::detached())
}

fn token_store() -> Arc<dyn TokenStore> {
    #[cfg(windows)]
    {
        Arc::new(sentinel_agent::auth::store::CredentialManagerStore::new())
    }
    #[cfg(not(windows))]
    {
        // Deliberately in memory, not a file: a development build that persisted a
        // real refresh token in plaintext would eventually be run against a real
        // tenant.
        Arc::new(sentinel_agent::auth::store::MemoryTokenStore::new())
    }
}

fn browser_launcher() -> Arc<dyn sentinel_agent::auth::browser::BrowserLauncher> {
    #[cfg(windows)]
    {
        Arc::new(sentinel_agent::auth::browser::SystemBrowser)
    }
    #[cfg(not(windows))]
    {
        Arc::new(sentinel_agent::auth::browser::RecordingLauncher::default())
    }
}

/// Where the device credential and the wrapped spool key live.
///
/// `%PROGRAMDATA%\MagickVoice\Sentinel\device` unless tenant config overrides it. That
/// directory is ACLed read-only for `Users` by the MSI precisely because it holds
/// machine identity: the SYSTEM service writes it at enrollment and this process, which
/// runs as the signed-in user, only ever reads it.
fn device_dir(local: &LocalConfig) -> PathBuf {
    match local.device_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => sentinel_service::device::credential_dir(),
    }
}

/// The device certificate for mTLS.
///
/// Loads the credential the service enrolled: the certificate chain from disk and a
/// signer over the non-exportable CNG key it was issued against
/// (`sentinel_agent::device`). Renewal is not this process's job — the service owns the
/// certificate's lifecycle, re-certifying the same key when it enters the 30-day window
/// (`sentinel_service::enroll::renewal_decision`) — and the agent picks up the new
/// certificate the next time it starts. Revocation is: a `4403` on the ingest socket or
/// a 403 on the heartbeat stops capture within the tick and stops the uplink
/// reconnecting, which is what wire.md requires.
///
/// `None` is preserved as the correct failure, unchanged from the stub this replaced:
/// no certificate means the gateway refuses the connection, and capture **spools
/// locally** rather than silently downgrading to an unauthenticated upload. There is no
/// configuration that turns mTLS off.
fn device_certificate(device_dir: &Path) -> Option<DeviceCredential> {
    match sentinel_agent::device::load(device_dir) {
        Ok(credential) => {
            if credential.meets_non_exportable_requirement() {
                tracing::info!(
                    target: telemetry::TARGET,
                    event = "device.credential_loaded",
                    device_id = %credential.device_id,
                    not_after = %credential.not_after,
                    key_kind = credential.key_kind.as_str(),
                    "device certificate loaded"
                );
            } else {
                // Never quietly. A software key is a development affordance that does
                // not meet spec 7.2, and a machine running on one has to be findable.
                tracing::error!(
                    target: telemetry::TARGET,
                    event = "device.credential_loaded",
                    device_id = %credential.device_id,
                    key_kind = credential.key_kind.as_str(),
                    meets_non_exportable_requirement = false,
                    "device certificate loaded with a SOFTWARE key: the private key is \
                     a file on disk and does not meet the non-exportable-key \
                     requirement (spec 7.2). Development builds only."
                );
            }
            Some(credential)
        }
        Err(e) => {
            tracing::error!(
                target: telemetry::TARGET,
                event = telemetry::event::DEVICE_CREDENTIAL_MISSING,
                error = %e,
                "no device certificate: the gateway will refuse the uplink and capture \
                 will spool locally until one exists. This is the correct failure, not \
                 a reason to connect without one."
            );
            None
        }
    }
}

fn ingest_url(local: &LocalConfig) -> String {
    let base = local
        .api_base_url
        .trim_end_matches('/')
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    format!("{base}/v1/ingest")
}

/// The SQLCipher key.
///
/// Read from the DPAPI-wrapped blob the service wrote at enrollment and unwrapped at
/// **machine** scope — unlike the refresh token, which is correctly user scope, because
/// the service and the agent run as different principals and a user-scoped wrap would
/// leave one of them unable to open the file (`docs/architecture.md`,
/// `sentinel_service::spoolkey`).
///
/// This returns a `Result` and has no default. The shape it replaced —
/// `env::var(..).unwrap_or_else(|_| "unconfigured".into())` — was worse than no
/// encryption at all, because it produced a spool that looked encrypted while every
/// machine on the floor used the same key. The caller blocks capture on an error; see
/// [`run`].
fn spool_key(device_dir: &Path) -> Result<String, sentinel_service::spoolkey::SpoolKeyError> {
    sentinel_service::spoolkey::resolve(device_dir, sentinel_service::spoolkey::wrapper().as_ref())
}
