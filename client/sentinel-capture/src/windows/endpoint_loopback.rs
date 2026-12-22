//! Audio endpoints: listing them, and capturing from one by id.
//!
//! The near channel is always a microphone endpoint. The far channel is endpoint
//! loopback on tier B, which captures everything rendered to the device; what limits it
//! to the call is that the caller names the endpoint, and that audio from outside the
//! call is marked `foreign` (see [`crate::foreign`]) and never transcribed. Nothing here
//! resolves a default device.

use super::stream::{native_pcm, CaptureStream};
use super::{audio_error, device_enumerator};
use crate::device::{AudioDevice, DeviceId, Direction};
use crate::pacing::Delivery;
use crate::resample::{Converter, SampleFormat};
use crate::source::{CaptureError, Result};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_ContainerId, PKEY_Device_FriendlyName};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
use windows::Win32::Media::Audio::{
    eCapture, eRender, IAudioClient, IMMDevice, AUDCLNT_E_INVALID_STREAM_FLAG,
    AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, PROPERTYKEY};

/// `WAVE_FORMAT_EXTENSIBLE` and `WAVE_FORMAT_IEEE_FLOAT` from mmreg.h, which
/// `windows-rs` does not surface in the Audio module.
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// Enumerate every render and capture endpoint the machine knows about, in whatever
/// state, so the widget can say "headset not detected" rather than showing an empty
/// list. An endpoint that cannot be read is left out; it must not hide the others.
pub fn enumerate_endpoints() -> Result<Vec<AudioDevice>> {
    let enumerator = device_enumerator()?;
    let states = DEVICE_STATE(
        DEVICE_STATE_ACTIVE.0
            | DEVICE_STATE_DISABLED.0
            | DEVICE_STATE_NOTPRESENT.0
            | DEVICE_STATE_UNPLUGGED.0,
    );
    let mut out = Vec::new();
    for (flow, direction) in [(eRender, Direction::Render), (eCapture, Direction::Capture)] {
        let collection = unsafe { enumerator.EnumAudioEndpoints(flow, states) }
            .map_err(|e| audio_error("EnumAudioEndpoints", &e))?;
        let count =
            unsafe { collection.GetCount() }.map_err(|e| audio_error("endpoint count", &e))?;
        for i in 0..count {
            match unsafe { collection.Item(i) }.and_then(|d| describe(&d, direction)) {
                Ok(device) => out.push(device),
                Err(e) => tracing::warn!(error = %e, "skipping an unreadable audio endpoint"),
            }
        }
    }
    Ok(out)
}

/// An endpoint's id string.
pub(super) fn endpoint_id(device: &IMMDevice) -> windows::core::Result<DeviceId> {
    let id = unsafe { device.GetId() }?;
    let text = unsafe { id.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(id.0 as *const _)) };
    Ok(DeviceId(text))
}

fn describe(device: &IMMDevice, direction: Direction) -> windows::core::Result<AudioDevice> {
    let id = endpoint_id(device)?;
    let state = unsafe { device.GetState() }?;
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }?;
    let friendly_name =
        property(&store, &PKEY_Device_FriendlyName).unwrap_or_else(|| id.0.clone());
    Ok(AudioDevice {
        id,
        // What survives a replug; the endpoint ID does not, and agents unplug USB headsets
        // constantly.
        container_id: property(&store, &PKEY_Device_ContainerId),
        friendly_name,
        direction,
        // Deliberately never set: "is default" must not influence selection on tier B.
        is_default: false,
        active: state == DEVICE_STATE_ACTIVE,
    })
}

/// A string or GUID property. Read from the variant directly: its string conversion
/// loads the shell's property system for what is a pointer already in hand, and is not
/// documented for GUIDs.
fn property(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    /// The head of a `PROPVARIANT` whose value is a pointer.
    #[repr(C)]
    struct PointerVariant {
        vt: u16,
        reserved: [u16; 3],
        value: *const std::ffi::c_void,
    }
    const VT_LPWSTR: u16 = 31;
    const VT_CLSID: u16 = 72;

    let value = unsafe { store.GetValue(key) }.ok()?;
    // `value` owns what this points to and outlives it.
    let raw = unsafe { &*std::ptr::from_ref(&value).cast::<PointerVariant>() };
    if raw.vt == VT_LPWSTR && !raw.value.is_null() {
        unsafe { PCWSTR(raw.value.cast()).to_string() }.ok().filter(|s| !s.is_empty())
    } else if raw.vt == VT_CLSID && !raw.value.is_null() {
        Some(format!("{{{:?}}}", unsafe { raw.value.cast::<GUID>().read_unaligned() }))
    } else {
        None
    }
}

