//! Turns the rows of one entry into its usage. The schema already refuses most of what is refused
//! here, but it cannot compare the coverage of an entry with its attempts. Names of providers and
//! models can be older than what Echo offers now.
use std::collections::BTreeMap;

use rusqlite::{types::ValueRef, Connection, Row, Statement};
use uuid::{Uuid, Variant, Version};

use super::super::UsageCoverage;
use crate::services::dictation::usage::{MAX_ATTEMPTS, MAX_LOCAL_CORRECTIONS};
use crate::storage::{record_validation, StorageError, StorageResult};

/// The kinds of quantity that can be added up, each on its own. Some are parts of others.
pub(super) const AMOUNTS: [&str; 14] = [
    "submitted_samples_16khz",
    "submitted_ms",
    "reported_ms",
    "billable_ms",
    "stream_elapsed_ms",
    "effective_terms",
    "input_tokens",
    "cached_input_tokens",
    "cache_write_tokens",
    "output_tokens",
    "billable_output_tokens",
    "audio_input_tokens",
    "text_input_tokens",
    "text_output_tokens",
];
/// The kinds that say how one attempt is billed. Their sum means nothing.
const TERMS: [&str; 3] = ["minimum_ms", "stream_minimum_ms", "increment_ms"];

/// The most bytes of a name, an ID or a time.
const MAX_NAME: usize = 128;

/// What `Decoder::entry` reads, in this order.
pub(super) const COLUMNS: &str =
    "id,created_at,julianday(created_at),duration_ms,provider_id,provider_model,
     hosted_provider_id,speech_coverage,correction_coverage,correction_state";

/// What one entry used, as it was saved and later completed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EntryUsage {
    pub id: String,
    pub created_at: String,
    /// The length of the recording, however often and to whom it was sent.
    pub recorded_ms: u64,
    /// Who wrote the text, with its model.
    pub provider: String,
    pub model: Option<String>,
    /// The provider that failed before a local model wrote the text.
    pub fallback_from: Option<String>,
    pub speech: UsageCoverage,
    pub correction: UsageCoverage,
    /// disabled, skipped, attempted or unknown.
    pub correction_state: &'static str,
    /// In the order of their IDs.
    pub attempts: Vec<AttemptUsage>,
}

/// One request, RUN or live connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttemptUsage {
    pub id: Uuid,
    pub group: UsageGroup,
    /// By kind. One that is not here does not apply or was never noted.
    pub units: BTreeMap<&'static str, UsageQuantity>,
}

/// Everything that can decide the price of an attempt but its quantities. All words are those of the
/// tables.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UsageGroup {
    pub stage: &'static str,
    pub provider: String,
    pub model: String,
    pub mode: &'static str,
    pub purpose: &'static str,
    pub multilingual: Option<bool>,
    pub training_opt_out: Option<bool>,
    pub remove_fillers: Option<bool>,
    pub outcome: &'static str,
    /// Says nothing about the outcome, nor the outcome about it.
    pub charge_state: &'static str,
}

/// `value` is `None` exactly when `source` is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UsageQuantity {
    pub source: &'static str,
    pub value: Option<u64>,
}

impl EntryUsage {
    pub(super) fn has(&self, group: &UsageGroup) -> bool {
        self.attempts.iter().any(|attempt| attempt.group == *group)
    }

    fn read(row: &Row) -> Option<Self> {
        let at = |column: usize| row.get_ref(column).ok();
        let created_at = name(at(1)?)?;
        // Only an instant that both can read has a place in History.
        record_validation::validate_rfc3339(&created_at).ok()?;
        at(2)?.as_f64().ok()?;
        let provider = name(at(4)?)?;
        let fallback_from = optional(at(6)?, name)?;
        // A local model finished for a hosted one, which need not be offered any more.
        if (fallback_from.as_deref()).is_some_and(|from| provider != "local" || from == "local") {
            return None;
        }
        let (speech, correction, correction_state) = match [at(7)?, at(8)?, at(9)?] {
            // An entry without usage.
            [ValueRef::Null, ValueRef::Null, ValueRef::Null] => (
                UsageCoverage::Unmeasured,
                UsageCoverage::Unmeasured,
                "unknown",
            ),
            [speech, correction, state] => (
                coverage(speech)?,
                coverage(correction)?,
                word(state, &["disabled", "skipped", "attempted", "unknown"])?,
            ),
        };
        Some(Self {
            id: name(at(0)?)?,
            created_at,
            recorded_ms: amount(at(3)?)?,
            provider,
            model: optional(at(5)?, name)?,
            fallback_from,
            speech,
            correction,
            correction_state,
            attempts: vec![],
        })
    }

