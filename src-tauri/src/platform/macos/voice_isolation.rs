//! Actor-owned, synchronous AudioToolbox effect. No device or audio graph.
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

const RATE: f64 = 16_000.0;
const VERIFIED_DELAY: f64 = 933.0;
pub(crate) const SLICE: usize = 512;
const GLOBAL: u32 = 0;
const INPUT: u32 = 1;
const OUTPUT: u32 = 2;
const STREAM_FORMAT: u32 = 8;
const LATENCY: u32 = 12;
const MAX_FRAMES: u32 = 14;
const TAIL_TIME: u32 = 20;
const BYPASS: u32 = 21;
const SET_CALLBACK: u32 = 23;
const MODE: u32 = 1;
const STANDARD: f32 = 1.0;
const SAMPLE_TIME_VALID: u32 = 1;

type Handle = *mut c_void;
type Status = i32;

#[repr(C)]
struct Component {
    kind: u32,
    subtype: u32,
    manufacturer: u32,
    flags: u32,
    mask: u32,
}

#[repr(C)]
#[derive(Default, PartialEq)]
struct StreamFormat {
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
#[derive(Default)]
struct Timestamp {
    sample: f64,
    host: u64,
    rate_scalar: f64,
    word_clock: u64,
    smpte: [u8; 24],
    flags: u32,
    reserved: u32,
}

// AudioBufferList with one inline AudioBuffer.
#[repr(C)]
struct Buffers {
    count: u32,
    buffer: AudioBuffer,
}

#[repr(C)]
struct AudioBuffer {
    channels: u32,
    bytes: u32,
    data: *mut f32,
}

#[repr(C)]
struct Callback {
    pull:
        unsafe extern "C" fn(Handle, *mut u32, *const Timestamp, u32, u32, *mut Buffers) -> Status,
    context: Handle,
}

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioComponentFindNext(previous: Handle, description: *const Component) -> Handle;
    fn AudioComponentInstanceNew(component: Handle, instance: *mut Handle) -> Status;
    fn AudioComponentInstanceDispose(unit: Handle) -> Status;
    fn AudioUnitSetProperty(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        data: *const c_void,
        size: u32,
    ) -> Status;
    fn AudioUnitGetProperty(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        data: Handle,
        size: *mut u32,
    ) -> Status;
    fn AudioUnitSetParameter(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        value: f32,
        offset: u32,
    ) -> Status;
    fn AudioUnitGetParameter(
        unit: Handle,
        id: u32,
        scope: u32,
        bus: u32,
        value: *mut f32,
    ) -> Status;
    fn AudioUnitInitialize(unit: Handle) -> Status;
    fn AudioUnitUninitialize(unit: Handle) -> Status;
    fn AudioUnitRender(
        unit: Handle,
        flags: *mut u32,
        time: *const Timestamp,
        bus: u32,
        frames: u32,
        output: *mut Buffers,
    ) -> Status;
}

fn check(status: Status) -> Result<(), ()> {
    (status == 0).then_some(()).ok_or(())
}

struct Input {
    pcm: [f32; SLICE],
    time: f64,
    pending: u32,
    failed: bool,
}

// The Apple effect pulls once synchronously on this render thread. Its callback
// context remains allocated until the unit is disposed, including on setup error.
unsafe extern "C" fn pull(
    context: Handle,
    _: *mut u32,
    time: *const Timestamp,
    bus: u32,
    frames: u32,
    output: *mut Buffers,
) -> Status {
    let Ok(mut input) = (*context.cast::<RefCell<Input>>()).try_borrow_mut() else {
        return -50;
    };
    if bus != 0
        || frames == 0
        || frames != input.pending
        || frames as usize > SLICE
        || time.is_null()
        || (*time).flags & SAMPLE_TIME_VALID == 0
        || (*time).sample != input.time
        || output.is_null()
        || (*output).count != 1
    {
        input.failed = true;
        return -50;
    }
    let bytes = frames * 4;
    if (*output).buffer.data.is_null() {
        (*output).buffer.data = input.pcm.as_mut_ptr();
    } else if (*output).buffer.channels != 1 || (*output).buffer.bytes < bytes {
        input.failed = true;
        return -50;
    } else {
        ptr::copy(input.pcm.as_ptr(), (*output).buffer.data, frames as usize);
    }
    (*output).buffer.channels = 1;
    (*output).buffer.bytes = bytes;
    input.pending = 0;
    0
}

pub(crate) struct VoiceIsolation {
    unit: Handle,
    input: Rc<RefCell<Input>>,
    initialized: bool,
    time: u64,
    delay: usize,
}

impl VoiceIsolation {
    fn component() -> Handle {
        // SAFETY: A null previous handle starts enumeration. The C description lives through the call.
        unsafe {
            AudioComponentFindNext(
                ptr::null_mut(),
                &Component {
                    kind: u32::from_be_bytes(*b"aufx"),
                    subtype: u32::from_be_bytes(*b"vois"),
                    manufacturer: u32::from_be_bytes(*b"appl"),
                    flags: 0,
                    mask: 0,
                },
            )
        }
    }

    pub(crate) fn available() -> bool {
        !Self::component().is_null()
    }

