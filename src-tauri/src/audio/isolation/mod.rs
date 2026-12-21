//! One processor per protected recording, owned by the capture actor. Push
//! bounded device blocks after metering. Finish once on release, drop on
//! cancellation or any error. Never replay input after an error.
mod converter;
#[cfg(test)]
pub(super) mod tests;

use std::collections::VecDeque;

use converter::Converter;
use rustvani_vad::SileroVad;

use crate::platform::{VoiceIsolation, ISOLATION_SLICE};

const WINDOW: usize = 512;
const PREROLL: usize = 8; // 256 ms
const HANGOVER: usize = 6_400; // 400 ms

/// Every sample advances the protected timeline. Use active for quiet cuts
/// and keep only the first 'keep' samples, masking the remainder with zeros.
pub(super) struct Window<'a> {
    pub samples: &'a [f32],
    pub active: bool,
    pub keep: usize,
}

pub(super) struct Isolation {
    converter: Converter,
    filter: Filter,
}

impl Isolation {
    pub(super) fn new(rate: u32, channels: u16) -> Result<Self, ()> {
        let converter = Converter::new(rate, channels)?;
        let unit = VoiceIsolation::new()?;
        let skip = unit.delay();
        Ok(Self {
            converter,
            filter: Filter {
                unit,
                skip,
                input: [0.; ISOLATION_SLICE],
                filled: 0,
                vad: SileroVad::new().map_err(|_| ())?,
                isolated: [0.; WINDOW],
                ready: 0,
                gate: Gate::default(),
            },
        })
    }

    pub(super) fn push(
        &mut self,
        samples: &[f32],
        mut emit: impl FnMut(Window<'_>),
    ) -> Result<(), ()> {
        self.converter
            .push(samples, |sample| self.filter.push(sample, &mut emit))
    }

    pub(super) fn finish(mut self, mut emit: impl FnMut(Window<'_>)) -> Result<(), ()> {
        self.converter
            .finish(|sample| self.filter.push(sample, &mut emit))?;
        self.filter.finish(&mut emit)
    }
}

struct Filter {
    unit: VoiceIsolation,
    skip: usize,
    input: [f32; ISOLATION_SLICE],
    filled: usize,
    vad: SileroVad,
    isolated: [f32; WINDOW],
    ready: usize,
    gate: Gate,
}

impl Filter {
    fn push(&mut self, sample: f32, emit: &mut impl FnMut(Window<'_>)) -> Result<(), ()> {
        self.input[self.filled] = sample;
        self.filled += 1;
        if self.filled == ISOLATION_SLICE {
            self.render(emit)?;
        }
        Ok(())
    }

    fn render(&mut self, emit: &mut impl FnMut(Window<'_>)) -> Result<(), ()> {
        let mut output = [0.; ISOLATION_SLICE];
        self.unit.render(&self.input[..self.filled], &mut output)?;
        let skip = self.skip.min(self.filled);
        self.skip -= skip;
        for &sample in &output[skip..self.filled] {
            self.isolated[self.ready] = sample.clamp(-1., 1.);
            self.ready += 1;
            if self.ready == WINDOW {
                self.infer(emit)?;
            }
        }
        self.filled = 0;
        Ok(())
    }

    fn infer(&mut self, emit: &mut impl FnMut(Window<'_>)) -> Result<(), ()> {
        self.isolated[self.ready..].fill(0.);
        let p = probability(&self.vad, &self.isolated)?;
        self.gate.observe(self.isolated, self.ready, p, emit)?;
        self.ready = 0;
        Ok(())
    }

    fn finish(mut self, emit: &mut impl FnMut(Window<'_>)) -> Result<(), ()> {
        // Exactly one delay's worth of zeros replaces the discarded prefix.
        // Continue the same render cadence even when the last block is short.
        for _ in 0..self.unit.delay() {
            self.push(0., emit)?;
        }
        if self.filled > 0 {
            self.render(emit)?;
        }
        if self.ready > 0 {
            self.infer(emit)?;
        }
        self.gate.finish(emit);
        Ok(())
    }
}

fn probability(vad: &SileroVad, samples: &[f32; WINDOW]) -> Result<f32, ()> {
    let mut pcm = [0_u8; WINDOW * 2];
    for (bytes, sample) in pcm.chunks_exact_mut(2).zip(samples) {
        bytes.copy_from_slice(&((sample * 32768.).round() as i16).to_le_bytes());
    }
    vad.infer(&pcm).map_err(|_| ())
}

struct Pending {
    samples: [f32; WINDOW],
    len: usize,
    active: bool,
    keep: usize,
}

impl Pending {
    fn emit(self, emit: &mut impl FnMut(Window<'_>)) {
        emit(Window {
            samples: &self.samples[..self.len],
            active: self.active,
            keep: self.keep,
        });
    }
}

#[derive(Default)]
struct Gate {
    active: bool,
    remaining: usize,
    pending: VecDeque<Pending>,
}

impl Gate {
    fn observe(
        &mut self,
        samples: [f32; WINDOW],
        len: usize,
        p: f32,
        emit: &mut impl FnMut(Window<'_>),
    ) -> Result<(), ()> {
        if !(0.0..=1.0).contains(&p) {
            return Err(());
        }
        self.active = p >= if self.active { 0.35 } else { 0.5 };
        let keep = if self.active {
            for window in &mut self.pending {
                window.keep = window.len;
            }
            self.remaining = HANGOVER;
            len
        } else {
            let keep = self.remaining.min(len);
            self.remaining -= keep;
            keep
        };
        if self.pending.len() == PREROLL {
            if let Some(oldest) = self.pending.pop_front() {
                oldest.emit(emit);
            }
        }
        self.pending.push_back(Pending {
            samples,
            len,
            active: self.active,
            keep,
        });
        Ok(())
    }

    fn finish(self, emit: &mut impl FnMut(Window<'_>)) {
        for window in self.pending {
            window.emit(emit);
        }
    }
}
