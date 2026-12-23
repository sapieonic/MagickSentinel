//! A PC to run the capture side of the agent on: an application that takes and releases
//! the microphone, two people talking, and audio devices that behave the way WASAPI's do
//! as seen through `sentinel-capture`. All of it is a function of a clock, which is either
//! simulated or real.
#![allow(dead_code)] // each test binary uses its own part of this

use sentinel_agent::audio::CaptureFactory;
use sentinel_agent::clock::Clock;
use sentinel_agent::pipeline::{lock, SharedSpool};
use sentinel_capture::call::{CallApp, CallMonitor, CallSignal};
use sentinel_capture::consent::Denied;
use sentinel_capture::device::{AudioDevice, DeviceEvent, DeviceId, Direction};
use sentinel_capture::source::{CaptureError, CaptureSource, Result, StreamHandle};
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::FRAME_SAMPLES;
use sentinel_core::config::SoftphoneConfig;
use sentinel_core::protocol::{unpack_segment, CallEnd, CallStart, Channel, ControlMessage};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

pub const MIC: &str = "ep-mic";
pub const SPEAKER: &str = "ep-speaker";
/// Unix time at zero on the simulated clock.
pub const EPOCH: u64 = 1_788_000_000_000;

#[derive(Clone)]
pub enum Time {
    Simulated(Arc<AtomicU64>),
    Real(Clock),
}

impl Time {
    pub fn ms(&self) -> u64 {
        match self {
            Time::Simulated(t) => t.load(Ordering::SeqCst),
            Time::Real(c) => c.now().mono_ms,
        }
    }
}

pub struct World {
    /// When each side speaks, in clock milliseconds.
    pub near: Vec<(u64, u64)>,
    pub far: Vec<(u64, u64)>,
    pub app: Option<CallApp>,
    pub rendering: bool,
    /// Something else is, which might be on the application's behalf.
    pub other_playing: bool,
    /// The audio service cannot be asked.
    pub monitor_down: bool,
    /// Endpoints that are plugged in, with their container.
    pub devices: Vec<(String, String, Direction)>,
    /// Opening anything on these fails.
    pub busy: Vec<String>,
    /// Stop delivering on this endpoint, without an error.
    pub stuck: Option<String>,
    pub tier: CaptureTier,
    /// Windows' privacy settings, and whether opening the microphone runs into them.
    pub denied: Option<Denied>,
    pub refuse: bool,

    pub polls: u64,
    pub sources: u32,
    pub open_now: usize,
    pub opened: Vec<(String, u32)>,
    pub attempts: u32,
}

pub type Shared = Arc<Mutex<World>>;

pub fn world() -> Shared {
    Arc::new(Mutex::new(World {
        near: Vec::new(),
        far: Vec::new(),
        app: None,
        rendering: false,
        other_playing: false,
        monitor_down: false,
        devices: vec![
            (MIC.into(), "cont-headset".into(), Direction::Capture),
            (SPEAKER.into(), "cont-headset".into(), Direction::Render),
        ],
        busy: Vec::new(),
        stuck: None,
        tier: CaptureTier::A,
        denied: None,
        refuse: false,
        polls: 0,
        sources: 0,
        open_now: 0,
        opened: Vec::new(),
        attempts: 0,
    }))
}

pub fn app(name: &str, pid: u32) -> CallApp {
    CallApp {
        pid,
        process_name: name.into(),
        mic_endpoint: MIC.into(),
        render_endpoint: Some(SPEAKER.into()),
    }
}

/// One second of voiced audio with an amplitude envelope, loud enough for the VAD.
fn voice() -> &'static [i16] {
    static VOICE: OnceLock<Vec<i16>> = OnceLock::new();
    VOICE.get_or_init(|| {
        let tau = std::f32::consts::TAU;
        (0..16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                let env = 0.35 + 0.15 * (tau * 3.0 * t).sin();
                (env * i16::MAX as f32 * (tau * 250.0 * t).sin()) as i16
            })
            .collect()
    })
}

struct Playing {
    device: String,
    dir: Direction,
    opened: u64,
    origin: u64,
    read: u64,
    /// Lost: errors until reopened.
    dead: bool,
}

