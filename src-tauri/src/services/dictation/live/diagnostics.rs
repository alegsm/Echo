//! The one log line of a live session. Every field is a closed word or a number.

use std::fmt;

use super::LiveFailure;
use crate::providers::live::LiveProvider;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stage {
    Connecting,
    Streaming,
    Draining,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LiveRecord {
    pub provider: LiveProvider,
    /// Where the session was when it closed.
    pub stage: Stage,
    pub failure: Option<LiveFailure>,
    pub elapsed_ms: u128,
    /// Audio that left, including the padding of the last chunk.
    pub audio_ms: u128,
    /// The most chunks that ever waited.
    pub queue_peak: usize,
}

impl fmt::Display for LiveRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stage = match self.stage {
            Stage::Connecting => "connecting",
            Stage::Streaming => "streaming",
            Stage::Draining => "draining",
        };
        let (outcome, reason) = match self.failure {
            None => ("completed", "none"),
            Some(LiveFailure::Canceled) => ("canceled", LiveFailure::Canceled.reason()),
            Some(failure) => ("failed", failure.reason()),
        };
        write!(
            formatter,
            "live_session provider={} stage={stage} outcome={outcome} reason={reason} elapsed_ms={} audio_ms={} queue_peak={}",
            self.provider.as_str(),
            self.elapsed_ms,
            self.audio_ms,
            self.queue_peak,
        )
    }
}
