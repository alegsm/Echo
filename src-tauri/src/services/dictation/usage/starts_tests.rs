//! What is known of the corrections of a recording whose hosted model also gets drafts, whatever is
//! lost of them. No local engine is needed, so this runs on every platform.
use super::starts::MAX_HOSTED_PREVIEWS;
use super::*;
use crate::storage::{test_support, UsageCoverage};
use uuid::Uuid;
use CorrectionPurpose::{Final, Preview};
use HostedModel::{Gpt, Haiku, Luna};

const NOTHING: CorrectionReport = CorrectionReport {
    input: None,
    cached_input: None,
    cache_write: None,
    output: None,
};

fn later() -> Instant {
    Instant::now() + std::time::Duration::from_secs(60)
}

fn live(usage: &RecordingUsage, model: HostedModel, purpose: CorrectionPurpose) -> Correcting {
    usage.correcting_live(model, purpose, later())
}

const fn starts(model: HostedModel, previews: u8, ended: bool) -> CorrectionStarts {
    CorrectionStarts::Live {
        model,
        previews,
        ended,
    }
}

/// Notes `count` answered requests of a recording that Groq transcribed.
fn speak(usage: &RecordingUsage, count: usize) {
    for _ in 0..count {
        let request = HostedUsage::new(ProviderId::GroqWhisperTurbo);
        let sent = usage.submitted(UsagePurpose::Segment, Some(320), request);
        sent.settle("succeeded", UsageReport::default());
    }
}

/// The entry of that recording.
fn entry() -> TranscriptRecord {
    test_support::transcript("id", "2026-01-01T00:00:00Z")
}

/// Streams a recording to Nova-3, and gives its entry.
fn stream(usage: &RecordingUsage) -> TranscriptRecord {
    let mut record = entry();
    record.provider_id = "deepgram-nova-3".into();
    record.provider_model = Some("nova-3-live".into());
    let mut stream = LiveStream::new(usage.clone());
    let hosted = HostedUsage {
        multilingual: Some(true),
        training_opt_out: Some(true),
        ..HostedUsage::new(ProviderId::DeepgramNova3)
    };
    stream.dispatched("nova-3-live", hosted);
    stream.opened();
    stream.answered();
    record
}

/// Leaves the list of corrections as a thread does that failed while it held it.
fn poison(usage: &RecordingUsage) {
    let usage = usage.clone();
    let _ = std::thread::spawn(move || {
        let _held = usage.ledger.corrections.noted.lock().unwrap();
        panic!("fixture");
    })
    .join();
}

fn rows(usage: &UsageSnapshot) -> Vec<(CorrectionRequest, &'static str)> {
    let rows = usage.corrections.iter();
    rows.map(|row| (row.request, row.outcome)).collect()
}

const ALL: usize = MAX_HOSTED_PREVIEWS as usize;

