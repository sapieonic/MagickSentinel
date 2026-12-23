//! A call, from a real application on a real audio service to the spool: the shipping
//! capture source and call monitor behind the shipping capture thread. Needs Windows with a
//! microphone and a loudspeaker; virtual ones will do. Ignored by default:
//!
//! ```text
//! cargo test -p sentinel-agent --test windows_call -- --ignored --nocapture --test-threads=1
//! ```
#![cfg(windows)]

mod common;

use common::{calls_of, Call};
use sentinel_agent::audio::{self, AudioHandle, CaptureFactory, CapturePolicy, Waker};
use sentinel_agent::clock::Clock;
use sentinel_agent::pipeline::SharedSpool;
use sentinel_agent::windows::factory::WindowsCapture;
use sentinel_capture::call::{CallMonitor, CallSignal};
use sentinel_capture::device::{DeviceId, Direction};
use sentinel_capture::source::CaptureSource;
use sentinel_core::config::{Policy, SoftphoneConfig, SpoolLimits};
use sentinel_core::protocol::{CaptureTier, Channel, EndReason};
use sentinel_core::spool::Spool;
use sentinel_core::state::{BlockReason, CallState};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME};

const RECORDING: &str = "SENTINEL_TEST_RECORDING";

/// Not a test: the stand-in softphone. It takes the microphone, plays the recording it was
/// given once, and holds on until it is killed.
#[test]
#[ignore = "helper process"]
fn the_softphone() {
    let Some(path) = std::env::var_os(RECORDING) else { return };
    let tier = sentinel_capture::tier::CaptureTier::B;
    let mut source = WindowsCapture { tier }.source().expect("source");
    let mic = device(source.as_ref(), Direction::Capture);
    source.open(&mic, Direction::Capture).expect("microphone");
    std::thread::sleep(Duration::from_millis(2_000));
    let wide: Vec<u16> = path.encode_wide().chain([0]).collect();
    unsafe { PlaySoundW(PCWSTR(wide.as_ptr()), None, SND_FILENAME | SND_ASYNC).expect("play") };
    std::thread::sleep(Duration::from_secs(90));
}

fn device(source: &dyn CaptureSource, direction: Direction) -> DeviceId {
    let all = source.enumerate().expect("devices");
    let found = all.iter().find(|d| d.active && d.direction == direction);
    found.unwrap_or_else(|| panic!("no active {direction:?} device; found {all:#?}")).id.clone()
}

/// A softphone on a call. Dropping it is hanging up.
struct Softphone {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Softphone {
    /// In which the other side speaks for `ms`.
    fn call(ms: usize) -> Softphone {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("speech.wav");
        speech(&wav, ms);
        // Under a name of its own, so that it is not taken for part of the test.
        let exe = dir.path().join("sentinel-test-softphone.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let child = Command::new(&exe)
            .args(["--ignored", "--exact", "the_softphone", "--nocapture"])
            .env(RECORDING, &wav)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Softphone { child, _dir: dir }
    }
}

impl Drop for Softphone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Words of 600 ms with 200 ms between them.
fn speech(path: &Path, ms: usize) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..ms * 48 {
        let on = if (i / 48) % 800 < 600 { 0.5 } else { 0.0 };
        let s = on * (std::f32::consts::TAU * 250.0 * i as f32 / 48_000.0).sin();
        w.write_sample((s * i16::MAX as f32) as i16).unwrap();
    }
    w.finalize().unwrap();
}

struct Agent {
    audio: AudioHandle,
    spool: SharedSpool,
}

impl Agent {
    fn start() -> Agent {
        let tier = sentinel_capture::tier::detect().tier().expect("a supported Windows");
        Agent::with(move || Box::new(WindowsCapture { tier }))
    }

    fn with(make: impl FnOnce() -> Box<dyn CaptureFactory> + Send + 'static) -> Agent {
        let spool: SharedSpool =
            Arc::new(Mutex::new(Spool::open_in_memory(SpoolLimits::default()).unwrap()));
        let audio = audio::spawn(
            make,
            spool.clone(),
            "device-1".into(),
            CaptureTier::B,
            CapturePolicy::from(&Policy::default()),
            Clock::start(),
            Arc::new(Waker::default()),
        )
        .unwrap();
        audio.allow("uid-a");
        std::thread::sleep(Duration::from_millis(1_000));
        Agent { audio, spool }
    }

