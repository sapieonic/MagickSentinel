//! Construction of the Windows capture objects, on the capture thread.

use super::capture_source::WindowsCaptureSource;
use crate::audio::CaptureFactory;
use sentinel_capture::call::CallMonitor;
use sentinel_capture::consent::Denied;
use sentinel_capture::source::CaptureSource;
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::windows::call_monitor::WasapiCallMonitor;
use sentinel_core::config::SoftphoneConfig;

pub struct WindowsCapture {
    /// What this machine supports.
    pub tier: CaptureTier,
}

impl CaptureFactory for WindowsCapture {
    fn monitor(&mut self, cfg: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>> {
        Ok(Box::new(WasapiCallMonitor::new(cfg)?))
    }

    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>> {
        Ok(Box::new(WindowsCaptureSource::new(self.tier)?))
    }

    fn microphone_denied(&mut self) -> Option<Denied> {
        sentinel_capture::windows::consent::microphone().denied()
    }
}
