//! The choice is fixed before play. Only the actor owns the selected processor.
use super::{
    segmenter::Segmenter, AudioCapturePolicy, AudioSegment, CaptureError, CaptureErrorCode,
};

pub(super) enum Processing {
    Plain(Box<Segmenter>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Protected(Box<super::protected::Protected>),
}

pub(super) fn unavailable() -> CaptureError {
    CaptureError::new(
        CaptureErrorCode::VoiceIsolationUnavailable,
        "voice_isolation",
    )
}

impl Processing {
    pub(super) fn new(
        enabled: bool,
        rate: u32,
        channels: u16,
        policy: &AudioCapturePolicy,
    ) -> Result<Self, CaptureError> {
        if !enabled {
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
        !matches!(self, Self::Plain(_))
    }

    pub(super) fn push(&mut self, samples: &[f32]) -> Result<(), CaptureError> {
        match self {
            Self::Plain(p) => p.push(samples),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.push(samples),
        }
    }

    pub(super) fn finish(&mut self) -> Result<(), CaptureError> {
        match self {
            Self::Plain(p) => p.finish(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.finish(),
        }
    }

    pub(super) fn segments(&self) -> &[AudioSegment] {
        match self {
            Self::Plain(p) => p.segments(),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Protected(p) => p.segments(),
        }
    }
}