// Keep: the longest recording keeps every draft and its final text beside all of its speech, with
// Regular and Live transcription. A draft too many is lost and takes no place from the final text.
// The next recording starts with nothing.
#[test]
fn the_longest_recording_keeps_its_drafts_and_its_final_text() {
    assert_eq!(MAX_HOSTED_PREVIEWS, 120);
    for ((model, streamed), over) in [Gpt, Haiku, Luna]
        .into_iter()
        .flat_map(|model| [(model, false), (model, true)])
        .flat_map(|case| [(case, false), (case, true)])
    {
        let case = format!("{model:?} {streamed} {over}");
        let usage = RecordingUsage::default();
        let record = if streamed {
            stream(&usage)
        } else {
            speak(&usage, MAX_ATTEMPTS);
            entry()
        };
        for n in 0..ALL {
            // A retry and a recovery work with copies.
            live(&usage.clone(), model, Preview).settle("succeeded", NOTHING);
            assert_eq!(
                usage.ledger.started.now(),
                starts(model, n as u8 + 1, false)
            );
        }
        let drafts = usage.snapshot(&record, streamed, None);
        assert_eq!(rows(&drafts).len(), ALL, "{case}");
        assert_eq!(drafts.started, starts(model, 120, false), "{case}");
        assert!(drafts.is_valid(&record, streamed), "{case}");
        if over {
            live(&usage, model, Preview).settle("succeeded", NOTHING);
        }
        live(&usage.clone(), model, Final).settle("failed", NOTHING);

        let all = usage.snapshot(&record, streamed, None);
        assert!(all.is_valid(&record, streamed), "{case}");
        assert_eq!(all.speech, UsageCoverage::Complete, "{case}");
        assert_eq!(all.attempts.len(), if streamed { 1 } else { 903 });
        assert_eq!(all.correction, UsageCorrection::Attempted { lost: over });
        assert_eq!(all.started, starts(model, 120, true), "{case}");
        let draft = (CorrectionRequest::HostedLive(model, Preview), "succeeded");
        let mut expected = vec![draft; ALL];
        expected.push((CorrectionRequest::HostedLive(model, Final), "failed"));
        assert_eq!(rows(&all), expected, "{case}");
        let ids = std::collections::BTreeSet::from_iter(all.corrections.iter().map(|row| row.id));
        assert_eq!(ids.len(), ALL + 1, "{case}");

        let next = RecordingUsage::default();
        // Without a correction, nobody looks at the list.
        let held = next.ledger.corrections.noted.lock().unwrap();
        let empty = next.snapshot(&entry(), false, None);
        drop(held);
        assert_eq!(empty.started, CorrectionStarts::Nothing);
        assert_eq!(empty.correction, UsageCorrection::Unknown);
        assert!(!next.ledger.corrections.lost.load(Ordering::Acquire));
    }
}

// Keep: a request that does not fit, comes too late or meets a busy list never waits and takes
// nothing from the others. Which model got drafts, how many and whether the final text followed
// stays known without their rows, and what is left can be saved but is never complete.
#[test]
fn what_started_is_known_without_its_row() {
    let hosted = |purpose| CorrectionRequest::HostedLive(Haiku, purpose);
    let (draft, last) = (hosted(Preview), hosted(Final));
    let only = CorrectionRequest::Hosted(Haiku);
    let local = |purpose| CorrectionRequest::Local(ModelId::Onivo, purpose);
    let start = |usage: &RecordingUsage, request| match request {
        CorrectionRequest::Hosted(model) => usage.correcting(model, later()),
        CorrectionRequest::HostedLive(model, purpose) => live(usage, model, purpose),
        CorrectionRequest::Local(model, purpose) => {
            usage.correcting_locally(model, purpose, later())
        }
    };
    let ended = |requests: &[CorrectionRequest]| -> Vec<_> {
        requests.iter().map(|sent| (*sent, "succeeded")).collect()
    };
    let onivo = |drafted| CorrectionStarts::Local {
        model: ModelId::Onivo,
        drafted,
    };
    let other = CorrectionRequest::HostedLive(Luna, Preview);
    // Each request, and whether it meets a busy list.
    for (case, sent, left, started) in [
        (
            "a lost first draft",
            vec![(draft, true), (draft, false), (last, false)],
            ended(&[draft, last]),
            starts(Haiku, 2, true),
        ),
        (
            "nothing but a lost draft",
            vec![(draft, true)],
            vec![],
            starts(Haiku, 1, false),
        ),
        (
            "a lost final text and its retry",
            vec![(draft, false), (last, true), (last, false)],
            ended(&[draft]),
            starts(Haiku, 1, true),
        ),
        (
            "a second final text",
            vec![(last, false), (last, false)],
            ended(&[last]),
            starts(Haiku, 0, true),
        ),
        (
            "a draft after the final text",
            vec![(draft, false), (last, false), (draft, false)],
            ended(&[draft, last]),
            starts(Haiku, 1, true),
        ),
        (
            "a draft after a lost final text",
            vec![(last, true), (draft, false)],
            vec![],
            starts(Haiku, 0, true),
        ),
        (
            "another model after a lost draft",
            vec![(draft, true), (other, false), (last, false)],
            ended(&[last]),
            starts(Haiku, 1, true),
        ),
        (
            "a model without drafts after a draft",
            vec![(draft, false), (only, false), (last, false)],
            ended(&[draft, last]),
            starts(Haiku, 1, true),
        ),
        (
            "a draft for a model without drafts",
            vec![(only, false), (draft, false), (last, false)],
            ended(&[only]),
            CorrectionStarts::Final(Haiku),
        ),
        (
            "a local model after a hosted one",
            vec![(draft, false), (local(Preview), false), (last, false)],
            ended(&[draft, last]),
            starts(Haiku, 1, true),
        ),
        (
            "a hosted model after a local one",
            vec![(local(Final), true), (draft, false), (local(Final), false)],
            ended(&[local(Final)]),
            onivo(false),
        ),
        (
            "a hosted final text after a local draft",
            vec![(local(Preview), false), (only, false)],
            ended(&[local(Preview)]),
            onivo(true),
        ),
    ] {
        for streamed in [false, true] {
            let usage = RecordingUsage::default();
            let record = if streamed {
                stream(&usage)
            } else {
                speak(&usage, 1);
                entry()
            };
            for (request, busy) in &sent {
                let held = busy.then(|| usage.ledger.corrections.noted.lock().unwrap());
                let sent = start(&usage, *request);
                drop(held);
                sent.settle("succeeded", NOTHING);
            }
            let mut known = usage.snapshot(&record, streamed, None);
            assert_eq!(rows(&known), left, "{case}");
            assert_eq!(known.started, started, "{case}");
            let lost = UsageCorrection::Attempted { lost: true };
            assert_eq!(known.correction, lost, "{case}");
            assert_eq!(known.speech, UsageCoverage::Complete, "{case}");
            // No local model gets the drafts of a live session.
            let fits = !(streamed && started == onivo(true));
            assert_eq!(known.is_valid(&record, streamed), fits, "{case}");
            // A request that was refused left no trace in what started. One that is missing did.
            known.correction = UsageCorrection::Attempted { lost: false };
            let missing = sent
                .iter()
                .any(|(request, busy)| *busy && *request != local(Final));
            let complete = known.is_valid(&record, streamed);
            assert_eq!(complete, fits && !missing, "{case}");
        }
    }
}

