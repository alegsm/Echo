use crate::audio::resample::{sanitized, sinc_kernel, sinc_shape, SAMPLE_RATE};

/// Absolute positions preserve rational phase across arbitrary interleaved
/// chunks. Only the filter's history and lookahead survive a push.
pub(super) struct Converter {
    rate: u32,
    channels: u16,
    partial: u16,
    sum: f64,
    mono: Vec<f32>,
    base: usize,
    next: usize,
    radius: usize,
    divisor: u32,
    cutoff: f64,
    kernels: Vec<Vec<f64>>,
}

impl Converter {
    pub(super) fn new(rate: u32, channels: u16) -> Result<Self, ()> {
        if channels == 0 || !(8_000..=192_000).contains(&rate) {
            return Err(());
        }
        let (cutoff, radius, divisor) = sinc_shape(rate);
        let phases = SAMPLE_RATE / divisor;
        // Bound the coefficient table. Rates requiring more phases
        // (including 11,025 Hz with 640) compute kernels on demand.
        let kernels = if rate != SAMPLE_RATE && phases <= 320 {
            (0..phases)
                .map(|phase| sinc_kernel(f64::from(phase) / f64::from(phases), cutoff, radius))
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            rate,
            channels,
            partial: 0,
            sum: 0.,
            mono: Vec::with_capacity(512 + 2 * radius as usize),
            base: 0,
            next: 0,
            radius: radius as usize,
            divisor,
            cutoff,
            kernels,
        })
    }

    pub(super) fn push(
        &mut self,
        samples: &[f32],
        mut emit: impl FnMut(f32) -> Result<(), ()>,
    ) -> Result<(), ()> {
        for chunk in samples.chunks(512) {
            for &sample in chunk {
                self.sum += sanitized(sample);
                self.partial += 1;
                if self.partial == self.channels {
                    let mono = (self.sum / f64::from(self.channels)) as f32;
                    self.partial = 0;
                    self.sum = 0.;
                    if self.rate == SAMPLE_RATE {
                        emit(mono)?;
                    } else {
                        self.mono.push(mono);
                    }
                }
            }
            self.convert(false, &mut emit)?;
        }
        Ok(())
    }

    pub(super) fn finish(mut self, mut emit: impl FnMut(f32) -> Result<(), ()>) -> Result<(), ()> {
        self.convert(true, &mut emit)
    }

    fn convert(
        &mut self,
        last: bool,
        emit: &mut impl FnMut(f32) -> Result<(), ()>,
    ) -> Result<(), ()> {
        let end = self.base + self.mono.len();
        let rate = self.rate as usize;
        let target = SAMPLE_RATE as usize;
        let count = (end * target + rate / 2) / rate;
        while self.next < count {
            let position = self.next * rate;
            let center = position / target;
            if !last && center + self.radius >= end {
                break;
            }
            let phase = (position % target) / self.divisor as usize;
            let temporary;
            let kernel = if let Some(kernel) = self.kernels.get(phase) {
                kernel
            } else {
                temporary = sinc_kernel(
                    phase as f64 / f64::from(SAMPLE_RATE / self.divisor),
                    self.cutoff,
                    self.radius as isize,
                );
                &temporary
            };
            let sample = kernel
                .iter()
                .enumerate()
                .map(|(tap, weight)| {
                    let source = (center + tap).saturating_sub(self.radius).min(end - 1);
                    f64::from(self.mono[source - self.base]) * weight
                })
                .sum::<f64>()
                .clamp(-1., 1.) as f32;
            emit(sample)?;
            self.next += 1;
        }
        let first = (self.next * rate / target).saturating_sub(self.radius);
        self.mono.drain(..first - self.base);
        self.base = first;
        Ok(())
    }
}
