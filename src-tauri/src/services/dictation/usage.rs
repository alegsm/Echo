//! What one recording sent to a provider or to local speech engines, and to the model that corrects
//! its text, kept in memory until its History entry is saved. It holds counts, choices, model names
//! and random IDs, never audio, text, keys or replies.
mod settlement;
mod starts;
#[cfg(test)]
mod starts_tests;

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};

use tokio::{sync::watch, time::Instant};

use settlement::Noted;
pub(crate) use settlement::{Outcomes, Settled, Unsettled};
use starts::Started;
pub(crate) use starts::{CorrectionStarts, MAX_HOSTED_PREVIEWS};

use super::{hosted_wait::HostedWaits, MAX_SEAM_REPAIRS, MAX_SEGMENTS};
use crate::providers::ProviderId;
use crate::services::polish::{HostedModel, ModelId, Notice};
use crate::storage::{
    CorrectionAttempt, CorrectionPurpose, CorrectionReport, CorrectionRequest, HostedUsage,
    SpeechBasis, TranscriptRecord, UsageAttempt, UsageBasis, UsageCorrection, UsageMembers,
    UsagePurpose, UsageReport, UsageSnapshot,
};

/// The most attempts one recording can need. Without a local fallback that is every piece twice,
/// every repair once and the whole recording once. With one it is every piece once at the provider
/// and in two passes of the local model. A live session has one stream in place of the pieces.
pub(crate) const MAX_ATTEMPTS: usize = {
    let ordinary = 2 * MAX_SEGMENTS + MAX_SEAM_REPAIRS + 1;
    let fallback = 3 * MAX_SEGMENTS;
    if ordinary > fallback {
        ordinary
    } else {
        fallback
    }
};

/// The most requests to a local correction model that are kept for one recording. A dictation asks
/// for at most `MAX_SEGMENTS` answers that it keeps, and this holds three times as many. Speech
/// that changes again and again can need more, and then the rest is marked as lost. A hosted model
/// gets far fewer, and `CorrectionStarts` limits those.
pub(crate) const MAX_LOCAL_CORRECTIONS: usize = 3 * MAX_SEGMENTS;

/// The usage of one recording. Its retry, its recovery and its local fallback share it. A
/// measurement never waits for another one: what cannot be noted at once is marked as lost.
#[derive(Clone, Default)]
pub(crate) struct RecordingUsage {
    /// What the start of the recording proved about AI Correction.
    pub correction: UsageCorrection,
    /// The Phrasebook terms that fit into Groq's prompt when the settings were frozen. The prompt
    /// itself no longer tells them apart.
    groq_terms: Option<usize>,
    ledger: Arc<Ledger>,
    /// Where the requests of the admitted job say that they are slow. It is no part of the usage.
    pub waits: HostedWaits,
}

/// Speech and correction are apart, so what one of them loses says nothing about the other.
#[derive(Default)]
struct Ledger {
    speech: Attempts<UsageAttempt>,
    /// The workers of local engines that may be writing a RUN, which is noted only once all of it
    /// is written.
    sending: AtomicUsize,
    corrections: Attempts<CorrectionAttempt>,
    /// The corrections that were sent, noted or not. Until there is one, nothing touches
    /// `corrections`. It stays when a row is lost.
    started: Started,
}

type Followed<T> = (Vec<T>, Vec<watch::Receiver<Option<T>>>);

struct Attempts<T> {
    noted: Mutex<Vec<Noted<T>>>,
    lost: AtomicBool,
}

impl<T> Default for Attempts<T> {
    fn default() -> Self {
        Self {
            noted: Mutex::default(),
            lost: AtomicBool::default(),
        }
    }
}

impl std::fmt::Debug for RecordingUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordingUsage")
    }
}

impl<T> Attempts<T> {
    fn with<R>(&self, act: impl FnOnce(&mut Vec<Noted<T>>) -> Option<R>) -> Option<R> {
        let done = (self.noted.try_lock().ok()).and_then(|mut noted| act(&mut noted));
        if done.is_none() {
            self.lost.store(true, Ordering::Release);
        }
        done
    }
}

impl<T: Clone> Attempts<T> {
    /// Keeps the first `most` attempts. `fits` is asked while nobody else can add one.
    fn note(&self, most: usize, attempt: T, fits: impl FnOnce() -> bool) -> Option<usize> {
        self.with(|attempts| {
            (attempts.len() < most && fits()).then(|| {
                attempts.push(Noted::new(attempt));
                attempts.len() - 1
            })
        })
    }

    /// An outcome that cannot be noted is told to nobody.
    fn settle(&self, position: usize, end: impl FnOnce(&mut T)) {
        if let Some(told) = self.with(|attempts| Some(attempts.get_mut(position)?.settle(end))) {
            told.tell();
        }
    }

    /// All attempts as they are now, and the outcomes that are still to come. `beside` is read at
    /// the same moment, also when the attempts are lost.
    fn followed<R>(&self, beside: impl Fn() -> R) -> (Followed<T>, R) {
        let all = self.with(|attempts| {
            let known = attempts.iter().map(|noted| noted.attempt.clone()).collect();
            let open = attempts.iter_mut().filter_map(Noted::follow).collect();
            Some(((known, open), beside()))
        });
        all.unwrap_or_else(|| (Default::default(), beside()))
    }
}

impl Ledger {
    /// Adds the row of a correction that made what started `reserved`. One that does not belong to
    /// this recording gets no row, and neither does one that a later one overtook.
    fn add(&self, request: CorrectionRequest, reserved: Option<CorrectionStarts>) -> Option<usize> {
        let Some(reserved) = reserved else {
            self.corrections.lost.store(true, Ordering::Release);
            return None;
        };
        let attempt = CorrectionAttempt {
            id: uuid::Uuid::new_v4(),
            request,
            outcome: "pending",
            reported: CorrectionReport::default(),
        };
        let in_turn = || self.started.is_in_turn(reserved);
        (self.corrections).note(MAX_LOCAL_CORRECTIONS, attempt, in_turn)
    }
}

/// An attempt that waits for its outcome.
struct Pending {
    ledger: Arc<Ledger>,
    position: Option<usize>,
}

impl Pending {
    /// Only the first outcome counts.
    fn settle(&mut self, outcome: &'static str, reported: UsageReport) {
        self.settle_with(outcome, |attempt| {
            if let Some(hosted) = &mut attempt.hosted {
                hosted.reported = reported;
            }
        });
    }

    /// `measured` adds what only the end of the attempt tells.
    fn settle_with(&mut self, outcome: &'static str, measured: impl FnOnce(&mut UsageAttempt)) {
        if let Some(position) = self.position.take() {
            self.ledger.speech.settle(position, |attempt| {
                attempt.outcome = outcome;
                measured(attempt);
            });
        }
    }
}

/// A request to a provider that Echo's HTTP client was given. Whoever lets go of it without an
/// outcome stopped waiting for the answer.
pub(crate) struct Submitted(Pending);