// Keep: an outcome or a look that meets a busy list, and a list that a failure left behind, cost only
// the correction. History then still says that something was sent.
#[test]
fn a_busy_or_broken_list_leaves_what_started() {
    for (case, outcomes) in [
        ("outcome", vec!["pending", "succeeded"]),
        ("look", vec![]),
        ("broken before", vec![]),
        ("broken after", vec![]),
    ] {
        let usage = RecordingUsage::default();
        speak(&usage, 1);
        let list = &usage.ledger.corrections.noted;
        if case == "broken before" {
            poison(&usage);
        }
        let draft = live(&usage, Luna, Preview);
        let held = (case == "outcome").then(|| list.lock().unwrap());
        draft.settle("succeeded", NOTHING);
        drop(held);
        live(&usage, Luna, Final).settle("succeeded", NOTHING);
        if case == "broken after" {
            poison(&usage);
        }
        let held = (case == "look").then(|| list.lock().unwrap());
        let known = usage.snapshot(&entry(), false, Some(Notice::Skipped));
        drop(held);
        let left: Vec<_> = rows(&known).into_iter().map(|(_, end)| end).collect();
        assert_eq!(left, outcomes, "{case}");
        assert_eq!(known.started, starts(Luna, 1, true), "{case}");
        let lost = UsageCorrection::Attempted { lost: true };
        assert_eq!(known.correction, lost, "{case}");
        assert_eq!(known.speech, UsageCoverage::Complete, "{case}");
        assert!(known.is_valid(&entry(), false), "{case}");

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = test_support::initialized(&path);
        let write = storage.corrected_transcript_writer("um".into(), None, Some(known));
        write(entry()).unwrap();
        let state = "SELECT correction_state||' '||correction_coverage||' '||(SELECT count(*)
            FROM transcript_usage_attempts WHERE stage='correction') FROM transcript_usage";
        let db = rusqlite::Connection::open(&path).unwrap();
        let state: String = db.query_row(state, [], |row| row.get(0)).unwrap();
        assert_eq!(state, format!("attempted incomplete {}", outcomes.len()));
    }
}

