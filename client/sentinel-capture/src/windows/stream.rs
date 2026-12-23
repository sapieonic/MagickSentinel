//! One open WASAPI capture stream, whichever way it was activated.

use super::{audio_error, now_ticks, Event};
use crate::pacing::{Delivery, StreamBuffer};
use crate::resample::{Converter, SampleFormat};
use crate::source::{CaptureError, Result};
use crate::{FRAME_SAMPLES, SAMPLE_RATE};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetEvent, SetThreadPriority, WaitForMultipleObjects, INFINITE,
    THREAD_PRIORITY_HIGHEST,
};

/// Four seconds, in 100 ns units: 128 KB. The engine holds audio through any stall shorter
/// than this, and on a slow disk with a virus scanner on it, one flush can take over a
/// second. Less than the 5 s our own queue takes, so catching up loses nothing. Process loopback accepts
/// this and holds next to nothing; see [`Drainer`].
const BUFFER_DURATION: i64 = 40_000_000;

/// More packets than the buffer can hold, so that a driver which never reports "empty"
/// cannot trap the reader.
const MAX_PACKETS: usize = 4096;

/// Most streams waited on at once. Two are ever open.
const MAX_WAIT: usize = 8;

pub(crate) fn pcm(channels: u16, rate: u32) -> WAVEFORMATEX {
    let block = channels * 2;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: rate,
        wBitsPerSample: 16,
        nBlockAlign: block,
        nAvgBytesPerSec: rate * block as u32,
        cbSize: 0,
    }
}

/// 16 kHz mono `i16`: what everything downstream works in, and what the engine is asked
/// for first.
pub(crate) fn native_pcm() -> (WAVEFORMATEX, Converter) {
    (pcm(1, SAMPLE_RATE), Converter::new(SampleFormat::I16, 1, SAMPLE_RATE))
}

/// The client and what has been taken from it so far.
struct Engine {
    // Dropped in this order: the services before the client they belong to.
    capture: IAudioCaptureClient,
    client: IAudioClient,
    converter: Converter,
    buffer: StreamBuffer,
    /// How long the client keeps audio, in ticks, if that is less than was asked for.
    holds: Option<u64>,
    emptied_at: u64,
}

// The interfaces live in the multithreaded apartment that `ensure_com` keeps, where any
// thread may call them.
unsafe impl Send for Engine {}

impl Engine {
    /// Move everything the engine has into the queue, without blocking.
    fn pump(&mut self) -> Result<()> {
        let now = now_ticks();
        if self.holds.is_some_and(|holds| now.saturating_sub(self.emptied_at) > holds) {
            self.buffer.missed();
        }
        self.emptied_at = now;
        for _ in 0..MAX_PACKETS {
            let waiting = unsafe { self.capture.GetNextPacketSize() }
                .map_err(|e| audio_error("GetNextPacketSize", &e))?;
            if waiting == 0 {
                self.buffer.drained(now_ticks());
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut stamp = 0u64;
            unsafe {
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut stamp))
            }
            .map_err(|e| audio_error("GetBuffer", &e))?;
            if frames == 0 {
                // `AUDCLNT_S_BUFFER_EMPTY` is a success code. No buffer is held, so there
                // is none to release.
                self.buffer.drained(now_ticks());
                return Ok(());
            }
            let set = |flag: i32| flags & flag as u32 != 0;
            let samples = if set(AUDCLNT_BUFFERFLAGS_SILENT.0) || data.is_null() {
                self.converter.silence(frames as usize)
            } else {
                let len = frames as usize * self.converter.frame_bytes();
                self.converter.convert(unsafe { std::slice::from_raw_parts(data, len) })
            };
            let start = (!set(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0)).then_some(stamp);
            let lost = set(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0);
            self.buffer.packet(start, now_ticks(), samples, lost);
            unsafe { self.capture.ReleaseBuffer(frames) }
                .map_err(|e| audio_error("ReleaseBuffer", &e))?;
        }
        Ok(())
    }

    /// Whether a frame can be read, or the stream has failed and reading will say so.
    fn poll_ready(&mut self) -> bool {
        self.pump().is_err() || self.buffer.available() >= FRAME_SAMPLES as u64
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Harmless on a stream that never started.
        let _ = unsafe { self.client.Stop() };
    }
}

fn lock(engine: &Mutex<Engine>) -> MutexGuard<'_, Engine> {
    engine.lock().unwrap_or_else(|e| e.into_inner())
}

/// A thread that empties a stream as fast as it fills, for a client that keeps next to
/// nothing whatever buffer it is asked for. It lives from `start` until the stream is
/// closed, so there is none while no call is on.
struct Drainer {
    stop: Event,
    /// Signalled when there is a frame to read.
    ready: Arc<Event>,
    thread: Option<JoinHandle<()>>,
}

/// An event of the caller's, borrowed by the drain thread. [`Drainer`] joins the thread
/// before anything it uses is dropped.
struct Borrowed(HANDLE);
unsafe impl Send for Borrowed {}

impl Drainer {
    fn start(engine: Arc<Mutex<Engine>>, filled: &Event) -> Result<Self> {
        let (stop, ready) = (Event::new()?, Arc::new(Event::new()?));
        let events = [Borrowed(stop.handle()), Borrowed(filled.handle())];
        let frame = ready.clone();
        let thread = std::thread::Builder::new()
            .name("far-drain".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let events = events.map(|e| e.0);
                // Late here is audio lost, on a PC that may be busy with everything else.
                let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                // The time limit is for a stream that delivers nothing: its silence has to
                // be counted all the same.
                loop {
                    let woke = unsafe { WaitForMultipleObjects(&events, false, 20) };
                    if woke == WAIT_OBJECT_0 || woke == WAIT_FAILED {
                        return;
                    }
                    let mut engine = lock(&engine);
                    let failed = engine.pump().is_err();
                    if failed || engine.buffer.available() >= FRAME_SAMPLES as u64 {
                        let _ = unsafe { SetEvent(frame.handle()) };
                    }
                    if failed {
                        // The reader gets the same error when it looks.
                        return;
                    }
                }
            })
            .map_err(|e| CaptureError::Platform(format!("drain thread: {e}")))?;
        Ok(Drainer { stop, ready, thread: Some(thread) })
    }
}

