//! A small WASAPI player and recorder that say exactly when each sample was played or
//! heard, on the clock in [`crate::clock`]. The product's capture code reports no times,
//! so these are what it is measured against.

use super::endpoints::open_device;
use crate::clock::mono_ms;
use crate::voice::Voice;
use anyhow::{Context, Result};
use sentinel_capture::device::AudioDevice;
use sentinel_capture::device::Direction;
use std::sync::OnceLock;
use std::time::Duration;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioClock, IAudioRenderClient, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::CLSCTX_ALL;

fn mono_format(rate: u32) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: rate,
        wBitsPerSample: 16,
        nBlockAlign: 2,
        nAvgBytesPerSec: rate * 2,
        cbSize: 0,
    }
}

fn open_client(device: &AudioDevice, rate: u32, flags: u32) -> Result<IAudioClient> {
    let client: IAudioClient = unsafe { open_device(&device.id.0)?.Activate(CLSCTX_ALL, None) }
        .with_context(|| format!("Activate {}", device.friendly_name))?;
    let format = mono_format(rate);
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            1_000_000,
            0,
            &format,
            None,
        )
    }
    .with_context(|| format!("Initialize {}", device.friendly_name))?;
    Ok(client)
}

pub const PLAY_RATE: u32 = 48_000;

/// A playing stream fed by a function from sample number to sample.
pub struct Player {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    size: u32,
    written: u64,
}

impl Player {
    pub fn open(device: &AudioDevice) -> Result<Player> {
        let client = open_client(device, PLAY_RATE, 0)?;
        unsafe {
            let size = client.GetBufferSize()?;
            let render = client.GetService().context("IAudioRenderClient")?;
            let clock = client.GetService().context("IAudioClock")?;
            Ok(Player { client, render, clock, size, written: 0 })
        }
    }

    /// Top the buffer up. Call at least every 40 ms.
    pub fn fill(&mut self, mut sample: impl FnMut(u64) -> i16) -> Result<()> {
        unsafe {
            let room = self.size - self.client.GetCurrentPadding()?;
            if room > 0 {
                let p = self.render.GetBuffer(room)? as *mut i16;
                for i in 0..room as usize {
                    p.add(i).write(sample(self.written + i as u64));
                }
                self.render.ReleaseBuffer(room, 0)?;
            }
            self.written += room as u64;
            Ok(())
        }
    }

    pub fn start(&self) -> Result<()> {
        unsafe { self.client.Start() }.context("Start")
    }

    /// When sample number zero left for the device. `None` until it has.
    pub fn zero_at_ms(&self) -> Option<f64> {
        let (mut pos, mut qpc) = (0u64, 0u64);
        unsafe {
            let freq = self.clock.GetFrequency().ok()?;
            self.clock.GetPosition(&mut pos, Some(&mut qpc)).ok()?;
            (pos > 0).then(|| qpc as f64 / 10_000.0 - pos as f64 * 1000.0 / freq as f64)
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// A recording stream that keeps the time of what it hears.
pub struct Recorder {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Audio from the first packet on. Gaps the engine left are filled with silence.
    pub samples: Vec<i16>,
    /// Shared-clock time of `samples[0]`.
    pub first_at_ms: Option<f64>,
    keep: bool,
}

pub const RECORD_RATE: u32 = 16_000;

impl Recorder {
    /// A microphone stream for a capture endpoint, loopback for a render one.
    pub fn open(device: &AudioDevice, keep: bool) -> Result<Recorder> {
        let flags =
            if device.direction == Direction::Render { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
        let client = open_client(device, RECORD_RATE, flags)?;
        unsafe {
            let capture = client.GetService().context("IAudioCaptureClient")?;
            client.Start().context("Start")?;
            Ok(Recorder { client, capture, samples: Vec::new(), first_at_ms: None, keep })
        }
    }

    /// Take whatever has arrived. Call at least every 50 ms.
    pub fn pump(&mut self) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                if self.keep {
                    let at = qpc as f64 / 10_000.0;
                    let first = *self.first_at_ms.get_or_insert(at);
                    let expected = ((at - first) * RECORD_RATE as f64 / 1000.0) as usize;
                    // Loopback says nothing while nothing plays.
                    if expected > self.samples.len() + RECORD_RATE as usize / 20 {
                        self.samples.resize(expected, 0);
                    }
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        self.samples.resize(self.samples.len() + frames as usize, 0);
                    } else {
                        self.samples.extend_from_slice(std::slice::from_raw_parts(
                            data as *const i16,
                            frames as usize,
                        ));
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Play `voice` during each of `spans`, silence otherwise, from now until `to_ms` into a
/// script that starts at shared-clock time `start_at`. Returns when the script's zero was
/// really played, for lining recordings up with it.
pub fn play_spans(
    device: &AudioDevice,
    voice: &Voice,
    spans: &[(u64, u64)],
    to_ms: u64,
    start_at: f64,
) -> Result<f64> {
    let when = OnceLock::from(start_at);
    let on = |ms: f64| spans.iter().any(|&(s, e)| ms >= s as f64 && ms < e as f64);
    let level = |ms: f64| if on(ms) { 1.0 } else { 0.0 };
    let zero = play(device, voice, level, &when, || mono_ms() - start_at >= to_ms as f64)?;
    zero.context("the device played nothing")
}

/// Play `voice`, as loud as `level` says for each millisecond of the script, for a start
/// that may not be known yet: silence until `start_at` is
/// set. `None` if that never happened.
pub fn play(
    device: &AudioDevice,
    voice: &Voice,
    level: impl Fn(f64) -> f64,
    start_at: &OnceLock<f64>,
    done: impl Fn() -> bool,
) -> Result<Option<f64>> {
    let mut player = Player::open(device)?;
    // Sample zero plays about now. Good to a few tens of milliseconds, and the return
    // value corrects for the rest.
    let opened = mono_ms();
    let script_ms = |start: f64, n: u64| opened - start + n as f64 * 1000.0 / PLAY_RATE as f64;
    let mut feed = |n: u64| {
        let Some(&start) = start_at.get() else { return 0 };
        let ms = script_ms(start, n);
        crate::voice::to_i16(voice.sample(ms) * level(ms))
    };
    player.fill(&mut feed)?;
    player.start()?;
    let mut zero_at = None;
    while !done() {
        std::thread::sleep(Duration::from_millis(15));
        player.fill(&mut feed)?;
        // The position is only meaningful once the device has run for a while.
        if mono_ms() - opened > 300.0 {
            zero_at = zero_at.or_else(|| player.zero_at_ms());
        }
    }
    Ok(zero_at.zip(start_at.get()).map(|(at, &start)| at - script_ms(start, 0)))
}
