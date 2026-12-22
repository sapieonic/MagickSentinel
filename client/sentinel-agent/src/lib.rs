//! The user-session half of the Sentinel endpoint client.
//!
//! It does capture and UI, because a SYSTEM service cannot: WASAPI is audio-session
//! scoped and services run in session 0. `sentinel-service` handles updates, config,
//! the watchdog and crash reporting.
//!
//! The pieces, in the order audio moves through them:
//!
//! | Module | Job |
//! |---|---|
//! | [`auth`] | RFC 8252 PKCE sign-in, token refresh, Credential Manager |
//! | [`agent`] | the network thread's loop: identity, uplink, heartbeat, policy, widget |
//! | [`identity`] | both-identities gate and the offline-grace clock |
//! | [`audio`] | the capture thread: call monitor, devices, keeping two channels in step |
//! | [`pipeline`] | VAD → detector → Opus → spool |
//! | [`encode`] | 16 kHz / 24 kbps / 20 ms frames, 50 to a segment |
//! | [`uplink`] | WSS + mTLS, resume, ack-driven spool deletion |
//! | [`heartbeat`] | the 30 s tamper and health signal |
//! | [`widget`] | the recording indicator: a small native window with sign-in, sign-out and portal |
//! | [`api`] | the REST routes the agent needs |
//! | [`device`] | loading the enrolled mTLS credential and signing with it |
//! | [`ui`] | the widget's loop, on the main thread, and the last seconds of the process |
//! | [`ipc`] | the agent side of the service's control pipe |
//! | [`clock`], [`power`] | time, and giving memory and cycles back between calls |
//!
//! Everything above is platform-neutral except the Credential Manager, the browser
//! launch, the widget window and the pipe client, each of which is `cfg(windows)` with
//! a headless counterpart so the whole pipeline runs in CI on Linux against
//! `WavReplaySource`.

pub mod agent;
pub mod api;
pub mod audio;
pub mod auth;
pub mod clock;
pub mod device;
pub mod encode;
pub mod heartbeat;
pub mod identity;
pub mod instance;
pub mod ipc;
pub mod pipeline;
pub mod power;
pub mod ui;
pub mod uplink;
pub mod widget;

#[cfg(windows)]
pub mod windows;

/// Build version, reported in every heartbeat.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Largest the log file gets before it is rolled over. Two are kept.
const LOG_BYTES: u64 = 1 << 20;

/// Initialise structured logging, optionally with OTLP export attached.
///
/// JSON, no PII (spec 12.10, 15). Nothing in this crate logs transcript text, an
/// account reference or a borrower name; where a value could carry one — a gateway
/// error message, a UIA scrape — it is dropped rather than logged.
///
/// To `file`, because the agent has no console; and to stderr when there is somebody to
/// read it. The level comes from `SENTINEL_LOG`: `debug`, or `info,rustls=warn`.
///
/// The OTLP layer is `None` unless the tenant turned telemetry on: see
/// `sentinel_core::config::TelemetrySettings` and `sentinel_service::telemetry`. Local
/// logging is unconditional and unaffected by it — the exporter is an addition, never a
/// replacement, because the log file is what a support engineer reads on a machine whose
/// uplink is the thing that is broken.
pub fn init_logging(
    file: Option<&std::path::Path>,
    otlp: Option<sentinel_service::telemetry::OtlpLayer>,
) {
    use std::io::IsTerminal;
    use tracing_subscriber::prelude::*;

    // `Targets`, not `EnvFilter`: the latter is a regular-expression engine.
    let filter: tracing_subscriber::filter::Targets = std::env::var("SENTINEL_LOG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            tracing_subscriber::filter::Targets::new()
                .with_default(tracing_subscriber::filter::LevelFilter::INFO)
        });
    let file = file.and_then(|path| {
        sentinel_core::logfile::RollingFile::open(path, LOG_BYTES).ok().map(std::sync::Mutex::new)
    });
    let to_stderr = cfg!(debug_assertions) || std::io::stderr().is_terminal();
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file.map(|f| {
            tracing_subscriber::fmt::layer().json().with_current_span(false).with_writer(f)
        }))
        .with(to_stderr.then(|| {
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(false)
                .with_writer(std::io::stderr)
        }))
        .with(otlp)
        .try_init();

    // Where, not what: a panic message can quote the value that caused it.
    std::panic::set_hook(Box::new(|info| {
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line()));
        tracing::error!(at = at.as_deref().unwrap_or("unknown"), "panic");
    }));
}
