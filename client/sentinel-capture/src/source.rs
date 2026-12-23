//! The capture abstraction.
//!
//! **This trait exists for testability, not portability.** It is here so tests can
//! inject a WAV-replay source and give the state machine, spool and uplink CI
//! coverage with no sound card. Do not add platform-neutral concepts to it, and do
//! not treat it as the seam for a future macOS or Linux client — there isn't one.

use crate::device::{AudioDevice, DeviceEvent, DeviceId, Direction};
use std::sync::mpsc::Sender;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("audio device {0} not found")]
    DeviceNotFound(String),
    #[error("stream handle {0} is not open")]
    BadHandle(u64),
    #[error("the audio device was invalidated and must be reopened")]
    DeviceInvalidated,
    #[error("capture tier {0:?} is not supported on this OS build")]
    UnsupportedTier(crate::tier::CaptureTier),
    #[error("softphone process not found: {0}")]
    SoftphoneNotFound(String),
    /// Windows' privacy settings, usually.
    #[error("access denied: {0}")]
    AccessDenied(String),
    #[error("audio subsystem error: {0}")]
    Platform(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CaptureError>;

/// An opaque handle to an open stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamHandle(pub u64);

pub trait CaptureSource: Send {
    fn enumerate(&self) -> Result<Vec<AudioDevice>>;
    fn open(&mut self, device: &DeviceId, dir: Direction) -> Result<StreamHandle>;
    /// Fill `buf` with 16 kHz mono `i16` samples, returning how many were written.
    /// Zero means no data is available yet, not end of stream. MUST NOT block: use
    /// [`CaptureSource::wait_ready`] to sleep until there is something to read.
    ///
    /// An open stream delivers audio at the rate time passes. Endpoint loopback hands
    /// over nothing at all while nothing is playing; the source fills that with silence
    /// itself, because a far channel that skips the quiet parts slides against the near
    /// one and puts every later word at the wrong time.
    fn read_frames(&mut self, h: StreamHandle, buf: &mut [i16]) -> Result<usize>;
    fn subscribe_device_changes(&mut self, tx: Sender<DeviceEvent>) -> Result<()>;
    fn close(&mut self, h: StreamHandle) -> Result<()>;

    /// Whether the audio engine reported a gap since the last call, clearing the
    /// flag.
    ///
    /// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` has to reach the encoder or the
    /// `silence_inserted` bit in the frame header can never be set on a real
    /// capture, and the server has no way to tell synthesised silence from a
    /// borrower saying nothing. Reported out-of-band rather than through
    /// `read_frames` because a glitch is a property of the stream between two reads,
    /// not of the samples either read returned.
    ///
    /// The default is `false` so a source with no notion of glitches — the WAV
    /// replay source in most of its configurations — needs no implementation.
    fn take_discontinuity(&mut self, _h: StreamHandle) -> Result<bool> {
        Ok(false)
    }

    /// Sleep until an open stream has data, or `timeout` passes.
    fn wait_ready(&mut self, timeout: std::time::Duration) {
        std::thread::sleep(timeout);
    }

    /// Name the application about to be captured, before `open`. Tier A captures that
    /// application's process tree and nothing else; tier B ignores it.
    fn set_call_app(&mut self, _app: Option<&crate::call::CallApp>) {}

    /// The tier the open far stream is really using, when the source knows. Tier A
    /// falls back to tier B if process loopback cannot be activated.
    fn effective_tier(&self) -> Option<crate::tier::CaptureTier> {
        None
    }
}
