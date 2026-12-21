//! Snapshot input endpoints without opening a stream. Only opaque keys cross IPC.
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{DeviceDescription, DeviceType, InterfaceType};
use sha2::{Digest, Sha256};

use super::{CaptureError, CaptureErrorCode};

const MAX_ENDPOINTS: usize = 512;
const MAX_INPUTS: usize = 128;
const MAX_LABEL: usize = 80;

#[derive(serde::Serialize)]
pub struct MicrophoneInput {
    id: Option<String>,
    label: String,
    selectable: bool,
}

struct Endpoint<D> {
    id: Option<String>,
    label: Option<String>,
    stable: bool,
    device: D,
}

fn unavailable() -> CaptureError {
    CaptureError::new(
        CaptureErrorCode::MicrophoneUnavailable,
        "microphone_inventory",
    )
}

fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' |
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

fn key(host: &str, raw: &str) -> Option<String> {
    if raw.is_empty() || raw.trim() != raw || raw.len() > 4096 || raw.chars().any(invisible) {
        return None;
    }
    let hash = Sha256::new()
        .chain_update(host)
        .chain_update([0])
        .chain_update(raw)
        .finalize();
    Some(format!("{hash:x}"))
}

fn input_label(description: &DeviceDescription, raw: &str) -> Option<String> {
    // CPAL can open an output endpoint in loopback mode. Use endpoint direction,
    // not success opening a stream or obtaining a default format.
    if !description.supports_input()
        || description.device_type() == DeviceType::Virtual
        || description.interface_type() == InterfaceType::Virtual
        || raw.to_ascii_lowercase().contains("loopback")
        || raw.starts_with("BlackHole")
        || raw.ends_with(".monitor")
    {
        return None;
    }
    if description.name() == raw {
        return Some("Microphone".into());
    }
    let label: String = description
        .name()
        .chars()
        .filter(|c| !invisible(*c))
        .take(MAX_LABEL)
        .collect();
    let label = label.trim();
    Some(
        if label.is_empty() {
            "Microphone"
        } else {
            label
        }
        .to_owned(),
    )
}

#[cfg(any(target_os = "linux", test))]
mod alsa;

#[cfg(target_os = "linux")]
pub(crate) type PreferredDevice = alsa::Bound<cpal::Device>;
#[cfg(not(target_os = "linux"))]
pub(crate) type PreferredDevice = cpal::Device;

fn scan() -> Result<Vec<Endpoint<PreferredDevice>>, CaptureError> {
    // WASAPI's CPAL iterator and property store can panic on a disappearing
    // endpoint. A partial scan must never be taken for proof of absence.
    let endpoints =
        std::panic::catch_unwind(scan_platform).unwrap_or_else(|_| Err(unavailable()))?;
    if endpoints.iter().filter(|e| e.label.is_some()).count() > MAX_INPUTS {
        return Err(unavailable());
    }
    Ok(endpoints)
}

#[cfg(target_os = "linux")]
use alsa::scan as scan_platform;

#[cfg(not(target_os = "linux"))]
fn scan_platform() -> Result<Vec<Endpoint<PreferredDevice>>, CaptureError> {
    let devices = cpal::default_host().devices().map_err(|_| unavailable())?;
    let mut endpoints = Vec::new();
    for (index, device) in devices.enumerate() {
        if index >= MAX_ENDPOINTS {
            return Err(unavailable());
        }
        let identity = device.id().ok();
        let raw = identity.as_ref().map_or("", |id| id.id());
        let description = device.description().map_err(|_| unavailable())?;
        let id = identity
            .as_ref()
            .and_then(|id| key(&id.host().to_string(), raw));
        // Keep excluded IDs for resolution. A device whose direction changed
        // or could not be read has not been proven absent.
        let label = input_label(&description, raw);
        endpoints.push(Endpoint {
            id,
            stable: true,
            label,
            device,
        });
    }
    Ok(endpoints)
}

fn choices<D>(endpoints: &[Endpoint<D>]) -> Vec<MicrophoneInput> {
    let mut inputs: Vec<_> = endpoints
        .iter()
        .filter_map(|e| {
            let label = e.label.clone()?;
            let selectable = e.stable
                && e.id.is_some()
                && endpoints.iter().filter(|other| other.id == e.id).count() == 1;
            Some(MicrophoneInput {
                id: e.id.clone(),
                label,
                selectable,
            })
        })
        .collect();
    inputs.sort_by(|a, b| (&a.label, &a.id).cmp(&(&b.label, &b.id)));
    let mut used = std::collections::HashSet::from(["System default".to_owned()]);
    for input in &mut inputs {
        let mut suffix = 1;
        let original = input.label.clone();
        while !used.insert(input.label.clone()) {
            suffix += 1;
            input.label = format!("{original} ({suffix})");
        }
    }
    inputs
}

