//! The usage that is written with a new History entry. Its tables are in `database`. It holds
//! counts, choices and fixed names, never audio, text, keys or replies.
use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use uuid::{Uuid, Variant, Version};

use super::TranscriptRecord;
use crate::providers::{groq, live, ProviderId};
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

    /// The most that `attempts` can prove about the speech of `record`. `live` says that the
    /// recording was made for a live session.
    pub(crate) fn of(record: &TranscriptRecord, live: bool, attempts: &[UsageAttempt]) -> Self {
        let local = record.provider_id == "local";
        let settled = attempts.iter().all(|attempt| attempt.outcome != "pending");
        // Text needs an attempt of the engine that wrote it. A Hosted recording without speech can
        // have sent nothing, for example when its key could not be read. Live text exists only
        // after the final answer of the provider, or of the local model that took over.
        let wrote = |attempt: &UsageAttempt| {
            attempt.hosted.is_none() == local && (!live || attempt.outcome == "succeeded")
        };
        let explained =
            attempts.iter().any(wrote) || (!live && !local && record.insertion_mode == "failed");
        if settled && explained {
            Self::Complete
        } else {
            Self::Incomplete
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

/// Which part of a recording was sent, that it was streamed while it was made, or that a local
/// engine replaced a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UsagePurpose {
    Segment,
    Repair,
    Whole,
    Stream,
    Fallback,
}

impl UsagePurpose {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Repair => "repair",
            Self::Whole => "whole",
            Self::Stream => "stream",
            Self::Fallback => "fallback",
        }
    }
}

/// One complete RUN that a local engine was sent, or one request that Echo gave to its HTTP client
/// for a provider, or one live connection that it asked a provider for.
#[derive(Clone)]
pub(crate) struct UsageAttempt {
    pub id: Uuid,
    pub model: &'static str,
    pub purpose: UsagePurpose,
    /// The word the table keeps: pending, succeeded, failed, timeout or canceled.
    pub outcome: &'static str,
    /// `None` when the audio was not in the layout Echo writes, and for a stream until it ends.
    /// Then it is what is known to have left, which can be zero although more was on its way.
    pub samples: Option<u64>,
    /// `None` for a local engine.
    pub hosted: Option<HostedUsage>,
}

/// What only a request to a provider has.
#[derive(Clone, Copy)]
pub(crate) struct HostedUsage {
    pub provider: ProviderId,
    /// A choice this provider does not have is `None`.
    pub multilingual: Option<bool>,
    pub training_opt_out: Option<bool>,
    pub remove_fillers: Option<bool>,
    /// The Phrasebook terms in the request, or `None` when they were not counted.
    pub terms: Option<usize>,
    /// How long the connection of a stream was open. `None` when Echo never saw it open, or it
    /// still is.
    pub stream_elapsed_ms: Option<u64>,
    pub reported: UsageReport,
}

/// What a reply says about its own usage. A number that it lacks, or that cannot be right, is
/// `None` and never zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageReport {
    pub ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Parts of `input_tokens`, never an addition to it.
    pub audio_input_tokens: Option<u64>,
    pub text_input_tokens: Option<u64>,
}

impl UsageReport {
    /// Whether the known parts of the input are no more than all of it. An unknown number
    /// contradicts nothing.
    pub(crate) fn parts_fit(&self) -> bool {
        let [audio, text] = [self.audio_input_tokens, self.text_input_tokens];
        let parts = audio.unwrap_or(0).checked_add(text.unwrap_or(0));
        self.input_tokens
            .is_none_or(|all| parts.is_some_and(|parts| parts <= all))
    }

    /// Whether `provider` can have given these numbers together and the database can hold them.
    pub(crate) fn can_come_from(&self, provider: ProviderId) -> bool {
        let tokens = [
            self.input_tokens,
            self.output_tokens,
            self.audio_input_tokens,
            self.text_input_tokens,
        ];
        let (timed, counted) = (self.ms.is_some(), tokens.iter().any(Option::is_some));
        let given = match provider {
            ProviderId::GroqWhisperTurbo | ProviderId::ElevenLabsScribeV3 => !timed && !counted,
            ProviderId::DeepgramNova3 => !counted,
            ProviderId::OpenAiTranscribe => !(timed && counted),
        };
        let mut known = tokens.into_iter().chain([self.ms]).flatten();
        given && self.parts_fit() && known.all(|value| i64::try_from(value).is_ok())
    }
}

