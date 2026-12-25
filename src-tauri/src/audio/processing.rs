//! The choice is fixed before play. Only the actor owns the selected processor.
use super::converter::Converter;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use super::isolation::Isolation;
use super::protected::{Pieces, Window};
use super::wav::pcm16;
use super::{
    segmenter::Segmenter, AudioCapturePolicy, AudioSegment, CaptureError, CaptureErrorCode,
};
use crate::services::dictation::live::LiveInput;

pub(super) enum Processing {
    Plain(Box<Segmenter>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Protected(Box<super::protected::Protected>),
    Live(Box<Live>),
}

/// What the frozen settings and the reservation ask of one recording.
pub(super) struct Wanted<'a> {
    pub(super) isolated: bool,
    pub(super) live: Option<&'a LiveInput>,
    /// A local model may still need the recording.
    pub(super) keep: bool,
}

pub(super) fn unavailable() -> CaptureError {
    CaptureError::new(
        CaptureErrorCode::VoiceIsolationUnavailable,
        "voice_isolation",
    )
}

impl Processing {
    pub(super) fn new(
        wanted: Wanted<'_>,
        rate: u32,
        channels: u16,
        policy: &AudioCapturePolicy,
    ) -> Result<Self, CaptureError> {
        if let Some(input) = wanted.live {
            let source = Source::new(wanted.isolated, rate, channels)?;
            let kept = wanted.keep.then(|| Kept::new(policy, source.is_isolated()));
            return Ok(Self::Live(Box::new(Live {
                source,
                output: Output {
                    window: [0.; WINDOW],
                    filled: 0,
                    input: input.clone(),
                    kept,
                },
            })));
        }
        if !wanted.isolated {
            return Ok(Self::Plain(Box::new(Segmenter::new(
                rate, channels, policy,
            ))));
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            super::protected::Protected::new(rate, channels, policy)
                .map(Box::new)
                .map(Self::Protected)
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        Err(unavailable())
    }

    pub(super) fn protected(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(_) => true,
            Self::Live(p) => p.source.is_isolated(),
        }
    }

    pub(super) fn push(&mut self, samples: &[f32]) -> Result<(), CaptureError> {
        match self {
            Self::Plain(p) => p.push(samples),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.push(samples),
            Self::Live(p) => p.push(samples),
        }
    }

