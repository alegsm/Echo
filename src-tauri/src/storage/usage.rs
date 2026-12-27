//! The usage that is written with a new History entry. Its tables are in `database`. It holds
//! counts, choices and fixed names, never audio, text, keys or replies.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "nothing in Echo shows usage yet, only tests read it"
    )
)]
mod read;
mod reconcile;

use std::collections::BTreeSet;

use rusqlite::{params, Connection, Statement};
use uuid::{Uuid, Variant, Version};

pub(crate) use read::{
    AttemptUsage, EntryUsage, GroupTotals, KindTotals, KnownTotal, UsageGroup, UsageQuantity,
    UsageTotals,
};
pub(super) use reconcile::Receipts;
pub(crate) use reconcile::Reconciliation;

use super::TranscriptRecord;
use crate::providers::{groq, live, ProviderId};
use crate::services::dictation::usage::{CorrectionStarts, MAX_ATTEMPTS, MAX_LOCAL_CORRECTIONS};
use crate::services::polish::{HostedModel, ModelId};

/// The longest audio a local engine takes at once, in samples.
const MAX_SAMPLES: u64 = 976_000;

/// How complete the evidence is. It says nothing about the amount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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

    fn known(complete: bool) -> Self {
        if complete {
            Self::Complete
        } else {
            Self::Incomplete
        }
    }
}

/// What an entry itself says about the attempts that its speech needs.
#[derive(Clone, Copy)]
pub(crate) struct SpeechBasis {
    local: bool,
    live: bool,
    failed: bool,
}

/// What decides, together with the attempts of an entry, how complete their evidence is. It is
/// fixed when the entry is saved. What is lost by then stays lost.
#[derive(Clone, Copy)]
pub(crate) struct UsageBasis {
    pub speech: SpeechBasis,
    pub speech_lost: bool,
    pub correction: UsageCorrection,
    /// Whether a local model was sent a draft, also when that request is lost.
    pub previewed: bool,
}

/// The attempts that an entry was saved with, by stage, whether they had ended or not.
pub(crate) struct UsageMembers {
    pub speech: BTreeSet<Uuid>,
    pub corrections: BTreeSet<Uuid>,
}

impl SpeechBasis {
    /// `live` says that the recording of `record` was made for a live session.
    pub(crate) fn of(record: &TranscriptRecord, live: bool) -> Self {
        Self {
            local: record.provider_id == "local",
            live,
            failed: record.insertion_mode == "failed",
        }
    }

    /// The most that attempts can prove about the speech, from the `end` of each.
    fn coverage<'a>(self, attempts: impl IntoIterator<Item = (bool, &'a str)>) -> UsageCoverage {
        let Self {
            local,
            live,
            failed,
        } = self;
        // Text needs an attempt of the engine that wrote it. A Hosted recording without speech can
        // have sent nothing, for example when its key could not be read. Live text exists only
        // after the final answer of the provider, or of the local model that took over.
        let mut explained = !live && !local && failed;
        for (by_local, outcome) in attempts {
            if outcome == "pending" {
                return UsageCoverage::Incomplete;
            }
            explained |= by_local == local && (!live || outcome == "succeeded");
        }
        UsageCoverage::known(explained)
    }
}

impl UsageBasis {
    /// The same, less what is lost.
    pub(crate) fn speech_coverage<'a>(
        &self,
        attempts: impl IntoIterator<Item = (bool, &'a str)>,
    ) -> UsageCoverage {
        UsageCoverage::known(
            !self.speech_lost && self.speech.coverage(attempts) == UsageCoverage::Complete,
        )
    }
}

/// What is known about AI Correction. The first two prove that it made no request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UsageCorrection {
    Disabled,
    Skipped,
    /// A request for a correction started. `lost` says that one of them, or how it ended, could
    /// not be noted.
    Attempted {
        lost: bool,
    },
    #[default]
    Unknown,
}

