use super::{Cue, Permit};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub(super) const START: &[u8] = include_bytes!("../../../assets/sounds/start.wav");
pub(super) const STOP: &[u8] = include_bytes!("../../../assets/sounds/stop.wav");

fn decode(bytes: &[u8]) -> Option<Vec<i16>> {
    let data = super::super::wav::pcm16_mono_data(bytes)?;
    if !(800..=2880).contains(&(data.len() / 2)) {
        return None;
    }
    let samples: Vec<_> = data
        .chunks_exact(2)
        .map(|s| i16::from_le_bytes([s[0], s[1]]))
        .collect();
    let peak = samples.iter().map(|s| s.unsigned_abs()).max()?;
    let soft = |edge: &[i16]| edge.iter().all(|s| s.unsigned_abs() <= peak / 4);
    ((1..=16384).contains(&peak)
        && samples.first()? == &0
        && samples.last()? == &0
        && soft(&samples[..32])
        && soft(&samples[samples.len() - 32..]))
    .then_some(samples)
}

pub(super) struct Render {
    pub permit: Permit,
    samples: Vec<f32>,
    pub(super) channels: usize,
    position: AtomicUsize,
}

impl Render {
    pub fn prepare(cue: &Cue, rate: u32, channels: u16) -> Option<Self> {
        if !(8000..=384000).contains(&rate) || !(1..=32).contains(&channels) {
            return None;
        }
        let mono = decode(if cue.start() { START } else { STOP })?;
        let channels = usize::from(channels);
        let rate = rate as usize;
        let frames = (mono.len() * rate).div_ceil(16000);
        let gain = f32::from(cue.volume) / (100.0 * 32768.0);
        let mut samples = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            let phase = frame * 16000;
            let index = phase / rate;
            let fraction = (phase % rate) as f32 / rate as f32;
            let a = f32::from(mono[index]);
            let b = f32::from(mono.get(index + 1).copied().unwrap_or(0));
            samples.extend(std::iter::repeat_n(
                (a + fraction * (b - a)) * gain,
                channels,
            ));
        }
        Some(Self {
            permit: cue.permit.clone(),
            samples,
            channels,
            position: AtomicUsize::new(0),
        })
    }

    pub fn done(&self) -> bool {
        self.position.load(Ordering::Acquire) >= self.samples.len()
    }

    pub fn live(&self, now: Instant) -> bool {
        self.permit.current()
            && now < self.permit.deadline + super::DRAIN
            && (self.position.load(Ordering::Acquire) != 0 || now < self.permit.deadline)
    }

    // One output callback consumes whole interleaved frames. No route calls or
    // synchronization with the capture callback.
    pub fn fill<T: cpal::Sample + cpal::FromSample<f32>>(&self, output: &mut [T], now: Instant) {
        output.fill(T::EQUILIBRIUM);
        if !self.live(now) {
            return;
        }
        let offset = self.position.load(Ordering::Relaxed);
        let count = (output.len() / self.channels * self.channels).min(self.samples.len() - offset);
        for (out, sample) in output.iter_mut().zip(&self.samples[offset..offset + count]) {
            *out = T::from_sample(*sample);
        }
        if !self.permit.current() {
            output.fill(T::EQUILIBRIUM);
        }
        self.position.store(offset + count, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn recording_sound_route_change_silences_the_next_render_block() {
        let now = Instant::now();
        let render = Render {
            permit: super::super::tests::cue(now, 100).permit,
            samples: vec![0.25, 0.25],
            channels: 1,
            position: AtomicUsize::new(0),
        };
        let mut output = [0f32];
        render.fill(&mut output, now);
        assert_eq!(output, [0.25]);

        // Model an older snapshot without changing the process-wide CoreAudio route.
        #[cfg(target_os = "macos")]
        let render = {
            let mut stale = render;
            stale.permit.route = stale.permit.route.wrapping_sub(1);
            stale
        };
        #[cfg(windows)]
        super::super::windows::notify_default_change(render.permit.clone());

        render.fill(&mut output, now);
        assert_eq!(output, [0.]);
    }

    #[test]
    fn recording_sound_assets_validate_independently() {
        assert!(decode(START).is_some(), "invalid start.wav");
        assert!(decode(STOP).is_some(), "invalid stop.wav");
        let wav = |n: usize, peak: f32, edge: f32| {
            let mut samples = vec![0.; n];
            samples[n / 2] = peak;
            samples[n - 3] = edge;
            crate::audio::encode_wav(&samples, 16000, 1)
        };
        for n in [800, 2880] {
            assert!(decode(&wav(n, 0.5, 0.)).is_some());
        }
        for bytes in [
            wav(799, 0.1, 0.),
            wav(2881, 0.1, 0.),
            wav(800, 0., 0.),
            wav(800, -0.6, 0.),
            wav(800, 0.2, 0.1),
            START[1..].to_vec(),
        ] {
            assert!(decode(&bytes).is_none());
        }
    }
}
