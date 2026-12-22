use super::super::{choices, resolve};
use super::*;

fn port(name: &str, serial: &str) -> Port {
    let identity = usb_identity("1234", "5678", serial);
    Port {
        name: name.into(),
        id: pcm_key(identity.as_deref(), 0),
        capture_inode: Some(42),
    }
}

fn route(card: &str) -> Result<(String, Option<String>, String), CaptureError> {
    Ok((
        format!("hw:CARD={card},DEV=0"),
        Some("Desk".into()),
        card.into(),
    ))
}

fn listed(ports: Inventory) -> Vec<Endpoint<Bound<String>>> {
    let aliases: Vec<_> = ports
        .iter()
        .flat_map(|(&(card, _), p)| [route(&p.name), route(&card.to_string())])
        .collect();
    map_devices(ports, aliases).unwrap()
}

#[test]
fn microphone_input_alsa_aliases_follow_hardware_after_probe_order_reverses() {
    let first = port("Desk", "first");
    let preferred = first.id.clone().unwrap();
    let original = listed(Inventory::from([
        ((0, 0), first),
        ((1, 0), port("Desk_1", "second")),
    ]));
    let reversed = listed(Inventory::from([
        ((0, 0), port("Desk", "second")),
        ((1, 0), port("Desk_1", "first")),
    ]));
    assert_eq!(choices(&original).len(), 2);
    assert!(choices(&original).iter().all(|choice| choice.selectable));
    assert_eq!(
        serde_json::to_value(choices(&original)).unwrap(),
        serde_json::to_value(choices(&reversed)).unwrap()
    );
    assert_eq!(resolve(reversed, &preferred).unwrap().unwrap().device, "1");
    let replacement = listed(Inventory::from([((0, 0), port("Desk", "second"))]));
    assert!(resolve(replacement, &preferred).unwrap().is_none());
    assert!(resolve(listed(Inventory::new()), &preferred)
        .unwrap()
        .is_none());
}

#[test]
fn microphone_input_alsa_refuses_partial_conflicting_and_wrong_direction_evidence() {
    let input = port("Desk", "first");
    let preferred = input.id.as_deref().unwrap();
    let ports = Inventory::from([((0, 0), input.clone())]);
    for hints in [
        vec![],
        vec![route("Desk")],
        vec![route("0"), route("0")],
        vec![route("0"), route("Gone")],
    ] {
        assert!(map_devices(ports.clone(), hints).is_err());
    }
    let duplicate = listed(Inventory::from([
        ((0, 0), input.clone()),
        ((1, 0), port("Desk_1", "first")),
    ]));
    assert_eq!(choices(&duplicate).len(), 2);
    assert!(choices(&duplicate).iter().all(|choice| !choice.selectable));
    assert!(resolve(duplicate, preferred).is_err());
    for serial in ["", "0000", "a\nb"] {
        let unknown = listed(Inventory::from([((0, 0), port("Desk", serial))]));
        assert!(!choices(&unknown)[0].selectable);
        assert!(resolve(unknown, preferred).is_err());
    }
    let mut output = input.clone();
    output.capture_inode = None;
    let wrong = listed(Inventory::from([((0, 0), output)]));
    assert!(choices(&wrong).is_empty());
    assert!(resolve(wrong, preferred).is_err());
    let wrong = map_devices(ports, [Ok(("hw:CARD=0,DEV=0".to_string(), None, ()))]).unwrap();
    assert!(choices(&wrong).is_empty());
    assert!(resolve(wrong, preferred).is_err());
}