    pub(super) fn finish(&mut self) -> Result<(), CaptureError> {
        match self {
            Self::Plain(p) => p.finish(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.finish(),
            Self::Live(p) => p.finish(),
        }
    }

    pub(super) fn segments(&self) -> &[AudioSegment] {
        match self {
            Self::Plain(p) => p.segments(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.segments(),
            Self::Live(p) => p.output.kept.as_ref().map_or(&[], Kept::segments),
        }
    }
}

/// 32 ms, like the windows of voice isolation.
const WINDOW: usize = 512;

/// Sends a recording while the user speaks. Each sample is converted once, and nothing is kept
/// unless a local model may still need it.
pub(super) struct Live {
    source: Source,
    output: Output,
}

/// Empty once the recording is finished.
enum Source {
    Plain(Option<Converter>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Isolated(Option<Box<Isolation>>),
}

impl Source {
    fn new(isolated: bool, rate: u32, channels: u16) -> Result<Self, CaptureError> {
        if !isolated {
            return Converter::new(rate, channels)
                .map(|converter| Self::Plain(Some(converter)))
                .map_err(|()| {
                    CaptureError::new(CaptureErrorCode::DeviceConfigFailed, "input_format")
                });
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Isolation::new(rate, channels)
                .map(|isolation| Self::Isolated(Some(Box::new(isolation))))
                .map_err(|()| unavailable())
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        Err(unavailable())
    }

    fn is_isolated(&self) -> bool {
        !matches!(self, Self::Plain(_))
    }
}

impl Live {
    fn push(&mut self, samples: &[f32]) -> Result<(), CaptureError> {
        let mut result = Ok(());
        let output = &mut self.output;
        let processed = match &mut self.source {
            Source::Plain(converter) => converter.as_mut().map_or(Ok(()), |converter| {
                converter.push(samples, |sample| {
                    result = output.sample(sample);
                    result.as_ref().map_or(Err(()), |()| Ok(()))
                })
            }),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Source::Isolated(isolation) => isolation.as_mut().map_or(Ok(()), |isolation| {
                isolation.push(samples, |window| {
                    if result.is_ok() {
                        result = output.window(window);
                    }
                })
            }),
        };
        result?;
        processed.map_err(|()| unavailable())
    }

    fn finish(&mut self) -> Result<(), CaptureError> {
        let mut result = Ok(());
        let output = &mut self.output;
        let processed = match &mut self.source {
            Source::Plain(converter) => converter.take().map_or(Ok(()), |converter| {
                converter.finish(|sample| {
                    result = output.sample(sample);
                    result.as_ref().map_or(Err(()), |()| Ok(()))
                })
            }),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Source::Isolated(isolation) => isolation.take().map_or(Ok(()), |isolation| {
                isolation.finish(|window| {
                    if result.is_ok() {
                        result = output.window(window);
                    }
                })
            }),
        };
        result?;
        processed.map_err(|()| unavailable())?;
        self.output.finish()
    }
}

struct Output {
    /// Plain samples until they fill a window.
    window: [f32; WINDOW],
    filled: usize,
    input: LiveInput,
    kept: Option<Kept>,
}

impl Output {
    fn sample(&mut self, sample: f32) -> Result<(), CaptureError> {
        self.window[self.filled] = sample;
        self.filled += 1;
        if self.filled == WINDOW {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), CaptureError> {
        let window = self.window;
        let samples = &window[..std::mem::take(&mut self.filled)];
        self.window(Window {
            samples,
            active: self.kept.as_ref().is_some_and(|kept| kept.is_loud(samples)),
            keep: samples.len(),
        })
    }

    fn window(&mut self, window: Window<'_>) -> Result<(), CaptureError> {
        let mut pcm = [0; WINDOW];
        for (sent, sample) in pcm.iter_mut().zip(&window.samples[..window.keep]) {
            *sent = pcm16(*sample);
        }
        self.input.push(&pcm[..window.samples.len()]);
        match &mut self.kept {
            Some(kept) => kept.push(window),
            None => Ok(()),
        }
    }

    fn finish(&mut self) -> Result<(), CaptureError> {
        if self.filled > 0 {
            self.flush()?;
        }
        if let Some(kept) = &mut self.kept {
            kept.finish()?;
        }
        self.input.finish();
        Ok(())
    }
}

/// How many windows in a row are searched for speech, and how many of them must be loud.
const SPEECH_WINDOWS: u32 = 6;
const LOUD_WINDOWS: u32 = 4;

/// The recording for the local model, in the pieces it takes.
struct Kept {
    pieces: Pieces,
    /// One bit for each of the newest windows, set when it was loud.
    recent: u8,
    /// Isolation keeps nothing but speech. Plain audio is all kept once speech was in it.
    heard: bool,
    minimum_rms: f64,
    minimum_peak: f32,
}

impl Kept {
    fn new(policy: &AudioCapturePolicy, isolated: bool) -> Self {
        Self {
            pieces: Pieces::new(policy.maximum_artifact_bytes),
            recent: 0,
            heard: isolated,
            minimum_rms: policy.minimum_signal_rms,
            minimum_peak: policy.minimum_signal_peak,
        }
    }

    fn is_loud(&self, samples: &[f32]) -> bool {
        let energy: f64 = samples
            .iter()
            .map(|sample| f64::from(*sample).powi(2))
            .sum();
        (energy / samples.len() as f64).sqrt() >= self.minimum_rms
            || samples
                .iter()
                .any(|sample| sample.abs() >= self.minimum_peak)
    }

    fn push(&mut self, window: Window<'_>) -> Result<(), CaptureError> {
        self.recent = (self.recent << 1 | u8::from(window.active)) & ((1 << SPEECH_WINDOWS) - 1);
        self.heard |= self.recent.count_ones() >= LOUD_WINDOWS;
        self.pieces.push(window)
    }

    fn finish(&mut self) -> Result<(), CaptureError> {
        self.pieces.finish()?;
        if !self.heard {
            // Like a recorded piece without speech, these keep their place and no audio.
            for piece in &mut self.pieces.segments {
                piece.bytes = None;
            }
            self.heard = true;
        }
        Ok(())
    }

    /// Nothing before there was speech, because a piece that was handed over cannot change.
    fn segments(&self) -> &[AudioSegment] {
        if self.heard {
            &self.pieces.segments
        } else {
            &[]
        }
    }
}
