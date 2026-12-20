use crate::audio::{
    level_clock_ms, AudioLevel, CaptureReservation, LEVEL_INTERVAL, LEVEL_LIFETIME,
};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub(super) struct Meter {
    rate: u32,
    channels: usize,
    frames: u32,
    count: usize,
    energy: f64,
    smoothed: f64,
    peak: Option<(Instant, f64)>,
    published: Option<Instant>,
    sequence: u64,
}

impl Meter {
    pub(super) fn new(rate: u32, channels: u16) -> Self {
        Self {
            rate,
            channels: usize::from(channels),
            frames: 0,
            count: 0,
            energy: 0.,
            smoothed: 0.,
            peak: None,
            published: None,
            sequence: 0,
        }
    }

    pub(super) fn measure(&mut self, blocks: &VecDeque<Vec<f32>>, now: Instant) {
        // Backdate windows within a batched drain from its newest sample.
        let mut remaining = blocks.iter().map(Vec::len).sum::<usize>();
        for &sample in blocks.iter().flatten() {
            remaining -= 1;
            let sample = if sample.is_finite() {
                sample.clamp(-1., 1.)
            } else {
                0.
            };
            self.energy += f64::from(sample).powi(2);
            self.count += 1;
            if !self.count.is_multiple_of(self.channels) {
                continue;
            }
            // Carry fractional frames at rates such as 11025 Hz.
            self.frames += 50;
            if self.frames < self.rate {
                continue;
            }
            self.frames -= self.rate;
            let rms = (self.energy / self.count as f64).sqrt();
            let target = ((20. * rms.max(1e-6).log10() + 54.) / 42.).clamp(0., 1.);
            let tau = if target > self.smoothed { 25. } else { 140. };
            self.smoothed += (target - self.smoothed) * (1. - f64::exp(-20. / tau));
            self.count = 0;
            self.energy = 0.;
            let age = Duration::from_secs_f64(
                remaining as f64 / (self.channels as f64 * f64::from(self.rate)),
            );
            if age <= LEVEL_LIFETIME
                && self.peak.is_none_or(|(at, peak)| {
                    now.duration_since(at) > LEVEL_LIFETIME || self.smoothed >= peak
                })
            {
                self.peak = Some((now - age, self.smoothed));
            }
        }
    }

    pub(super) fn publish(
        &mut self,
        now: Instant,
        reservation: &CaptureReservation,
        session_id: &str,
    ) -> Option<AudioLevel> {
        if self
            .published
            .is_some_and(|at| now.duration_since(at) < LEVEL_INTERVAL)
        {
            return None;
        }
        let (at, level) = self.peak.take()?;
        let age = now.duration_since(at);
        if age > LEVEL_LIFETIME {
            return None;
        }
        self.published = Some(now);
        self.sequence += 1;
        Some(AudioLevel {
            generation: reservation.generation,
            intent_id: reservation.intent_id.clone(),
            session_id: session_id.to_owned(),
            sequence: self.sequence,
            measured_at_ms: level_clock_ms().saturating_sub(age.as_millis() as u64),
            level,
        })
    }
}