impl HostedUsage {
    pub(crate) const fn new(provider: ProviderId) -> Self {
        Self {
            provider,
            multilingual: None,
            training_opt_out: None,
            remove_fillers: None,
            terms: None,
            stream_elapsed_ms: None,
            reported: UsageReport {
                ms: None,
                input_tokens: None,
                output_tokens: None,
                audio_input_tokens: None,
                text_input_tokens: None,
            },
        }
    }

    /// Whether these are the choices a request has, or with `stream` a live connection.
    fn has_own_choices(&self, stream: bool) -> bool {
        let nova = self.provider == ProviderId::DeepgramNova3;
        let scribe = self.provider == ProviderId::ElevenLabsScribeV3;
        self.multilingual.is_some() == (nova || (scribe && stream))
            && self.training_opt_out.is_some() == nova
            && self.remove_fillers.is_some() == scribe
    }
}

/// The model that `provider` has for a live session, if it has one.
const fn live_model(provider: ProviderId) -> Option<&'static str> {
    match provider {
        ProviderId::ElevenLabsScribeV3 => Some(live::scribe::MODEL),
        ProviderId::DeepgramNova3 => Some(live::deepgram::MODEL),
        ProviderId::GroqWhisperTurbo | ProviderId::OpenAiTranscribe => None,
    }
}

impl UsageAttempt {
    /// Whether this is what one request of a Regular recording can be. With a local fallback, each
    /// piece is sent once and nothing else is.
    fn is_request(&self, hosted: &HostedUsage, fell_back: bool) -> bool {
        use UsagePurpose::*;
        self.model == hosted.provider.model()
            && (self.purpose == Segment || (!fell_back && matches!(self.purpose, Repair | Whole)))
            && self.samples != Some(0)
            && hosted.stream_elapsed_ms.is_none()
            && hosted.has_own_choices(false)
    }

    /// Whether this is what one live connection can be. Its quantities are known once it is over,
    /// and nothing can leave or be answered before it is open.
    fn is_stream(&self, hosted: &HostedUsage) -> bool {
        let reported = hosted.reported.ms.is_some();
        let quantities = match (self.outcome, self.samples, hosted.stream_elapsed_ms) {
            ("pending", samples, elapsed) => samples.is_none() && elapsed.is_none() && !reported,
            (_, None, _) => false,
            (outcome, Some(samples), None) => outcome != "succeeded" && samples == 0 && !reported,
            (_, Some(samples), Some(ms)) => [samples, ms].iter().all(|n| i64::try_from(*n).is_ok()),
        };
        live_model(hosted.provider) == Some(self.model)
            && self.purpose == UsagePurpose::Stream
            && quantities
            && hosted.has_own_choices(true)
    }

    /// Every quantity that applies, with where a known value comes from.
    fn units(&self) -> Vec<(&'static str, &'static str, Option<u64>)> {
        let mut units = vec![("submitted_samples_16khz", "measured", self.samples)];
        let Some(hosted) = &self.hosted else {
            return units;
        };
        let reported = &hosted.reported;
        let minimum = (hosted.provider == ProviderId::GroqWhisperTurbo).then_some(groq::MINIMUM_MS);
        units.extend([
            (
                "effective_terms",
                "measured",
                hosted.terms.map(|terms| terms as u64),
            ),
            ("minimum_ms", "inferred", minimum),
            ("increment_ms", "inferred", None),
            ("billable_ms", "reported", None),
            ("reported_ms", "reported", reported.ms),
        ]);
        if hosted.provider == ProviderId::OpenAiTranscribe {
            units.extend([
                ("input_tokens", "reported", reported.input_tokens),
                ("output_tokens", "reported", reported.output_tokens),
                (
                    "audio_input_tokens",
                    "reported",
                    reported.audio_input_tokens,
                ),
                ("text_input_tokens", "reported", reported.text_input_tokens),
            ]);
        }
        if self.purpose == UsagePurpose::Stream {
            units.extend([
                ("stream_minimum_ms", "inferred", None),
                ("stream_elapsed_ms", "measured", hosted.stream_elapsed_ms),
            ]);
        }
        units
    }
}