impl UsageCorrection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Skipped => "skipped",
            Self::Attempted { .. } => "attempted",
            Self::Unknown => "unknown",
        }
    }

    /// `outcomes` are those of the corrections that were noted.
    fn coverage<'a>(self, outcomes: impl IntoIterator<Item = &'a str>) -> UsageCoverage {
        match self {
            Self::Disabled | Self::Skipped => UsageCoverage::Complete,
            Self::Attempted { lost } => UsageCoverage::known(
                !lost && outcomes.into_iter().all(|outcome| outcome != "pending"),
            ),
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

/// A kind of quantity, where a known value comes from, and the value.
type Unit = (&'static str, &'static str, Option<u64>);

/// What the row of an attempt says from its start on. Only its outcome and its quantities can
/// change after that.
struct Dispatched {
    stage: &'static str,
    provider: &'static str,
    model: &'static str,
    mode: &'static str,
    purpose: &'static str,
    /// Only the provider knows whether it charged for a request, whatever came of it.
    charge: &'static str,
    multilingual: Option<bool>,
    training_opt_out: Option<bool>,
    remove_fillers: Option<bool>,
}

impl Dispatched {
    /// Runs a statement that takes the entry, the attempt, these columns in this order and the
    /// outcome, and that changes one row.
    fn write(
        &self,
        statement: &mut Statement,
        id: &str,
        attempt_id: &str,
        outcome: &str,
    ) -> rusqlite::Result<()> {
        expect_one(statement.execute(params![
            id,
            attempt_id,
            self.stage,
            self.provider,
            self.model,
            self.mode,
            self.purpose,
            self.charge,
            self.multilingual,
            self.training_opt_out,
            self.remove_fillers,
            outcome
        ])?)
    }
}

/// SQLite can skip a row without an error.
fn expect_one(changed: usize) -> rusqlite::Result<()> {
    match changed {
        1 => Ok(()),
        _ => Err(rusqlite::Error::StatementChangedRows(changed)),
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
    /// Whether a local engine got it, and its outcome.
    pub(crate) fn end(&self) -> (bool, &'static str) {
        (self.hosted.is_none(), self.outcome)
    }

    /// Whether one attempt can be like this, whichever entry it belongs to.
    fn is_possible(&self) -> bool {
        let quantities = match &self.hosted {
            None => {
                self.outcome != "timeout"
                    && (self.samples).is_some_and(|samples| (1..=MAX_SAMPLES).contains(&samples))
            }
            Some(hosted) => {
                hosted.reported.can_come_from(hosted.provider)
                    && match self.purpose {
                        UsagePurpose::Stream => self.is_stream(hosted),
                        _ => self.is_request(hosted),
                    }
            }
        };
        quantities
            && ["pending", "succeeded", "failed", "timeout", "canceled"].contains(&self.outcome)
    }

    fn dispatched(&self) -> Dispatched {
        let hosted = self.hosted.as_ref();
        let (provider, mode, charge) = match hosted {
            Some(hosted) if self.purpose == UsagePurpose::Stream => {
                (hosted.provider.as_str(), "live", "possible")
            }
            Some(hosted) => (hosted.provider.as_str(), "regular", "possible"),
            None => ("local", "local", "free"),
        };
        Dispatched {
            stage: "speech",
            provider,
            model: self.model,
            mode,
            purpose: self.purpose.as_str(),
            charge,
            multilingual: hosted.and_then(|hosted| hosted.multilingual),
            training_opt_out: hosted.and_then(|hosted| hosted.training_opt_out),
            remove_fillers: hosted.and_then(|hosted| hosted.remove_fillers),
        }
    }

    /// Whether this is what one request of a Regular recording can be.
    fn is_request(&self, hosted: &HostedUsage) -> bool {
        use UsagePurpose::*;
        self.model == hosted.provider.model()
            && matches!(self.purpose, Segment | Repair | Whole)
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
    fn units(&self) -> Vec<Unit> {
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

/// Which text a model was sent: a draft while the user spoke, or the final text or a part of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CorrectionPurpose {
    Preview,
    Final,
}

impl CorrectionPurpose {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Preview => "preview",
            Self::Final => "final",
        }
    }
}

/// The model that a correction went to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CorrectionRequest {
    /// The final text, for a model that gets nothing else.
    Hosted(HostedModel),
    /// All of a draft or the final text, for a model that gets both.
    HostedLive(HostedModel, CorrectionPurpose),
    Local(ModelId, CorrectionPurpose),
}

impl CorrectionRequest {
    /// The company of a hosted model, as usage names it.
    pub(crate) fn provider(self) -> &'static str {
        match self {
            Self::Hosted(model) | Self::HostedLive(model, _) => model.provider_name(),
            Self::Local(..) => "local",
        }
    }

    pub(crate) fn model(self) -> &'static str {
        match self {
            Self::Hosted(model) | Self::HostedLive(model, _) => model.id(),
            Self::Local(model, _) => model.id(),
        }
    }

    pub(crate) const fn hosted(self) -> Option<HostedModel> {
        match self {
            Self::Hosted(model) | Self::HostedLive(model, _) => Some(model),
            Self::Local(..) => None,
        }
    }

    const fn purpose(self) -> CorrectionPurpose {
        match self {
            Self::Hosted(_) => CorrectionPurpose::Final,
            Self::HostedLive(_, purpose) | Self::Local(_, purpose) => purpose,
        }
    }
}