// Keep: a request counts from its start. An entry that is saved before its row is there is
// incomplete, and a row that a later request overtook is left out, so the final text stays last.
#[test]
fn a_start_without_its_row_is_missing_and_never_comes_late() {
    let usage = RecordingUsage::default();
    speak(&usage, 1);
    let (draft, last) = (
        CorrectionRequest::HostedLive(Gpt, Preview),
        CorrectionRequest::HostedLive(Gpt, Final),
    );
    let ledger = &*usage.ledger;
    // What a start does before it asks for the list.
    let reserved = ledger.started.reserve(draft);
    let between = usage.snapshot(&entry(), false, None);
    assert!(between.corrections.is_empty());
    assert_eq!(between.started, starts(Gpt, 1, false));
    let missing = UsageCorrection::Attempted { lost: true };
    assert_eq!(between.correction, missing);
    assert!(between.is_valid(&entry(), false));
    // Nothing is lost yet, so its row can still come.
    ledger.add(draft, reserved);
    let here = usage.snapshot(&entry(), false, None);
    assert_eq!(rows(&here), [(draft, "pending")]);
    assert_eq!(here.correction, UsageCorrection::Attempted { lost: false });

    let reserved = ledger.started.reserve(draft);

    live(&usage, Gpt, Final).settle("succeeded", NOTHING);
    ledger.add(draft, reserved);
    let after = usage.snapshot(&entry(), false, None);
    assert_eq!(rows(&after), [(draft, "pending"), (last, "succeeded")]);
    // The draft that is left is the first one.
    assert_eq!(after.corrections[0].id, here.corrections[0].id);
    assert_eq!(
        (after.started, after.correction),
        (starts(Gpt, 2, true), missing)
    );
    assert!(after.is_valid(&entry(), false));
}

// Keep: copies of a recording can start corrections at once while others look at them. None waits
// for another, no look sees rows that contradict what started, and the limit holds.
#[test]
fn copies_that_start_at_once_agree_on_what_started() {
    let usage = RecordingUsage::default();
    speak(&usage, 1);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..20 {
                    live(&usage.clone(), Luna, Preview).settle("succeeded", NOTHING);
                    let seen = usage.snapshot(&entry(), false, None);
                    assert!(seen.is_valid(&entry(), false));
                }
            });
        }
    });
    live(&usage, Luna, Final).settle("succeeded", NOTHING);
    let all = usage.snapshot(&entry(), false, None);
    assert_eq!(all.started, starts(Luna, 120, true));
    // Forty drafts were too many.
    assert_eq!(all.correction, UsageCorrection::Attempted { lost: true });
    assert!(all.is_valid(&entry(), false));
    let last = CorrectionRequest::HostedLive(Luna, Final);
    assert_eq!(rows(&all).last(), Some(&(last, "succeeded")));
}

/// Makes the usage of an entry contradict itself.
type Change = fn(&mut UsageSnapshot);

