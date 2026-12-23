//! Tier A capture: process loopback.
//!
//! `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` gives us exactly one application's
//! render audio and nothing else — no Spotify, no notification sounds. It requires
//! Windows 11 or Server 2022; see `crate::tier` for why "build 20348+" is the wrong
//! threshold to test for.
//!
//! Details that are easy to get wrong:
//!
//! * The activation is asynchronous. The completion handler has to be a real, agile COM
//!   object (`#[implement]` makes it one), and it may run after we have stopped waiting,
//!   so it owns everything the activation still refers to.
//! * The client is not a full `IAudioClient`: `GetMixFormat`, `IsFormatSupported` and
//!   `GetDevicePeriod` return `E_NOTIMPL`, and `GetBufferSize` returns garbage. The format
//!   is simply stated, with `AUTOCONVERTPCM`, as Microsoft's ApplicationLoopback sample
//!   does.
//! * It accepts any buffer duration and holds a few tens of milliseconds: on Windows Server
//!   2022 and 2025, a reader that stayed away for 3.5 s lost 3.4 s of audio, unreported.
//! * A process that exits, or plays nothing, produces silence and never an error.

use super::stream::{native_pcm, pcm, CaptureStream};
use super::{audio_error, ensure_com, Event};
use crate::pacing::Delivery;
use crate::resample::{Converter, SampleFormat};
use crate::source::{CaptureError, Result};
use windows::core::{implement, Interface};
use windows::Win32::Foundation::{S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioClient, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Threading::{SetEvent, WaitForSingleObject};

/// How long the audio service gets to activate. It takes milliseconds when it works, and
/// the start of a call is being missed meanwhile.
const ACTIVATION_TIMEOUT_MS: u32 = 2_000;

/// How long audio waits to be fetched, in ticks: 40 ms. About 60 ms was seen.
const HOLDS: u64 = crate::pacing::TICKS_PER_SECOND / 25;

/// `windows_core::PROPVARIANT` wraps a private layout, so a BLOB variant cannot be
/// built through its public API. We lay out the same 24-byte structure by hand and
/// hand the activation call a pointer to it. The size assertion below is what keeps
/// this honest across `windows-rs` upgrades.
#[repr(C)]
struct BlobPropVariant {
    vt: u16,
    reserved: [u16; 3],
    blob: BLOB,
}

const _: () = assert!(
    std::mem::size_of::<BlobPropVariant>() == std::mem::size_of::<windows_core::PROPVARIANT>(),
    "PROPVARIANT layout changed; the hand-rolled BLOB variant is no longer valid"
);

/// `VT_BLOB`, spelled out so this file does not depend on the Variant feature just
/// for one constant.
const VT_BLOB_U16: u16 = 65;

/// Signals the caller. Holds the event and the activation parameters, because on a
/// timeout the operation is still running and still uses both.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    done: std::sync::Arc<Event>,
    _params: Box<AUDIOCLIENT_ACTIVATION_PARAMS>,
}

#[allow(non_snake_case)]
impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _op: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        unsafe { SetEvent(self.done.handle()) }
    }
}

/// Open process loopback on `pid` and everything below it in the process tree.
pub fn open(pid: u32) -> Result<CaptureStream> {
    ensure_com()?;
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // The second format is the everyday one, in case an engine will not go straight to
    // 16 kHz mono; our own converter then does the rest.
    let formats =
        [native_pcm(), (pcm(2, 48_000), Converter::new(SampleFormat::I16, 2, 48_000))];
    let mut failure = None;
    for (format, converter) in formats {
        let client = activate(pid)?;
        let opened = unsafe {
            CaptureStream::initialise(client, flags, &format, converter, Delivery::WhilePlaying)
        };
        match opened {
            Ok(stream) => return stream.map(|s| s.that_holds(HOLDS)),
            Err(e) => failure = Some(audio_error("process loopback Initialize", &e)),
        }
    }
    Err(failure.unwrap_or(CaptureError::DeviceInvalidated))
}

fn activate(pid: u32) -> Result<IAudioClient> {
    let mut params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    });
    let prop = BlobPropVariant {
        vt: VT_BLOB_U16,
        reserved: [0; 3],
        blob: BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: std::ptr::from_mut(params.as_mut()).cast(),
        },
    };
    let done = std::sync::Arc::new(Event::new()?);
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationHandler { done: done.clone(), _params: params }.into();

    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(std::ptr::from_ref(&prop).cast()),
            &handler,
        )
    }
    .map_err(|e| audio_error("ActivateAudioInterfaceAsync", &e))?;

    if unsafe { WaitForSingleObject(done.handle(), ACTIVATION_TIMEOUT_MS) } != WAIT_OBJECT_0 {
        return Err(CaptureError::Platform("process loopback activation timed out".into()));
    }

    let mut hr = S_OK;
    let mut unknown: Option<windows::core::IUnknown> = None;
    unsafe { op.GetActivateResult(&mut hr, &mut unknown) }
        .map_err(|e| audio_error("GetActivateResult", &e))?;
    hr.ok().map_err(|e| audio_error("process loopback activation", &e))?;
    unknown
        .ok_or_else(|| CaptureError::Platform("activation returned no interface".into()))?
        .cast()
        .map_err(|e| audio_error("cast to IAudioClient", &e))
}