pub(crate) struct UsageSnapshot {
    pub speech: UsageCoverage,
    pub correction: UsageCorrection,
    pub attempts: Vec<UsageAttempt>,
}

impl UsageSnapshot {
    /// Whether this can be the usage of `record`, which `live` says was made for a live session.
    /// An entry is saved without usage rather than with wrong usage.
    pub(crate) fn is_valid(&self, record: &TranscriptRecord, live: bool) -> bool {
        use UsagePurpose::*;
        let attempts = &self.attempts;
        let local = record.provider_id == "local";
        let fell_back = record.fallback_from.is_some();
        // The provider that was chosen for the recording, whoever wrote its text.
        let provider = record.fallback_from.as_ref().unwrap_or(&record.provider_id);
        let provider = ProviderId::try_from(provider.as_str()).ok();
        // A recording keeps its model through every retry, and History accepts only the models
        // Echo has.
        let entry_model = |model| record.provider_model.as_deref() == Some(model);
        // A live session has a provider with a live model, also when it never got to connect.
        let live_entry = provider
            .and_then(live_model)
            .is_some_and(|model| local || entry_model(model));
        let ids: BTreeSet<_> = attempts.iter().map(|attempt| attempt.id).collect();
        let hosted = attempts.iter().filter(|attempt| attempt.hosted.is_some());
        let most = UsageCoverage::of(record, live, attempts);
        attempts.len() <= MAX_ATTEMPTS
            && ids.len() == attempts.len()
            // A live session connects once, and only a local engine works after it.
            && (!live || (live_entry && hosted.count() <= 1))
            && attempts.iter().all(|attempt| {
                attempt.id.get_version() == Some(Version::Random)
                    && attempt.id.get_variant() == Variant::RFC4122
                    && ["pending", "succeeded", "failed", "timeout", "canceled"]
                        .contains(&attempt.outcome)
                    && match &attempt.hosted {
                        None => {
                            local
                                && entry_model(attempt.model)
                                && match attempt.purpose {
                                    Segment | Repair | Whole => !fell_back,
                                    Fallback => fell_back,
                                    Stream => false,
                                }
                                && attempt.outcome != "timeout"
                                && (attempt.samples)
                                    .is_some_and(|samples| (1..=MAX_SAMPLES).contains(&samples))
                        }
                        Some(hosted) => {
                            provider == Some(hosted.provider)
                                && (local || entry_model(attempt.model))
                                && if live {
                                    attempt.is_stream(hosted)
                                } else {
                                    attempt.is_request(hosted, local)
                                }
                                && hosted.reported.can_come_from(hosted.provider)
                        }
                    }
            })
            && (self.speech == most
                || (self.speech, most) == (UsageCoverage::Incomplete, UsageCoverage::Complete))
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
        "INSERT INTO transcript_usage_attempts(transcript_id,attempt_id,stage,provider,model,mode,purpose,outcome,charge_state,multilingual,training_opt_out,remove_fillers)
         VALUES(?1,?2,'speech',?3,?4,?5,?6,?7,?8,?9,?10,?11)",
    )?;
    let mut units = connection.prepare(
        "INSERT INTO transcript_usage_units(transcript_id,attempt_id,kind,value,source)
         VALUES(?1,?2,?3,?4,?5)",
    )?;
    for attempt in &usage.attempts {
        let attempt_id = attempt.id.to_string();
        let hosted = attempt.hosted.as_ref();
        // Only the provider knows whether it charged for a request, whatever came of it.
        let (provider, mode, charge) = match hosted {
            Some(hosted) if attempt.purpose == UsagePurpose::Stream => {
                (hosted.provider.as_str(), "live", "possible")
            }
            Some(hosted) => (hosted.provider.as_str(), "regular", "possible"),
            None => ("local", "local", "free"),
        };
        attempts.insert(params![
            id,
            attempt_id,
            provider,
            attempt.model,
            mode,
            attempt.purpose.as_str(),
            attempt.outcome,
            charge,
            hosted.and_then(|hosted| hosted.multilingual),
            hosted.and_then(|hosted| hosted.training_opt_out),
            hosted.and_then(|hosted| hosted.remove_fillers)
        ])?;
        for (kind, source, value) in attempt.units() {
            let source = value.map_or("unavailable", |_| source);
            units.insert(params![id, attempt_id, kind, value, source])?;
        }
    }
    Ok(())
}