/// `WindowsCaptureSource`, with the parts that matter to its caller: samples are placed by
/// the clock and delivered late, streams opened within 5 s of each other share an origin,
/// and only whole frames come out.
pub struct FakeSource {
    world: Shared,
    time: Time,
    streams: BTreeMap<u64, Playing>,
    next: u64,
    app: Option<CallApp>,
}

impl CaptureSource for FakeSource {
    fn enumerate(&self) -> Result<Vec<AudioDevice>> {
        let w = self.world.lock().unwrap();
        Ok(w.devices
            .iter()
            .map(|(id, container, dir)| AudioDevice {
                id: id.as_str().into(),
                container_id: Some(container.clone()),
                is_default: false,
                friendly_name: id.clone(),
                direction: *dir,
                active: true,
            })
            .collect())
    }

    fn open(&mut self, device: &DeviceId, dir: Direction) -> Result<StreamHandle> {
        let now = self.time.ms();
        let mut w = self.world.lock().unwrap();
        w.attempts += 1;
        if dir == Direction::Capture && (w.refuse || w.denied.is_some()) {
            return Err(CaptureError::AccessDenied("0x80070005".into()));
        }
        if w.busy.contains(&device.0) {
            return Err(CaptureError::Platform("in use".into()));
        }
        if !w.devices.iter().any(|(id, _, d)| *id == device.0 && *d == dir) {
            return Err(CaptureError::DeviceNotFound(device.0.clone()));
        }
        w.open_now += 1;
        w.opened.push((device.0.clone(), self.app.as_ref().map_or(0, |a| a.pid)));
        let origin =
            self.streams.values().find(|s| now - s.opened < 5_000).map_or(now, |s| s.origin);
        self.next += 1;
        self.streams.insert(
            self.next,
            Playing { device: device.0.clone(), dir, opened: now, origin, read: 0, dead: false },
        );
        Ok(StreamHandle(self.next))
    }

    fn read_frames(&mut self, h: StreamHandle, buf: &mut [i16]) -> Result<usize> {
        let now = self.time.ms();
        let w = self.world.lock().unwrap();
        let s = self.streams.get_mut(&h.0).ok_or(CaptureError::BadHandle(h.0))?;
        s.dead |= !w.devices.iter().any(|(id, ..)| *id == s.device);
        if s.dead {
            return Err(CaptureError::DeviceInvalidated);
        }
        if w.stuck.as_ref() == Some(&s.device) {
            return Ok(0);
        }
        // Loopback of a quiet application is made up by the source, some way behind.
        let (said, lag) = match s.dir {
            Direction::Capture => (&w.near, 10),
            Direction::Render => (&w.far, 200),
        };
        let due = ((now.saturating_sub(lag).saturating_sub(s.origin)) * 16).saturating_sub(s.read);
        let n = (due as usize).min(buf.len()) / FRAME_SAMPLES * FRAME_SAMPLES;
        for frame in buf[..n].chunks_mut(FRAME_SAMPLES) {
            let at = s.origin * 16 + s.read;
            for (i, out) in frame.iter_mut().enumerate() {
                let k = at + i as u64;
                // In words, 600 ms with 200 ms between them: the VAD learns to ignore
                // a sound that never pauses.
                let speaking = said
                    .iter()
                    .any(|&(a, b)| (a * 16..b * 16).contains(&k) && (k - a * 16) % 12_800 < 9_600);
                *out = if speaking { voice()[(k % 16_000) as usize] } else { 0 };
            }
            s.read += FRAME_SAMPLES as u64;
        }
        Ok(n)
    }

    fn subscribe_device_changes(&mut self, _: Sender<DeviceEvent>) -> Result<()> {
        Ok(())
    }

    fn close(&mut self, h: StreamHandle) -> Result<()> {
        if self.streams.remove(&h.0).is_some() {
            self.world.lock().unwrap().open_now -= 1;
        }
        Ok(())
    }

    fn set_call_app(&mut self, app: Option<&CallApp>) {
        self.app = app.cloned();
    }

    fn effective_tier(&self) -> Option<CaptureTier> {
        Some(self.world.lock().unwrap().tier)
    }
}

struct FakeMonitor(Shared);

impl CallMonitor for FakeMonitor {
    fn poll(&mut self) -> Result<CallSignal> {
        let mut w = self.0.lock().unwrap();
        w.polls += 1;
        if w.monitor_down {
            return Err(CaptureError::Platform("the audio service is not running".into()));
        }
        let on = w.app.is_some();
        Ok(CallSignal {
            app: w.app.clone(),
            rendering: on && (w.rendering || w.other_playing),
            plays_itself: on && w.rendering,
        })
    }
}

