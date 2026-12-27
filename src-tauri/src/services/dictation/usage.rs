//! What one recording sent to a provider or to local speech engines, kept in memory until its
//! History entry is saved. It holds counts, choices, model names and random IDs, never audio, text,
//! keys or replies.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use super::{MAX_SEAM_REPAIRS, MAX_SEGMENTS};
use crate::providers::ProviderId;
use crate::services::polish::Notice;
use crate::storage::{
    HostedUsage, TranscriptRecord, UsageAttempt, UsageCorrection, UsageCoverage, UsagePurpose,
    UsageReport, UsageSnapshot,
};

/// The most attempts one recording can need. Without a local fallback that is every piece twice,
/// every repair once and the whole recording once. With one it is every piece once at the provider
/// and in two passes of the local model.
pub(crate) const MAX_ATTEMPTS: usize = {
    let ordinary = 2 * MAX_SEGMENTS + MAX_SEAM_REPAIRS + 1;
    let fallback = 3 * MAX_SEGMENTS;
    if ordinary > fallback {
        ordinary
    } else {
        fallback
    }
};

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
}

#[derive(Default)]
struct Ledger {
    attempts: Mutex<Vec<UsageAttempt>>,
    lost: AtomicBool,
}

impl std::fmt::Debug for RecordingUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordingUsage")
    }
}

impl Ledger {
    fn with<T>(&self, act: impl FnOnce(&mut Vec<UsageAttempt>) -> Option<T>) -> Option<T> {
        let done = (self.attempts.try_lock().ok()).and_then(|mut attempts| act(&mut attempts));
        if done.is_none() {
            self.lost.store(true, Ordering::Release);
        }
        done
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
        if let Some(position) = self.position.take() {
            self.ledger.with(|attempts| {
                let attempt = attempts.get_mut(position)?;
                attempt.outcome = outcome;
                if let Some(hosted) = &mut attempt.hosted {
                    hosted.reported = reported;
                }
                Some(())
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

    fn note(
        &self,
        model: &'static str,
        purpose: UsagePurpose,
        samples: Option<u64>,
        hosted: Option<HostedUsage>,
    ) -> Pending {
        let position = self.ledger.with(|attempts| {
            (attempts.len() < MAX_ATTEMPTS).then(|| {
                attempts.push(UsageAttempt {
                    id: uuid::Uuid::new_v4(),
                    model,
                    purpose,
                    outcome: "pending",
                    samples,
                    hosted,
                });
                attempts.len() - 1
            })
        });
        Pending {
            ledger: self.ledger.clone(),
            position,
        }
    }

    /// The usage of the entry `record`, as far as it is known now. `live` says that a live session
    /// received the recording. `notice` is what the final correction told the user.
    pub(crate) fn snapshot(
        &self,
        record: &TranscriptRecord,
        live: bool,
        notice: Option<Notice>,
    ) -> UsageSnapshot {
        let attempts = self.ledger.with(|attempts| Some(attempts.clone()));
        let attempts = attempts.unwrap_or_default();
        let lost = self.ledger.lost.load(Ordering::Acquire);
        UsageSnapshot {
            speech: match UsageCoverage::of(record, live, &attempts) {
                UsageCoverage::Complete if lost => UsageCoverage::Incomplete,
                coverage => coverage,
            },
            correction: match notice {
                Some(Notice::Skipped) => UsageCorrection::Skipped,
                _ => self.correction,
            },
            attempts,
        }
    }
}

/// Only the workers of the local engines measure, and they run on Apple silicon alone.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod sent {
    use super::*;

    /// A RUN that an engine was sent and has not answered. It counts as failed unless its worker
    /// says otherwise. The worker lets go of it before the caller hears anything.
    pub(crate) struct Sent(Pending);

    impl RecordingUsage {
        /// Notes a RUN once all of it was written. `pcm` is its audio without any header.
        pub(crate) fn sent(&self, model: &'static str, purpose: UsagePurpose, pcm: &[u8]) -> Sent {
            Sent(self.note(model, purpose, Some(pcm.len() as u64 / 2), None))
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
    use crate::storage::{test_support::transcript, APPLE_MODEL, LOCAL_MODEL, LOCAL_MODEL_Q8};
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
        usage.sent(LOCAL_MODEL, UsagePurpose::Segment, &[0; 640])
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
            let run = usage.sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
            run.succeeded();
        }
        let mut record = entry();
        record.fallback_from = Some("groq-whisper-turbo".into());
        let full = usage.snapshot(&record, false, None);
        assert_eq!(full.speech, UsageCoverage::Complete);
        assert!(full.is_valid(&record, false));
        drop(groq(&usage, UsagePurpose::Segment));
        let over = usage.snapshot(&record, false, None);
        assert_eq!(over.speech, UsageCoverage::Incomplete);
        assert_eq!(over.attempts.len(), 903);
        assert!(over.is_valid(&record, false));
    }

    // Keep: how complete an entry's usage is follows from how it was recorded, not from the engine
    // that wrote it. No request of a live session is measured.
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
            ("live", hosted_entry(), true, "", Unmeasured),
            ("before the upload", taken_over(), false, "run", Complete),
            ("after it", taken_over(), false, "request run", Complete),
            ("during it", taken_over(), false, "open run", Incomplete),
            ("no local RUN", taken_over(), false, "request", Incomplete),
            ("live fallback", taken_over(), true, "run", Incomplete),
        ] {
            let usage = RecordingUsage::default();
            let mut open = None;
            for step in noted.split(' ') {
                match step {
                    "request" => groq(&usage, UsagePurpose::Segment)
                        .settle("timeout", UsageReport::default()),
                    "open" => open = Some(groq(&usage, UsagePurpose::Segment)),
                    "run" => {
                        let run = usage.sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
                        run.succeeded();
                    }
                    _ => {}
                }
            }
            let snapshot = usage.snapshot(&record, live, None);
            assert_eq!(snapshot.speech, expected, "{case}");
            assert!(snapshot.is_valid(&record, live), "{case}");
            drop(open);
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
                    let held = usage.ledger.attempts.lock().unwrap();
                    let lost = run(&copy);
                    drop(held);
                    lost.succeeded();
                }
                "end" => {
                    let open = run(&copy);
                    let held = usage.ledger.attempts.lock().unwrap();
                    open.succeeded();
                    drop(held);
                    noted = 2;
                }
                "snapshot" => {
                    let held = usage.ledger.attempts.lock().unwrap();
                    let contended = snapshot(&copy);
                    drop(held);
                    assert!(contended.attempts.is_empty() && contended.is_valid(&entry(), false));
                }
                _ => {
                    let _ = std::thread::spawn(move || {
                        let _held = copy.ledger.attempts.lock().unwrap();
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

        let refuse = |record: TranscriptRecord, usage: &RecordingUsage, changes: &[_]| {
            let valid = usage.snapshot(&record, false, None);
            assert!(valid.is_valid(&record, false));
            let accepted = changes.iter().filter(|(_, change): &&(&str, Change)| {
                let (mut record, mut usage) =
                    (record.clone(), usage.snapshot(&record, false, None));
                change(&mut record, &mut usage);
                usage.is_valid(&record, false)
            });
            let accepted: Vec<_> = accepted.map(|(case, _)| case).collect();
            assert!(accepted.is_empty(), "{accepted:?}");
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

        let fallback = RecordingUsage::default();
        drop(groq(&fallback, UsagePurpose::Segment));
        for _ in 0..2 {
            let sent = fallback.sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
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
    }
}
