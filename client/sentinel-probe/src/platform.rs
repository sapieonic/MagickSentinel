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
    use crate::win::sessions;
    use sentinel_agent::windows::capture_source::WindowsCaptureSource;

    /// Stands in for `sentinel_capture::windows::call_monitor::WasapiCallMonitor` until
    /// that lands: the application with an active capture session, by polling.
    pub struct InterimMonitor {
        cfg: SoftphoneConfig,
    }

    impl CallMonitor for InterimMonitor {
        fn poll(&mut self) -> Result<CallSignal> {
            let sessions =
                sessions::list().map_err(|e| CaptureError::Platform(format!("{e:#}")))?;
            let me = std::process::id();
            let excluded = |name: &str| {
                self.cfg.excluded_process_names.iter().any(|x| x.eq_ignore_ascii_case(name))
            };
            let mic = sessions.iter().find(|s| {
                s.direction == Direction::Capture
                    && s.state == "active"
                    && s.pid != me
                    && !excluded(&s.process)
            });
            let Some(mic) = mic else { return Ok(CallSignal::default()) };
            let render = sessions.iter().find(|s| {
                s.direction == Direction::Render && s.state == "active" && s.root_pid == mic.root_pid
            });
            Ok(CallSignal {
                app: Some(CallApp {
                    pid: mic.root_pid,
                    process_name: mic.process.clone(),
                    mic_endpoint: DeviceId(mic.endpoint_id.clone()),
                    render_endpoint: render.map(|r| DeviceId(r.endpoint_id.clone())),
                }),
                rendering: render.is_some(),
            })
        }
    }

    /// The agent's capture source, rebuilt for each call: today's takes the process to
    /// capture in its constructor.
    pub struct LiveSource {
        tier: CaptureTier,
        inner: WindowsCaptureSource,
    }

    impl CaptureSource for LiveSource {
        fn enumerate(&self) -> Result<Vec<AudioDevice>> {
            self.inner.enumerate()
        }
        fn open(&mut self, device: &DeviceId, dir: Direction) -> Result<StreamHandle> {
            self.inner.open(device, dir)
        }
        fn read_frames(&mut self, h: StreamHandle, buf: &mut [i16]) -> Result<usize> {
            self.inner.read_frames(h, buf)
        }
        fn subscribe_device_changes(&mut self, tx: Sender<DeviceEvent>) -> Result<()> {
            self.inner.subscribe_device_changes(tx)
        }
        fn close(&mut self, h: StreamHandle) -> Result<()> {
            self.inner.close(h)
        }
        fn take_discontinuity(&mut self, h: StreamHandle) -> Result<bool> {
            self.inner.take_discontinuity(h)
        }
        fn wait_ready(&mut self, _timeout: std::time::Duration) {
            // Today's `read_frames` waits for 10 ms by itself.
        }
        fn set_call_app(&mut self, app: Option<&CallApp>) {
            if let Ok(s) = WindowsCaptureSource::new(self.tier, app.map(|a| a.pid)) {
                self.inner = s;
            }
        }
        fn effective_tier(&self) -> Option<CaptureTier> {
            Some(self.inner.effective_tier())
        }
    }

    pub fn open(
        cfg: &SoftphoneConfig,
        tier: CaptureTier,
    ) -> anyhow::Result<(Box<dyn CallMonitor>, Box<dyn CaptureSource>)> {
        let source = LiveSource { tier, inner: WindowsCaptureSource::new(tier, None)? };
        Ok((Box::new(InterimMonitor { cfg: cfg.clone() }), Box::new(source)))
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
        let spans = if *who == Speaker::Far { self.script.far() } else { self.script.near() };
        let n = buf.len().min(now.saturating_sub(*at) as usize);
        for (i, s) in buf[..n].iter_mut().enumerate() {
            let sample = *at + i as u64;
            let ms = sample as f64 * 1000.0 / SAMPLE_RATE as f64;
            *s = if during(&spans, ms as u64) { to_i16(voice.sample(ms)) } else { 0 };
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