/// One request to a model that corrects text.
#[derive(Clone)]
pub(crate) struct CorrectionAttempt {
    pub id: Uuid,
    pub request: CorrectionRequest,
    /// The same words as for speech.
    pub outcome: &'static str,
    pub reported: CorrectionReport,
}

/// What a reply of a correction model says about its own usage, in tokens. A number that it lacks, or
/// that cannot be right, is `None` and never zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CorrectionReport {
    pub input: Option<u64>,
    /// A part of `input`, except for Haiku, which counts it apart.
    pub cached_input: Option<u64>,
    /// Only Haiku reports it, apart from `input`.
    pub cache_write: Option<u64>,
    /// Hidden reasoning included, where the provider says so.
    pub output: Option<u64>,
}

impl CorrectionReport {
    /// Whether the cached input is no more than the whole input it is a part of. An unknown number
    /// contradicts nothing. `model` is `None` for a local one.
    pub(crate) fn cached_fits(&self, model: Option<HostedModel>) -> bool {
        match (model, self.input, self.cached_input) {
            (Some(HostedModel::Haiku), ..) => true,
            (_, Some(all), Some(cached)) => cached <= all,
            _ => true,
        }
    }
}

impl CorrectionAttempt {
    /// Whether one request can have ended like this. Only a reply that was read reports anything.
    fn is_possible(&self) -> bool {
        let reported = &self.reported;
        let numbers = [
            reported.input,
            reported.cached_input,
            reported.cache_write,
            reported.output,
        ];
        let read = match self.outcome {
            "succeeded" | "failed" => true,
            "pending" | "timeout" | "canceled" => false,
            _ => return false,
        };
        let mut known = numbers.into_iter().flatten();
        (read || *reported == CorrectionReport::default())
            && (self.request.hosted() == Some(HostedModel::Haiku) || reported.cache_write.is_none())
            && reported.cached_fits(self.request.hosted())
            && known.all(|value| i64::try_from(value).is_ok())
    }

    /// A recording whose drafts were corrected while the user spoke says so on every correction. A
    /// hosted model has that from its request, and a local one from whether it was sent a draft.
    fn dispatched(&self, previewed: bool) -> Dispatched {
        let live = match self.request {
            CorrectionRequest::Hosted(_) => false,
            CorrectionRequest::HostedLive(..) => true,
            CorrectionRequest::Local(..) => previewed,
        };
        Dispatched {
            stage: "correction",
            provider: self.request.provider(),
            model: self.request.model(),
            mode: if live { "live" } else { "final" },
            purpose: self.request.purpose().as_str(),
            charge: match self.request {
                CorrectionRequest::Hosted(_) | CorrectionRequest::HostedLive(..) => "possible",
                CorrectionRequest::Local(..) => "free",
            },
            multilingual: None,
            training_opt_out: None,
            remove_fillers: None,
        }
    }

    /// Every quantity that applies, with where a known value comes from.
    fn units(&self) -> Vec<Unit> {
        let reported = &self.reported;
        let model = self.request.hosted();
        // OpenAI and Anthropic bill all output tokens they report. What Groq bills for hidden
        // reasoning is not documented. Nobody bills for a local model.
        let billable = match model {
            Some(HostedModel::Luna | HostedModel::Haiku) => reported.output,
            Some(HostedModel::Gpt) | None => None,
        };
        let mut units = vec![
            ("input_tokens", "reported", reported.input),
            ("cached_input_tokens", "reported", reported.cached_input),
            ("output_tokens", "reported", reported.output),
            ("billable_output_tokens", "inferred", billable),
        ];
        if model == Some(HostedModel::Haiku) {
            units.push(("cache_write_tokens", "reported", reported.cache_write));
        }
        units
    }
}

pub(crate) struct UsageSnapshot {
    pub speech: UsageCoverage,
    pub correction: UsageCorrection,
    /// The speech of the recording.
    pub attempts: Vec<UsageAttempt>,
    pub corrections: Vec<CorrectionAttempt>,
    /// The corrections that started, also those that are lost.
    pub started: CorrectionStarts,
}

