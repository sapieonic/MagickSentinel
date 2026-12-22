//! Construction of the Windows capture objects, on the capture thread.

use super::capture_source::WindowsCaptureSource;
use crate::audio::CaptureFactory;
use sentinel_capture::call::CallMonitor;
use sentinel_capture::source::CaptureSource;
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::windows::ComGuard;
use sentinel_core::config::SoftphoneConfig;

pub struct WindowsCapture {
    tier: CaptureTier,
    /// COM for this thread, for as long as anything made here lives.
    _com: Option<ComGuard>,
}

impl WindowsCapture {
    /// Call on the capture thread.
    pub fn new(tier: CaptureTier) -> Self {
        WindowsCapture { tier, _com: ComGuard::new().ok() }
    }
}

impl CaptureFactory for WindowsCapture {
    fn monitor(&mut self, cfg: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>> {
        // INTEGRATOR: with the capture branch merged, the body is
        // Ok(Box::new(sentinel_capture::windows::call_monitor::WasapiCallMonitor::new(cfg)?))
        let _ = cfg;
        anyhow::bail!("the call monitor is not in this build")
    }

    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>> {
        // INTEGRATOR: with the capture branch merged, drop the second argument.
        Ok(Box::new(WindowsCaptureSource::new(self.tier, None)?))
    }
}