    #[track_caller]
    fn wait(&self, what: &str, seconds: u64, done: impl Fn(&Agent) -> bool) {
        let limit = Instant::now() + Duration::from_secs(seconds);
        while !done(self) {
            assert!(
                Instant::now() < limit,
                "{what}: {:?}, {:?}",
                self.audio.status(),
                self.audio.take_events()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn in_call(&self) -> bool {
        self.audio.status().state == CallState::InCall
    }

    fn only_call(&self) -> Call {
        assert!(self.audio.block(BlockReason::Shutdown, Duration::from_secs(5)));
        let mut calls = calls_of(&self.spool);
        assert_eq!(calls.len(), 1);
        calls.remove(0)
    }
}

/// How much of a channel was captured, rather than filled in, in percent. The last second
/// is always filled up, so not of that.
fn captured(call: &Call, ch: Channel) -> usize {
    let packets = &call.packets[ch.as_u8() as usize];
    let packets = &packets[..packets.len().saturating_sub(50)];
    let gaps: Vec<_> = (0..packets.len()).filter(|&i| packets[i].is_empty()).collect();
    println!("{ch:?}: gaps at {gaps:?} of {}", packets.len());
    100 * packets.iter().filter(|p| !p.is_empty()).count() / packets.len().max(1)
}

#[test]
#[ignore = "needs an audio device"]
fn a_softphone_call_is_recorded_and_ends_when_it_hangs_up() {
    let agent = Agent::start();
    assert_eq!(agent.audio.status().state, CallState::Idle, "the microphone is already in use");
    let phone = Softphone::call(6_000);
    agent.wait("the call to be noticed", 20, Agent::in_call);
    std::thread::sleep(Duration::from_millis(5_000));
    drop(phone);
    agent.wait("the hangup", 10, |a| a.audio.status().state == CallState::Idle);

    let call = agent.only_call();
    let first = call.speech_from(Channel::Far, 0).expect("the other side") - call.started_ms();
    let share = Channel::ALL.map(|ch| captured(&call, ch));
    let heard = call.speech_from(Channel::Near, 0).map(|t| t as i64 - call.started_ms() as i64);
    println!("first word at {first} ms, microphone's at {heard:?}; {share:?} % captured");
    assert!((500..=1_500).contains(&first), "a second before the first word");
    assert!(share.iter().all(|&s| s >= 80), "{share:?}");
    assert_eq!(call.end.unwrap().reason, EndReason::Hangup);
}

#[test]
#[ignore = "needs an audio device"]
fn a_microphone_silent_for_ten_seconds_ends_the_record_although_it_is_still_held() {
    let agent = Agent::start();
    let _phone = Softphone::call(3_000);
    agent.wait("the call to be noticed", 20, Agent::in_call);
    agent.wait("the record to end", 25, |a| a.audio.status().state == CallState::Armed);
    let call = agent.only_call();
    let length = call.ended_ms() - call.started_ms();
    println!("the record is {length} ms long");
    assert!((10_000..=16_000).contains(&length));
    assert_eq!(call.end.unwrap().reason, EndReason::Silence);
}

/// The real microphone, for an application that is only said to exist. Runs under Wine,
/// which has neither loopback nor a list of who is using what.
struct Said;

impl CaptureFactory for Said {
    fn monitor(&mut self, _: &SoftphoneConfig) -> anyhow::Result<Box<dyn CallMonitor>> {
        let source = self.source()?;
        Ok(Box::new(SaidMonitor(device(source.as_ref(), Direction::Capture))))
    }
    fn source(&mut self) -> anyhow::Result<Box<dyn CaptureSource>> {
        WindowsCapture { tier: sentinel_capture::tier::CaptureTier::B }.source()
    }
}

struct SaidMonitor(DeviceId);

impl CallMonitor for SaidMonitor {
    fn poll(&mut self) -> sentinel_capture::source::Result<CallSignal> {
        let mut app = common::app("softphone.exe", 1);
        app.mic_endpoint = self.0.clone();
        app.render_endpoint = None;
        Ok(CallSignal { app: Some(app), rendering: true, plays_itself: true })
    }
}

#[test]
#[ignore = "needs a microphone that hears this machine's loudspeaker"]
fn a_real_microphone_is_recorded_without_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("speech.wav");
    speech(&wav, 12_000);
    let wide: Vec<u16> = wav.as_os_str().encode_wide().chain([0]).collect();
    let agent = Agent::with(|| Box::new(Said));
    agent.wait("the microphone", 10, |a| a.audio.status().state == CallState::Armed);
    // Nothing from before the microphone was opened can be in the record, so let it hear
    // the second that is checked for below.
    std::thread::sleep(Duration::from_millis(1_500));
    unsafe { PlaySoundW(PCWSTR(wide.as_ptr()), None, SND_FILENAME | SND_ASYNC).expect("play") };
    agent.wait("the call", 10, Agent::in_call);
    std::thread::sleep(Duration::from_secs(10));
    let call = agent.only_call();
    let first = call.speech_from(Channel::Near, 0).unwrap() - call.started_ms();
    let last = call.last_speech(Channel::Near).unwrap() - call.started_ms();
    let share = captured(&call, Channel::Near);
    println!("speech from {first} ms to {last} ms; {share} % captured");
    assert!((500..=1_500).contains(&first), "a second before the first word");
    assert!(share >= 98);
    assert!(last - first >= 9_000);
}
