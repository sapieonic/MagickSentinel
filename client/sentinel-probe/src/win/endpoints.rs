//! Finding endpoints, and choosing the machine's defaults on a CI runner.

use anyhow::{anyhow, Context, Result};
use sentinel_capture::device::{AudioDevice, Direction};
use sentinel_capture::windows::endpoint_loopback::enumerate_endpoints;
use windows::core::{interface, IUnknown, IUnknown_Vtbl, GUID, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, ERole, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("MMDeviceEnumerator")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn open_device(id: &str) -> Result<IMMDevice> {
    let w = wide(id);
    unsafe { enumerator()?.GetDevice(PCWSTR(w.as_ptr())) }.with_context(|| format!("GetDevice {id}"))
}

/// Endpoint id of the machine's default device.
pub fn default_id(direction: Direction, communications: bool) -> Result<String> {
    let flow = if direction == Direction::Render { eRender } else { eCapture };
    let role = if communications { eCommunications } else { eConsole };
    let dev = unsafe { enumerator()?.GetDefaultAudioEndpoint(flow, role) }
        .with_context(|| format!("no default {direction:?} endpoint"))?;
    device_id(&dev)
}

pub fn device_id(dev: &IMMDevice) -> Result<String> {
    unsafe {
        let p = dev.GetId()?;
        let s = p.to_string();
        CoTaskMemFree(Some(p.0 as *const _));
        Ok(s?)
    }
}

/// An active endpoint whose name contains `name`, or the default one for `None`.
pub fn find(direction: Direction, name: Option<&str>) -> Result<AudioDevice> {
    let all = enumerate_endpoints()?;
    let active = |d: &&AudioDevice| d.direction == direction && d.active;
    let found = match name {
        Some(n) => {
            let n = n.to_lowercase();
            all.iter().filter(active).find(|d| d.friendly_name.to_lowercase().contains(&n))
        }
        None => {
            let id = default_id(direction, false)?;
            all.iter().find(|d| d.id.0 == id)
        }
    };
    found.cloned().ok_or_else(|| {
        let names: Vec<_> = all.iter().filter(active).map(|d| d.friendly_name.as_str()).collect();
        anyhow!("no active {direction:?} endpoint matching {name:?}; there is {names:?}")
    })
}

/// `IPolicyConfig`, undocumented but unchanged since Windows 7. It is what the Sound
/// control panel uses. Only `SetDefaultEndpoint` is ever called; the rest hold its place
/// in the vtable.
#[allow(non_snake_case)]
mod policy {
    use super::*;

    #[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: IUnknown {
        unsafe fn GetMixFormat(&self) -> HRESULT;
        unsafe fn GetDeviceFormat(&self) -> HRESULT;
        unsafe fn ResetDeviceFormat(&self) -> HRESULT;
        unsafe fn SetDeviceFormat(&self) -> HRESULT;
        unsafe fn GetProcessingPeriod(&self) -> HRESULT;
        unsafe fn SetProcessingPeriod(&self) -> HRESULT;
        unsafe fn GetShareMode(&self) -> HRESULT;
        unsafe fn SetShareMode(&self) -> HRESULT;
        unsafe fn GetPropertyValue(&self) -> HRESULT;
        unsafe fn SetPropertyValue(&self) -> HRESULT;
        pub unsafe fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
        unsafe fn SetEndpointVisibility(&self) -> HRESULT;
    }
}
const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Make an endpoint the default for every role.
pub fn set_default(id: &str) -> Result<()> {
    let w = wide(id);
    unsafe {
        let config: policy::IPolicyConfig =
            CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_ALL).context("IPolicyConfig")?;
        for role in [eConsole, eMultimedia, eCommunications] {
            config.SetDefaultEndpoint(PCWSTR(w.as_ptr()), role).ok().context("SetDefaultEndpoint")?;
        }
    }
    Ok(())
}

/// An endpoint's volume slider.
pub struct Volume(IAudioEndpointVolume);

impl Volume {
    pub fn of(id: &str) -> Result<Volume> {
        unsafe { open_device(id)?.Activate(CLSCTX_ALL, None) }
            .map(Volume)
            .context("IAudioEndpointVolume")
    }

    /// Slider position from 0 to 1, muted, and whether the device itself applies them.
    pub fn get(&self) -> Result<(f32, bool, bool)> {
        unsafe {
            Ok((
                self.0.GetMasterVolumeLevelScalar()?,
                self.0.GetMute()?.as_bool(),
                self.0.QueryHardwareSupport()? != 0,
            ))
        }
    }

    pub fn set(&self, level: f32, muted: bool) -> Result<()> {
        unsafe {
            self.0.SetMasterVolumeLevelScalar(level, std::ptr::null())?;
            self.0.SetMute(muted, std::ptr::null())?;
        }
        Ok(())
    }
}