    pub(crate) fn new() -> Result<Self, ()> {
        let component = Self::component();
        if component.is_null() {
            return Err(());
        }
        let mut unit = ptr::null_mut();
        // SAFETY: The component was found and the out pointer holds one handle.
        unsafe {
            check(AudioComponentInstanceNew(component, &mut unit))?;
        }
        if unit.is_null() {
            return Err(());
        }
        let mut effect = Self {
            unit,
            input: Rc::new(RefCell::new(Input {
                pcm: [0.; SLICE],
                time: 0.,
                pending: 0,
                failed: false,
            })),
            initialized: false,
            time: 0,
            delay: 0,
        };
        let format = StreamFormat {
            rate: RATE,
            format: u32::from_be_bytes(*b"lpcm"),
            flags: 1 | 8 | 32, // float | packed | non-interleaved
            packet_bytes: 4,
            packet_frames: 1,
            frame_bytes: 4,
            channels: 1,
            bits: 32,
            reserved: 0,
        };
        let callback = Callback {
            pull,
            context: Rc::as_ptr(&effect.input).cast_mut().cast(),
        };
        // SAFETY: These are the native bus-zero property types. The unit copies the
        // callback descriptor and effect owns the stable context through disposal.
        unsafe {
            effect.set(STREAM_FORMAT, INPUT, &format)?;
            effect.set(STREAM_FORMAT, OUTPUT, &format)?;
            effect.set(SET_CALLBACK, INPUT, &callback)?;
            check(AudioUnitSetParameter(unit, MODE, GLOBAL, 0, STANDARD, 0))?;
            check(AudioUnitInitialize(unit))?;
            effect.initialized = true;
            let limit: u32 = effect.get(MAX_FRAMES, GLOBAL)?;
            let latency: f64 = effect.get(LATENCY, GLOBAL)?;
            let tail: f64 = effect.get(TAIL_TIME, GLOBAL)?;
            // Standard mode was measured at 58.29 ms. Reject other lookahead
            // profiles until their alignment has been verified independently.
            if limit < SLICE as u32
                || (latency * RATE).round() != VERIFIED_DELAY
                || !(0.0..=VERIFIED_DELAY / RATE).contains(&tail)
                || effect.get::<StreamFormat>(STREAM_FORMAT, INPUT)? != format
                || effect.get::<StreamFormat>(STREAM_FORMAT, OUTPUT)? != format
            {
                return Err(());
            }
            effect.delay = (latency * RATE).round() as usize;
        }
        effect.check_enabled()?;
        Ok(effect)
    }

    // Callers must match the property's native type, scope and size.
    unsafe fn set<T>(&self, id: u32, scope: u32, value: &T) -> Result<(), ()> {
        check(AudioUnitSetProperty(
            self.unit,
            id,
            scope,
            0,
            ptr::from_ref(value).cast(),
            size_of::<T>() as u32,
        ))
    }

    unsafe fn get<T: Default>(&self, id: u32, scope: u32) -> Result<T, ()> {
        let mut value = T::default();
        let mut bytes = size_of::<T>() as u32;
        check(AudioUnitGetProperty(
            self.unit,
            id,
            scope,
            0,
            ptr::from_mut(&mut value).cast(),
            &mut bytes,
        ))?;
        (bytes as usize == size_of::<T>())
            .then_some(value)
            .ok_or(())
    }

    fn check_enabled(&self) -> Result<(), ()> {
        let mut mode = 0.0;
        // SAFETY: The initialized unit exposes Float32 mode and UInt32 bypass.
        unsafe {
            check(AudioUnitGetParameter(self.unit, MODE, GLOBAL, 0, &mut mode))?;
            if mode != STANDARD || self.get::<u32>(BYPASS, GLOBAL)? != 0 {
                return Err(());
            }
        }
        Ok(())
    }

    pub(crate) fn delay(&self) -> usize {
        self.delay
    }

    pub(crate) fn render(&mut self, pcm: &[f32], output: &mut [f32; SLICE]) -> Result<(), ()> {
        if pcm.is_empty() || pcm.len() > SLICE {
            return Err(());
        }
        self.check_enabled()?;
        let time = Timestamp {
            sample: self.time as f64,
            flags: SAMPLE_TIME_VALID,
            ..Default::default()
        };
        {
            let mut input = self.input.borrow_mut();
            input.pcm[..pcm.len()].copy_from_slice(pcm);
            input.time = time.sample;
            input.pending = pcm.len() as u32;
        }
        output.fill(f32::NAN);
        let bytes = (pcm.len() * 4) as u32;
        let mut buffers = Buffers {
            count: 1,
            buffer: AudioBuffer {
                channels: 1,
                bytes,
                data: output.as_mut_ptr(),
            },
        };
        let mut flags = 0;
        // SAFETY: The only buffer covers every requested frame. No Rust borrow
        // of Input is live during the synchronous callback.
        unsafe {
            check(AudioUnitRender(
                self.unit,
                &mut flags,
                &time,
                0,
                pcm.len() as u32,
                &mut buffers,
            ))?;
        }
        let input = self.input.borrow();
        if input.failed
            || input.pending != 0
            || buffers.count != 1
            || buffers.buffer.channels != 1
            || buffers.buffer.data != output.as_mut_ptr()
            || buffers.buffer.bytes != bytes
            || !output[..pcm.len()].iter().all(|s| s.is_finite())
        {
            return Err(());
        }
        self.time += pcm.len() as u64;
        Ok(())
    }
}

impl Drop for VoiceIsolation {
    fn drop(&mut self) {
        // SAFETY: This is the sole owner and no render can overlap drop.
        unsafe {
            if self.initialized {
                AudioUnitUninitialize(self.unit);
            }
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_bypass_and_oversized_render() {
        let mut unit = VoiceIsolation::new().unwrap();
        let mut output = [0.; SLICE];
        assert!(unit.render(&[0.; SLICE + 1], &mut output).is_err());
        // SAFETY: The owned unit accepts a UInt32 global bypass property.
        unsafe {
            unit.set(BYPASS, GLOBAL, &1_u32).unwrap();
        }
        assert!(unit.render(&[0.; SLICE], &mut output).is_err());
    }
}
