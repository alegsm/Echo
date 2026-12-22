//! Read-only HAL route evidence. AUHAL is bound to the observed device, so a
//! subsequent default change cannot redirect samples to a different device.
mod unit;

use super::{AtomicU64, Cue, Ordering};
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use std::ffi::c_void;
use std::ptr;

type Id = u32;
const SYSTEM: Id = 1;
const GLOBAL: u32 = code(b"glob");
const INPUT: u32 = code(b"inpt");
const OUTPUT: u32 = code(b"outp");
const DEFAULT: Address = Address::new(b"dOut", GLOBAL);
const DEVICES: Address = Address::new(b"dev#", GLOBAL);
const ALIVE: Address = Address::new(b"livn", GLOBAL);
const TRANSPORT: Address = Address::new(b"tran", GLOBAL);
const ACTIVE: Address = Address::new(b"sact", GLOBAL);
const TERMINAL: Address = Address::new(b"term", GLOBAL);
const RATE: Address = Address::new(b"nsrt", GLOBAL);

const fn code(bytes: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*bytes)
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

impl Address {
    const fn new(selector: &[u8; 4], scope: u32) -> Self {
        Self {
            selector: code(selector),
            scope,
            element: 0,
        }
    }
}

type Listener = extern "C" fn(Id, u32, *const Address, *mut c_void) -> i32;
#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectHasProperty(id: Id, address: *const Address) -> u8;
    fn AudioObjectGetPropertyDataSize(
        id: Id,
        address: *const Address,
        count: u32,
        args: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: Id,
        address: *const Address,
        count: u32,
        args: *const c_void,
        size: *mut u32,
        value: *mut c_void,
    ) -> i32;
    fn AudioObjectAddPropertyListener(
        id: Id,
        address: *const Address,
        listener: Listener,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectRemovePropertyListener(
        id: Id,
        address: *const Address,
        listener: Listener,
        data: *mut c_void,
    ) -> i32;
}

fn read<T>(id: Id, address: Address, buffer: &mut [T]) -> Option<()> {
    let data = buffer.as_mut_ptr().cast();
    let bytes = u32::try_from(std::mem::size_of_val(buffer)).ok()?;
    let mut size = bytes;
    // SAFETY: the private callers below pass a writable buffer of exactly
    // 'bytes' for a known scalar, retained CFStringRef or AudioObjectID array.
    let status =
        unsafe { AudioObjectGetPropertyData(id, &address, 0, ptr::null(), &mut size, data) };
    (status == 0 && size == bytes).then_some(())
}

fn scalar(id: Id, address: Address) -> Option<u32> {
    let mut value = 0u32;
    read(id, address, std::slice::from_mut(&mut value))?;
    Some(value)
}

fn list(id: Id, address: Address) -> Option<Vec<Id>> {
    let mut bytes = 0;
    // SAFETY: no qualifier, one writable size.
    let status =
        unsafe { AudioObjectGetPropertyDataSize(id, &address, 0, ptr::null(), &mut bytes) };
    if status != 0 || bytes == 0 || bytes % 4 != 0 || bytes > 512 * 4 {
        return None;
    }
    let mut values = vec![0; bytes as usize / 4];
    read(id, address, &mut values)?;
    Some(values)
}

fn uid(id: Id) -> Option<String> {
    let mut value: CFStringRef = ptr::null();
    read(
        id,
        Address::new(b"uid ", GLOBAL),
        std::slice::from_mut(&mut value),
    )?;
    if value.is_null() {
        return None;
    }
    // SAFETY: kAudioDevicePropertyDeviceUID returns a retained CFString.
    Some(unsafe { CFString::wrap_under_create_rule(value) }.to_string())
}

// Notifications never borrow the worker or callback state. A late notification
// can suppress a cue, but can never dereference a disposed unit.
pub(super) static ROUTE: AtomicU64 = AtomicU64::new(0);
extern "C" fn changed(_: Id, _: u32, _: *const Address, _: *mut c_void) -> i32 {
    ROUTE.fetch_add(1, Ordering::AcqRel);
    0
}

#[derive(Default)]
struct Watch(Vec<(Id, Address)>);

impl Watch {
    fn add(&mut self, id: Id, address: Address) -> Option<()> {
        if self.0.contains(&(id, address)) {
            return Some(());
        }
        // SAFETY: static callback, no borrowed context, matching removal in Drop.
        if unsafe { AudioObjectAddPropertyListener(id, &address, changed, ptr::null_mut()) } != 0 {
            return None;
        }
        self.0.push((id, address));
        Some(())
    }

