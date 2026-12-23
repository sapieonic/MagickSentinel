//! `SentinelService.exe` — the SYSTEM service (spec 6.1).
//!
//! Started by the SCM under LocalSystem. Run with `--console` from a prompt to host only
//! the pipe, for debugging: launching an agent needs a privilege that not even an
//! elevated administrator has.

// Without this the service gets a console, and a conhost.exe beside it, that nobody will
// ever see.
#![cfg_attr(windows, windows_subsystem = "windows")]

use sentinel_core::config::LocalConfig;
use sentinel_core::logfile::RollingFile;
use sentinel_service::telemetry;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;

/// Each of the two files kept. The service says little; this is weeks.
const LOG_BYTES: u64 = 2 * 1024 * 1024;

fn main() -> anyhow::Result<()> {
    let console = std::env::args().any(|a| a == "--console");
    let data = sentinel_service::data_dir();
    // The handle owns the exporter thread, where there is one, for the life of the
    // process.
    let local = sentinel_service::machine_config::load(&data);
    let _telemetry = if console {
        attach_console();
        init_logging(&local, std::io::stdout)
    } else {
        // Before the first write, so that the log is never created in a folder with the
        // permissions it happened to inherit.
        #[cfg(windows)]
        let _ = sentinel_service::windows::storage::prepare(&data);
        match RollingFile::open(&data.join("logs").join("service.log"), LOG_BYTES) {
            Ok(file) => init_logging(&local, std::sync::Mutex::new(file)),
            Err(_) => init_logging(&local, std::io::sink),
        }
    };
    serve(console)
}

#[cfg(windows)]
fn serve(console: bool) -> anyhow::Result<()> {
    use sentinel_service::windows::{body, pipe, scm};
    if console {
        pipe::serve(std::sync::Arc::new(body::ServiceState::detect()));
        return Ok(());
    }
    // Again on every start: a repair or an administrator can drop them, and a watchdog
    // that is not restarted is not there.
    if let Err(e) = sentinel_service::recovery::apply_recovery_actions() {
        tracing::warn!(error = %e, "could not apply service recovery actions");
    }
    scm::run(body::run)?;
    Ok(())
}

/// The shipping service is Windows-only; this keeps the workspace building elsewhere.
#[cfg(not(windows))]
fn serve(_console: bool) -> anyhow::Result<()> {
    anyhow::bail!("SentinelService is a Windows service")
}

/// Write to the prompt we were started from, which a windowed program is not given.
fn attach_console() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Structured JSON, no PII (spec 12.10 and 15), plus OTLP export if the tenant turned it
/// on.
///
/// The level comes from `SENTINEL_LOG` as a plain `debug` or `warn`. An `EnvFilter` would
/// accept more and bring a regular expression engine into a process that logs a few lines
/// an hour.
fn init_logging<W>(local: &LocalConfig, writer: W) -> Option<telemetry::TelemetryHandle>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let level = std::env::var("SENTINEL_LOG")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(LevelFilter::INFO);
    let fmt = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(false)
        .with_writer(writer);

    let (layer, handle, url) = match local.otlp_logs_url() {
        None => (None, None, None),
        Some(url) => {
            let (layer, handle) = telemetry::OtlpLayer::new(
                telemetry::Resource {
                    service_name: "sentinel-service".into(),
                    service_version: sentinel_service::VERSION.into(),
                    tenant_id: local.tenant_hint.clone(),
                    device_id: local.device_id.clone(),
                },
                Box::new(sentinel_service::http::HttpOtlpShipper::new(url.clone())),
            );
            (Some(layer), Some(handle), Some(url))
        }
    };
    let _ = tracing_subscriber::registry().with(level).with(fmt).with(layer).try_init();
    match url {
        Some(url) if local.otlp_goes_via_gateway(&url) => {
            tracing::info!(endpoint = %url, "telemetry export enabled, relayed by the gateway");
        }
        Some(url) => tracing::warn!(
            endpoint = %url,
            "telemetry is being sent DIRECTLY to a collector rather than through the \
             gateway. This opens a second egress from this endpoint and is intended \
             for development only."
        ),
        None => {}
    }
    handle
}
