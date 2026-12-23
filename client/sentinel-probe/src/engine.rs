//! Watches for calls the way the agent does, and says what it sees.
//!
//! The monitor, the capture source, the VAD, the foreign-audio suppressor and the
//! detector are the agent's own. What is left out is everything after them: nothing is
//! encoded, spooled or sent.

use sentinel_capture::device::{AudioDevice, Direction};
use sentinel_capture::foreign::Decision;
use sentinel_capture::source::{CaptureError, CaptureSource, StreamHandle};
use sentinel_capture::tier::CaptureTier;
use sentinel_capture::vad::frame_db;
use sentinel_capture::{
    CallApp, CallMonitor, CallSignal, ForeignAudioSuppressor, Vad, FRAME_MS, FRAME_SAMPLES,
    SAMPLE_RATE,
};
use sentinel_core::config::VadConfig;
use sentinel_core::state::{CallState, ChannelVoice, Detector, DetectorInput, Transition};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

/// How often the monitor is asked. Detection has to be within a second.
const POLL_MS: u64 = 250;
/// How far one channel may run ahead before the other is padded with silence.
const MAX_LEAD_SAMPLES: usize = SAMPLE_RATE as usize * 2 / 5;
/// Audio kept from before a call is confirmed, when recording to disk.
const PREROLL_SAMPLES: usize = SAMPLE_RATE as usize * 10;

#[derive(Debug, Clone)]
pub struct Options {
    pub vad: VadConfig,
    pub tier: CaptureTier,
    /// Write each call to `call-NNN.wav` here. Audio touches the disk no other way.
    pub save_wav: Option<PathBuf>,
    /// Report levels this often while the streams are open.
    pub level_every_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            vad: VadConfig::default(),
            tier: CaptureTier::A,
            save_wav: None,
            level_every_ms: 1_000,
        }
    }
}