impl Submitted {
    pub(crate) fn settle(mut self, outcome: &'static str, reported: UsageReport) {
        self.0.settle(outcome, reported);
    }
}

impl Drop for Submitted {
    fn drop(&mut self) {
        self.0.settle("canceled", UsageReport::default());
    }
}

/// A correction that Echo's HTTP client was given. Whoever lets go of it without an outcome stopped
/// waiting for the reply, because its time was up or for another reason.
pub(crate) struct Correcting {
    ledger: Arc<Ledger>,
    position: Option<usize>,
    deadline: Instant,
}

impl Correcting {
    pub(crate) fn settle(mut self, outcome: &'static str, reported: CorrectionReport) {
        self.finish(outcome, reported);
    }

    /// Only the first outcome counts.
    fn finish(&mut self, outcome: &'static str, reported: CorrectionReport) {
        if let Some(position) = self.position.take() {
            self.ledger.corrections.settle(position, |attempt| {
                (attempt.outcome, attempt.reported) = (outcome, reported);
            });
        }
    }
}

impl Drop for Correcting {
    fn drop(&mut self) {
        let outcome = if Instant::now() >= self.deadline {
            "timeout"
        } else {
            "canceled"
        };
        self.finish(outcome, CorrectionReport::default());
    }
}

/// The one connection of a live session, and what is known about it so far. The task that owns the
/// socket owns this too, so whatever ends that task settles the attempt from what is here.
pub(crate) struct LiveStream {
    usage: RecordingUsage,
    request: Option<Pending>,
    opened: Option<Instant>,
    samples: usize,
    reported_ms: Option<u64>,
    answered: bool,
}

impl LiveStream {
    pub(crate) fn new(usage: RecordingUsage) -> Self {
        Self {
            usage,
            request: None,
            opened: None,
            samples: 0,
            reported_ms: None,
            answered: false,
        }
    }

    /// Notes the connection right before the request for it may start to leave.
    pub(crate) fn dispatched(&mut self, model: &'static str, hosted: HostedUsage) {
        let request = (self.usage).note(model, UsagePurpose::Stream, None, Some(hosted));
        self.request = Some(request);
    }

    /// The provider accepted the connection.
    pub(crate) fn opened(&mut self) {
        self.opened = Some(Instant::now());
    }

    /// Where the connection says that an answer is slow.
    pub(crate) fn waits(&self) -> &HostedWaits {
        &self.usage.waits
    }

    pub(crate) fn is_opened(&self) -> bool {
        self.opened.is_some()
    }

    /// `samples` more have left completely.
    pub(crate) fn flushed(&mut self, samples: usize) {
        self.samples += samples;
    }

    pub(crate) fn samples(&self) -> usize {
        self.samples
    }

    /// The provider's own number of how much audio it processed.
    pub(crate) fn reported(&mut self, ms: Option<u64>) {
        self.reported_ms = ms;
    }

    /// The provider's final answer is here. Nothing that happens later takes this back.
    pub(crate) fn answered(&mut self) {
        self.answered = true;
    }

    /// The connection is over. `outcome` counts only when the final answer never came.
    pub(crate) fn settle(&mut self, outcome: &'static str) {
        let Some(mut request) = self.request.take() else {
            return;
        };
        let outcome = if self.answered { "succeeded" } else { outcome };
        let elapsed = (self.opened).map(|opened| opened.elapsed().as_millis() as u64);
        request.settle_with(outcome, |attempt| {
            attempt.samples = Some(self.samples as u64);
            if let Some(hosted) = &mut attempt.hosted {
                hosted.stream_elapsed_ms = elapsed;
                hosted.reported.ms = self.reported_ms;
            }
        });
    }
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        self.settle("canceled");
    }
}

impl RecordingUsage {
    /// The usage of a recording that is about to start.
    pub(crate) fn frozen(groq_terms: Option<usize>) -> Self {
        Self {
            groq_terms,
            ..Self::default()
        }
    }

    /// Notes a request to a provider right before it starts. `samples` is its audio, if known.
    pub(crate) fn submitted(
        &self,
        purpose: UsagePurpose,
        samples: Option<u64>,
        mut hosted: HostedUsage,
    ) -> Submitted {
        if hosted.provider == ProviderId::GroqWhisperTurbo {
            hosted.terms = self.groq_terms;
        }
        Submitted(self.note(hosted.provider.model(), purpose, samples, Some(hosted)))
    }

    /// Notes a final correction by `model` right before its request starts. It has until `deadline`.
    pub(crate) fn correcting(&self, model: HostedModel, deadline: Instant) -> Correcting {
        self.correct(CorrectionRequest::Hosted(model), deadline)
    }

    /// The same when `model` also gets the drafts of this recording.
    pub(crate) fn correcting_live(
        &self,
        model: HostedModel,
        purpose: CorrectionPurpose,
        deadline: Instant,
    ) -> Correcting {
        self.correct(CorrectionRequest::HostedLive(model, purpose), deadline)
    }

    /// The same for a local model.
    pub(crate) fn correcting_locally(
        &self,
        model: ModelId,
        purpose: CorrectionPurpose,
        deadline: Instant,
    ) -> Correcting {
        self.correct(CorrectionRequest::Local(model, purpose), deadline)
    }

    /// The start comes before the row, so it is known also when the row is lost.
    fn correct(&self, request: CorrectionRequest, deadline: Instant) -> Correcting {
        let position = self
            .ledger
            .add(request, self.ledger.started.reserve(request));
        Correcting {
            ledger: self.ledger.clone(),
            position,
            deadline,
        }
    }

    fn note(
        &self,
        model: &'static str,
        purpose: UsagePurpose,
        samples: Option<u64>,
        hosted: Option<HostedUsage>,
    ) -> Pending {
        let attempt = UsageAttempt {
            id: uuid::Uuid::new_v4(),
            model,
            purpose,
            outcome: "pending",
            samples,
            hosted,
        };
        let position = self.ledger.speech.note(MAX_ATTEMPTS, attempt, || true);
        Pending {
            ledger: self.ledger.clone(),
            position,
        }
    }