    fn endpoint(&mut self, id: Id, scope: u32) -> Option<()> {
        self.add(id, ALIVE)?;
        self.add(id, TRANSPORT)?;
        let streams = Address::new(b"stm#", scope);
        self.add(id, streams)?;
        let source = Address::new(b"ssrc", scope);
        // SAFETY: scalar property lookup with a valid address.
        if unsafe { AudioObjectHasProperty(id, &source) } != 0 {
            self.add(id, source)?;
            scalar(id, source)?;
        }
        for stream in list(id, streams)? {
            self.add(stream, ACTIVE)?;
            self.add(stream, TERMINAL)?;
        }
        Some(())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        for (id, address) in self.0.drain(..) {
            // SAFETY: exactly the registration above, with no context to free.
            unsafe {
                AudioObjectRemovePropertyListener(id, &address, changed, ptr::null_mut());
            }
        }
    }
}

fn physical(transport: u32) -> bool {
    [
        code(b"bltn"),
        code(b"usb "),
        code(b"blue"),
        code(b"blea"),
        code(b"pci "),
        code(b"thun"),
        code(b"1394"),
    ]
    .contains(&transport)
}

fn confirmed(scope: u32, transport: u32, terminals: &[u32]) -> bool {
    physical(transport)
        && match (scope, terminals) {
            (INPUT, [mic]) => *mic == code(b"micr") || *mic == code(b"hmic"),
            (OUTPUT, [output]) => *output == code(b"hdph"),
            _ => false,
        }
}

fn verify(id: Id, scope: u32) -> Option<()> {
    if scalar(id, ALIVE)? != 1 {
        return None;
    }
    let streams = list(id, Address::new(b"stm#", scope))?;
    let mut terminals = Vec::new();
    for stream in streams {
        match scalar(stream, ACTIVE)? {
            0 => (),
            1 => terminals.push(scalar(stream, TERMINAL)?),
            _ => return None,
        }
    }
    confirmed(scope, scalar(id, TRANSPORT)?, &terminals).then_some(())
}

pub(super) fn play(cue: Cue) -> Option<()> {
    let mut watch = Watch::default();
    watch.add(SYSTEM, DEFAULT)?;
    watch.add(SYSTEM, DEVICES)?;
    let out = scalar(SYSTEM, DEFAULT)?;
    if out == 0 {
        return None;
    }
    watch.add(out, RATE)?;
    watch.endpoint(out, OUTPUT)?;
    let input = if let Some(endpoint) = &cue.input {
        if endpoint.id().is_empty() || endpoint.host() != cpal::HostId::CoreAudio {
            return None;
        }
        watch.add(SYSTEM, Address::new(b"dIn ", GLOBAL))?;
        let mut found = None;
        for device in list(SYSTEM, DEVICES)? {
            if uid(device)? == endpoint.id() && found.replace(device).is_some() {
                return None;
            }
        }
        let id = found?;
        watch.endpoint(id, INPUT)?;
        Some((id, endpoint.id()))
    } else {
        None
    };
    let stable = || -> Option<()> {
        if scalar(SYSTEM, DEFAULT)? != out || scalar(out, ALIVE)? != 1 {
            return None;
        }
        if let Some((id, expected)) = input {
            if uid(id)? != expected {
                return None;
            }
            verify(id, INPUT)?;
            verify(out, OUTPUT)?;
        }
        Some(())
    };
    stable()?;
    if !cue.valid() {
        return None;
    }
    let unit = unit::Unit::open(out, &cue)?;
    stable()?;
    if !cue.valid() {
        return None;
    }
    unit.start()?;
    super::drain(unit.render(), || stable().is_some());
    drop(unit);
    drop(watch);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recording_sound_requires_an_unambiguous_physical_route() {
        assert!(confirmed(OUTPUT, code(b"bltn"), &[code(b"hdph")]));
        assert!(confirmed(INPUT, code(b"usb "), &[code(b"hmic")]));
        for transport in [b"virt", b"grup", b"????"] {
            assert!(!confirmed(OUTPUT, code(transport), &[code(b"hdph")]));
        }
        for terminals in [
            vec![],
            vec![code(b"spkr")],
            vec![code(b"hdph"), code(b"spkr")],
        ] {
            assert!(!confirmed(OUTPUT, code(b"bltn"), &terminals));
        }
        assert!(!confirmed(INPUT, code(b"bltn"), &[code(b"line")]));
    }
}
