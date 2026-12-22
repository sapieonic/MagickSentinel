//! One open WASAPI capture stream, whichever way it was activated.

use super::{audio_error, now_ticks, Event};
use crate::pacing::{Delivery, StreamBuffer};
use crate::resample::{Converter, SampleFormat};
use crate::source::Result;
use crate::{FRAME_SAMPLES, SAMPLE_RATE};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, WAIT_FAILED, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};

/// Four seconds, in 100 ns units: 128 KB. The engine holds audio through any stall shorter
/// than this, and on a slow disk with a virus scanner on it, one flush can take over a
/// second. Less than the 5 s our own queue takes, so catching up loses nothing.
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

pub struct CaptureStream {
    // Dropped in this order: the services before the client they belong to, and the event
    // only once nothing can signal it.
    capture: IAudioCaptureClient,
    client: IAudioClient,
    event: Event,
    converter: Converter,
    buffer: StreamBuffer,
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
    ) -> windows::core::Result<std::result::Result<Self, crate::CaptureError>> {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            BUFFER_DURATION,
            0,
            format,
            None,
        )?;
        let finish = move || -> Result<Self> {
            let event = Event::new()?;
            client
                .SetEventHandle(event.handle())
                .map_err(|e| audio_error("SetEventHandle", &e))?;
            let capture: IAudioCaptureClient =
                client.GetService().map_err(|e| audio_error("GetService", &e))?;
            let buffer = StreamBuffer::new(delivery, now_ticks());
            Ok(CaptureStream { capture, client, event, converter, buffer, delivery })
        };
        Ok(finish())
    }

    /// Start delivering. Sample zero is at `anchor`, in [`now_ticks`].
    pub fn start(&mut self, anchor: u64) -> Result<()> {
        self.buffer = StreamBuffer::new(self.delivery, anchor);
        unsafe { self.client.Start() }.map_err(|e| audio_error("IAudioClient::Start", &e))
    }

    /// How many samples per channel Windows agreed to hold, in the stream's own format.
    /// Process loopback does not say.
    pub fn buffer_frames(&self) -> Result<u32> {
        unsafe { self.client.GetBufferSize() }.map_err(|e| audio_error("GetBufferSize", &e))
    }

    /// Move everything the engine has into the queue, without blocking.
    pub fn pump(&mut self) -> Result<()> {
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

    /// Fill `buf` with whole 20 ms frames, returning how many samples were written.
    pub fn read(&mut self, buf: &mut [i16]) -> Result<usize> {
        let mut failure = None;
        if self.buffer.available() < buf.len() as u64 {
            failure = self.pump().err();
        }
        // What was captured before a device went away is still part of the call. The
        // error comes back on the next read.
        match (self.buffer.read(buf), failure) {
            (0, Some(e)) => Err(e),
            (n, _) => Ok(n),
        }
    }

    pub fn take_discontinuity(&mut self) -> bool {
        self.buffer.take_discontinuity()
    }

    /// Whether a frame can be read, or the stream has failed and reading will say so.
    fn poll_ready(&mut self) -> bool {
        self.pump().is_err() || self.buffer.available() >= FRAME_SAMPLES as u64
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        // Harmless on a stream that never started.
        let _ = unsafe { self.client.Stop() };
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
        events[count] = s.event.handle();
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
