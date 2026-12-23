//! `CaptureSource` over the WASAPI streams in `sentinel-capture`.
//!
//! The adapter that lets the pipeline drive the sound card through the same trait it
//! drives `WavReplaySource` through in CI. The caller names the endpoints, which it takes
//! from the call signal or from tenant policy; nothing here picks a device.
//!
//! **Tier A falls back to tier B per call.** If process loopback cannot be activated,
//! capturing nothing would look identical to a quiet shift, so the far channel is opened
//! as endpoint loopback instead and [`CaptureSource::effective_tier`] says so. The caller
//! reports `tier_downgrade` from that.

use sentinel_capture::call::CallApp;
use sentinel_capture::device::{AudioDevice, DeviceEvent, DeviceId, Direction};
use sentinel_capture::source::{CaptureError, CaptureSource, Result, StreamHandle};
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::windows::notification::DeviceNotifications;
use sentinel_capture::windows::stream::{wait_ready, CaptureStream};
use sentinel_capture::windows::{endpoint_loopback, ensure_com, now_ticks, process_loopback};
use std::collections::BTreeMap;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

/// Streams opened this close together are one capture and share a time origin, so that
/// equal sample counts mean equal times whatever each took to open.
const SAME_CAPTURE: Duration = Duration::from_secs(5);

/// After process loopback fails, how long to go straight to tier B. A failure can take two
/// seconds to report, and those are the first two seconds of a call.
const TIER_A_RETRY: Duration = Duration::from_secs(600);

struct Open {
    stream: CaptureStream,
    opened: Instant,
    anchor: u64,
}

/// The live capture source.
pub struct WindowsCaptureSource {
    tier: CaptureTier,
    call_app: Option<CallApp>,
    streams: BTreeMap<u64, Open>,
    next_handle: u64,
    /// The tier of the last far stream opened.
    far_tier: Option<CaptureTier>,
    tier_a_failed: Option<Instant>,
    notifications: Vec<DeviceNotifications>,
}

// WASAPI objects are free-threaded, and `ensure_com` gives every thread an apartment, so
// the source may move between threads. It is not `Sync`, and nothing shares it.
unsafe impl Send for WindowsCaptureSource {}

impl WindowsCaptureSource {
    /// `tier` is what this machine supports. The application to capture on tier A comes
    /// from [`CaptureSource::set_call_app`].
    pub fn new(tier: CaptureTier) -> Result<Self> {
        ensure_com()?;
        Ok(WindowsCaptureSource {
            tier,
            call_app: None,
            streams: BTreeMap::new(),
            next_handle: 1,
            far_tier: None,
            tier_a_failed: None,
            notifications: Vec::new(),
        })
    }

    fn open_far(&mut self, device: &DeviceId) -> Result<(CaptureStream, CaptureTier)> {
        let resting = self.tier_a_failed.is_some_and(|t| t.elapsed() < TIER_A_RETRY);
        if self.tier == CaptureTier::A && !resting {
            if let Some(app) = &self.call_app {
                match process_loopback::open(app.pid) {
                    Ok(stream) => {
                        self.tier_a_failed = None;
                        return Ok((stream, CaptureTier::A));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "process loopback unavailable; using tier B");
                        self.tier_a_failed = Some(Instant::now());
                    }
                }
            }
        }
        Ok((endpoint_loopback::open(&device.0, Direction::Render)?, CaptureTier::B))
    }

    fn stream(&mut self, h: StreamHandle) -> Result<&mut CaptureStream> {
        self.streams.get_mut(&h.0).map(|o| &mut o.stream).ok_or(CaptureError::BadHandle(h.0))
    }
}

impl CaptureSource for WindowsCaptureSource {
    fn enumerate(&self) -> Result<Vec<AudioDevice>> {
        endpoint_loopback::enumerate_endpoints()
    }

