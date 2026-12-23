//! Where the probe gets its monitor and capture source from. The one module to change
//! when those change.

use crate::script::Script;
use crate::voice::{to_i16, Speaker, Voice};
use sentinel_capture::device::{AudioDevice, DeviceEvent, DeviceId, Direction};
use sentinel_capture::source::{CaptureError, Result, StreamHandle};
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::{CallApp, CallMonitor, CallSignal, CaptureSource, SAMPLE_RATE};
use sentinel_core::config::SoftphoneConfig;
use std::sync::mpsc::Sender;

#[cfg(windows)]
mod live {
    use super::*;
    use sentinel_agent::windows::capture_source::WindowsCaptureSource;
    use sentinel_capture::windows::call_monitor::WasapiCallMonitor;

    pub fn open(
        cfg: &SoftphoneConfig,
        tier: CaptureTier,
    ) -> anyhow::Result<(Box<dyn CallMonitor>, Box<dyn CaptureSource>)> {
        Ok((Box::new(WasapiCallMonitor::new(cfg)?), Box::new(WindowsCaptureSource::new(tier)?)))
    }

    pub fn default_endpoint(dir: Direction) -> Option<DeviceId> {
        crate::win::endpoints::default_id(dir, false).ok().map(DeviceId)
    }
}

/// The monitor and source the agent uses on this machine.
#[cfg(windows)]
pub use live::open;

#[cfg(not(windows))]
pub fn open(
    _cfg: &SoftphoneConfig,
    _tier: CaptureTier,
) -> anyhow::Result<(Box<dyn CallMonitor>, Box<dyn CaptureSource>)> {
    anyhow::bail!("live capture needs Windows; try --demo")
}

/// The machine's default endpoint, where the platform has one.
#[cfg(windows)]
pub use live::default_endpoint;

#[cfg(not(windows))]
pub fn default_endpoint(_dir: Direction) -> Option<DeviceId> {
    None
}

/// Milliseconds into a script.
pub type ScriptClock = std::sync::Arc<dyn Fn() -> u64 + Send + Sync>;

fn during(spans: &[(u64, u64)], now: u64) -> bool {
    spans.iter().any(|&(s, e)| now >= s && now < e)
}

/// An application holding the microphone when the script says so.
pub struct ScriptedMonitor {
    pub script: Script,
    /// It is another application that plays.
    pub other_plays: bool,
    pub clock: ScriptClock,
}

impl CallMonitor for ScriptedMonitor {
    fn poll(&mut self) -> Result<CallSignal> {
        let now = (self.clock)();
        if !during(&self.script.mic(), now) {
            return Ok(CallSignal::default());
        }
        let rendering = during(&self.script.speaker(), now);
        Ok(CallSignal {
            app: Some(CallApp {
                pid: 1,
                process_name: "demo.exe".into(),
                mic_endpoint: "mic".into(),
                render_endpoint: rendering.then(|| "speaker".into()),
            }),
            rendering,
            plays_itself: rendering && !self.other_plays,
        })
    }
}

/// Both sides of a script, heard at the time they are spoken. Unlike
/// [`sentinel_capture::WavReplaySource`], a stream opened late misses the beginning, as
/// a real one does.
pub struct ScriptedSource {
    pub script: Script,
    pub clock: ScriptClock,
    streams: Vec<(Speaker, u64)>,
}

impl ScriptedSource {
    pub fn new(script: Script, clock: ScriptClock) -> Self {
        ScriptedSource { script, clock, streams: Vec::new() }
    }
}

impl CaptureSource for ScriptedSource {
    fn enumerate(&self) -> Result<Vec<AudioDevice>> {
        let device = |id: &str, name: &str, direction| AudioDevice {
            id: id.into(),
            container_id: Some("demo".into()),
            friendly_name: name.into(),
            direction,
            is_default: true,
            active: true,
        };
        Ok(vec![
            device("speaker", "Demo speaker", Direction::Render),
            device("mic", "Demo microphone", Direction::Capture),
        ])
    }

    fn open(&mut self, _device: &DeviceId, dir: Direction) -> Result<StreamHandle> {
        let who = if dir == Direction::Render { Speaker::Far } else { Speaker::Near };
        self.streams.push((who, (self.clock)() * SAMPLE_RATE as u64 / 1000));
        Ok(StreamHandle(self.streams.len() as u64 - 1))
    }

    fn read_frames(&mut self, h: StreamHandle, buf: &mut [i16]) -> Result<usize> {
        let now = (self.clock)() * SAMPLE_RATE as u64 / 1000;
        let (who, at) =
            self.streams.get_mut(h.0 as usize).ok_or(CaptureError::BadHandle(h.0))?;
        let voice = Voice::new(*who);
        let far = self.script.far();
        let n = buf.len().min(now.saturating_sub(*at) as usize);
        for (i, s) in buf[..n].iter_mut().enumerate() {
            let sample = *at + i as u64;
            let ms = sample as f64 * 1000.0 / SAMPLE_RATE as f64;
            let level = match who {
                Speaker::Far if during(&far, ms as u64) => 1.0,
                Speaker::Far => 0.0,
                Speaker::Near => self.script.mic_level(ms),
            };
            *s = to_i16(voice.sample(ms) * level);
        }
        *at += n as u64;
        Ok(n)
    }

    fn subscribe_device_changes(&mut self, _tx: Sender<DeviceEvent>) -> Result<()> {
        Ok(())
    }

    fn close(&mut self, _h: StreamHandle) -> Result<()> {
        Ok(())
    }
}
