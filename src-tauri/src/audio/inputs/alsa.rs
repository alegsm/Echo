//! ALSA card names and indices are both allocated at probe time. Use them
//! only to join CPAL hints to the kernel inventory for this one scan.
use std::collections::BTreeMap;

use super::{key, unavailable, CaptureError, CaptureErrorCode, Endpoint, MAX_ENDPOINTS};

#[cfg(unix)]
mod kernel;
#[cfg(test)]
mod tests;

type Address = (u32, u32); // card index, PCM device
type Inventory = BTreeMap<Address, Port>;

#[derive(Clone, PartialEq, Eq)]
struct Port {
    name: String,
    id: Option<String>,
    // A new kernel PCM at the same address invalidates an open in progress.
    capture_inode: Option<u64>,
}

pub(crate) struct Bound<D> {
    device: D,
    address: Address,
    port: Port,
}

fn usb_identity(vendor: &str, product: &str, serial: &str) -> Option<String> {
    if [vendor, product]
        .iter()
        .any(|s| s.len() != 4 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || serial.trim() != serial
        || serial.bytes().all(|b| b == b'0')
        || serial.chars().any(super::invisible)
    {
        return None;
    }
    Some(format!("usb:{vendor}:{product}:{serial}"))
}

fn pcm_key(identity: Option<&str>, pcm: u32) -> Option<String> {
    key("alsa", &format!("pcm:{pcm}:{}", identity?))
}

// CPAL may silently skip physical devices when opening a control fails.
// Check every kernel capture against a numeric route and never open by name.
fn map_devices<D>(
    ports: Inventory,
    devices: impl IntoIterator<Item = Result<(String, Option<String>, D), CaptureError>>,
) -> Result<Vec<Endpoint<Bound<D>>>, CaptureError> {
    let mut routes = BTreeMap::new();
    for (index, device) in devices.into_iter().enumerate() {
        if index >= MAX_ENDPOINTS {
            return Err(unavailable());
        }
        let (raw, label, device) = device?;
        let Some((card, pcm)) = raw
            .strip_prefix("hw:CARD=")
            .and_then(|s| s.split_once(",DEV="))
        else {
            continue;
        };
        let pcm = pcm.parse::<u32>().map_err(|_| unavailable())?;
        let Ok(card_index) = card.parse::<u32>() else {
            // Named aliases add no device. A stale hint means the snapshot
            // may span a hotplug, so it cannot prove absence.
            if !ports.iter().any(|(&(_, n), p)| n == pcm && p.name == card) {
                return Err(unavailable());
            }
            continue;
        };
        let address = (card_index, pcm);
        if !ports.contains_key(&address) || routes.insert(address, (label, device)).is_some() {
            return Err(unavailable());
        }
    }
    let mut endpoints = Vec::new();
    for (address, port) in ports {
        let Some((mut label, device)) = routes.remove(&address) else {
            if port.capture_inode.is_some() || port.id.is_some() {
                return Err(unavailable());
            }
            continue;
        };
        if port.capture_inode.is_none() || port.name.to_ascii_lowercase().contains("loopback") {
            label = None;
            if port.id.is_none() {
                continue;
            }
        }
        endpoints.push(Endpoint {
            label,
            stable: port.id.is_some(),
            id: port.id.clone(),
            device: Bound {
                device,
                address,
                port,
            },
        });
    }
    Ok(endpoints)
}

impl<D> Bound<D> {
    fn checked_open<S>(
        self,
        mut scan: impl FnMut() -> Result<Inventory, CaptureError>,
        build: impl FnOnce(D) -> Result<S, CaptureError>,
    ) -> Result<S, CaptureError> {
        let mut check = || {
            let ports = scan()?;
            if ports.get(&self.address) != Some(&self.port) {
                // Only the actor's subsequent complete scan may allow fallback.
                return Err(CaptureError::new(
                    CaptureErrorCode::DeviceUnavailable,
                    "input_changed",
                ));
            }
            if self.port.id.is_none()
                || self.port.capture_inode.is_none()
                || ports.values().filter(|p| p.id == self.port.id).count() != 1
            {
                return Err(unavailable());
            }
            Ok(())
        };
        check()?;
        let stream = build(self.device)?;
        check()?;
        Ok(stream)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn open<S>(
        self,
        build: impl FnOnce(D) -> Result<S, CaptureError>,
    ) -> Result<S, CaptureError> {
        self.checked_open(|| kernel::inventory(std::path::Path::new("/")), build)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn scan() -> Result<Vec<Endpoint<Bound<cpal::Device>>>, CaptureError> {
    use super::{input_label, DeviceTrait, HostTrait};

    let ports = kernel::inventory(std::path::Path::new("/"))?;
    let devices = cpal::default_host().devices().map_err(|_| unavailable())?;
    let mapped = map_devices(
        ports.clone(),
        devices.map(|device| {
            let identity = device.id().map_err(|_| unavailable())?;
            let raw = identity.id();
            let description = device.description().map_err(|_| unavailable())?;
            Ok((raw.to_owned(), input_label(&description, raw), device))
        }),
    )?;
    if kernel::inventory(std::path::Path::new("/"))? != ports {
        return Err(unavailable());
    }
    Ok(mapped)
}