#[test]
fn microphone_input_alsa_rechecks_binding_before_and_after_build() {
    let input = port("Desk", "first");
    let current = Inventory::from([((0, 0), input.clone())]);
    let selected = || {
        resolve(listed(current.clone()), input.id.as_deref().unwrap())
            .unwrap()
            .unwrap()
    };
    let replacement = Inventory::from([((0, 0), port("Desk", "second"))]);
    assert!(selected()
        .checked_open(
            || Ok(replacement.clone()),
            |_| -> Result<(), _> { panic!("opened stale index") }
        )
        .is_err());
    for stale in [
        Ok(replacement),
        Ok(Inventory::new()),
        Err(unavailable()),
        Ok(Inventory::from([(
            (0, 0),
            Port {
                capture_inode: Some(43),
                ..input.clone()
            },
        )])),
        Ok(Inventory::from([
            ((0, 0), input.clone()),
            ((1, 0), port("Desk_1", "first")),
        ])),
    ] {
        let mut snapshots = [Ok(current.clone()), stale].into_iter();
        assert!(selected()
            .checked_open(|| snapshots.next().unwrap(), Ok)
            .is_err());
    }
    assert_eq!(
        selected().checked_open(|| Ok(current.clone()), Ok).unwrap(),
        "0"
    );
}

#[cfg(unix)]
#[test]
fn microphone_input_alsa_kernel_validates_capture_usb_serial_and_fixed_pci_endpoints() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let proc = root.join("proc/asound");
    let sys = root.join("sys/class/sound");
    let usb = root.join("sys/devices/usb1/1-1");
    let interface = usb.join("1-1:1.0");
    fs::create_dir_all(&interface).unwrap();
    fs::create_dir_all(proc.join("card0/pcm0c")).unwrap();
    fs::create_dir_all(sys.join("card0")).unwrap();
    fs::write(proc.join("card0/id"), "Desk\n").unwrap();
    fs::write(proc.join("pcm"), "00-00: Desk : capture 1\n").unwrap();
    symlink(&interface, sys.join("card0/device")).unwrap();
    symlink("usb", interface.join("subsystem")).unwrap();
    fs::write(interface.join("bInterfaceNumber"), "00\n").unwrap();
    fs::write(usb.join("idVendor"), "1234\n").unwrap();
    fs::write(usb.join("idProduct"), "5678\n").unwrap();
    let scan = || kernel::inventory(&root);
    assert!(scan().is_err());
    fs::create_dir(sys.join("pcmC0D0c")).unwrap();
    assert!(scan().unwrap()[&(0, 0)].id.is_none());
    fs::write(usb.join("serial"), "first\n").unwrap();
    assert_eq!(scan().unwrap()[&(0, 0)].id, port("Desk", "first").id);
    let pci = root.join("sys/devices/pci0000:00/0000:00:1f.3");
    fs::create_dir_all(&pci).unwrap();
    symlink("pci", pci.join("subsystem")).unwrap();
    fs::write(pci.join("vendor"), "0x1234\n").unwrap();
    fs::write(pci.join("device"), "0x5678\n").unwrap();
    fs::create_dir_all(sys.join("card1")).unwrap();
    symlink(&pci, sys.join("card1/device")).unwrap();
    fs::create_dir_all(proc.join("card1/pcm0c")).unwrap();
    fs::create_dir_all(proc.join("card1/pcm1c")).unwrap();
    fs::create_dir(sys.join("pcmC1D0c")).unwrap();
    fs::create_dir(sys.join("pcmC1D1c")).unwrap();
    fs::write(proc.join("card1/id"), "BuiltIn\n").unwrap();
    fs::write(
        proc.join("pcm"),
        "00-00: Desk : capture 1\n01-00: BuiltIn : capture 1\n01-01: BuiltIn : capture 1\n",
    )
    .unwrap();
    assert!(scan().unwrap()[&(1, 0)].id.is_none());
    fs::write(pci.join("removable"), "fixed\n").unwrap();
    let fixed = scan().unwrap();
    assert!(fixed[&(1, 0)].id.is_some());
    assert_ne!(fixed[&(1, 0)].id, fixed[&(1, 1)].id);
    fs::write(proc.join("pcm"), "").unwrap();
    assert!(scan().is_err());
}
