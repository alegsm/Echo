//! Enumerated WASAPI devices are pinned. A CPAL default device is a moving
//! target and is only used to read the current output ID.
use super::Permit;
use ::windows::core::{Result, PCWSTR};
use ::windows::Win32::Foundation::PROPERTYKEY;
use ::windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, DEVICE_STATE,
};
use ::windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceDirection, DeviceId, DeviceType, Host, InterfaceType};

fn verified(device: &Device, direction: DeviceDirection) -> Option<()> {
    let info = device.description().ok()?;
    if info.direction() != direction
        || !matches!(
            info.interface_type(),
            InterfaceType::BuiltIn | InterfaceType::Usb | InterfaceType::Bluetooth
        )
    {
        return None;
    }
    match (direction, info.device_type()) {
        (DeviceDirection::Input, DeviceType::Microphone | DeviceType::Headset)
        | (DeviceDirection::Output, DeviceType::Headphones | DeviceType::Headset) => Some(()),
        _ => None,
    }
}

pub(super) fn pinned(host: &Host, input: Option<&DeviceId>, output: &DeviceId) -> Option<Device> {
    if output.host() != cpal::HostId::Wasapi
        || input.is_some_and(|id| id.id().is_empty() || id == output)
    {
        return None;
    }
    let mut matched_input = false;
    let mut matched_output = None;
    for (i, device) in host.devices().ok()?.enumerate() {
        if i >= 512 {
            return None;
        }
        let id = device.id().ok()?;
        if Some(&id) == input {
            if matched_input {
                return None;
            }
            verified(&device, DeviceDirection::Input)?;
            matched_input = true;
        }
        if &id == output {
            if input.is_some() {
                verified(&device, DeviceDirection::Output)?;
            }
            if matched_output.replace(device).is_some() {
                return None;
            }
        }
    }
    if input.is_some() && !matched_input {
        return None;
    }
    matched_output
}

#[::windows::core::implement(IMMNotificationClient)]
struct Notifications {
    permit: Permit,
}

#[cfg(test)]
pub(super) fn notify_default_change(permit: Permit) {
    use ::windows::Win32::Media::Audio::{eConsole, eRender};
    let client: IMMNotificationClient = Notifications { permit }.into();
    // SAFETY: call our own in-process listener. A null ID denotes no default endpoint.
    unsafe {
        client
            .OnDefaultDeviceChanged(eRender, eConsole, PCWSTR::null())
            .unwrap();
    }
}

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> Result<()> {
        self.permit.revoke();
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        self.permit.revoke();
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        self.permit.revoke();
        Ok(())
    }
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        self.permit.revoke();
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        self.permit.revoke();
        Ok(())
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: same worker thread as the successful initialization.
        unsafe {
            CoUninitialize();
        }
    }
}

pub(super) struct Watch {
    devices: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    _apartment: Apartment,
}

impl Watch {
    pub(super) fn register(permit: Permit) -> Option<Self> {
        // SAFETY: this worker owns COM registration and unregisters before
        // dropping the two interface pointers and finally the apartment.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
            let apartment = Apartment;
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let client: IMMNotificationClient = Notifications { permit }.into();
            devices.RegisterEndpointNotificationCallback(&client).ok()?;
            Some(Self {
                devices,
                client,
                _apartment: apartment,
            })
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: same live pair used for registration on this worker.
        unsafe {
            let _ = self
                .devices
                .UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}