    /// Whether the coverage can be true next to these attempts. One that was lost leaves its stage
    /// incomplete.
    fn is_consistent(&self) -> bool {
        let stage = |stage| {
            let outcomes = (self.attempts.iter())
                .filter(move |attempt| attempt.group.stage == stage)
                .map(|attempt| attempt.group.outcome);
            (
                outcomes.clone().next().is_none(),
                outcomes.clone().all(|outcome| outcome != "pending"),
            )
        };
        let (no_speech, speech_ended) = stage("speech");
        let (no_correction, correction_ended) = stage("correction");
        let speech = match self.speech {
            UsageCoverage::Complete => speech_ended,
            UsageCoverage::Incomplete => true,
            UsageCoverage::Unmeasured => no_speech,
        };
        speech
            && match (self.correction_state, self.correction) {
                ("disabled" | "skipped", UsageCoverage::Complete)
                | ("unknown", UsageCoverage::Unmeasured) => no_correction,
                ("attempted", UsageCoverage::Complete) => !no_correction && correction_ended,
                ("attempted", UsageCoverage::Incomplete) => true,
                _ => false,
            }
    }
}

impl UsageGroup {
    /// From the second column on.
    fn read(row: &Row) -> Option<Self> {
        let at = |column: usize| row.get_ref(column).ok();
        let group = Self {
            stage: word(at(1)?, &["speech", "correction"])?,
            provider: name(at(2)?)?,
            model: name(at(3)?)?,
            mode: word(at(4)?, &["regular", "local", "live", "final"])?,
            purpose: word(
                at(5)?,
                &[
                    "segment", "repair", "whole", "fallback", "stream", "preview", "final",
                ],
            )?,
            outcome: word(
                at(6)?,
                &["pending", "succeeded", "failed", "timeout", "canceled"],
            )?,
            charge_state: word(at(7)?, &["free", "possible", "confirmed", "unknown"])?,
            multilingual: optional(at(8)?, choice)?,
            training_opt_out: optional(at(9)?, choice)?,
            remove_fillers: optional(at(10)?, choice)?,
        };
        group.is_possible().then_some(group)
    }

    /// The rules for a dispatch and its charge, as in the schema.
    fn is_possible(&self) -> bool {
        let local = self.provider == "local";
        let dispatch = match (self.stage, self.mode, self.purpose) {
            ("speech", "regular" | "local", "segment" | "repair" | "whole" | "fallback")
            | ("speech", "live", "stream") => local == (self.mode == "local"),
            ("correction", "live", "preview" | "final") | ("correction", "final", "final") => true,
            _ => false,
        };
        dispatch && local == (self.charge_state == "free")
    }
}

/// The statements for the attempts of an entry, for the quantities of an attempt, and for whether an
/// entry has quantities without their attempt.
pub(super) struct Decoder<'c> {
    attempts: Statement<'c>,
    units: Statement<'c>,
    orphans: Statement<'c>,
}

impl<'c> Decoder<'c> {
    pub(super) fn new(connection: &'c Connection) -> StorageResult<Self> {
        Ok(Self {
            attempts: connection.prepare(
                "SELECT attempt_id,stage,provider,model,mode,purpose,outcome,charge_state,
                        multilingual,training_opt_out,remove_fillers
                 FROM transcript_usage_attempts WHERE transcript_id=?1 ORDER BY attempt_id",
            )?,
            units: connection.prepare(
                "SELECT kind,value,source FROM transcript_usage_units
                 WHERE transcript_id=?1 AND attempt_id=?2",
            )?,
            orphans: connection.prepare(
                "SELECT 1 FROM transcript_usage_units u
                 WHERE transcript_id=?1 AND NOT EXISTS (
                   SELECT 1 FROM transcript_usage_attempts a
                   WHERE a.transcript_id=u.transcript_id AND a.attempt_id=u.attempt_id)",
            )?,
        })
    }