    /// The usage of the entry `record`, as far as it is known now, and what of it is still to come.
    /// `live` says that the recording was made for a live session. `notice` is what the final
    /// correction told the user. It counts only when no request for that correction started.
    pub(crate) fn evidence(
        &self,
        record: &TranscriptRecord,
        live: bool,
        notice: Option<Notice>,
    ) -> (UsageSnapshot, Option<Unsettled>) {
        let ledger = &*self.ledger;
        // The recording is over, so a worker that is counted from here on finds it closed. One that
        // was counted before is either seen here or has noted its RUN. Writing a zero more, rather
        // than reading, puts the two in one order.
        let sending = ledger.sending.fetch_add(0, Ordering::AcqRel) > 0;
        let ((attempts, speech), ()) = ledger.speech.followed(|| ());
        let speech_lost = sending || ledger.speech.lost.load(Ordering::Acquire);
        let ((corrections, corrected_later), started) = match ledger.started.now() {
            CorrectionStarts::Nothing => Default::default(),
            _ => ledger.corrections.followed(|| ledger.started.now()),
        };
        let basis = UsageBasis {
            speech: SpeechBasis::of(record, live),
            speech_lost,
            correction: match notice {
                _ if started != CorrectionStarts::Nothing => UsageCorrection::Attempted {
                    // A request can have started and wait for its row.
                    lost: ledger.corrections.lost.load(Ordering::Acquire)
                        || !started.are_all_in(&corrections),
                },
                Some(Notice::Skipped) => UsageCorrection::Skipped,
                _ => self.correction,
            },
            previewed: started.drafted_locally(),
        };
        let outcomes = Outcomes {
            speech,
            corrections: corrected_later,
        };
        let unsettled = (!outcomes.is_empty()).then(|| Unsettled {
            basis,
            members: UsageMembers {
                speech: attempts.iter().map(|attempt| attempt.id).collect(),
                corrections: corrections.iter().map(|attempt| attempt.id).collect(),
            },
            outcomes,
        });
        let snapshot = UsageSnapshot {
            speech: basis.speech_coverage(attempts.iter().map(UsageAttempt::end)),
            correction: basis.correction,
            attempts,
            corrections,
            started,
        };
        (snapshot, unsettled)
    }