/// Open the endpoint with this id: loopback on a render endpoint, ordinary capture on a
/// microphone.
pub fn open(endpoint_id: &str, direction: Direction) -> Result<CaptureStream> {
    let enumerator = device_enumerator()?;
    let wide: Vec<u16> = endpoint_id.encode_utf16().chain(std::iter::once(0)).collect();
    let device = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
        .map_err(|_| CaptureError::DeviceNotFound(endpoint_id.to_string()))?;
    let activate = || -> Result<IAudioClient> {
        unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| audio_error("Activate(IAudioClient)", &e))
    };
    let (delivery, flags) = match direction {
        Direction::Render => (Delivery::WhilePlaying, AUDCLNT_STREAMFLAGS_LOOPBACK),
        Direction::Capture => (Delivery::Continuous, 0),
    };

    // Have the engine convert: its converter is better than ours, runs in its process,
    // and leaves a sixth of the data to copy.
    let (format, converter) = native_pcm();
    let convert = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let opened = unsafe {
        CaptureStream::initialise(activate()?, flags | convert, &format, converter, delivery)
    };
    let refused = match opened {
        Ok(stream) => return stream,
        Err(e) => e,
    };
    let about_format =
        [AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_E_INVALID_STREAM_FLAG, E_INVALIDARG, E_NOTIMPL];
    if !about_format.contains(&refused.code()) {
        return Err(audio_error("IAudioClient::Initialize", &refused));
    }

    tracing::info!(error = %refused, "audio engine will not convert; using the mix format");
    let client = activate()?;
    let mix = MixFormat::of(&client)?;
    let converter = unsafe { converter_for(mix.0) }?;
    unsafe { CaptureStream::initialise(client, flags, mix.0, converter, delivery) }
        .map_err(|e| audio_error("IAudioClient::Initialize", &e))?
}

/// The device's mix format, freed on every path.
struct MixFormat(*mut WAVEFORMATEX);

impl MixFormat {
    fn of(client: &IAudioClient) -> Result<Self> {
        unsafe { client.GetMixFormat() }
            .map(MixFormat)
            .map_err(|e| audio_error("GetMixFormat", &e))
    }
}

impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
    }
}

/// A converter for a mix format, handling the extensible case that every modern driver
/// actually returns.
///
/// # Safety
/// `fmt` must point to a complete wave format.
unsafe fn converter_for(fmt: *const WAVEFORMATEX) -> Result<Converter> {
    let base = fmt.read_unaligned();
    let (tag, bits, channels, rate) =
        (base.wFormatTag, base.wBitsPerSample, base.nChannels, base.nSamplesPerSec);
    let (integer, float) = if tag == WAVE_FORMAT_EXTENSIBLE {
        // The structure is packed, so the GUID must be read unaligned.
        let subformat =
            std::ptr::addr_of!((*(fmt as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned();
        (subformat == SUBTYPE_PCM, subformat == SUBTYPE_IEEE_FLOAT)
    } else {
        (tag as u32 == WAVE_FORMAT_PCM, tag == WAVE_FORMAT_IEEE_FLOAT)
    };
    let format = match bits {
        32 if float => SampleFormat::F32,
        8 if integer => SampleFormat::U8,
        16 if integer => SampleFormat::I16,
        24 if integer => SampleFormat::I24,
        32 if integer => SampleFormat::I32,
        _ => {
            return Err(CaptureError::Platform(format!(
                "unsupported mix format: tag {tag:#06x}, {bits} bits"
            )))
        }
    };
    Ok(Converter::new(format, channels as usize, rate))
}
