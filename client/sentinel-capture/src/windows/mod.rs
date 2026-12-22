//! WASAPI: audio streams, device notifications and the call monitor.
//!
//! Everything under this module is `cfg(windows)`. It is deliberately thin: which
//! application is on a call ([`crate::callwatch`]), how packets become a continuous
//! stream ([`crate::pacing`]) and format conversion ([`crate::resample`]) are all
//! platform-neutral and tested elsewhere.

pub mod call_monitor;
pub mod endpoint_loopback;
pub mod notification;
pub mod os;
pub mod process_loopback;
pub mod stream;

use crate::pacing::TICKS_PER_SECOND;
use crate::source::{CaptureError, Result};
use std::sync::OnceLock;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE};
use windows::Win32::Media::Audio::{
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
};
use windows::Win32::System::Com::{CoCreateInstance, CoIncrementMTAUsage, CLSCTX_ALL};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::CreateEventW;

/// Make COM usable on every thread, for the life of the process.
///
/// Rather than `CoInitializeEx` per thread, which claims the thread's apartment: the
/// widget needs a single-threaded one, and whichever of the two initialised a shared
/// thread second would fail. This keeps the multithreaded apartment alive for threads
/// that choose none, and leaves the choice open. It also needs no matching release, so
/// there is no order in which interfaces can outlive COM.
pub fn ensure_com() -> Result<()> {
    static MTA: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    MTA.get_or_init(|| match unsafe { CoIncrementMTAUsage() } {
        Ok(_cookie) => Ok(()),
        Err(e) => Err(format!("CoIncrementMTAUsage: {e}")),
    })
    .clone()
    .map_err(CaptureError::Platform)
}

pub(crate) fn device_enumerator() -> Result<IMMDeviceEnumerator> {
    ensure_com()?;
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| audio_error("device enumerator", &e))
}

/// The device or the audio service went away; reopening is what fixes it.
fn is_invalidated(e: &windows::core::Error) -> bool {
    [
        AUDCLNT_E_DEVICE_INVALIDATED,
        AUDCLNT_E_SERVICE_NOT_RUNNING,
        AUDCLNT_E_RESOURCES_INVALIDATED,
    ]
    .contains(&e.code())
}

/// Map a WASAPI failure, spelling out the two an administrator can do something about.
pub(crate) fn audio_error(what: &str, e: &windows::core::Error) -> CaptureError {
    if is_invalidated(e) {
        return CaptureError::DeviceInvalidated;
    }
    let code = e.code();
    CaptureError::Platform(if code == AUDCLNT_E_DEVICE_IN_USE {
        format!("{what}: another application holds the device in exclusive mode ({code})")
    } else if code == E_ACCESSDENIED {
        format!("{what}: access denied; check that Windows privacy settings let desktop apps use the microphone ({code})")
    } else {
        format!("{what}: {e}")
    })
}

/// The performance counter in 100 ns ticks, the clock WASAPI stamps packets with.
pub fn now_ticks() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    // Neither call can fail on any supported Windows.
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut f = 0i64;
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1) as u64
    });
    let mut counter = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut counter) };
    (counter as u128 * TICKS_PER_SECOND as u128 / frequency as u128) as u64
}

/// An owned event object.
pub(crate) struct Event(HANDLE);

// An event handle may be used from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub(crate) fn new() -> Result<Self> {
        unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map(Event)
            .map_err(|e| CaptureError::Platform(format!("CreateEvent: {e}")))
    }

    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
