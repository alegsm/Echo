//! AUHAL output bus 0. The unit defaults to output enabled and input disabled.
//! Set only its device and client-side format, never hardware properties.
use super::super::Render;
use super::{code, Cue, Id};
use std::{ffi::c_void, ptr, time::Instant};

type Handle = *mut c_void;
const GLOBAL: u32 = 0;
const INPUT: u32 = 1;
const OUTPUT: u32 = 2;
const CURRENT_DEVICE: u32 = 2000;
const STREAM_FORMAT: u32 = 8;
const SET_CALLBACK: u32 = 23;

#[repr(C)]
struct Component {
    kind: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    mask: u32,
}
#[repr(C)]
#[derive(Default)]
struct Format {
    rate: f64,
    format: u32,
    flags: u32,
    packet_bytes: u32,
    packet_frames: u32,
    frame_bytes: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}
#[repr(C)]
struct Buffers {
    count: u32,
    buffer: Buffer,
}
#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *mut f32,
}
#[repr(C)]
struct Callback {
    render: unsafe extern "C" fn(Handle, *mut u32, *const c_void, u32, u32, *mut Buffers) -> i32,
    context: Handle,
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioComponentFindNext(previous: Handle, description: *const Component) -> Handle;
    fn AudioComponentInstanceNew(component: Handle, unit: *mut Handle) -> i32;
    fn AudioComponentInstanceDispose(unit: Handle) -> i32;
    fn AudioUnitSetProperty(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        data: *const c_void,
        size: u32,
    ) -> i32;
    fn AudioUnitGetProperty(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        data: Handle,
        size: *mut u32,
    ) -> i32;
    fn AudioUnitInitialize(unit: Handle) -> i32;
    fn AudioUnitUninitialize(unit: Handle) -> i32;
    fn AudioOutputUnitStart(unit: Handle) -> i32;
    fn AudioOutputUnitStop(unit: Handle) -> i32;
}

unsafe extern "C" fn render(
    context: Handle,
    _: *mut u32,
    _: *const c_void,
    _: u32,
    frames: u32,
    list: *mut Buffers,
) -> i32 {
    // SAFETY: AUHAL supplies the AudioBufferList. Our client format requests
    // one packed, interleaved buffer. The context lives through unit disposal.
    unsafe {
        if list.is_null() || (*list).count != 1 {
            return -50;
        }
        let list = &mut (*list).buffer;
        let state = &*context.cast::<Render>();
        let count = frames as usize * state.channels;
        if list.channels as usize != state.channels
            || list.data.is_null()
            || (list.bytes as usize) < count * 4
        {
            return -50;
        }
        state.fill(
            std::slice::from_raw_parts_mut(list.data, count),
            Instant::now(),
        );
    }
    0
}

pub(super) struct Unit {
    handle: Handle,
    state: Option<Box<Render>>,
}

impl Unit {
    pub(super) fn open(device: Id, cue: &Cue) -> Option<Self> {
        let description = Component {
            kind: code(b"auou"),
            subtype: code(b"ahal"),
            manufacturer: code(b"appl"),
            flags: 0,
            mask: 0,
        };
        // SAFETY: standard AudioComponent ABI, one owned instance. All early
        // exits after creation run Drop, including failures during initialization.
        unsafe {
            let component = AudioComponentFindNext(ptr::null_mut(), &description);
            if component.is_null() {
                return None;
            }
            let mut handle = ptr::null_mut();
            if AudioComponentInstanceNew(component, &mut handle) != 0 || handle.is_null() {
                return None;
            }
            let mut unit = Self {
                handle,
                state: None,
            };
            unit.set(CURRENT_DEVICE, GLOBAL, &device)?;
            let mut hardware = Format::default();
            let mut size = size_of::<Format>() as u32;
            if AudioUnitGetProperty(
                handle,
                STREAM_FORMAT,
                OUTPUT,
                0,
                ptr::addr_of_mut!(hardware).cast(),
                &mut size,
            ) != 0
                || size != size_of::<Format>() as u32
                || hardware.rate.fract() != 0.0
            {
                return None;
            }
            let state = Box::new(Render::prepare(
                cue,
                hardware.rate as u32,
                hardware.channels.try_into().ok()?,
            )?);
            let bytes = hardware.channels * 4;
            let client = Format {
                rate: hardware.rate,
                format: code(b"lpcm"),
                flags: 1 | 8,
                packet_bytes: bytes,
                packet_frames: 1,
                frame_bytes: bytes,
                channels: hardware.channels,
                bits: 32,
                reserved: 0,
            };
            unit.set(STREAM_FORMAT, INPUT, &client)?;
            let callback = Callback {
                render,
                context: ptr::from_ref(&*state).cast_mut().cast(),
            };
            unit.state = Some(state);
            unit.set(SET_CALLBACK, INPUT, &callback)?;
            if !cue.valid() || AudioUnitInitialize(handle) != 0 {
                return None;
            }
            Some(unit)
        }
    }

    fn set<T>(&self, id: u32, scope: u32, value: &T) -> Option<()> {
        // SAFETY: the property copies the typed value. The callback's pointed-to
        // state is separately owned by this instance.
        (unsafe {
            AudioUnitSetProperty(
                self.handle,
                id,
                scope,
                0,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        } == 0)
            .then_some(())
    }

    pub(super) fn render(&self) -> &Render {
        self.state.as_deref().expect("initialized output")
    }

    pub(super) fn start(&self) -> Option<()> {
        // SAFETY: only a successfully initialized unit escapes open.
        (unsafe { AudioOutputUnitStart(self.handle) } == 0).then_some(())
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.permit.revoke();
        }
        // SAFETY: stop the render thread and dispose before freeing its context.
        // If disposal itself fails, retain the silenced context for late calls.
        unsafe {
            AudioOutputUnitStop(self.handle);
            AudioUnitUninitialize(self.handle);
            if AudioComponentInstanceDispose(self.handle) != 0 {
                std::mem::forget(self.state.take());
            }
        }
    }
}
