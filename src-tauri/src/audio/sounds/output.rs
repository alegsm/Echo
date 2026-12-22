//! CPAL output for WASAPI and ALSA. Linux has no reliable headphone proof.
use super::{drain, Cue, Render};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, DeviceId, SampleFormat, Stream, StreamConfig};
use std::sync::Arc;
use std::time::Instant;

fn open<T: cpal::SizedSample + cpal::FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    render: Arc<Render>,
) -> Option<Stream> {
    let permit = render.permit.clone();
    device
        .build_output_stream(
            config,
            move |samples: &mut [T], _| render.fill(samples, Instant::now()),
            move |_| permit.revoke(),
            Some(super::FIRST_FRAME),
        )
        .ok()
}

fn route(input: Option<&DeviceId>) -> Option<(DeviceId, Device)> {
    let host = cpal::default_host();
    let default = host.default_output_device()?;
    let id = default.id().ok()?;
    if id.id().is_empty() {
        return None;
    }
    #[cfg(windows)]
    let device = super::windows::pinned(&host, input, &id)?;
    #[cfg(not(windows))]
    let device = input.is_none().then_some(default)?;
    Some((id, device))
}

pub(super) fn play(cue: Cue) -> Option<()> {
    #[cfg(not(windows))]
    if cue.start() {
        return None;
    }
    #[cfg(windows)]
    let _watch = super::windows::Watch::register(cue.permit.clone())?;
    let (id, device) = route(cue.input.as_ref())?;
    let stable = || route(cue.input.as_ref()).is_some_and(|(current, _)| current == id);
    let config = device.default_output_config().ok()?;
    let render = Arc::new(Render::prepare(
        &cue,
        config.sample_rate(),
        config.channels(),
    )?);
    if !cue.valid() {
        return None;
    }
    let stream = match config.sample_format() {
        SampleFormat::F32 => open::<f32>,
        SampleFormat::I16 => open::<i16>,
        SampleFormat::I32 => open::<i32>,
        SampleFormat::U16 => open::<u16>,
        SampleFormat::F64 => open::<f64>,
        _ => return None,
    }(&device, config.config(), render.clone())?;
    if !stable() || !cue.valid() {
        return None;
    }
    stream.play().ok()?;
    drain(&render, stable);
    let _ = stream.pause();
    Some(())
}
