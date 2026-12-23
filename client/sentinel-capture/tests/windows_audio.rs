//! WASAPI against a real audio service. Needs Windows with one active render and one
//! active capture endpoint; a virtual audio device will do. The defaults are the ones used.
//! Ignored by default:
//!
//! ```text
//! cargo test -p sentinel-capture --test windows_audio -- --ignored --nocapture
//! ```
//!
//! The tests take turns, because a tone played by one would be heard by another, and each
//! has a time limit, because a wedged audio service blocks rather than failing.
#![cfg(windows)]

use sentinel_capture::call::{CallMonitor, CallSignal};
use sentinel_capture::device::{AudioDevice, Direction};
use sentinel_capture::source::CaptureError;
use sentinel_capture::tier::{self, CaptureTier};
use sentinel_capture::windows::call_monitor::WasapiCallMonitor;
use sentinel_capture::windows::stream::{wait_ready, CaptureStream};
use sentinel_capture::windows::{consent, endpoint_loopback, ensure_com, now_ticks, process_loopback};
use sentinel_capture::{FRAME_SAMPLES, SAMPLE_RATE};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

const TONE_HZ: f64 = 440.0;
const ROLE: &str = "SENTINEL_TEST_ROLE";
const DIALER: &str = "sentinel-test-dialer.exe";

/// Run `body` alone and within `limit`.
fn exclusive(limit: Duration, body: impl FnOnce() + Send + 'static) {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match finished.recv_timeout(limit) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("no result within {limit:?}: WASAPI hung"),
        // Either it finished, or it panicked and `join` carries the message.
        _ => {
            if let Err(e) = worker.join() {
                std::panic::resume_unwind(e);
            }
        }
    }
}

/// The machine's default device, so that whoever runs this can choose. The order devices
/// are listed in changes from one machine to the next, and not every one can be looped
/// back: VB-CABLE's own speaker cannot.
fn endpoint(direction: Direction) -> AudioDevice {
    ensure_com().unwrap();
    let flow = if direction == Direction::Render { eRender } else { eCapture };
    let id = unsafe {
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let device = devices.GetDefaultAudioEndpoint(flow, eConsole);
        let id = device.unwrap_or_else(|e| panic!("no {direction:?} endpoint: {e}")).GetId();
        id.unwrap().to_string().unwrap()
    };
    let all = endpoint_loopback::enumerate_endpoints().expect("enumerating endpoints");
    all.into_iter().find(|d| d.id.0 == id).expect("the default endpoint is not listed")
}