pub struct FakeFactory {
    pub world: Shared,
    pub time: Time,
}

impl CaptureFactory for FakeFactory {
    fn monitor(&mut self, _: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>> {
        Ok(Box::new(FakeMonitor(self.world.clone())))
    }
    fn microphone_denied(&mut self) -> Option<Denied> {
        self.world.lock().unwrap().denied
    }
    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>> {
        self.world.lock().unwrap().sources += 1;
        Ok(Box::new(FakeSource {
            world: self.world.clone(),
            time: self.time.clone(),
            streams: BTreeMap::new(),
            next: 0,
            app: None,
        }))
    }
}

/// One call as it stands in a spool, or arrived at a gateway.
#[derive(Debug, Clone)]
pub struct Call {
    pub start: CallStart,
    pub end: Option<CallEnd>,
    /// Every 20 ms packet of each channel. Sequences were checked to run from 0.
    pub packets: [Vec<Vec<u8>>; 2],
}

impl Call {
    pub fn started_ms(&self) -> u64 {
        ms(&self.start.started_at)
    }
    pub fn ended_ms(&self) -> u64 {
        ms(&self.end.as_ref().expect("ended").ended_at)
    }
    /// Unix time of the first packet of speech in `channel` at or after `from`.
    pub fn speech_from(&self, channel: Channel, from: u64) -> Option<u64> {
        let first = from.saturating_sub(self.started_ms()) as usize / 20;
        let packets = &self.packets[channel.as_u8() as usize];
        (first..packets.len()).find(|&i| is_speech(&packets[i])).map(|i| self.at(i))
    }
    /// Unix time of the last packet of speech in `channel`.
    pub fn last_speech(&self, channel: Channel) -> Option<u64> {
        let packets = &self.packets[channel.as_u8() as usize];
        packets.iter().rposition(|p| is_speech(p)).map(|i| self.at(i))
    }
    fn at(&self, packet: usize) -> u64 {
        self.started_ms() + packet as u64 * 20
    }
}

/// 24 kbps speech is about 60 bytes a packet; digital silence is under 10.
fn is_speech(packet: &[u8]) -> bool {
    packet.len() > 25
}

pub fn ms(rfc3339: &str) -> u64 {
    let t = time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339);
    (t.expect("a timestamp").unix_timestamp_nanos() / 1_000_000) as u64
}

/// Everything in the spool, checked: both channels run from sequence 0 without a hole, are
/// equally long, and agree with `call.end`. Oldest first.
pub fn calls_of(spool: &SharedSpool) -> Vec<Call> {
    let spool = lock(spool);
    let ids = spool.pending_calls().unwrap();
    let mut calls: Vec<Call> = ids
        .iter()
        .map(|id| {
            let json = spool.call_start_json(id).unwrap().expect("call.start");
            let ControlMessage::CallStart(start) = ControlMessage::from_json(&json).unwrap() else {
                panic!("{json}")
            };
            let end = spool.call_end_json(id).unwrap().map(|json| {
                match ControlMessage::from_json(&json).unwrap() {
                    ControlMessage::CallEnd(end) => end,
                    other => panic!("{other:?}"),
                }
            });
            let packets = Channel::ALL.map(|ch| {
                let rows = spool.next_segments(id, ch, 0, usize::MAX >> 1).unwrap();
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.seq, i as u32, "{ch:?} runs from 0 without a hole");
                    assert_eq!(row.timestamp_ms, i as u64 * 1_000);
                }
                if let Some(end) = &end {
                    let last = end.last_seq.get(&ch.as_u8().to_string()).copied();
                    assert_eq!(last, rows.last().map(|r| r.seq), "last_seq is what was spooled");
                }
                rows.iter()
                    .flat_map(|r| unpack_segment(&r.payload).unwrap())
                    .map(|p| p.to_vec())
                    .collect::<Vec<_>>()
            });
            assert_eq!(packets[0].len(), packets[1].len(), "the channels cover the same time");
            Call { start, end, packets }
        })
        .collect();
    // Not by id: two records can be made in one millisecond.
    calls.sort_by_key(Call::started_ms);
    calls
}
