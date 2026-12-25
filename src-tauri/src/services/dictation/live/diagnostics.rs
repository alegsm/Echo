//! The one log line of a live session. Every field is a closed word or a number.

use std::fmt;

use super::LiveFailure;
#[cfg(test)]
use crate::providers::live::scribe::ScribeError;
use crate::providers::live::transport::StatusClass;
use crate::providers::live::{LiveProvider, LiveReport};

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
    /// Audio that left, including any padding of the last chunk.
    pub audio_ms: u128,
    /// The most chunks that ever waited.
    pub queue_peak: usize,
    /// `None` when the adapter reports nothing about its provider.
    pub evidence: Option<Evidence>,
}

/// What the provider did, for a failure that its reason alone does not explain.
#[derive(Clone, Copy, Debug)]
pub(super) struct Evidence {
    pub report: LiveReport,
    pub audio_left: bool,
    pub upgrade_answered: Option<StatusClass>,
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
        )?;
        let Some(evidence) = &self.evidence else {
            return Ok(());
        };
        let report = &evidence.report;
        if outcome == "failed" {
            #[cfg(test)]
            let error = report.provider_error.map_or("unknown", ScribeError::as_str);
            #[cfg(not(test))]
            let error = "unknown";
            let audio = if evidence.audio_left {
                "after_audio"
            } else {
                "before_audio"
            };
            write!(formatter, " provider_error={error} failed={audio}")?;
            if let Some(class) = evidence.upgrade_answered {
                write!(formatter, " http_status={class}")?;
            }
        }
        write!(
            formatter,
            " unknown_messages={} unsolicited_commits={}",
            report.unknown_messages, report.unsolicited_commits,
        )
    }
}