// Keep: rows that one recording cannot have sent are never saved, and a loss excuses none of them.
#[test]
fn drafts_that_contradict_their_recording_are_not_stored() {
    let usage = RecordingUsage::default();
    speak(&usage, 1);
    for purpose in [Preview, Preview, Final] {
        live(&usage, Luna, purpose).settle("succeeded", NOTHING);
    }
    for lost in [false, true] {
        let whole = || {
            let mut whole = usage.snapshot(&entry(), false, None);
            whole.correction = UsageCorrection::Attempted { lost };
            whole
        };
        assert!(whole().is_valid(&entry(), false));
        let changes: [(&str, Change); 17] = [
            ("another model", |usage| {
                usage.corrections[1].request = CorrectionRequest::HostedLive(Gpt, Preview)
            }),
            ("a model without drafts", |usage| {
                usage.corrections[2].request = CorrectionRequest::Hosted(Luna)
            }),
            ("a local model", |usage| {
                usage.corrections[1].request = CorrectionRequest::Local(ModelId::S1, Preview)
            }),
            ("a draft after the final text", |usage| {
                usage.corrections.swap(1, 2)
            }),
            ("a second final text", |usage| {
                usage.corrections[1].request = CorrectionRequest::HostedLive(Luna, Final)
            }),
            ("a draft nobody sent", |usage| {
                usage.started = starts(Luna, 1, true)
            }),
            ("a final text nobody sent", |usage| {
                usage.started = starts(Luna, 2, false)
            }),
            ("the starts of another model", |usage| {
                usage.started = starts(Haiku, 2, true)
            }),
            ("the starts of a model without drafts", |usage| {
                usage.started = CorrectionStarts::Final(Luna)
            }),
            ("nothing started", |usage| {
                usage.started = CorrectionStarts::Nothing
            }),
            ("nothing started and nothing left", |usage| {
                usage.started = CorrectionStarts::Nothing;
                usage.corrections.clear();
            }),
            ("skipped but started", |usage| {
                usage.corrections.clear();
                usage.correction = UsageCorrection::Skipped;
            }),
            ("too many drafts", |usage| {
                let draft = usage.corrections[0].clone();
                usage.corrections = vec![draft; ALL + 1];
                (usage.corrections.iter_mut()).for_each(|sent| sent.id = Uuid::new_v4());
                usage.started = starts(Luna, 121, false);
            }),
            ("the ID of another draft", |usage| {
                usage.corrections[1].id = usage.corrections[0].id
            }),
            ("the ID of a speech request", |usage| {
                usage.corrections[2].id = usage.attempts[0].id
            }),
            ("a report without a reply", |usage| {
                usage.corrections[0].outcome = "timeout";
                usage.corrections[0].reported.input = Some(0);
            }),
            ("a cache write of another provider", |usage| {
                usage.corrections[0].reported.cache_write = Some(0)
            }),
        ];
        for (case, change) in changes {
            let mut changed = whole();
            change(&mut changed);
            assert!(!changed.is_valid(&entry(), false), "{case} {lost}");
        }
        // Only a loss explains a row that is not there.
        for missing in 0..3 {
            let mut left = whole();
            left.corrections.remove(missing);
            assert_eq!(left.is_valid(&entry(), false), lost, "{missing}");
        }
    }
}

// Keep: a loss explains rows that are not there, never starts that no recording can have. Those are
// refused whichever rows are left, and all others go with every part of their own rows.
#[test]
fn a_loss_explains_only_starts_that_can_have_happened() {
    let usage = RecordingUsage::default();
    speak(&usage, 1);
    for purpose in [Preview, Preview, Final] {
        live(&usage, Luna, purpose).settle("succeeded", NOTHING);
    }
    let mut wrong = vec![];
    for (previews, ended, possible) in [
        (0, false, false),
        // The final text can be all there was, and any row can be lost.
        (0, true, true),
        (1, false, true),
        (2, true, true),
        (120, false, true),
        (120, true, true),
        (121, false, false),
        (121, true, false),
        (u8::MAX, true, false),
    ] {
        // Every part of the three rows, from none to all.
        for kept in 0..8_u8 {
            let mut left = usage.snapshot(&entry(), false, None);
            left.correction = UsageCorrection::Attempted { lost: true };
            left.started = starts(Luna, previews, ended);
            let mut bits = (0..3).map(|n| kept & (1 << n) != 0);
            left.corrections.retain(|_| bits.next().unwrap());
            let drafts = (kept & 3).count_ones() as u8;
            let fits = drafts <= previews && (ended || kept < 4);
            if left.is_valid(&entry(), false) != (possible && fits) {
                wrong.push((previews, ended, rows(&left).len()));
            }
        }
    }
    assert_eq!(wrong, [], "drafts, final text and rows");
}
