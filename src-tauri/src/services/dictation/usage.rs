//! What one recording sent to local speech engines, kept in memory until its History entry is
//! saved. It holds counts, model names and random IDs, never audio, text, keys or replies.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use super::{MAX_SEAM_REPAIRS, MAX_SEGMENTS};
use crate::services::polish::Notice;
use crate::storage::{
    TranscriptRecord, UsageAttempt, UsageCorrection, UsageCoverage, UsageSnapshot,
};

/// Every piece twice, every repair once and the whole recording once.
pub(crate) const MAX_ATTEMPTS: usize = 2 * MAX_SEGMENTS + MAX_SEAM_REPAIRS + 1;

/// The usage of one recording. Its retry, its recovery and its local fallback share it. A
/// measurement never waits for another one: what cannot be noted at once is marked as lost.
#[derive(Clone, Default)]
pub(crate) struct RecordingUsage {
    /// What the start of the recording proved about AI Correction.
    pub correction: UsageCorrection,
    local: Arc<Ledger>,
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

impl RecordingUsage {
    /// The usage of the entry `record`, as far as it is known now. `notice` is what the final
    /// correction told the user.
    pub(crate) fn snapshot(
        &self,
        record: &TranscriptRecord,
        notice: Option<Notice>,
    ) -> UsageSnapshot {
        let attempts = self.local.with(|attempts| Some(attempts.clone()));
        let attempts = attempts.unwrap_or_default();
        let lost = self.local.lost.load(Ordering::Acquire);
        let local = record.provider_id == "local";
        let settled =
            !attempts.is_empty() && attempts.iter().all(|attempt| attempt.outcome != "pending");
        let speech = if !local && !lost && attempts.is_empty() {
            UsageCoverage::Unmeasured
        } else if local && record.fallback_from.is_none() && !lost && settled {
            UsageCoverage::Complete
        } else {
            // The requests to a provider that failed first are not measured.
            UsageCoverage::Incomplete
        };
        UsageSnapshot {
            speech,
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
    use crate::storage::UsagePurpose;

    /// A RUN that an engine was sent and has not answered. It counts as failed unless its worker
    /// says otherwise. The worker lets go of it before the caller hears anything.
    pub(crate) struct Sent {
        usage: Arc<Ledger>,
        position: Option<usize>,
    }

    impl RecordingUsage {
        /// Notes a RUN once all of it was written. `pcm` is its audio without any header.
        pub(crate) fn sent(&self, model: &'static str, purpose: UsagePurpose, pcm: &[u8]) -> Sent {
            let position = self.local.with(|attempts| {
                (attempts.len() < MAX_ATTEMPTS).then(|| {
                    attempts.push(UsageAttempt {
                        id: uuid::Uuid::new_v4(),
                        model,
                        purpose,
                        outcome: "pending",
                        samples: pcm.len() as u64 / 2,
                    });
                    attempts.len() - 1
                })
            });
            Sent {
                usage: self.local.clone(),
                position,
            }
        }
    }

    impl Sent {
        pub(crate) fn succeeded(mut self) {
            self.settle("succeeded");
        }

        pub(crate) fn canceled(mut self) {
            self.settle("canceled");
        }

        fn settle(&mut self, outcome: &'static str) {
            if let Some(position) = self.position.take() {
                self.usage.with(|attempts| {
                    attempts.get_mut(position)?.outcome = outcome;
                    Some(())
                });
            }
        }
    }

    impl Drop for Sent {
        fn drop(&mut self) {
            self.settle("failed");
        }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use crate::storage::{
        test_support::transcript, UsagePurpose, APPLE_MODEL, LOCAL_MODEL, LOCAL_MODEL_Q8,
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
        usage.sent(LOCAL_MODEL, UsagePurpose::Segment, &[0; 640])
    }

    fn snapshot(usage: &RecordingUsage) -> UsageSnapshot {
        usage.snapshot(&entry(), None)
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
                    let held = usage.local.attempts.lock().unwrap();
                    let lost = run(&copy);
                    drop(held);
                    lost.succeeded();
                }
                "end" => {
                    let open = run(&copy);
                    let held = usage.local.attempts.lock().unwrap();
                    open.succeeded();
                    drop(held);
                    noted = 2;
                }
                "snapshot" => {
                    let held = usage.local.attempts.lock().unwrap();
                    let contended = snapshot(&copy);
                    drop(held);
                    assert!(contended.attempts.is_empty() && contended.is_valid(&entry()));
                }
                _ => {
                    let _ = std::thread::spawn(move || {
                        let _held = copy.local.attempts.lock().unwrap();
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
            assert!(snapshot.is_valid(&entry()), "{case}");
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
            assert!(usage.snapshot(&record, None).is_valid(&record));
            let accepted = changes.iter().filter(|(_, change): &&(&str, Change)| {
                let (mut record, mut usage) = (record.clone(), usage.snapshot(&record, None));
                change(&mut record, &mut usage);
                usage.is_valid(&record)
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
                ("no samples", |_, usage| usage.attempts[0].samples = 0),
                ("too many samples", |_, usage| {
                    usage.attempts[0].samples = 976_001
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
                ("complete after a hosted model", |_, usage| {
                    usage.speech = UsageCoverage::Complete
                }),
                ("another purpose in a fallback", |_, usage| {
                    usage.attempts[1].purpose = UsagePurpose::Segment
                }),
                ("no hosted model", |record, _| record.fallback_from = None),
                ("local RUNs of a hosted entry", |record, _| {
                    *record = transcript("id", "2026-01-01T00:00:00Z");
                    record.provider_model = Some(LOCAL_MODEL.into());
                }),
            ],
        );
        refuse(
            transcript("id", "2026-01-01T00:00:00Z"),
            &RecordingUsage::default(),
            &[("complete hosted speech", |_, usage| {
                usage.speech = UsageCoverage::Complete
            })],
        );
    }
}