    fn open(&mut self, device: &DeviceId, dir: Direction) -> Result<StreamHandle> {
        let opened = Instant::now();
        let started = now_ticks();
        let (mut stream, tier) = match dir {
            Direction::Render => {
                let (stream, tier) = self.open_far(device)?;
                (stream, Some(tier))
            }
            Direction::Capture => (endpoint_loopback::open(&device.0, dir)?, None),
        };
        let anchor = self
            .streams
            .values()
            .find(|o| o.opened.elapsed() < SAME_CAPTURE)
            .map_or(started, |o| o.anchor);
        stream.start(anchor)?;
        if tier.is_some() {
            self.far_tier = tier;
        }

        let handle = self.next_handle;
        self.next_handle += 1;
        self.streams.insert(handle, Open { stream, opened, anchor });
        Ok(StreamHandle(handle))
    }

    fn read_frames(&mut self, h: StreamHandle, buf: &mut [i16]) -> Result<usize> {
        self.stream(h)?.read(buf)
    }

    fn subscribe_device_changes(&mut self, tx: Sender<DeviceEvent>) -> Result<()> {
        self.notifications.push(DeviceNotifications::register(tx)?);
        Ok(())
    }

    fn close(&mut self, h: StreamHandle) -> Result<()> {
        // Dropping the stream stops the client and closes its event handle.
        self.streams.remove(&h.0);
        Ok(())
    }

    fn take_discontinuity(&mut self, h: StreamHandle) -> Result<bool> {
        Ok(self.stream(h)?.take_discontinuity())
    }

    fn wait_ready(&mut self, timeout: Duration) {
        wait_ready(self.streams.values_mut().map(|o| &mut o.stream), timeout);
    }

    fn set_call_app(&mut self, app: Option<&CallApp>) {
        self.call_app = app.cloned();
    }

    fn effective_tier(&self) -> Option<CaptureTier> {
        self.far_tier
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_capture::{FRAME_MS, FRAME_SAMPLES};

    /// The whole source against a real audio service, on whichever tier this machine has.
    #[test]
    #[ignore = "needs an audio device"]
    fn both_channels_advance_together_in_real_time() {
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let tier = sentinel_capture::tier::detect().tier().expect("supported Windows");
            let mut source = WindowsCaptureSource::new(tier).expect("source");
            let devices = source.enumerate().expect("enumerate");
            let pick = |dir: Direction| {
                let found = devices.iter().find(|d| d.active && d.direction == dir);
                found.unwrap_or_else(|| panic!("no active {dir:?} endpoint: {devices:#?}"))
            };
            let (render, mic) = (pick(Direction::Render), pick(Direction::Capture));
            source.set_call_app(Some(&CallApp {
                pid: std::process::id(),
                process_name: "test".into(),
                mic_endpoint: mic.id.clone(),
                render_endpoint: Some(render.id.clone()),
            }));
            let far = source.open(&render.id, Direction::Render).expect("far");
            let near = source.open(&mic.id, Direction::Capture).expect("near");
            assert_eq!(source.effective_tier(), Some(tier), "process loopback did not open");

            let begun = Instant::now();
            let mut ms = [0u64; 2];
            let mut buf = [0i16; FRAME_SAMPLES];
            while begun.elapsed() < Duration::from_secs(5) {
                source.wait_ready(Duration::from_millis(100));
                for (h, ms) in [far, near].into_iter().zip(&mut ms) {
                    while source.read_frames(h, &mut buf).expect("read") > 0 {
                        *ms += FRAME_MS as u64;
                    }
                }
            }
            println!("far {} ms, near {} ms in {:?}", ms[0], ms[1], begun.elapsed());
            for ms in ms {
                assert!((4_600..=5_400).contains(&ms), "{ms} ms of audio in 5 s");
            }
            assert!(ms[0].abs_diff(ms[1]) <= 300, "the channels are apart: {ms:?}");
            source.close(far).unwrap();
            assert!(matches!(source.read_frames(far, &mut buf), Err(CaptureError::BadHandle(_))));
            let _ = done.send(());
        });
        let timed_out = Err(std::sync::mpsc::RecvTimeoutError::Timeout);
        if finished.recv_timeout(Duration::from_secs(60)) == timed_out {
            panic!("WASAPI hung");
        }
        worker.join().unwrap();
    }
}