    /// The entry in `row`, which starts with `COLUMNS`, with all its attempts.
    pub(super) fn entry(&mut self, row: &Row) -> StorageResult<EntryUsage> {
        let mut entry = EntryUsage::read(row).ok_or(StorageError::Validation("usage.entry"))?;
        let (mut speech, mut corrections) = (MAX_ATTEMPTS, MAX_LOCAL_CORRECTIONS);
        let mut rows = self.attempts.query([&entry.id])?;
        while let Some(row) = rows.next()? {
            let refused = StorageError::Validation("usage.attempt");
            let read = attempt_id(row.get_ref(0)?).zip(UsageGroup::read(row));
            let Some((id, group)) = read else {
                return Err(refused);
            };
            let left = match group.stage {
                "speech" => &mut speech,
                _ => &mut corrections,
            };
            *left = left.checked_sub(1).ok_or(refused)?;
            let units = units(&mut self.units, &entry.id, id)?;
            entry.attempts.push(AttemptUsage { id, group, units });
        }
        if !entry.is_consistent() {
            return Err(StorageError::Validation("usage.coverage"));
        }
        if self.orphans.exists([&entry.id])? {
            return Err(StorageError::Validation("usage.units"));
        }
        Ok(entry)
    }
}

fn units(
    statement: &mut Statement,
    entry: &str,
    attempt: Uuid,
) -> StorageResult<BTreeMap<&'static str, UsageQuantity>> {
    let mut units = BTreeMap::new();
    let mut rows = statement.query([entry, &attempt.to_string()])?;
    while let Some(row) = rows.next()? {
        let [kind, value, source] = [row.get_ref(0)?, row.get_ref(1)?, row.get_ref(2)?];
        let kind = word(kind, &AMOUNTS).or_else(|| word(kind, &TERMS));
        let (kind, quantity) = kind
            .zip(quantity(value, source))
            .ok_or(StorageError::Validation("usage.units"))?;
        units.insert(kind, quantity);
    }
    Ok(units)
}

fn quantity(value: ValueRef, source: ValueRef) -> Option<UsageQuantity> {
    let source = word(source, &["reported", "measured", "inferred", "unavailable"])?;
    let value = optional(value, amount)?;
    (value.is_none() == (source == "unavailable")).then_some(UsageQuantity { source, value })
}

/// The one of `known` that is stored. Nothing is copied, and no other word gets any further.
fn word(value: ValueRef, known: &[&'static str]) -> Option<&'static str> {
    let ValueRef::Text(stored) = value else {
        return None;
    };
    (known.iter().copied()).find(|word| word.as_bytes() == stored)
}

fn coverage(value: ValueRef) -> Option<UsageCoverage> {
    use UsageCoverage::{Complete, Incomplete, Unmeasured};
    let known = [Complete, Incomplete, Unmeasured];
    let stored = word(value, &known.map(UsageCoverage::as_str))?;
    known.into_iter().find(|known| known.as_str() == stored)
}

/// A text that is short enough to be copied.
fn name(value: ValueRef) -> Option<String> {
    match value {
        ValueRef::Text(stored) if (1..=MAX_NAME).contains(&stored.len()) => {
            std::str::from_utf8(stored).ok().map(str::to_owned)
        }
        _ => None,
    }
}

/// A random UUID in the one way that Echo writes it.
fn attempt_id(value: ValueRef) -> Option<Uuid> {
    let stored = value.as_str().ok()?;
    Uuid::try_parse(stored).ok().filter(|id| {
        id.get_version() == Some(Version::Random)
            && id.get_variant() == Variant::RFC4122
            && id.to_string() == stored
    })
}

fn amount(value: ValueRef) -> Option<u64> {
    match value {
        ValueRef::Integer(stored) => u64::try_from(stored).ok(),
        _ => None,
    }
}

fn choice(value: ValueRef) -> Option<bool> {
    match value {
        ValueRef::Integer(0) => Some(false),
        ValueRef::Integer(1) => Some(true),
        _ => None,
    }
}

/// `Some(None)` for a stored null, and `None` when `read` refuses anything else.
fn optional<T>(value: ValueRef, read: impl FnOnce(ValueRef) -> Option<T>) -> Option<Option<T>> {
    match value {
        ValueRef::Null => Some(None),
        value => read(value).map(Some),
    }
}
