//! `IMMNotificationClient` — device hot-plug handling.
//!
//! Agents unplug USB headsets constantly: to take a break, to answer a personal call,
//! to move desks between shifts. Losing an in-progress call to a replug is not
//! acceptable, so the capture loop re-resolves its devices on every state change and
//! reopens the stream rather than waiting for the next call.
//!
//! `OnDefaultDeviceChanged` is passed on but is not a *selection* signal. It matters only
//! because a default change often accompanies the endpoint churn we do care about.

use super::{audio_error, device_enumerator};
use crate::device::{DeviceEvent, DeviceId, Direction};
use crate::source::Result;
use std::sync::mpsc::Sender;
use windows::core::{implement, PCWSTR};
use windows::Win32::Media::Audio::{
    eCapture, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

#[implement(IMMNotificationClient)]
pub struct DeviceNotificationClient {
    tx: Sender<DeviceEvent>,
}

impl DeviceNotificationClient {
    pub fn new(tx: Sender<DeviceEvent>) -> Self {
        DeviceNotificationClient { tx }
    }
}

fn direction_of(flow: EDataFlow) -> Direction {
    if flow == eCapture {
        Direction::Capture
    } else {
        Direction::Render
    }
}

/// Null when the last device of a kind goes away and there is no new default.
fn id_of(id: &PCWSTR) -> DeviceId {
    if id.is_null() {
        return DeviceId(String::new());
    }
    DeviceId(unsafe { id.to_string() }.unwrap_or_default())
}

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for DeviceNotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(DeviceEvent::StateChanged {
            id: id_of(pwstrdeviceid),
            active: dwnewstate == DEVICE_STATE_ACTIVE,
        });
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        // The full device description needs a property-store read, which must not
        // happen on this callback thread: the audio engine holds a lock while it
        // fires notifications and a re-entrant enumeration deadlocks. The capture
        // loop re-enumerates when it sees the event.
        let _ = self.tx.send(DeviceEvent::StateChanged {
            id: id_of(pwstrdeviceid),
            active: true,
        });
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let _ = self.tx.send(DeviceEvent::Removed(id_of(pwstrdeviceid)));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        let _ = self.tx.send(DeviceEvent::DefaultChanged {
            id: id_of(pwstrdefaultdeviceid),
            direction: direction_of(flow),
        });
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// A live registration. Dropping it unregisters, without which the audio service would
/// keep calling a sink that is gone.
pub struct DeviceNotifications {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl DeviceNotifications {
    pub fn register(tx: Sender<DeviceEvent>) -> Result<Self> {
        let enumerator = device_enumerator()?;
        let client: IMMNotificationClient = DeviceNotificationClient::new(tx).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
            .map_err(|e| audio_error("RegisterEndpointNotificationCallback", &e))?;
        Ok(DeviceNotifications { enumerator, client })
    }
}

impl Drop for DeviceNotifications {
    fn drop(&mut self) {
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) };
    }
}
