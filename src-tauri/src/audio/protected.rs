#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use super::isolation::Isolation;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use super::processing::unavailable;
use super::resample::SAMPLE_RATE;
use super::types::MINIMUM_SEGMENT_SECONDS;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use super::AudioCapturePolicy;
use super::{encode_wav, AudioSegment, CaptureError, CaptureErrorCode, SegmentCutKind};
use std::ops::Range;

const SECOND: usize = SAMPLE_RATE as usize;
const LIMIT: usize = 12 * SECOND;

/// Every sample advances the protected timeline. Use active for quiet cuts
/// and keep only the first 'keep' samples, masking the remainder with zeros.
pub(super) struct Window<'a> {
    pub samples: &'a [f32],
    pub active: bool,
    pub keep: usize,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) struct Protected {
    processor: Option<Isolation>,
    pieces: Pieces,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Protected {
    pub(super) fn new(
        rate: u32,
        channels: u16,
        policy: &AudioCapturePolicy,
    ) -> Result<Self, CaptureError> {
        Ok(Self {
            processor: Some(Isolation::new(rate, channels).map_err(|_| unavailable())?),
            pieces: Pieces::new(policy.maximum_artifact_bytes),
        })
    }

    pub(super) fn push(&mut self, samples: &[f32]) -> Result<(), CaptureError> {
        let mut result = Ok(());
        self.processor
            .as_mut()
            .ok_or_else(unavailable)?
            .push(samples, |window| {
                if result.is_ok() {
                    result = self.pieces.push(window);
                }
            })
            .map_err(|_| unavailable())?;
        result
    }

    pub(super) fn finish(&mut self) -> Result<(), CaptureError> {
        let mut result = Ok(());
        self.processor
            .take()
            .ok_or_else(unavailable)?
            .finish(|window| {
                if result.is_ok() {
                    result = self.pieces.push(window);
                }
            })
            .map_err(|_| unavailable())?;
        result?;
        self.pieces.finish()
    }

    pub(super) fn segments(&self) -> &[AudioSegment] {
        &self.pieces.segments
    }

    #[cfg(test)]
    pub(super) fn lose_processor(&mut self) {
        self.processor.take();
    }
}

/// Only the open piece holds floats. Positions refer to the continuous, delay-compensated
/// timeline, including samples omitted from the ends of encoded pieces.
pub(super) struct Pieces {
    start: usize,
    samples: Vec<f32>,
    retained: Vec<Range<usize>>,
    last_active_end: usize,
    pub(super) segments: Vec<AudioSegment>,
    remaining: usize,
}

impl Pieces {
    pub(super) fn new(remaining: usize) -> Self {
        Self {
            start: 0,
            samples: Vec::new(),
            retained: Vec::new(),
            last_active_end: 0,
            segments: Vec::new(),
            remaining,
        }
    }

    pub(super) fn push(&mut self, window: Window<'_>) -> Result<(), CaptureError> {
        let before = self.start + self.samples.len();
        let end = before + window.samples.len();
        // Isolation has already waited for preroll. Never expose the rejected suffix,
        // even to the valley search or for a gap wholly inside one piece.
        self.samples
            .extend_from_slice(&window.samples[..window.keep]);
        self.samples.resize(end - self.start, 0.);
        if window.keep > 0 {
            self.retained.push(before..before + window.keep);
        }

        let speech_end = self.last_active_end.max(self.start);
        let quiet = (self.start + MINIMUM_SEGMENT_SECONDS * SECOND)
            .max(speech_end + SECOND / 2)
            .min((self.start + 3 * SECOND).max(speech_end + SECOND / 4));
        let inactive_end = if window.active { before } else { end };
        if window.active {
            self.last_active_end = end;
        }
        // A quiet boundary can fall inside hangover or the next onset's preroll.
        // Keep a lone tail with its word. If speech resumes during the pad, split
        // the two words at the original quiet boundary.
        let boundary = if quiet <= inactive_end && window.keep < window.samples.len() {
            Some(quiet.max(before + window.keep).min(end))
        } else if quiet <= inactive_end && window.active && speech_end > self.start {
            Some(quiet)
        } else {
            None
        };
        if let Some(at) = boundary.filter(|at| *at <= self.start + LIMIT) {
            self.close(at - self.start, SegmentCutKind::QuietWindow)?;
        } else if self.samples.len() >= LIMIT {
            let block = SECOND / 10;
            let valley = self.samples[LIMIT - SECOND..LIMIT]
                .chunks_exact(block)
                .enumerate()
                .map(|(index, s)| (index, s.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>()))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap()
                .0;
            self.close(
                LIMIT - SECOND + (valley + 1) * block,
                SegmentCutKind::Valley,
            )?;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Result<(), CaptureError> {
        self.close(self.samples.len(), SegmentCutKind::ReleaseTail)
    }

    fn close(&mut self, len: usize, cut_kind: SegmentCutKind) -> Result<(), CaptureError> {
        if len == 0 {
            return Ok(());
        }
        let end = self.start + len;
        let mut spans = self.retained.iter().take_while(|r| r.start < end);
        let range = match spans.next() {
            Some(first) => first.start.max(self.start)..spans.last().unwrap_or(first).end.min(end),
            None => end..end,
        };
        let bytes = if range.is_empty() {
            None
        } else {
            let samples = &self.samples[range.start - self.start..range.end - self.start];
            let wav = encode_wav(samples, SAMPLE_RATE, 1);
            self.remaining = self.remaining.checked_sub(wav.len()).ok_or_else(|| {
                CaptureError::new(CaptureErrorCode::ArtifactSizeLimit, "segment_encode")
            })?;
            Some(wav.into())
        };
        self.segments.push(AudioSegment {
            ordinal: self.segments.len() as u32,
            cut_kind,
            bytes,
            duration_ms: (end * 1000 / SECOND - self.start * 1000 / SECOND) as u64,
            protected_samples: Some(range),
        });
        self.samples.drain(..len);
        self.retained.retain(|r| r.end > end);
        self.start = end;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::wav::pcm16_mono_data;

    fn feed(pieces: &mut Pieces, n: usize, active: bool, retained: usize, level: f32) {
        let samples = vec![level; n];
        for (i, chunk) in samples.chunks(512).enumerate() {
            pieces
                .push(Window {
                    samples: chunk,
                    active,
                    keep: retained.saturating_sub(i * 512).min(chunk.len()),
                })
                .unwrap();
        }
    }

    #[test]
    fn voice_isolation_keeps_quiet_preroll_and_hangover_and_masks_an_interior_gap() {
        let mut pieces = Pieces::new(100_000);
        feed(&mut pieces, 15000, false, 0, 0.9);
        feed(&mut pieces, 4096, false, 4096, 0.001);
        feed(&mut pieces, 512, true, 512, 0.0008);
        feed(&mut pieces, 6600, false, 6400, 0.001);
        feed(&mut pieces, 4096, false, 4096, 0.001);
        feed(&mut pieces, 512, true, 512, 0.0008);
        feed(&mut pieces, 8000, false, 6400, 0.001);
        assert_eq!(pieces.segments.len(), 1);
        let piece = &pieces.segments[0];
        assert_eq!(piece.protected_samples, Some(15000..37216));
        let pcm = pcm16_mono_data(piece.bytes.as_ref().unwrap()).unwrap();
        let gap = (4096 + 512 + 6400) * 2;
        assert!(pcm[gap..gap + 400].iter().all(|&s| s == 0));
        assert_eq!(pcm.chunks_exact(2).filter(|s| *s == [0, 0]).count(), 200);
        assert_eq!(piece.cut_kind, SegmentCutKind::QuietWindow);
    }

    #[test]
    fn voice_isolation_splits_resumed_speech_at_250ms_and_preserves_valley_remainder() {
        let mut pieces = Pieces::new(500_000);
        feed(&mut pieces, 30500, false, 0, 0.9);
        feed(&mut pieces, 4096, false, 4096, 0.001);
        feed(&mut pieces, 512, true, 512, 0.0008);
        feed(&mut pieces, 8000, false, 6400, 0.001);
        assert_eq!(pieces.segments[0].protected_samples, Some(30500..41508));
        let mut pieces = Pieces::new(500_000);
        feed(&mut pieces, 48000, true, 48000, 0.1);
        feed(&mut pieces, 4608, false, 4608, 0.01);
        feed(&mut pieces, 512, true, 512, 0.1);
        assert_eq!(pieces.segments[0].protected_samples, Some(0..52000));
        let mut pieces = Pieces::new(500_000);
        feed(&mut pieces, LIMIT - 8000, true, LIMIT - 8000, 0.1);
        feed(&mut pieces, 1600, true, 1600, 0.01);
        feed(&mut pieces, 6401, true, 6401, 0.1);
        pieces
            .close(pieces.samples.len(), SegmentCutKind::ReleaseTail)
            .unwrap();
        assert_eq!(pieces.segments[0].cut_kind, SegmentCutKind::Valley);
        assert_eq!(pieces.segments[0].protected_samples, Some(0..LIMIT - 6400));
        assert_eq!(
            pieces.segments[1].protected_samples,
            Some(LIMIT - 6400..LIMIT + 1)
        );
    }

    #[test]
    fn voice_isolation_budget_includes_every_header_and_silent_ordinal() {
        let mut pieces = Pieces::new(AudioCapturePolicy::default().maximum_artifact_bytes);
        for i in 0..300 {
            if i % 2 == 0 {
                feed(&mut pieces, 24000, true, 24000, 0.1);
                feed(&mut pieces, 8000, false, 6400, 0.01);
            } else {
                feed(&mut pieces, 32000, false, 0, 0.9);
            }
        }
        assert_eq!(pieces.segments.len(), 300);
        assert!(pieces
            .segments
            .iter()
            .enumerate()
            .all(|(i, s)| s.ordinal == i as u32 && s.bytes.is_some() == i.is_multiple_of(2)));
        let mut tiny = Pieces::new(45);
        feed(&mut tiny, 1, true, 1, 0.12);
        assert_eq!(
            tiny.close(1, SegmentCutKind::ReleaseTail).unwrap_err().code,
            CaptureErrorCode::ArtifactSizeLimit
        );
    }
}