/// One thing that happened: a name and its details.
pub type Event = (&'static str, Value);

struct Channel {
    handle: StreamHandle,
    device: AudioDevice,
    vad: Vad,
    fifo: VecDeque<i16>,
    level: Level,
    in_call: Level,
    padded: u64,
}

#[derive(Debug, Clone, Copy)]
struct Level {
    frames: u64,
    voiced: u64,
    speech: u64,
    peak_db: f32,
}

impl Default for Level {
    fn default() -> Self {
        Level { frames: 0, voiced: 0, speech: 0, peak_db: -120.0 }
    }
}

impl Level {
    fn json(&self) -> Value {
        let s = |frames: u64| (frames * FRAME_MS as u64) as f64 / 1000.0;
        json!({
            "peak_db": (self.peak_db as f64 * 10.0).round() / 10.0,
            "voiced_s": s(self.voiced),
            "speech_s": s(self.speech),
        })
    }
}

impl Channel {
    fn slice(&mut self) -> ([i16; FRAME_SAMPLES], ChannelVoice) {
        let mut frame = [0i16; FRAME_SAMPLES];
        for (slot, s) in frame.iter_mut().zip(self.fifo.drain(..FRAME_SAMPLES)) {
            *slot = s;
        }
        let voiced = self.vad.push_frame(&frame);
        let speech = voiced && self.vad.last_frame_was_speech();
        for l in [&mut self.level, &mut self.in_call] {
            l.frames += 1;
            l.voiced += voiced as u64;
            l.speech += speech as u64;
            l.peak_db = l.peak_db.max(frame_db(&frame));
        }
        (frame, ChannelVoice { voiced, speech_ms: if speech { FRAME_MS as u64 } else { 0 } })
    }
}

struct Call {
    number: u32,
    started_ms: u64,
    wav: Option<(PathBuf, hound::WavWriter<BufWriter<File>>)>,
}

pub struct Engine {
    opts: Options,
    monitor: Box<dyn CallMonitor>,
    source: Box<dyn CaptureSource>,
    detector: Detector,
    suppressor: ForeignAudioSuppressor,
    signal: CallSignal,
    next_poll_ms: u64,
    next_level_ms: u64,
    streams: Option<(Channel, Channel)>,
    /// Far, near, interleaved: audio not yet known to belong to a call.
    held: VecDeque<[i16; 2]>,
    call: Option<Call>,
    calls: u32,
    /// The same complaint every quarter second helps nobody.
    last_error: String,
    out: Vec<Event>,
}

impl Engine {
    pub fn new(opts: Options, monitor: Box<dyn CallMonitor>, source: Box<dyn CaptureSource>) -> Self {
        let mut detector = Detector::new(opts.vad);
        detector.feed(0, DetectorInput::Unblock);
        Engine {
            suppressor: match opts.tier {
                CaptureTier::A => ForeignAudioSuppressor::for_tier_a(),
                CaptureTier::B => ForeignAudioSuppressor::new(Default::default()),
            },
            opts,
            monitor,
            source,
            detector,
            signal: CallSignal::default(),
            next_poll_ms: 0,
            next_level_ms: 0,
            streams: None,
            held: VecDeque::new(),
            call: None,
            calls: 0,
            last_error: String::new(),
            out: Vec::new(),
        }
    }

    pub fn state(&self) -> CallState {
        self.detector.state()
    }

    /// Whether streams are open, and so whether the caller should come back in
    /// milliseconds or can take its time.
    pub fn capturing(&self) -> bool {
        self.streams.is_some()
    }

    pub fn wait(&mut self) {
        if self.capturing() {
            self.source.wait_ready(std::time::Duration::from_millis(20));
        } else {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Do whatever is due at `now_ms`, and return what happened.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Event> {
        if now_ms >= self.next_poll_ms {
            self.next_poll_ms = now_ms + POLL_MS;
            match self.monitor.poll() {
                Ok(signal) => self.on_signal(now_ms, signal),
                Err(e) => self.error("monitor", e.to_string()),
            }
        }
        if let Err(e) = self.pump(now_ms) {
            self.error("capture", e.to_string());
            // A lost device comes back as a new endpoint; reopen while still armed.
            self.close();
        }
        if !self.capturing() && self.detector.state() != CallState::Idle {
            self.open();
            self.feed(now_ms, DetectorInput::Tick);
        }
        std::mem::take(&mut self.out)
    }

    /// End whatever is running, so its recording is complete.
    pub fn finish(&mut self, now_ms: u64) -> Vec<Event> {
        self.feed(now_ms, DetectorInput::Block(sentinel_core::state::BlockReason::Shutdown));
        std::mem::take(&mut self.out)
    }

    fn on_signal(&mut self, now_ms: u64, signal: CallSignal) {
        if signal != self.signal {
            match (&self.signal.app, &signal.app) {
                (old, Some(app)) if old.as_ref().map(|a| a.pid) != Some(app.pid) => {
                    self.out.push(("app_detected", self.describe(app)));
                }
                (Some(app), None) => {
                    self.out.push(("app_released", json!({ "process": app.process_name })));
                }
                _ => {}
            }
            if signal.rendering != self.signal.rendering && signal.app.is_some() {
                self.out.push((
                    "app_playing",
                    json!({ "playing": signal.rendering, "itself": signal.plays_itself }),
                ));
            }
            self.signal = signal.clone();
        }
        // What it takes back was only ever left out of the detector's sight.
        let _ = self.suppressor.observe(now_ms, &signal);
        self.feed(
            now_ms,
            DetectorInput::Session { mic_active: signal.mic_active(), rendering: signal.rendering },
        );
        self.follow_speaker();
    }

    fn describe(&self, app: &CallApp) -> Value {
        let devices = self.source.enumerate().unwrap_or_default();
        let name = |id: &sentinel_capture::DeviceId| {
            devices.iter().find(|d| d.id == *id).map(|d| d.friendly_name.clone())
        };
        json!({
            "process": app.process_name,
            "pid": app.pid,
            "microphone": name(&app.mic_endpoint),
            "speaker": app.render_endpoint.as_ref().and_then(name),
        })
    }

    /// Tier B records one endpoint, so it has to be the one the application plays on,
    /// which is often not known until after the microphone is open.
    fn follow_speaker(&mut self) {
        if self.tier() != CaptureTier::B {
            return;
        }
        let Some(want) = self.signal.app.as_ref().and_then(|a| a.render_endpoint.clone()) else {
            return;
        };
        let Some((far, _)) = &self.streams else { return };
        if far.device.id == want {
            return;
        }
        match self.source.open(&want, Direction::Render) {
            Ok(handle) => {
                let device = self.device(Direction::Render, Some(&want));
                if let (Some((far, _)), Some(device)) = (&mut self.streams, device) {
                    let _ = self.source.close(far.handle);
                    far.handle = handle;
                    self.out.push(("speaker_changed", json!({ "speaker": device.friendly_name })));
                    far.device = device;
                }
            }
            Err(e) => self.error("speaker", e.to_string()),
        }
    }

    fn tier(&self) -> CaptureTier {
        self.source.effective_tier().unwrap_or(self.opts.tier)
    }

    fn device(&self, dir: Direction, id: Option<&sentinel_capture::DeviceId>) -> Option<AudioDevice> {
        let all = self.source.enumerate().ok()?;
        match id {
            Some(id) => all.into_iter().find(|d| d.id == *id),
            None => {
                let id = crate::platform::default_endpoint(dir);
                all.into_iter().filter(|d| d.direction == dir && d.active).find(|d| {
                    id.as_ref().map_or(d.is_default, |id| d.id == *id)
                })
            }
        }
    }

    fn open(&mut self) {
        let app = self.signal.app.clone();
        let result = (|| {
            let render = app.as_ref().and_then(|a| a.render_endpoint.as_ref());
            let far = self
                .device(Direction::Render, render)
                .ok_or_else(|| CaptureError::DeviceNotFound("speaker".into()))?;
            let near = self
                .device(Direction::Capture, app.as_ref().map(|a| &a.mic_endpoint))
                .ok_or_else(|| CaptureError::DeviceNotFound("microphone".into()))?;
            self.source.set_call_app(app.as_ref());
            let far_handle = self.source.open(&far.id, Direction::Render)?;
            let near_handle = match self.source.open(&near.id, Direction::Capture) {
                Ok(h) => h,
                Err(e) => {
                    let _ = self.source.close(far_handle);
                    return Err(e);
                }
            };
            let channel = |handle, device, vad| Channel {
                handle,
                device,
                vad,
                fifo: VecDeque::new(),
                level: Level::default(),
                in_call: Level::default(),
                padded: 0,
            };
            Ok((
                channel(far_handle, far, Vad::default()),
                channel(near_handle, near, Vad::for_microphone()),
            ))
        })();
        match result {
            Ok((far, near)) => {
                self.out.push((
                    "listening",
                    json!({
                        "speaker": far.device.friendly_name,
                        "microphone": near.device.friendly_name,
                        "tier": self.tier().as_str(),
                    }),
                ));
                self.streams = Some((far, near));
                // Tier A may have been asked for and not be available.
                self.suppressor.set_enabled(self.tier() == CaptureTier::B);
            }
            Err(e) => self.error("open", e.to_string()),
        }
    }

    fn close(&mut self) {
        if let Some((far, near)) = self.streams.take() {
            let _ = self.source.close(far.handle);
            let _ = self.source.close(near.handle);
        }
        self.held.clear();
    }

    /// Read both channels and feed the detector one 20 ms slice at a time.
    fn pump(&mut self, now_ms: u64) -> Result<(), CaptureError> {
        let Some((far, near)) = &mut self.streams else { return Ok(()) };
        let mut buf = [0i16; FRAME_SAMPLES * 5];
        for ch in [&mut *far, &mut *near] {
            // Bounded, so a source that is always ready cannot hold the loop.
            for _ in 0..10 {
                let n = self.source.read_frames(ch.handle, &mut buf)?;
                ch.fifo.extend(&buf[..n]);
                if n < buf.len() {
                    break;
                }
            }
        }
        let (f, n) = (far.fifo.len(), near.fifo.len());
        for (behind, ahead_by) in [(far, n.saturating_sub(f)), (near, f.saturating_sub(n))] {
            if ahead_by > MAX_LEAD_SAMPLES {
                behind.fifo.extend(std::iter::repeat(0).take(ahead_by));
                behind.padded += ahead_by as u64;
            }
        }

        while let Some((far, near)) = &mut self.streams {
            if far.fifo.len() < FRAME_SAMPLES || near.fifo.len() < FRAME_SAMPLES {
                break;
            }
            let (far_audio, mut far_voice) = far.slice();
            let (near_audio, near_voice) = near.slice();
            let decision = self.suppressor.judge(now_ms, far_voice.voiced, FRAME_MS as u64);
            if decision == Decision::MarkForeign {
                far_voice = ChannelVoice::silent();
            }
            if self.opts.save_wav.is_some() {
                self.held.extend(far_audio.iter().zip(&near_audio).map(|(&f, &n)| [f, n]));
                if self.call.is_none() {
                    let excess = self.held.len().saturating_sub(PREROLL_SAMPLES);
                    self.held.drain(..excess);
                }
            }
            self.feed(now_ms, DetectorInput::Voice { far: far_voice, near: near_voice });
            if self.detector.state() == CallState::InCall {
                self.write_held();
            }
        }

        if now_ms >= self.next_level_ms {
            self.next_level_ms = now_ms + self.opts.level_every_ms;
            let near_silence_ms = self.detector.near_silence_ms();
            if let Some((far, near)) = &mut self.streams {
                self.out.push((
                    "level",
                    json!({
                        "state": self.detector.state().as_str(),
                        "far": std::mem::take(&mut far.level).json(),
                        "near": std::mem::take(&mut near.level).json(),
                        "microphone_silent_s": near_silence_ms as f64 / 1000.0,
                    }),
                ));
            }
        }
        Ok(())
    }

    fn feed(&mut self, now_ms: u64, input: DetectorInput) {
        match self.detector.feed(now_ms, input) {
            Transition::None | Transition::Unblocked | Transition::Blocked(_) => {}
            Transition::Armed => {
                self.out.push(("armed", json!({})));
                self.open();
            }
            Transition::ArmDiscarded => {
                self.out.push(("disarmed", json!({})));
                self.close();
            }
            Transition::CallStarted { continuation } => {
                self.calls += 1;
                let wav = self.start_wav(self.calls);
                if let Some((far, near)) = &mut self.streams {
                    far.in_call = Level::default();
                    near.in_call = Level::default();
                    far.padded = 0;
                    near.padded = 0;
                }
                self.out.push((
                    "call_started",
                    json!({
                        "call": self.calls,
                        "continues": continuation.then(|| self.calls - 1),
                        "process": self.signal.app.as_ref().map(|a| a.process_name.clone()),
                        "tier": self.tier().as_str(),
                    }),
                ));
                self.call = Some(Call { number: self.calls, started_ms: now_ms, wav });
                self.write_held();
            }
            Transition::ConversationOver => {
                self.held.clear();
                self.out.push(("conversation_over", json!({})));
            }
            Transition::WrapStarted => self.out.push(("microphone_released", json!({}))),
            Transition::Resumed => self.out.push(("call_resumed", json!({}))),
            Transition::CallEnded(reason) => {
                // What was held after a hangup is not part of the call.
                self.held.clear();
                if let Some(call) = self.call.take() {
                    let channel = |ch: &Channel| {
                        let mut v = ch.in_call.json();
                        v["padded_ms"] = json!(ch.padded * 1000 / SAMPLE_RATE as u64);
                        v
                    };
                    let mut ev = json!({
                        "call": call.number,
                        "reason": reason,
                        "duration_s": now_ms.saturating_sub(call.started_ms) as f64 / 1000.0,
                        "far": self.streams.as_ref().map(|s| channel(&s.0)),
                        "near": self.streams.as_ref().map(|s| channel(&s.1)),
                    });
                    if let Some((path, writer)) = call.wav {
                        match writer.finalize() {
                            Ok(()) => ev["wav"] = json!(path),
                            Err(e) => self.error("wav", e.to_string()),
                        }
                    }
                    self.out.push(("call_ended", ev));
                }
                if self.detector.state() != CallState::Armed {
                    self.close();
                }
            }
        }
    }

    fn start_wav(&mut self, number: u32) -> Option<(PathBuf, hound::WavWriter<BufWriter<File>>)> {
        let path = self.opts.save_wav.as_ref()?.join(format!("call-{number:03}.wav"));
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        match hound::WavWriter::create(&path, spec) {
            Ok(w) => Some((path, w)),
            Err(e) => {
                self.error("wav", format!("{}: {e}", path.display()));
                None
            }
        }
    }

    fn write_held(&mut self) {
        let Some((_, w)) = self.call.as_mut().and_then(|c| c.wav.as_mut()) else { return };
        let mut failed = None;
        for s in self.held.drain(..).flatten() {
            if let Err(e) = w.write_sample(s) {
                failed = Some(e.to_string());
                break;
            }
        }
        if let Some(e) = failed {
            self.error("wav", e);
        }
    }

    fn error(&mut self, what: &str, message: String) {
        let line = format!("{what}: {message}");
        if line != self.last_error {
            self.out.push(("error", json!({ "what": what, "message": message })));
            self.last_error = line;
        }
    }
}