impl Drop for Drainer {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.handle()) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct CaptureStream {
    // Dropped in this order: what uses the engine, the engine, and the event only once
    // nothing can signal it.
    drainer: Option<Drainer>,
    engine: Arc<Mutex<Engine>>,
    filled: Event,
    delivery: Delivery,
}

impl CaptureStream {
    /// Initialise an activated client. A client whose `Initialize` failed must be
    /// discarded, so on error the caller activates another before trying again.
    ///
    /// # Safety
    /// `format` must point to a complete wave format, extension included.
    pub(crate) unsafe fn initialise(
        client: IAudioClient,
        flags: u32,
        format: *const WAVEFORMATEX,
        converter: Converter,
        delivery: Delivery,
    ) -> windows::core::Result<std::result::Result<Self, CaptureError>> {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            BUFFER_DURATION,
            0,
            format,
            None,
        )?;
        let finish = move || -> Result<Self> {
            let filled = Event::new()?;
            client
                .SetEventHandle(filled.handle())
                .map_err(|e| audio_error("SetEventHandle", &e))?;
            let capture: IAudioCaptureClient =
                client.GetService().map_err(|e| audio_error("GetService", &e))?;
            let now = now_ticks();
            let engine = Arc::new(Mutex::new(Engine {
                capture,
                client,
                converter,
                buffer: StreamBuffer::new(delivery, now),
                holds: None,
                emptied_at: now,
            }));
            Ok(CaptureStream { drainer: None, engine, filled, delivery })
        };
        Ok(finish())
    }

    /// Say that the client keeps only `holds` ticks of audio, not [`BUFFER_DURATION`]. The
    /// stream then gets a thread that empties it.
    pub(crate) fn that_holds(self, holds: u64) -> Self {
        lock(&self.engine).holds = Some(holds);
        self
    }

    /// Start delivering. Sample zero is at `anchor`, in [`now_ticks`].
    pub fn start(&mut self, anchor: u64) -> Result<()> {
        let drains = {
            let mut engine = lock(&self.engine);
            engine.buffer = StreamBuffer::new(self.delivery, anchor);
            engine.emptied_at = now_ticks();
            unsafe { engine.client.Start() }
                .map_err(|e| audio_error("IAudioClient::Start", &e))?;
            engine.holds.is_some()
        };
        if drains && self.drainer.is_none() {
            self.drainer = Some(Drainer::start(self.engine.clone(), &self.filled)?);
        }
        Ok(())
    }

    /// How many samples per channel Windows agreed to hold, in the stream's own format.
    /// What process loopback says here means nothing.
    pub fn buffer_frames(&self) -> Result<u32> {
        unsafe { lock(&self.engine).client.GetBufferSize() }
            .map_err(|e| audio_error("GetBufferSize", &e))
    }

    /// Move everything the engine has into the queue, without blocking.
    pub fn pump(&mut self) -> Result<()> {
        lock(&self.engine).pump()
    }

    /// Fill `buf` with whole 20 ms frames, returning how many samples were written.
    pub fn read(&mut self, buf: &mut [i16]) -> Result<usize> {
        let mut engine = lock(&self.engine);
        let mut failure = None;
        if engine.buffer.available() < buf.len() as u64 {
            failure = engine.pump().err();
        }
        // What was captured before a device went away is still part of the call. The
        // error comes back on the next read.
        match (engine.buffer.read(buf), failure) {
            (0, Some(e)) => Err(e),
            (n, _) => Ok(n),
        }
    }

    pub fn take_discontinuity(&mut self) -> bool {
        lock(&self.engine).buffer.take_discontinuity()
    }

    fn poll_ready(&mut self) -> bool {
        lock(&self.engine).poll_ready()
    }

    /// Signalled when it is worth looking again.
    fn event(&self) -> HANDLE {
        self.drainer.as_ref().map_or(self.filled.handle(), |d| d.ready.handle())
    }
}

/// Sleep until one of `streams` has a frame to read, or `timeout` passes.
///
/// The engine signals every 10 ms and a frame is 20, so it goes back to sleep on the odd
/// signals instead of waking the pipeline for half a frame.
pub fn wait_ready<'a>(
    mut streams: impl Iterator<Item = &'a mut CaptureStream>,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let mut waiting: [Option<&mut CaptureStream>; MAX_WAIT] =
        std::array::from_fn(|_| streams.next());
    let mut events = [HANDLE::default(); MAX_WAIT];
    let mut count = 0;
    for s in waiting.iter().flatten() {
        events[count] = s.event();
        count += 1;
    }
    if count == 0 {
        std::thread::sleep(timeout);
        return;
    }
    let events = &events[..count];
    loop {
        // Every stream is pumped, not just up to the first that is ready.
        let ready = waiting.iter_mut().flatten().fold(false, |any, s| s.poll_ready() | any);
        if ready {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        // Rounded up, or the last fraction of a millisecond is spent spinning.
        let ms = (left.as_micros().div_ceil(1000)).min(INFINITE as u128 - 1) as u32;
        let woke = unsafe { WaitForMultipleObjects(events, false, ms) };
        if woke == WAIT_TIMEOUT {
            return;
        }
        if woke == WAIT_FAILED {
            std::thread::sleep(left);
            return;
        }
    }
}