fn resolve<D>(endpoints: Vec<Endpoint<D>>, preferred: &str) -> Result<Option<D>, CaptureError> {
    let mut found = None;
    let mut incomplete = false;
    for endpoint in endpoints {
        if endpoint.id.is_none() {
            incomplete = true;
        } else if endpoint.id.as_deref() == Some(preferred) {
            if found.is_some() || !endpoint.stable || endpoint.label.is_none() {
                return Err(unavailable());
            }
            found = Some(endpoint.device);
        }
    }
    if found.is_none() && incomplete {
        return Err(unavailable());
    }
    Ok(found)
}

pub(crate) fn list() -> Result<Vec<MicrophoneInput>, CaptureError> {
    Ok(choices(&scan()?))
}

pub(crate) fn preferred_device(preferred: &str) -> Result<Option<PreferredDevice>, CaptureError> {
    resolve(scan()?, preferred)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{DeviceDescriptionBuilder, DeviceDirection};

    fn endpoint(raw: &str, device: usize) -> Endpoint<usize> {
        Endpoint {
            id: key("host", raw),
            stable: true,
            label: Some("Desk".into()),
            device,
        }
    }

    #[test]
    fn microphone_inputs_use_endpoint_direction_and_exclude_loopback_without_opening() {
        for direction in [
            DeviceDirection::Input,
            DeviceDirection::Duplex,
            DeviceDirection::Output,
            DeviceDirection::Unknown,
        ] {
            let description =
                DeviceDescriptionBuilder::new(format!("\n\u{202e}{}", "M".repeat(120)))
                    .direction(direction)
                    .build();
            assert_eq!(
                input_label(&description, "hardware"),
                description.supports_input().then(|| "M".repeat(MAX_LABEL))
            );
            for raw in [
                "com.cpal.LoopbackRecordAggregateDevice.1.1",
                "sink.monitor",
                "hw:CARD=Loopback,DEV=0",
            ] {
                assert!(input_label(&description, raw).is_none());
            }
        }
        let unnamed = DeviceDescriptionBuilder::new("native-id")
            .direction(DeviceDirection::Input)
            .build();
        assert_eq!(
            input_label(&unnamed, "native-id").as_deref(),
            Some("Microphone")
        );
        let virtual_input = DeviceDescriptionBuilder::new("Desk")
            .direction(DeviceDirection::Input)
            .device_type(DeviceType::Virtual)
            .build();
        assert!(input_label(&virtual_input, "virtual").is_none());
    }

    #[test]
    fn microphone_inputs_keep_same_name_devices_distinct_across_reordering_and_removal() {
        let inputs = [endpoint("first", 1), endpoint("second", 2)];
        let reordered = [endpoint("second", 2), endpoint("first", 1)];
        let rendered = serde_json::to_value(choices(&inputs)).unwrap();
        assert_eq!(rendered, serde_json::to_value(choices(&reordered)).unwrap());
        assert_ne!(rendered[0]["label"], rendered[1]["label"]);
        assert!(!rendered.to_string().contains("first"));
        let preferred = key("host", "first").unwrap();
        assert_eq!(preferred.len(), 64);
        assert_ne!(key("another", "first").unwrap(), preferred);
        assert_eq!(
            resolve(vec![endpoint("second", 2)], &preferred).unwrap(),
            None
        );
        assert_eq!(resolve(reordered.into(), &preferred).unwrap(), Some(1));
    }

    #[test]
    fn microphone_inputs_refuse_ambiguous_unstable_or_incomplete_identity() {
        let preferred = key("host", "first").unwrap();
        let duplicate = vec![endpoint("first", 1), endpoint("first", 2)];
        assert!(choices(&duplicate).iter().all(|item| !item.selectable));
        assert!(resolve(duplicate, &preferred).is_err());
        for raw in ["", " id", "id\n", "id\u{202e}", &"x".repeat(4097)] {
            let endpoints = vec![endpoint(raw, 1)];
            assert!(!choices(&endpoints)[0].selectable);
            assert!(resolve(endpoints, &preferred).is_err());
        }
        let mut unstable = endpoint("first", 1);
        unstable.stable = false;
        assert!(!choices(std::slice::from_ref(&unstable))[0].selectable);
        assert!(resolve(vec![unstable], &preferred).is_err());
        let mut output = endpoint("first", 1);
        output.label = None;
        assert!(choices(std::slice::from_ref(&output)).is_empty());
        assert!(resolve(vec![output], &preferred).is_err());
    }
}
