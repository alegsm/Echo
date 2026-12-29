//! The one log line of a live session. Every field is a closed word or a number.

use std::fmt;

use tokio_tungstenite::tungstenite::protocol::frame::coding;

use super::LiveFailure;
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

/// What said that the provider was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    Summary,
    Close,
}

/// The code of a close: one of the two that Deepgram documents for a fault, or any other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseCode {
    Policy,
    Error,
    Other,
}

impl From<Option<coding::CloseCode>> for CloseCode {
    fn from(code: Option<coding::CloseCode>) -> Self {
        match code {
            Some(coding::CloseCode::Policy) => Self::Policy,
            Some(coding::CloseCode::Error) => Self::Error,
            _ => Self::Other,
        }
    }
}

/// What the provider did, for a failure that its reason alone does not explain.
#[derive(Clone, Copy, Debug)]
pub(super) struct Evidence {
    pub report: LiveReport,
    pub audio_left: bool,
    pub upgrade_answered: Option<StatusClass>,
    pub ended_by: Option<Ending>,
    pub closed_with: Option<CloseCode>,
    /// From the stop to the end.
    pub drain_ms: u128,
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
            if report.nova3.is_none() {
                let error = report.provider_error.map_or("unknown", ScribeError::as_str);
                write!(formatter, " provider_error={error}")?;
            }
            let audio = if evidence.audio_left {
                "after_audio"
            } else {
                "before_audio"
            };
            write!(formatter, " failed={audio}")?;
            if let Some(class) = evidence.upgrade_answered {
                write!(formatter, " http_status={class}")?;
            }
            if let (Some(_), Some(code)) = (&report.nova3, evidence.closed_with) {
                let code = match code {
                    CloseCode::Policy => "1008",
                    CloseCode::Error => "1011",
                    CloseCode::Other => "other",
                };
                write!(formatter, " close_code={code}")?;
            }
        }
        let Some(nova3) = &report.nova3 else {
            return write!(
                formatter,
                " unknown_messages={} unsolicited_commits={}",
                report.unknown_messages, report.unsolicited_commits,
            );
        };
        let ended_by = match evidence.ended_by {
            None => "none",
            Some(Ending::Summary) => "summary",
            Some(Ending::Close) => "close",
        };
        write!(
            formatter,
            " ended_by={ended_by} unknown_messages={} schema_errors={} stale_results={} last_final_ms={} drain_ms={}",
            report.unknown_messages,
            nova3.schema_errors,
            nova3.stale_results,
            nova3.last_final_ms,
            evidence.drain_ms,
        )
    }
}
