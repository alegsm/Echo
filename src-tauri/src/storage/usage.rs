//! The usage that is written with a new History entry. Its tables are in `database`.
use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use uuid::{Uuid, Variant, Version};

use super::TranscriptRecord;
use crate::services::dictation::usage::MAX_ATTEMPTS;

/// The longest audio a local engine takes at once, in samples.
const MAX_SAMPLES: u64 = 976_000;

/// How complete the evidence is. It says nothing about the amount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsageCoverage {
    Complete,
    Incomplete,
    Unmeasured,
}

impl UsageCoverage {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::Unmeasured => "unmeasured",
        }
    }
}

/// What is known about AI Correction. The first two prove that it made no request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UsageCorrection {
    Disabled,
    Skipped,
    #[default]
    Unknown,
}

impl UsageCorrection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Skipped => "skipped",
            Self::Unknown => "unknown",
        }
    }

    const fn coverage(self) -> UsageCoverage {
        match self {
            Self::Disabled | Self::Skipped => UsageCoverage::Complete,
            Self::Unknown => UsageCoverage::Unmeasured,
        }
    }
}

/// Which part of a recording a local engine was given, or that it replaced a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsagePurpose {
    Segment,
    Repair,
    Whole,
    Fallback,
}

impl UsagePurpose {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Repair => "repair",
            Self::Whole => "whole",
            Self::Fallback => "fallback",
        }
    }
}

/// One complete RUN that a local engine was sent.
#[derive(Clone)]
pub(crate) struct UsageAttempt {
    pub id: Uuid,
    pub model: &'static str,
    pub purpose: UsagePurpose,
    /// The word the table keeps: pending, succeeded, failed or canceled.
    pub outcome: &'static str,
    pub samples: u64,
}

pub(crate) struct UsageSnapshot {
    pub speech: UsageCoverage,
    pub correction: UsageCorrection,
    pub attempts: Vec<UsageAttempt>,
}

impl UsageSnapshot {
    /// Whether this can be the usage of `record`. An entry is saved without usage rather than with
    /// wrong usage.
    pub(crate) fn is_valid(&self, record: &TranscriptRecord) -> bool {
        let attempts = &self.attempts;
        let local = record.provider_id == "local";
        let fell_back = record.fallback_from.is_some();
        let ids: BTreeSet<_> = attempts.iter().map(|attempt| attempt.id).collect();
        attempts.len() <= MAX_ATTEMPTS
            && ids.len() == attempts.len()
            // Only local engines are measured.
            && (local || attempts.is_empty())
            && attempts.iter().all(|attempt| {
                attempt.id.get_version() == Some(Version::Random)
                    && attempt.id.get_variant() == Variant::RFC4122
                    // A recording keeps its local model through every retry, and History accepts
                    // only the models Echo has.
                    && record.provider_model.as_deref() == Some(attempt.model)
                    && (attempt.purpose == UsagePurpose::Fallback) == fell_back
                    && ["pending", "succeeded", "failed", "canceled"].contains(&attempt.outcome)
                    && (1..=MAX_SAMPLES).contains(&attempt.samples)
            })
            && match self.speech {
                // The hosted requests before a fallback are not measured.
                UsageCoverage::Complete => {
                    !fell_back
                        && !attempts.is_empty()
                        && attempts.iter().all(|attempt| attempt.outcome != "pending")
                }
                UsageCoverage::Incomplete => true,
                UsageCoverage::Unmeasured => !local,
            }
    }
}

/// Adds usage to the entry that `transaction` has just written. If that fails, the entry stays
/// and has no usage. Answers false when the failure took the transaction with it or could not be
/// undone. Nothing of that transaction may be committed then.
pub(super) fn attach(transaction: &Connection, id: &str, usage: &UsageSnapshot) -> bool {
    if transaction.execute_batch("SAVEPOINT entry_usage").is_ok() {
        let saved = insert(transaction, id, usage)
            .and_then(|()| transaction.execute_batch("RELEASE entry_usage"));
        if saved.is_err()
            && transaction
                .execute_batch("ROLLBACK TO entry_usage; RELEASE entry_usage")
                .is_err()
        {
            return false;
        }
    }
    !transaction.is_autocommit()
}

/// `Statement::insert` also fails when SQLite skipped the row without an error.
fn insert(connection: &Connection, id: &str, usage: &UsageSnapshot) -> rusqlite::Result<()> {
    let mut entry = connection.prepare(
        "INSERT INTO transcript_usage(transcript_id,speech_coverage,correction_coverage,correction_state)
         VALUES(?1,?2,?3,?4)",
    )?;
    entry.insert(params![
        id,
        usage.speech.as_str(),
        usage.correction.coverage().as_str(),
        usage.correction.as_str()
    ])?;
    let mut attempts = connection.prepare(
        "INSERT INTO transcript_usage_attempts(transcript_id,attempt_id,stage,provider,model,mode,purpose,outcome,charge_state)
         VALUES(?1,?2,'speech','local',?3,'local',?4,?5,'free')",
    )?;
    let mut units = connection.prepare(
        "INSERT INTO transcript_usage_units(transcript_id,attempt_id,kind,value,source)
         VALUES(?1,?2,'submitted_samples_16khz',?3,'measured')",
    )?;
    for attempt in &usage.attempts {
        let attempt_id = attempt.id.to_string();
        attempts.insert(params![
            id,
            attempt_id,
            attempt.model,
            attempt.purpose.as_str(),
            attempt.outcome
        ])?;
        units.insert(params![id, attempt_id, attempt.samples])?;
    }
    Ok(())
}