impl UsageSnapshot {
    /// Whether `corrections` can belong to one recording that started these. What is lost explains a
    /// missing request, never a wrong one.
    fn corrections_agree(&self, live: bool) -> bool {
        let (corrections, started) = (&self.corrections, self.started);
        let present = match self.correction {
            UsageCorrection::Attempted { lost } => {
                started != CorrectionStarts::Nothing
                    && if lost {
                        started.explain(corrections)
                    } else {
                        started.are_all_in(corrections)
                    }
            }
            _ => started == CorrectionStarts::Nothing && corrections.is_empty(),
        };
        present
            && corrections.len() <= MAX_LOCAL_CORRECTIONS
            // No local model gets the drafts of a live session.
            && !(live && started.drafted_locally())
            && corrections.iter().all(CorrectionAttempt::is_possible)
    }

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
        let corrections = &self.corrections;
        let ids: BTreeSet<_> = (attempts.iter().map(|attempt| attempt.id))
            .chain(corrections.iter().map(|attempt| attempt.id))
            .collect();
        let hosted = attempts.iter().filter(|attempt| attempt.hosted.is_some());
        let most = SpeechBasis::of(record, live).coverage(attempts.iter().map(UsageAttempt::end));
        attempts.len() <= MAX_ATTEMPTS
            && ids.len() == attempts.len() + corrections.len()
            && ids.iter().all(|id| {
                id.get_version() == Some(Version::Random) && id.get_variant() == Variant::RFC4122
            })
            && self.corrections_agree(live)
            // A live session connects once, and only a local engine works after it.
            && (!live || (live_entry && hosted.count() <= 1))
            && attempts.iter().all(|attempt| {
                attempt.is_possible()
                    && match &attempt.hosted {
                        None => {
                            local
                                && entry_model(attempt.model)
                                && match attempt.purpose {
                                    Segment | Repair | Whole => !fell_back,
                                    Fallback => fell_back,
                                    Stream => false,
                                }
                        }
                        Some(hosted) => {
                            provider == Some(hosted.provider)
                                && (local || entry_model(attempt.model))
                                // With a local fallback, a Regular recording sends each piece once
                                // and nothing else.
                                && match attempt.purpose {
                                    Stream => live,
                                    Segment => !live,
                                    _ => !live && !local,
                                }
                        }
                    }
            })
            && (self.speech == most
                || (self.speech, most) == (UsageCoverage::Incomplete, UsageCoverage::Complete))
    }
}

/// What became of the usage of an entry that a transaction has just written.
pub(super) enum Attachment {
    Attached,
    /// The entry stays, and nothing of its usage is left.
    Omitted,
    /// The failure took the transaction with it or could not be undone. Nothing of that
    /// transaction may be committed.
    Broken,
}

/// Adds usage to the entry that `transaction` has just written. A failure costs only the usage, if
/// SQLite lets it.
pub(super) fn attach(transaction: &Connection, id: &str, usage: &UsageSnapshot) -> Attachment {
    let mut attached = Attachment::Omitted;
    if transaction.execute_batch("SAVEPOINT entry_usage").is_ok() {
        let saved = insert(transaction, id, usage)
            .and_then(|()| transaction.execute_batch("RELEASE entry_usage"));
        if saved.is_ok() {
            attached = Attachment::Attached;
        } else if transaction
            .execute_batch("ROLLBACK TO entry_usage; RELEASE entry_usage")
            .is_err()
        {
            return Attachment::Broken;
        }
    }
    if transaction.is_autocommit() {
        Attachment::Broken
    } else {
        attached
    }
}

fn insert(connection: &Connection, id: &str, usage: &UsageSnapshot) -> rusqlite::Result<()> {
    let outcomes = usage.corrections.iter().map(|attempt| attempt.outcome);
    expect_one(connection.execute(
        "INSERT INTO transcript_usage(transcript_id,speech_coverage,correction_coverage,correction_state)
         VALUES(?1,?2,?3,?4)",
        params![
            id,
            usage.speech.as_str(),
            usage.correction.coverage(outcomes).as_str(),
            usage.correction.as_str()
        ],
    )?)?;
    let mut attempts = connection.prepare(
        "INSERT INTO transcript_usage_attempts(transcript_id,attempt_id,stage,provider,model,mode,purpose,charge_state,multilingual,training_opt_out,remove_fillers,outcome)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
    )?;
    let mut units = connection.prepare(
        "INSERT INTO transcript_usage_units(transcript_id,attempt_id,kind,value,source)
         VALUES(?1,?2,?3,?4,?5)",
    )?;
    let mut add = |attempt_id: Uuid,
                   start: Dispatched,
                   outcome,
                   quantities: Vec<Unit>|
     -> rusqlite::Result<()> {
        let attempt_id = attempt_id.to_string();
        start.write(&mut attempts, id, &attempt_id, outcome)?;
        for (kind, source, value) in quantities {
            let source = value.map_or("unavailable", |_| source);
            expect_one(units.execute(params![id, attempt_id, kind, value, source])?)?;
        }
        Ok(())
    };
    for attempt in &usage.attempts {
        let start = attempt.dispatched();
        add(attempt.id, start, attempt.outcome, attempt.units())?;
    }
    for attempt in &usage.corrections {
        let start = attempt.dispatched(usage.started.drafted_locally());
        add(attempt.id, start, attempt.outcome, attempt.units())?;
    }
    Ok(())
}