/// Plays a tone until dropped.
struct Tone {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Tone {
    fn play(endpoint_id: &str) -> Tone {
        let id = endpoint_id.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (ready, playing) = mpsc::channel();
        let thread = std::thread::spawn(move || unsafe {
            ensure_com().unwrap();
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
            let device = devices.GetDevice(PCWSTR(wide.as_ptr())).unwrap();
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 96_000,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    2_000_000,
                    0,
                    &format,
                    None,
                )
                .expect("the tone could not be played");
            let size = client.GetBufferSize().unwrap();
            let render: IAudioRenderClient = client.GetService().unwrap();
            let mut n = 0u64;
            let mut started = false;
            while !stopped.load(Ordering::Relaxed) {
                let free = size - client.GetCurrentPadding().unwrap();
                if free > 0 {
                    let data = render.GetBuffer(free).unwrap() as *mut i16;
                    for i in 0..free as usize {
                        let t = n as f64 / 48_000.0;
                        let v = (std::f64::consts::TAU * TONE_HZ * t).sin() * 0.3;
                        data.add(i).write((v * i16::MAX as f64) as i16);
                        n += 1;
                    }
                    render.ReleaseBuffer(free, 0).unwrap();
                }
                if !started {
                    client.Start().unwrap();
                    started = true;
                    let _ = ready.send(());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = client.Stop();
        });
        playing.recv_timeout(Duration::from_secs(10)).expect("the tone did not start");
        Tone { stop, thread: Some(thread) }
    }
}

impl Drop for Tone {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Another application, as far as Windows is concerned: this test binary under a different
/// name, so that it is not taken for part of the test process.
struct Dialer {
    child: Child,
    dir: PathBuf,
}

impl Dialer {
    fn start(role: &str) -> Dialer {
        let unique = format!("sentinel-test-{}-{}", std::process::id(), now_ticks());
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(DIALER);
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let child = Command::new(&exe)
            .args(["--ignored", "--exact", "the_other_application", "--nocapture"])
            .env(ROLE, role)
            .stdout(Stdio::null())
            .spawn()
            .expect("starting the stand-in dialer");
        Dialer { child, dir }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Dialer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Not a test: what the process started by [`Dialer`] runs.
#[test]
#[ignore = "helper process for the call monitor tests"]
fn the_other_application() {
    let Ok(role) = std::env::var(ROLE) else { return };
    let mic = endpoint(Direction::Capture);
    let mut held = endpoint_loopback::open(&mic.id.0, Direction::Capture).expect("dialer mic");
    held.start(now_ticks()).expect("dialer mic start");
    let _tone = (role == "call").then(|| Tone::play(&endpoint(Direction::Render).id.0));
    // Killed by the parent; the limit is for a parent that died.
    let end = Instant::now() + Duration::from_secs(90);
    while Instant::now() < end {
        wait_ready([&mut held].into_iter(), Duration::from_millis(100));
        let _ = held.pump();
        while held.read(&mut [0; FRAME_SAMPLES]).is_ok_and(|n| n > 0) {}
    }
}

/// Read a started stream for `length`, returning the samples.
fn record(stream: &mut CaptureStream, length: Duration) -> Vec<i16> {
    let end = Instant::now() + length;
    let mut out = Vec::new();
    let mut buf = [0i16; FRAME_SAMPLES];
    while Instant::now() < end {
        wait_ready([&mut *stream].into_iter(), Duration::from_millis(50));
        while let n @ 1.. = stream.read(&mut buf).expect("reading") {
            out.extend(&buf[..n]);
        }
    }
    out
}

/// Assert that `samples` is as long as `length` took, bar the lag an idle stream may have.
fn assert_real_time(samples: &[i16], length: Duration) {
    let got = samples.len() as f64 / SAMPLE_RATE as f64;
    let want = length.as_secs_f64();
    println!("{got:.3} s of audio in {want:.3} s");
    assert!(got > want - 0.35 && got < want + 0.1, "{got:.3} s of audio in {want:.3} s");
}

fn peak(samples: &[i16]) -> u16 {
    samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)
}

/// The share of the signal's energy at the tone's frequency, 0 to 1.
fn tone_share(samples: &[i16]) -> f64 {
    let (mut re, mut im, mut total) = (0.0, 0.0, 0.0);
    for (i, &s) in samples.iter().enumerate() {
        let a = std::f64::consts::TAU * TONE_HZ * i as f64 / SAMPLE_RATE as f64;
        let s = s as f64;
        re += s * a.cos();
        im += s * a.sin();
        total += s * s;
    }
    if total == 0.0 {
        return 0.0;
    }
    2.0 * (re * re + im * im) / (samples.len() as f64 * total)
}

fn assert_tone(samples: &[i16]) {
    let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
    let (level, share) = (peak(middle), tone_share(middle));
    println!("peak {level}, {:.1}% at {TONE_HZ} Hz", share * 100.0);
    assert!(level > 500, "nothing was heard: peak {level}");
    assert!(share > 0.9, "not the tone that was played, or broken up: {share:.3}");
}

fn poll_until(
    monitor: &mut WasapiCallMonitor,
    what: &str,
    accept: impl Fn(&CallSignal) -> bool,
) -> CallSignal {
    let start = Instant::now();
    let mut last = None;
    while start.elapsed() < Duration::from_secs(15) {
        let signal = monitor.poll().expect("poll");
        if accept(&signal) {
            println!("{what} after {:?}", start.elapsed());
            return signal;
        }
        last = Some(signal);
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("{what}: not within 15 s; last signal {last:?}");
}

fn is(pid: u32) -> impl Fn(&CallSignal) -> bool {
    move |s| s.app.as_ref().is_some_and(|a| a.pid == pid)
}

fn handles() -> u32 {
    let mut n = 0;
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }.unwrap();
    n
}

fn private_bytes() -> usize {
    let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
    let size = std::mem::size_of_val(&m) as u32;
    let p = std::ptr::from_mut(&mut m).cast::<PROCESS_MEMORY_COUNTERS>();
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), p, size) }.unwrap();
    m.PrivateUsage
}

#[test]
#[ignore = "needs an audio device"]
fn endpoints_are_enumerated() {
    exclusive(Duration::from_secs(30), || {
        let all = endpoint_loopback::enumerate_endpoints().expect("enumerating endpoints");
        println!("{all:#?}");
        for d in &all {
            assert!(!d.id.0.is_empty() && !d.friendly_name.is_empty(), "{d:?}");
            assert!(d.container_id.as_ref().map_or(true, |c| c.len() == 38), "{d:?}");
        }
        endpoint(Direction::Render);
        endpoint(Direction::Capture);
    });
}

#[test]
#[ignore = "needs an audio device"]
fn an_unknown_endpoint_is_reported_as_missing() {
    exclusive(Duration::from_secs(30), || {
        let id = "{0.0.0.00000000}.{00000000-0000-0000-0000-000000000000}";
        let result = endpoint_loopback::open(id, Direction::Render);
        assert!(matches!(result.err(), Some(CaptureError::DeviceNotFound(_))));
    });
}

#[test]
#[ignore = "needs an audio device"]
fn loopback_runs_in_real_time_while_nothing_plays() {
    exclusive(Duration::from_secs(30), || {
        let length = Duration::from_secs(4);
        let mut far =
            endpoint_loopback::open(&endpoint(Direction::Render).id.0, Direction::Render).unwrap();
        far.start(now_ticks()).unwrap();
        let heard = record(&mut far, length);
        assert_real_time(&heard, length);
        assert!(peak(&heard) < 50, "expected silence, peak {}", peak(&heard));
        assert!(!far.take_discontinuity(), "silence is not a fault");
    });
}

#[test]
#[ignore = "needs an audio device"]
fn loopback_hears_a_tone_that_starts_and_stops() {
    exclusive(Duration::from_secs(40), || {
        let device = endpoint(Direction::Render).id.0;
        let length = Duration::from_secs(2);
        let mut far = endpoint_loopback::open(&device, Direction::Render).unwrap();
        far.start(now_ticks()).unwrap();
        let begun = Instant::now();
        let mut all = record(&mut far, length);
        {
            let _tone = Tone::play(&device);
            // Skips what was recorded while the tone was being set up.
            all.extend(record(&mut far, Duration::from_millis(500)));
            let heard = record(&mut far, length);
            assert_tone(&heard);
            all.extend(heard);
        }
        all.extend(record(&mut far, length));
        assert_real_time(&all, begun.elapsed());
    });
}

#[test]
#[ignore = "needs an audio device"]
fn the_microphone_runs_in_real_time() {
    exclusive(Duration::from_secs(30), || {
        let length = Duration::from_secs(4);
        let mut near =
            endpoint_loopback::open(&endpoint(Direction::Capture).id.0, Direction::Capture)
                .unwrap();
        near.start(now_ticks()).unwrap();
        assert_real_time(&record(&mut near, length), length);
        near.take_discontinuity();
        record(&mut near, length);
        assert!(!near.take_discontinuity(), "audio lost on an idle machine");
    });
}

/// `client/e2e/microphone-switches.ps1` runs this once for each way the switches can be set.
#[test]
#[ignore = "needs an audio device"]
fn the_microphone_opens_unless_consent_says_it_is_denied() {
    exclusive(Duration::from_secs(20), || {
        let consent = consent::microphone();
        let mic = endpoint(Direction::Capture).id.0;
        let opened = endpoint_loopback::open(&mic, Direction::Capture).and_then(|mut near| {
            near.start(now_ticks())?;
            Ok(peak(&record(&mut near, Duration::from_secs(1))))
        });
        println!("SWITCHES {consent:?} says {:?}, Windows says {opened:?}", consent.denied());
        match opened {
            Ok(_) => assert_eq!(consent.denied(), None),
            Err(CaptureError::AccessDenied(_)) => assert_ne!(consent.denied(), None),
            Err(e) => panic!("{e}"),
        }
    });
}

#[test]
#[ignore = "needs an audio device"]
fn a_stall_of_three_and_a_half_seconds_loses_nothing() {
    exclusive(Duration::from_secs(60), || {
        let speaker = endpoint(Direction::Render).id.0;
        let mic = endpoint(Direction::Capture).id.0;
        let _tone = Tone::play(&speaker);
        let mut streams = vec![
            ("speaker", endpoint_loopback::open(&speaker, Direction::Render).unwrap()),
            ("microphone", endpoint_loopback::open(&mic, Direction::Capture).unwrap()),
        ];
        if tier::detect().tier() == Some(CaptureTier::A) {
            streams.push(("application", process_loopback::open(std::process::id()).unwrap()));
        }
        for (name, mut stream) in streams {
            println!("{name}: buffer of {:?} frames", stream.buffer_frames());
            stream.start(now_ticks()).unwrap();
            let begun = Instant::now();
            let mut heard = record(&mut stream, Duration::from_secs(1));
            stream.take_discontinuity();
            std::thread::sleep(Duration::from_millis(3_500));
            let late = heard.len();
            heard.extend(record(&mut stream, Duration::from_secs(1)));
            assert_real_time(&heard, begun.elapsed());
            assert!(!stream.take_discontinuity(), "{name}: audio lost");
            if name != "microphone" {
                let holes = heard[late..].chunks_exact(FRAME_SAMPLES).filter(|f| peak(f) < 500);
                assert_eq!(holes.count(), 0, "{name}: silence where the tone was");
            }
        }
    });
}

#[test]
#[ignore = "needs an audio device"]
fn process_loopback_hears_its_target_and_nobody_else() {
    exclusive(Duration::from_secs(60), || {
        if tier::detect().tier() != Some(CaptureTier::A) {
            println!("SKIPPED: {:?} has no process loopback", tier::detect());
            return;
        }
        let length = Duration::from_secs(3);
        let dialer = Dialer::start("mic");
        let mut own = process_loopback::open(std::process::id()).expect("loopback on ourselves");
        let mut other = process_loopback::open(dialer.pid()).expect("loopback on another process");
        own.start(now_ticks()).unwrap();
        assert_real_time(&record(&mut own, length), length);

        let _tone = Tone::play(&endpoint(Direction::Render).id.0);
        record(&mut own, Duration::from_millis(500));
        assert_tone(&record(&mut own, length));

        other.start(now_ticks()).unwrap();
        let heard = record(&mut other, length);
        assert_real_time(&heard, length);
        assert!(peak(&heard) < 50, "heard another process: peak {}", peak(&heard));
    });
}

#[test]
#[ignore = "needs an audio device"]
fn the_monitor_sees_a_call_begin_play_and_end() {
    exclusive(Duration::from_secs(90), || {
        // Created first, so the sessions below are all new to it.
        let mut monitor = WasapiCallMonitor::new(&Default::default()).expect("monitor");
        let idle = monitor.poll().expect("poll");
        assert_eq!(idle.app, None, "something is using the microphone on this machine");

        let mic = endpoint(Direction::Capture).id;
        let mut ours = endpoint_loopback::open(&mic.0, Direction::Capture).unwrap();
        ours.start(now_ticks()).unwrap();
        for _ in 0..8 {
            assert_eq!(monitor.poll().expect("poll").app, None, "took itself for a call");
            std::thread::sleep(Duration::from_millis(250));
        }

        let dialer = Dialer::start("call");
        let seen = poll_until(&mut monitor, "call seen", is(dialer.pid()));
        let app = seen.app.unwrap();
        assert_eq!((app.process_name.as_str(), app.mic_endpoint), (DIALER, mic));
        let playing = poll_until(&mut monitor, "playback seen", |s| s.rendering);
        let on = playing.app.and_then(|a| a.render_endpoint);
        assert_eq!(on, Some(endpoint(Direction::Render).id));

        drop(dialer);
        poll_until(&mut monitor, "call over", |s| s.app.is_none());
    });
}

#[test]
#[ignore = "needs an audio device"]
fn polling_does_not_leak() {
    exclusive(Duration::from_secs(90), || {
        let mut monitor = WasapiCallMonitor::new(&Default::default()).expect("monitor");
        let mut dialer = Some(Dialer::start("call"));
        let pid = dialer.as_ref().map(Dialer::pid).unwrap();
        poll_until(&mut monitor, "call seen", is(pid));
        for round in ["during a call", "idle"] {
            // COM and the audio client keep caches that fill on first use.
            (0..50).for_each(|_| drop(monitor.poll().expect("poll")));
            let (h, m, t) = (handles(), private_bytes(), Instant::now());
            (0..200).for_each(|_| drop(monitor.poll().expect("poll")));
            let each = t.elapsed() / 200;
            let (dh, dm) = (handles() as i64 - h as i64, private_bytes() as i64 - m as i64);
            println!("{round}: {each:?} a poll, {dh:+} handles, {dm:+} private bytes");
            assert!(dh <= 5, "{round}: 200 polls left {dh} handles open");
            assert!(dm < 1 << 20, "{round}: 200 polls grew memory by {dm} bytes");
            // Forces the session managers to be replaced, which is where a leak would be.
            for _ in 0..20 {
                let m = WasapiCallMonitor::new(&Default::default()).and_then(|mut m| m.poll());
                m.expect("a second monitor");
            }
            let dh = handles() as i64 - h as i64;
            assert!(dh <= 15, "{round}: 20 monitors left {dh} handles open");
            if dialer.take().is_some() {
                poll_until(&mut monitor, "call over", |s| s.app.is_none());
            }
        }
    });
}

#[test]
#[ignore = "needs an audio device"]
fn opening_and_closing_streams_does_not_leak() {
    exclusive(Duration::from_secs(90), || {
        let (far, near) = (endpoint(Direction::Render).id.0, endpoint(Direction::Capture).id.0);
        let cycle = || {
            for (id, dir) in [(&far, Direction::Render), (&near, Direction::Capture)] {
                let mut s = endpoint_loopback::open(id, dir).expect("open");
                s.start(now_ticks()).expect("start");
                s.pump().expect("pump");
            }
        };
        (0..10).for_each(|_| cycle());
        let before = handles();
        (0..40).for_each(|_| cycle());
        let grown = handles() as i64 - before as i64;
        println!("{grown:+} handles after 80 streams");
        assert!(grown <= 10, "80 streams left {grown} handles open");
    });
}
