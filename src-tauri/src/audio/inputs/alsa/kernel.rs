//! Cross-check procfs and sysfs because CPAL can return a partial ALSA scan.
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::{pcm_key, unavailable, usb_identity, CaptureError, Inventory, Port, MAX_ENDPOINTS};

fn read(path: &Path, limit: usize) -> io::Result<String> {
    let mut value = String::new();
    fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_string(&mut value)?;
    if value.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

fn attribute(path: &Path, file: &str) -> io::Result<String> {
    let mut value = read(&path.join(file), 4096)?;
    if value.ends_with('\n') {
        value.pop();
    }
    Ok(value)
}

fn identity(card: &Path, devices: &Path) -> io::Result<Option<String>> {
    let physical = card.join("device");
    if !physical.try_exists()? {
        return Ok(None);
    }
    let physical = physical.canonicalize()?;
    let bus = fs::read_link(physical.join("subsystem"))?;
    match bus.file_name().and_then(|s| s.to_str()) {
        Some("usb") => {
            // Only inspect the attached device. A parent hub's serial would
            // silently associate a replacement microphone with the old one.
            let usb = if physical.join("bInterfaceNumber").try_exists()? {
                physical.parent().ok_or(io::ErrorKind::InvalidData)?
            } else {
                &physical
            };
            if !usb.join("serial").try_exists()? {
                return Ok(None);
            }
            Ok(usb_identity(
                &attribute(usb, "idVendor")?,
                &attribute(usb, "idProduct")?,
                &attribute(usb, "serial")?,
            ))
        }
        Some("pci") => {
            // Restrict this to fixed root-bus functions. Downstream devices
            // can move between bus numbers when bridges are re-enumerated.
            let Ok(path) = physical.strip_prefix(devices) else {
                return Ok(None);
            };
            if path.components().count() != 2
                || !path.starts_with("pci0000:00")
                || !physical.join("removable").try_exists()?
                || attribute(&physical, "removable")? != "fixed"
            {
                return Ok(None);
            }
            Ok(Some(format!(
                "pci:{}:{}:{}",
                path.display(),
                attribute(&physical, "vendor")?,
                attribute(&physical, "device")?
            )))
        }
        _ => Ok(None),
    }
}

pub(super) fn inventory(root: &Path) -> Result<Inventory, CaptureError> {
    snapshot(root).map_err(|_| unavailable())
}

fn snapshot(root: &Path) -> io::Result<Inventory> {
    let proc = root.join("proc/asound");
    let sys = root.join("sys/class/sound");
    let mut captures = BTreeSet::new();
    for entry in fs::read_dir(&sys)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| io::ErrorKind::InvalidData)?;
        if name.starts_with("pcmC") && name.ends_with('c') {
            captures.insert(name);
            if captures.len() > MAX_ENDPOINTS {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
    }
    let mut ports = Inventory::new();
    let table = read(&proc.join("pcm"), MAX_ENDPOINTS * 1024)?;
    for line in table.lines() {
        let (card, pcm) = line
            .split_once(':')
            .and_then(|(address, _)| address.split_once('-'))
            .and_then(|(c, p)| Some((c.parse::<u32>().ok()?, p.parse::<u32>().ok()?)))
            .ok_or(io::ErrorKind::InvalidData)?;
        let dir = proc.join(format!("card{card}"));
        let node = format!("pcmC{card}D{pcm}c");
        let capture = dir.join(format!("pcm{pcm}c")).try_exists()?;
        if capture != captures.remove(&node)
            || (!capture && !dir.join(format!("pcm{pcm}p")).try_exists()?)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let physical = identity(&sys.join(format!("card{card}")), &root.join("sys/devices"))?;
        let port = Port {
            name: attribute(&dir, "id")?,
            id: pcm_key(physical.as_deref(), pcm),
            capture_inode: if capture {
                Some(fs::metadata(sys.join(node))?.ino())
            } else {
                None
            },
        };
        if ports.len() >= MAX_ENDPOINTS || ports.insert((card, pcm), port).is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    if !captures.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(ports)
}