    /// The same without what is still to come.
    #[cfg(test)]
    pub(crate) fn snapshot(
        &self,
        record: &TranscriptRecord,
        live: bool,
        notice: Option<Notice>,
    ) -> UsageSnapshot {
        self.evidence(record, live, notice).0
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
pub(crate) use sent::Sending;

/// Only the workers of the local engines measure, and they run on Apple silicon alone.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod sent {
    use super::*;

    /// A RUN that an engine was sent and has not answered. It counts as failed unless its worker
    /// says otherwise. The worker lets go of it before the caller hears anything.
    pub(crate) struct Sent(Pending);

    /// A worker that may be writing a RUN. An entry that is saved meanwhile cannot know whether the
    /// RUN will be complete, so its speech stays incomplete.
    pub(crate) struct Sending(RecordingUsage);

    impl RecordingUsage {
        /// Counts the worker from before it asks for the last time whether it may send a RUN.
        pub(crate) fn sending(&self) -> Sending {
            self.ledger.sending.fetch_add(1, Ordering::AcqRel);
            Sending(self.clone())
        }
    }

    impl Sending {
        /// Notes the RUN once all of it was written. `pcm` is its audio without any header.
        pub(crate) fn sent(self, model: &'static str, purpose: UsagePurpose, pcm: &[u8]) -> Sent {
            Sent((self.0).note(model, purpose, Some(pcm.len() as u64 / 2), None))
        }
    }

    impl Drop for Sending {
        fn drop(&mut self) {
            self.0.ledger.sending.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl Sent {
        pub(crate) fn succeeded(mut self) {
            self.0.settle("succeeded", UsageReport::default());
        }

        pub(crate) fn canceled(mut self) {
            self.0.settle("canceled", UsageReport::default());
        }
    }

    impl Drop for Sent {
        fn drop(&mut self) {
            self.0.settle("failed", UsageReport::default());
        }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use crate::storage::{
        test_support::transcript, UsageCoverage, APPLE_MODEL, LOCAL_MODEL, LOCAL_MODEL_Q8,
    };
    use uuid::Uuid;

    /// Makes an entry and its usage contradict each other.
    type Change = fn(&mut TranscriptRecord, &mut UsageSnapshot);

    /// The entry of a recording that the Q4 model transcribed.
    fn entry() -> TranscriptRecord {
        let mut record = transcript("id", "2026-01-01T00:00:00Z");
        record.provider_id = "local".into();
        record.provider_model = Some(LOCAL_MODEL.into());
        (record.language, record.prompt) = (None, None);
        record
    }

    fn run(usage: &RecordingUsage) -> sent::Sent {
        usage
            .sending()
            .sent(LOCAL_MODEL, UsagePurpose::Segment, &[0; 640])
    }

    fn snapshot(usage: &RecordingUsage) -> UsageSnapshot {
        usage.snapshot(&entry(), false, None)
    }

    /// The entry of a recording that Groq transcribed.
    fn hosted_entry() -> TranscriptRecord {
        transcript("id", "2026-01-01T00:00:00Z")
    }

    /// A request as the adapter of `provider` describes it.
    fn request(usage: &RecordingUsage, provider: ProviderId, purpose: UsagePurpose) -> Submitted {
        let nova = (provider == ProviderId::DeepgramNova3).then_some(true);
        let hosted = HostedUsage {
            multilingual: nova,
            training_opt_out: nova,
            remove_fillers: (provider == ProviderId::ElevenLabsScribeV3).then_some(false),
            ..HostedUsage::new(provider)
        };
        usage.submitted(purpose, Some(320), hosted)
    }

    /// A final correction that is under way, with time left.
    fn correct(usage: &RecordingUsage, model: HostedModel) -> Correcting {
        usage.correcting(model, later())
    }

    fn later() -> Instant {
        Instant::now() + std::time::Duration::from_secs(60)
    }

    /// A request to ONIVO that is under way, with time left.
    fn ask(usage: &RecordingUsage, purpose: CorrectionPurpose) -> Correcting {
        usage.correcting_locally(ModelId::Onivo, purpose, later())
    }

    /// What a local model said about one correction.
    const COUNTED: CorrectionReport = CorrectionReport {
        input: Some(36),
        cached_input: Some(0),
        cache_write: None,
        output: Some(16),
    };

    /// What Haiku said about one correction.
    const TOKENS: CorrectionReport = CorrectionReport {
        input: Some(36),
        cached_input: Some(40),
        cache_write: Some(0),
        output: Some(16),
    };

    const LIVE: &str = "nova-3-live";

    /// The entry of a live recording that Nova-3 transcribed.
    fn live_entry() -> TranscriptRecord {
        let mut record = hosted_entry();
        record.provider_id = "deepgram-nova-3".into();
        record.provider_model = Some(LIVE.into());
        record
    }

    /// The entry of a live recording that the Q4 model transcribed in place of Nova-3.
    fn live_taken_over() -> TranscriptRecord {
        let mut record = entry();
        record.fallback_from = Some("deepgram-nova-3".into());
        record
    }

    /// A connection that is about to be asked for, as the adapter of Nova-3 Live describes it.
    fn stream(usage: &RecordingUsage) -> LiveStream {
        let hosted = HostedUsage {
            multilingual: Some(true),
            training_opt_out: Some(true),
            terms: Some(2),
            ..HostedUsage::new(ProviderId::DeepgramNova3)
        };
        let mut stream = LiveStream::new(usage.clone());
        stream.dispatched(LIVE, hosted);
        stream
    }

    /// The same one, answered after one chunk of audio.
    fn answered(usage: &RecordingUsage) -> LiveStream {
        let mut stream = stream(usage);
        stream.opened();
        stream.flushed(1_600);
        stream.answered();
        stream
    }

    fn fall_back(usage: &RecordingUsage) {
        let run = usage
            .sending()
            .sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
        run.succeeded();
    }

    fn groq(usage: &RecordingUsage, purpose: UsagePurpose) -> Submitted {
        request(usage, ProviderId::GroqWhisperTurbo, purpose)
    }

    // Keep: the longest recording fits, both without a local fallback and with one that needs its
    // retry.
    #[test]
    fn the_limit_holds_every_attempt_a_recording_may_need() {
        assert_eq!(MAX_SEGMENTS, 301);
        assert_eq!(MAX_ATTEMPTS, 903);
        let usage = RecordingUsage::default();
        for _ in 0..301 {
            groq(&usage, UsagePurpose::Segment).settle("failed", UsageReport::default());
        }
        for _ in 0..602 {
            let run = usage
                .sending()
                .sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
            run.succeeded();
        }
        // The correction has a place of its own.
        correct(&usage, HostedModel::Haiku).settle("succeeded", TOKENS);
        let mut record = entry();
        record.fallback_from = Some("groq-whisper-turbo".into());
        let full = usage.snapshot(&record, false, None);
        assert_eq!(full.speech, UsageCoverage::Complete);
        assert_eq!((full.attempts.len(), full.corrections.len()), (903, 1));
        assert!(full.is_valid(&record, false));
        drop(groq(&usage, UsagePurpose::Segment));
        let over = usage.snapshot(&record, false, None);
        assert_eq!(over.speech, UsageCoverage::Incomplete);
        assert_eq!(over.attempts.len(), 903);
        assert_eq!(over.correction, UsageCorrection::Attempted { lost: false });
        assert!(over.is_valid(&record, false));

        // So do 120 drafts of a hosted model and the final text after them, also when the local
        // model that took over is tried again.
        let usage = RecordingUsage::default();
        (0..301).for_each(|_| drop(groq(&usage, UsagePurpose::Segment)));
        for n in 0..602 {
            fall_back(&usage.clone());
            if n < 120 {
                let draft = CorrectionPurpose::Preview;
                usage
                    .correcting_live(HostedModel::Haiku, draft, later())
                    .settle("failed", TOKENS);
            }
        }
        let last = CorrectionPurpose::Final;
        drop(usage.correcting_live(HostedModel::Haiku, last, later()));
        let full = usage.snapshot(&record, false, None);
        assert_eq!((full.attempts.len(), full.corrections.len()), (903, 121));
        assert_eq!(full.speech, UsageCoverage::Complete);
        assert_eq!(full.correction, UsageCorrection::Attempted { lost: false });
        assert!(full.is_valid(&record, false));
    }

    // Keep: a recording that corrects its text again and again keeps the first requests, and only
    // its correction says that some are missing. The entry with all of them can be saved.
    #[test]
    fn a_full_list_of_local_corrections_keeps_its_rows_beside_all_the_speech() {
        use CorrectionPurpose::{Final, Preview};
        assert_eq!(MAX_LOCAL_CORRECTIONS, 903);
        let usage = RecordingUsage::default();
        (0..903).for_each(|_| run(&usage).succeeded());
        for n in 0..903 {
            let purpose = if n < 602 { Preview } else { Final };
            ask(&usage, purpose).settle("succeeded", COUNTED);
        }
        let full = snapshot(&usage);
        assert_eq!((full.attempts.len(), full.corrections.len()), (903, 903));
        assert_eq!(full.correction, UsageCorrection::Attempted { lost: false });
        assert!(full.is_valid(&entry(), false));

        // Its answer has no place either, and it is still not a hosted model's one request.
        ask(&usage, Final).settle("failed", COUNTED);
        let over = snapshot(&usage);
        assert_eq!(over.speech, UsageCoverage::Complete);
        assert_eq!(over.correction, UsageCorrection::Attempted { lost: true });
        let ids = |usage: &UsageSnapshot| -> Vec<Uuid> {
            let speech = usage.attempts.iter().map(|attempt| attempt.id);
            speech
                .chain(usage.corrections.iter().map(|attempt| attempt.id))
                .collect()
        };
        assert_eq!(ids(&over), ids(&full));
        assert!(over
            .corrections
            .iter()
            .all(|sent| sent.outcome == "succeeded"));
        assert!(over.is_valid(&entry(), false));

        let kept = std::collections::BTreeSet::from_iter(ids(&over).iter().map(Uuid::to_string));
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = crate::storage::test_support::initialized(&path);
        let stages = crate::storage::LocalStages {
            load_ms: None,
            run_ms: 7.,
        };
        let write =
            storage.corrected_transcript_writer("um hello".into(), Some(stages), Some(over));
        write(entry()).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        let state: String = db
            .query_row(
                "SELECT speech_coverage||' '||correction_state||' '||correction_coverage
                 FROM transcript_usage",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "complete attempted incomplete");
        let mut saved = db
            .prepare("SELECT attempt_id FROM transcript_usage_attempts ORDER BY attempt_id")
            .unwrap();
        let saved = saved.query_map([], |row| row.get::<_, String>(0)).unwrap();
        assert!(saved.map(Result::unwrap).eq(kept));
    }

    // Keep: whether drafts were corrected is known also when nothing is left of their requests.
    // Without that, what remains would pass for a recording that was corrected once at its end.
    #[test]
    fn a_draft_that_cannot_be_noted_still_shows_in_what_is_left() {
        use CorrectionPurpose::{Final, Preview};
        for case in ["draft", "overflow", "poisoned", "no draft"] {
            let usage = RecordingUsage::default();
            run(&usage).succeeded();
            if case == "poisoned" {
                let copy = usage.clone();
                let _ = std::thread::spawn(move || {
                    let _held = copy.ledger.corrections.noted.lock().unwrap();
                    panic!("fixture");
                })
                .join();
            }
            if case == "overflow" {
                let finals = 0..MAX_LOCAL_CORRECTIONS;
                finals.for_each(|_| ask(&usage, Final).settle("succeeded", COUNTED));
            }
            let held = (case == "draft").then(|| usage.ledger.corrections.noted.lock().unwrap());
            let first = if case == "no draft" { Final } else { Preview };
            let lost = ask(&usage, first);
            drop(held);
            lost.settle("succeeded", COUNTED);
            ask(&usage, Final).settle("succeeded", COUNTED);
            let mut left = snapshot(&usage);
            let rows = match case {
                "draft" => 1,
                "no draft" => 2,
                "overflow" => MAX_LOCAL_CORRECTIONS,
                _ => 0,
            };
            assert_eq!(left.corrections.len(), rows, "{case}");
            let is_final = |sent: &CorrectionAttempt| {
                sent.request == CorrectionRequest::Local(ModelId::Onivo, Final)
            };
            assert!(left.corrections.iter().all(is_final), "{case}");
            let lost = case != "no draft";
            let known = CorrectionStarts::Local {
                model: ModelId::Onivo,
                drafted: lost,
            };
            assert_eq!(left.started, known, "{case}");
            let known = UsageCorrection::Attempted { lost };
            assert_eq!(left.correction, known, "{case}");
            assert_eq!(left.speech, UsageCoverage::Complete, "{case}");
            assert!(left.is_valid(&entry(), false), "{case}");
            // The rows cannot explain the draft, so without a loss it contradicts them.
            left.correction = UsageCorrection::Attempted { lost: false };
            assert_eq!(left.is_valid(&entry(), false), !lost, "{case}");
        }
    }

    // Keep: a request for a correction never waits to be measured. What is lost of it makes only
    // the correction incomplete, still says that something was sent, and leaves the speech alone.
    #[test]
    fn a_correction_that_cannot_be_noted_costs_the_speech_nothing() {
        // The outcome that is left of the correction, and whether some of it is lost.
        for ((case, outcome, lost), request) in [
            ("noted", Some("succeeded"), false),
            ("dropped", Some("canceled"), false),
            ("late", Some("timeout"), false),
            ("open", Some("pending"), false),
            ("start", None, true),
            ("end", Some("pending"), true),
            ("second", Some("succeeded"), true),
            ("snapshot", None, true),
            ("poisoned", None, true),
        ]
        .into_iter()
        .flat_map(|case| {
            let haiku = CorrectionRequest::Hosted(HostedModel::Haiku);
            let live = CorrectionRequest::HostedLive(HostedModel::Haiku, CorrectionPurpose::Final);
            let draft = CorrectionRequest::Local(ModelId::S1, CorrectionPurpose::Preview);
            [(case, haiku), (case, live), (case, draft)]
        }) {
            // Only a hosted model is held to one final request.
            if (case, request.hosted()) == ("second", None) {
                continue;
            }
            let start = |usage: &RecordingUsage, deadline| match request {
                CorrectionRequest::Hosted(model) => usage.correcting(model, deadline),
                CorrectionRequest::HostedLive(model, purpose) => {
                    usage.correcting_live(model, purpose, deadline)
                }
                CorrectionRequest::Local(model, purpose) => {
                    usage.correcting_locally(model, purpose, deadline)
                }
            };
            let answer = request.hosted().map_or(COUNTED, |_| TOKENS);
            let usage = RecordingUsage::default();
            // A recovery works with a copy.
            let copy = usage.clone();
            run(&copy).succeeded();
            let hold =
                |now: &str| (case == now).then(|| usage.ledger.corrections.noted.lock().unwrap());
            if case == "poisoned" {
                let copy = usage.clone();
                let _ = std::thread::spawn(move || {
                    let _held = copy.ledger.corrections.noted.lock().unwrap();
                    panic!("fixture");
                })
                .join();
            }
            let held = hold("start");
            let sent = match case {
                "late" => start(&copy, Instant::now()),
                _ => start(&copy, later()),
            };
            drop(held);
            let held = hold("end");
            let open = match case {
                "open" => Some(sent),
                "dropped" | "late" => {
                    drop(sent);
                    None
                }
                _ => {
                    sent.settle("succeeded", answer);
                    None
                }
            };
            drop(held);
            if case == "second" {
                correct(&copy, HostedModel::Luna).settle("failed", CorrectionReport::default());
            }
            let held = hold("snapshot");
            // The user was told of a skip, but a request counts for more.
            let snapshot = usage.snapshot(&entry(), false, Some(Notice::Skipped));
            drop((held, open));
            assert_eq!(snapshot.speech, UsageCoverage::Complete, "{case}");
            assert_eq!(snapshot.attempts.len(), 1, "{case}");
            let attempted = UsageCorrection::Attempted { lost };
            assert_eq!(snapshot.correction, attempted, "{case}");
            assert!(snapshot.is_valid(&entry(), false), "{case}");
            let left = snapshot.corrections.iter().map(|sent| {
                let read = sent.outcome == "succeeded";
                let reported = if read { answer } else { Default::default() };
                assert_eq!(sent.reported, reported, "{case}");
                assert_eq!(sent.request, request, "{case}");
                sent.outcome
            });
            assert_eq!(Vec::from_iter(left), Vec::from_iter(outcome), "{case}");
        }

        // Lost speech says nothing about the correction either.
        let usage = RecordingUsage::default();
        let held = usage.ledger.speech.noted.lock().unwrap();
        run(&usage).succeeded();
        drop(held);
        correct(&usage, HostedModel::Gpt).settle("failed", CorrectionReport::default());
        let snapshot = snapshot(&usage);
        assert_eq!(snapshot.speech, UsageCoverage::Incomplete);
        let known = UsageCorrection::Attempted { lost: false };
        assert_eq!(snapshot.correction, known);
        assert!(snapshot.is_valid(&entry(), false));
    }

    // Keep: how complete an entry's usage is follows from how it was recorded, not from the engine
    // that wrote it.
    #[test]
    fn coverage_depends_on_the_mode_and_on_open_requests() {
        use UsageCoverage::*;
        let taken_over = || {
            let mut record = entry();
            record.fallback_from = Some("groq-whisper-turbo".into());
            record
        };
        let silent = || {
            let mut record = hosted_entry();
            record.insertion_mode = "failed".into();
            record
        };
        // What was noted: a request, one without an answer yet, and a RUN of the local model.
        for (case, record, live, noted, expected) in [
            ("answered", hosted_entry(), false, "request", Complete),
            ("open", hosted_entry(), false, "open", Incomplete),
            ("text from nowhere", hosted_entry(), false, "", Incomplete),
            ("nothing sent, no text", silent(), false, "", Complete),
            ("live", live_entry(), true, "answer", Complete),
            ("live, open", live_entry(), true, "stream", Incomplete),
            ("live, no answer", live_entry(), true, "break", Incomplete),
            ("live text from nowhere", live_entry(), true, "", Incomplete),
            ("before the upload", taken_over(), false, "run", Complete),
            ("after it", taken_over(), false, "request run", Complete),
            ("during it", taken_over(), false, "open run", Incomplete),
            ("no local RUN", taken_over(), false, "request", Incomplete),
            ("live, not sent", live_taken_over(), true, "run", Complete),
            (
                "live, broken",
                live_taken_over(),
                true,
                "break run",
                Complete,
            ),
            (
                "live, not used",
                live_taken_over(),
                true,
                "answer run",
                Complete,
            ),
            (
                "live, unsettled",
                live_taken_over(),
                true,
                "stream run",
                Incomplete,
            ),
            (
                "live, no local RUN",
                live_taken_over(),
                true,
                "break",
                Incomplete,
            ),
            (
                "live, no local answer",
                live_taken_over(),
                true,
                "break failed canceled",
                Incomplete,
            ),
            (
                "live, not sent, no local answer",
                live_taken_over(),
                true,
                "failed",
                Incomplete,
            ),
            (
                "live, local retry",
                live_taken_over(),
                true,
                "break failed canceled run",
                Complete,
            ),
        ] {
            let usage = RecordingUsage::default();
            let mut open = None;
            let mut streaming = None;
            for step in noted.split(' ') {
                match step {
                    "request" => groq(&usage, UsagePurpose::Segment)
                        .settle("timeout", UsageReport::default()),
                    "open" => open = Some(groq(&usage, UsagePurpose::Segment)),
                    "run" => fall_back(&usage),
                    "failed" => drop(usage.sending().sent(
                        LOCAL_MODEL,
                        UsagePurpose::Fallback,
                        &[0; 640],
                    )),
                    "canceled" => usage
                        .sending()
                        .sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640])
                        .canceled(),
                    "stream" => streaming = Some(stream(&usage)),
                    "break" => stream(&usage).settle("failed"),
                    "answer" => drop(answered(&usage)),
                    _ => {}
                }
            }
            let snapshot = usage.snapshot(&record, live, None);
            assert_eq!(snapshot.speech, expected, "{case}");
            assert!(snapshot.is_valid(&record, live), "{case}");
            drop((open, streaming));
        }
    }

    // Keep: a live session never waits to be measured. A connection that could not be noted, or
    // whose end could not, leaves the entry incomplete and without a made-up number.
    #[test]
    fn a_connection_that_cannot_be_noted_makes_the_rest_incomplete() {
        for (case, expected) in [
            ("noted", vec![("succeeded", Some(1_600))]),
            ("start", vec![]),
            ("end", vec![("pending", None)]),
        ] {
            let usage = RecordingUsage::default();
            let ledger = usage.ledger.clone();
            let hold = |now: &str| (case == now).then(|| ledger.speech.noted.lock().unwrap());
            let held = hold("start");
            let stream = answered(&usage);
            drop(held);
            // Its own count goes on, so the Debug log tells the same.
            assert_eq!(stream.samples(), 1_600);
            let held = hold("end");
            drop(stream);
            drop(held);
            for taken_over in [false, true] {
                let record = if taken_over {
                    fall_back(&usage);
                    live_taken_over()
                } else {
                    live_entry()
                };
                let snapshot = usage.snapshot(&record, true, None);
                let coverage = match case {
                    "noted" => UsageCoverage::Complete,
                    _ => UsageCoverage::Incomplete,
                };
                assert_eq!(snapshot.speech, coverage, "{case}");
                assert!(snapshot.is_valid(&record, true), "{case}");
                let hosted = snapshot.attempts.iter().filter_map(|attempt| {
                    let hosted = attempt.hosted.as_ref()?;
                    let settled = attempt.outcome != "pending";
                    assert_eq!(hosted.stream_elapsed_ms.is_some(), settled, "{case}");
                    Some((attempt.outcome, attempt.samples))
                });
                assert_eq!(Vec::from_iter(hosted), expected, "{case}");
            }
        }
    }

    // Keep: a recording that cannot note a RUN keeps the ones it has and says that some are
    // missing. No RUN waits for a measurement.
    #[test]
    fn usage_that_cannot_be_noted_makes_the_rest_incomplete() {
        for case in [
            "limit",
            "over the limit",
            "start",
            "end",
            "snapshot",
            "poisoned",
        ] {
            let usage = RecordingUsage::default();
            // A recovery works with a copy.
            let copy = usage.clone();
            run(&copy).succeeded();
            let (mut noted, mut settled) = (1, 1);
            match case {
                "limit" | "over the limit" => {
                    (noted, settled) = (MAX_ATTEMPTS, MAX_ATTEMPTS);
                    let more = usize::from(case == "over the limit");
                    (1..MAX_ATTEMPTS + more).for_each(|_| run(&copy).succeeded());
                }
                "start" => {
                    let held = usage.ledger.speech.noted.lock().unwrap();
                    let lost = run(&copy);
                    drop(held);
                    lost.succeeded();
                }
                "end" => {
                    let open = run(&copy);
                    let held = usage.ledger.speech.noted.lock().unwrap();
                    open.succeeded();
                    drop(held);
                    noted = 2;
                }
                "snapshot" => {
                    let held = usage.ledger.speech.noted.lock().unwrap();
                    let contended = snapshot(&copy);
                    drop(held);
                    assert!(contended.attempts.is_empty() && contended.is_valid(&entry(), false));
                }
                _ => {
                    let _ = std::thread::spawn(move || {
                        let _held = copy.ledger.speech.noted.lock().unwrap();
                        panic!("fixture");
                    })
                    .join();
                    (noted, settled) = (0, 0);
                }
            }
            let snapshot = snapshot(&usage);
            let expected = if case == "limit" {
                UsageCoverage::Complete
            } else {
                UsageCoverage::Incomplete
            };
            assert_eq!(snapshot.speech, expected, "{case}");
            assert_eq!(snapshot.attempts.len(), noted, "{case}");
            let succeeded = |attempt: &&UsageAttempt| attempt.outcome == "succeeded";
            let count = snapshot.attempts.iter().filter(succeeded).count();
            assert_eq!(count, settled, "{case}");
            assert!(snapshot.is_valid(&entry(), false), "{case}");
        }
    }

    // Keep: an entry never gets usage that it or its own rows contradict, and the log of a
    // recording's settings shows nothing of what was noted.
    #[test]
    fn contradictory_usage_is_not_stored() {
        let usage = RecordingUsage::default();
        let nothing_noted = format!("{usage:?}");
        run(&usage).succeeded();
        run(&usage).canceled();
        drop(run(&usage));
        assert_eq!(format!("{usage:?}"), nothing_noted);
        let outcomes = snapshot(&usage).attempts.into_iter().map(|run| run.outcome);
        assert_eq!(
            Vec::from_iter(outcomes),
            ["succeeded", "canceled", "failed"]
        );

        let refuse_from =
            |live, record: TranscriptRecord, usage: &RecordingUsage, changes: &[_]| {
                let valid = usage.snapshot(&record, live, None);
                assert!(valid.is_valid(&record, live));
                let accepted = changes.iter().filter(|(_, change): &&(&str, Change)| {
                    let (mut record, mut usage) =
                        (record.clone(), usage.snapshot(&record, live, None));
                    change(&mut record, &mut usage);
                    usage.is_valid(&record, live)
                });
                let accepted: Vec<_> = accepted.map(|(case, _)| case).collect();
                assert!(accepted.is_empty(), "{accepted:?}");
            };
        let refuse = |record: TranscriptRecord, usage: &RecordingUsage, changes: &[_]| {
            refuse_from(false, record, usage, changes)
        };
        refuse(
            entry(),
            &usage,
            &[
                ("same ID", |_, usage| {
                    usage.attempts[1].id = usage.attempts[0].id
                }),
                ("UUID version 1", |_, usage| {
                    usage.attempts[0].id = Uuid::from_u128(0x1000_8000_0000_0000_0001)
                }),
                ("UUID variant", |_, usage| {
                    usage.attempts[0].id = Uuid::from_u128(0x4000_c000_0000_0000_0001)
                }),
                ("unknown model", |_, usage| {
                    usage.attempts[0].model = "another model"
                }),
                ("mixed models", |_, usage| {
                    usage.attempts[1].model = LOCAL_MODEL_Q8
                }),
                ("model of another entry", |record, _| {
                    record.provider_model = Some(APPLE_MODEL.into())
                }),
                ("fallback without a hosted model", |_, usage| {
                    usage.attempts[2].purpose = UsagePurpose::Fallback
                }),
                ("a RUN as a stream", |_, usage| {
                    usage.attempts[2].purpose = UsagePurpose::Stream
                }),
                ("no samples", |_, usage| usage.attempts[0].samples = Some(0)),
                ("unknown samples", |_, usage| {
                    usage.attempts[0].samples = None
                }),
                ("too many samples", |_, usage| {
                    usage.attempts[0].samples = Some(976_001)
                }),
                ("pending but complete", |_, usage| {
                    usage.attempts[0].outcome = "pending"
                }),
                ("hosted outcome", |_, usage| {
                    usage.attempts[0].outcome = "timeout"
                }),
                ("complete without a RUN", |_, usage| usage.attempts.clear()),
                ("RUNs but unmeasured", |_, usage| {
                    usage.speech = UsageCoverage::Unmeasured
                }),
                ("local but unmeasured", |_, usage| {
                    usage.attempts.clear();
                    usage.speech = UsageCoverage::Unmeasured;
                }),
                ("over the limit", |_, usage| {
                    let runs = usage.attempts.iter().cycle().take(MAX_ATTEMPTS + 1);
                    usage.attempts = runs.cloned().collect();
                    (usage.attempts.iter_mut()).for_each(|run| run.id = Uuid::new_v4());
                }),
            ],
        );

        let corrected = usage.clone();
        correct(&corrected, HostedModel::Haiku).settle("failed", TOKENS);
        refuse(
            entry(),
            &corrected,
            &[
                ("the ID of a RUN", |_, usage| {
                    usage.corrections[0].id = usage.attempts[0].id
                }),
                ("UUID version 1", |_, usage| {
                    usage.corrections[0].id = Uuid::from_u128(0x1000_8000_0000_0000_0001)
                }),
                ("a second correction", |_, usage| {
                    let mut second = usage.corrections[0].clone();
                    second.id = Uuid::new_v4();
                    usage.corrections.push(second);
                }),
                ("skipped but sent", |_, usage| {
                    usage.correction = UsageCorrection::Skipped
                }),
                ("unknown but sent", |_, usage| {
                    usage.correction = UsageCorrection::Unknown
                }),
                ("complete without a request", |_, usage| {
                    usage.corrections.clear()
                }),
                ("unknown outcome", |_, usage| {
                    usage.corrections[0].outcome = "refused"
                }),
                ("a report before the reply", |_, usage| {
                    usage.corrections[0].outcome = "pending"
                }),
                ("a report without a reply", |_, usage| {
                    usage.corrections[0].outcome = "timeout"
                }),
                ("a cache write of another provider", |_, usage| {
                    usage.corrections[0].request = CorrectionRequest::Hosted(HostedModel::Luna);
                    usage.corrections[0].reported.cached_input = None;
                }),
                ("a part above the whole", |_, usage| {
                    usage.corrections[0].request = CorrectionRequest::Hosted(HostedModel::Gpt);
                    usage.corrections[0].reported.cache_write = None;
                }),
                ("too many tokens", |_, usage| {
                    usage.corrections[0].reported.output = Some(i64::MAX as u64 + 1)
                }),
            ],
        );

        use CorrectionPurpose::{Final, Preview};
        let drafted = RecordingUsage::default();
        run(&drafted).succeeded();
        ask(&drafted, Preview).settle("succeeded", COUNTED);
        ask(&drafted, Final).settle("failed", COUNTED);
        // A loss explains none of these.
        for lost in [false, true] {
            if lost {
                let _held = drafted.ledger.corrections.noted.lock().unwrap();
                drop(ask(&drafted, Preview));
            }
            refuse(
                entry(),
                &drafted,
                &[
                    ("another local model", |_, usage| {
                        usage.corrections[1].request = CorrectionRequest::Local(ModelId::S1, Final)
                    }),
                    ("a hosted model after a local one", |_, usage| {
                        let gpt = CorrectionRequest::Hosted(HostedModel::Gpt);
                        usage.corrections[1].request = gpt
                    }),
                    ("a hosted model after a lost draft", |_, usage| {
                        let gpt = CorrectionRequest::Hosted(HostedModel::Gpt);
                        usage.corrections.truncate(1);
                        usage.corrections[0].request = gpt
                    }),
                    ("a draft nobody sent", |_, usage| {
                        usage.started = CorrectionStarts::Local {
                            model: ModelId::Onivo,
                            drafted: false,
                        }
                    }),
                    ("skipped but drafted", |_, usage| {
                        usage.corrections.clear();
                        usage.correction = UsageCorrection::Skipped
                    }),
                    ("the ID of a RUN", |_, usage| {
                        usage.corrections[1].id = usage.attempts[0].id
                    }),
                    ("a cache write", |_, usage| {
                        usage.corrections[0].reported.cache_write = Some(0)
                    }),
                    ("a part above the whole", |_, usage| {
                        usage.corrections[0].reported.cached_input = Some(37)
                    }),
                    ("a report without a reply", |_, usage| {
                        usage.corrections[0].outcome = "canceled"
                    }),
                    ("over the limit", |_, usage| {
                        let sent = usage.corrections.iter().cycle();
                        let sent = sent.take(MAX_LOCAL_CORRECTIONS + 1);
                        usage.corrections = sent.cloned().collect();
                        (usage.corrections.iter_mut()).for_each(|sent| sent.id = Uuid::new_v4());
                    }),
                ],
            );
        }

        // The drafts of a live session are shown as they came, and only its final text is corrected.
        let live = RecordingUsage::default();
        drop(answered(&live));
        ask(&live, Final).settle("succeeded", COUNTED);
        assert!((live.snapshot(&live_entry(), true, None)).is_valid(&live_entry(), true));
        drop(ask(&live, Preview));
        assert!(!(live.snapshot(&live_entry(), true, None)).is_valid(&live_entry(), true));

        let fallback = RecordingUsage::default();
        drop(groq(&fallback, UsagePurpose::Segment));
        for _ in 0..2 {
            let sent = fallback
                .sending()
                .sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
            sent.succeeded();
        }
        let mut record = entry();
        record.fallback_from = Some("groq-whisper-turbo".into());
        refuse(
            record,
            &fallback,
            &[
                ("another purpose in a fallback", |_, usage| {
                    usage.attempts[1].purpose = UsagePurpose::Segment
                }),
                ("a repair before a fallback", |_, usage| {
                    usage.attempts[0].purpose = UsagePurpose::Repair
                }),
                ("another hosted model", |record, _| {
                    record.fallback_from = Some("deepgram-nova-3".into())
                }),
                ("complete without a RUN", |_, usage| {
                    usage.attempts.truncate(1);
                    usage.speech = UsageCoverage::Complete
                }),
                ("unmeasured", |_, usage| {
                    usage.speech = UsageCoverage::Unmeasured
                }),
                ("no hosted model", |record, _| record.fallback_from = None),
                ("local RUNs of a hosted entry", |record, _| {
                    *record = transcript("id", "2026-01-01T00:00:00Z");
                    record.provider_model = Some(LOCAL_MODEL.into());
                }),
            ],
        );
        let hosted = RecordingUsage::default();
        use UsagePurpose::*;
        for (purpose, outcome) in [
            (Segment, "timeout"),
            (Repair, "failed"),
            (Whole, "succeeded"),
        ] {
            groq(&hosted, purpose).settle(outcome, UsageReport::default());
        }
        refuse(
            hosted_entry(),
            &hosted,
            &[
                ("unmeasured", |_, usage| {
                    usage.speech = UsageCoverage::Unmeasured
                }),
                ("complete without a request", |_, usage| {
                    usage.attempts.clear()
                }),
                ("pending but complete", |_, usage| {
                    usage.attempts[0].outcome = "pending"
                }),
                ("unknown outcome", |_, usage| {
                    usage.attempts[0].outcome = "refused"
                }),
                ("no samples", |_, usage| usage.attempts[0].samples = Some(0)),
                ("fallback", |_, usage| usage.attempts[0].purpose = Fallback),
                ("model of another provider", |_, usage| {
                    usage.attempts[0].model = "nova-3"
                }),
                ("request to another provider", |_, usage| {
                    let other = RecordingUsage::default();
                    drop(request(&other, ProviderId::OpenAiTranscribe, Segment));
                    let other = other.snapshot(&hosted_entry(), false, None);
                    usage.attempts.extend(other.attempts);
                }),
                ("choice of another provider", |_, usage| {
                    let hosted = usage.attempts[0].hosted.as_mut().unwrap();
                    hosted.remove_fillers = Some(true)
                }),
                ("live model", |record, _| {
                    record.provider_model = Some("nova-3-live".into())
                }),
                ("a local RUN", |_, usage| {
                    let local = RecordingUsage::default();
                    run(&local).succeeded();
                    usage.attempts.extend(snapshot(&local).attempts);
                }),
            ],
        );
        // The same requests cannot belong to a live session.
        let mut live = hosted.snapshot(&hosted_entry(), false, None);
        for speech in [UsageCoverage::Incomplete, UsageCoverage::Unmeasured] {
            live.speech = speech;
            assert!(!live.is_valid(&hosted_entry(), true));
        }

        let streamed = RecordingUsage::default();
        drop(answered(&streamed));
        let regular = streamed.snapshot(&live_entry(), true, None);
        assert!(!regular.is_valid(&live_entry(), false), "not a live entry");
        refuse_from(
            true,
            live_entry(),
            &streamed,
            &[
                ("a second connection", |_, usage| {
                    let mut second = usage.attempts[0].clone();
                    second.id = Uuid::new_v4();
                    usage.attempts.push(second);
                }),
                ("a request of Regular", |_, usage| {
                    usage.attempts[0].purpose = Segment
                }),
                ("the Regular model", |record, usage| {
                    usage.attempts[0].model = "nova-3";
                    record.provider_model = Some("nova-3".into());
                }),
                ("the Regular model of the entry", |record, _| {
                    record.provider_model = Some("nova-3".into())
                }),
                ("the other live model", |record, usage| {
                    usage.attempts[0].model = "scribe_v3_live";
                    record.provider_model = Some("scribe_v3_live".into());
                }),
                ("the entry of another provider", |record, _| {
                    record.provider_id = "elevenlabs-scribe-v3".into()
                }),
                ("a provider without Live", |record, usage| {
                    record.provider_id = "groq-whisper-turbo".into();
                    let hosted = HostedUsage {
                        stream_elapsed_ms: Some(0),
                        ..HostedUsage::new(ProviderId::GroqWhisperTurbo)
                    };
                    usage.attempts[0].hosted = Some(hosted);
                }),
                ("an unknown choice", |_, usage| {
                    let hosted = usage.attempts[0].hosted.as_mut().unwrap();
                    hosted.multilingual = None
                }),
                ("no connection", |_, usage| usage.attempts.clear()),
                ("no answer", |_, usage| usage.attempts[0].outcome = "failed"),
                ("unmeasured", |_, usage| {
                    usage.speech = UsageCoverage::Unmeasured
                }),
                ("a local RUN", |_, usage| {
                    let local = RecordingUsage::default();
                    run(&local).succeeded();
                    usage.attempts.extend(snapshot(&local).attempts);
                }),
            ],
        );
        fall_back(&streamed);
        refuse_from(
            true,
            live_taken_over(),
            &streamed,
            &[
                ("after another provider", |record, _| {
                    record.fallback_from = Some("elevenlabs-scribe-v3".into())
                }),
                ("after no provider", |record, _| record.fallback_from = None),
                ("a piece in place of the fallback", |_, usage| {
                    usage.attempts[1].purpose = Segment
                }),
                ("a RUN as a stream", |_, usage| {
                    usage.attempts[1].purpose = Stream
                }),
                ("another local model", |_, usage| {
                    usage.attempts[1].model = LOCAL_MODEL_Q8
                }),
                ("pending but complete", |_, usage| {
                    usage.attempts[0].outcome = "pending"
                }),
                ("complete without a local answer", |_, usage| {
                    usage.attempts[1].outcome = "failed"
                }),
            ],
        );

        // Without any connection, the entry alone tells whether it can be a live one.
        let unsent = RecordingUsage::default();
        fall_back(&unsent);
        refuse_from(
            true,
            live_taken_over(),
            &unsent,
            &[
                ("after Groq", |record, _| {
                    record.fallback_from = Some("groq-whisper-turbo".into())
                }),
                ("after OpenAI", |record, _| {
                    record.fallback_from = Some("openai-gpt-4o-mini-transcribe".into())
                }),
                ("local without a fallback", |record, usage| {
                    record.fallback_from = None;
                    usage.attempts[0].purpose = Segment;
                }),
            ],
        );
        refuse_from(
            true,
            live_entry(),
            &RecordingUsage::default(),
            &[
                ("the Regular model", |record, _| {
                    record.provider_model = Some("nova-3".into())
                }),
                ("the other live model", |record, _| {
                    record.provider_model = Some("scribe_v3_live".into())
                }),
                ("a provider without Live", |record, _| {
                    *record = hosted_entry()
                }),
                ("a local entry without a fallback", |record, _| {
                    *record = entry()
                }),
            ],
        );
    }
}
