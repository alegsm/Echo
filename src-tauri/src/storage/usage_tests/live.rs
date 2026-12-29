//! What History holds of a hosted model that got the drafts of a recording, from the requests over
//! the save and the late outcomes to both readers.
use super::period::{summed, told as added, YEAR};
use super::read::{stored, told};
use super::*;
use crate::services::dictation::usage::Correcting;
use CorrectionPurpose::{Final, Preview};
use HostedModel::{Gpt, Haiku, Luna};

const fn counts(values: [Option<u64>; 4]) -> CorrectionReport {
    let [input, cached_input, cache_write, output] = values;
    CorrectionReport {
        input,
        cached_input,
        cache_write,
        output,
    }
}

fn send(usage: &RecordingUsage, model: HostedModel, purpose: CorrectionPurpose) -> Correcting {
    usage.correcting_live(model, purpose, later())
}

const fn word(coverage: UsageCoverage) -> &'static str {
    match coverage {
        UsageCoverage::Complete => "complete",
        UsageCoverage::Incomplete => "incomplete",
        UsageCoverage::Unmeasured => "unmeasured",
    }
}

/// Every reader and SQLite itself agree about all entries, and about how complete each stage is.
fn assert_read(storage: &EchoStorage, db: &Connection, entries: &[&str]) {
    for id in entries {
        let read = storage.usage_for_entry(id).unwrap().unwrap();
        assert_eq!(told(&read), stored(db, id), "{id}");
        let covered = [read.speech, read.correction].map(word);
        assert_eq!(covered, coverage(db, id), "{id}");
    }
    let period = storage.usage_for_period(YEAR.0, YEAR.1, None, None);
    let period = period.unwrap();
    assert_eq!(period.entries, entries.len() as u64);
    assert_eq!(added(&period), summed(db));
    for (column, read) in [
        ("speech_coverage", &period.speech),
        ("correction_coverage", &period.correction),
    ] {
        let sql = format!("SELECT {column},count(*) FROM transcript_usage GROUP BY 1 ORDER BY 1");
        let read = read.iter().map(|(coverage, entries)| {
            let entries = Value::Integer(*entries as i64);
            vec![Value::Text(word(*coverage).into()), entries]
        });
        assert_eq!(Rows::from_iter(read), rows(db, &sql), "{column}");
    }
}

// Keep: every draft and the final text of a hosted model reach the entry and the period with their
// own ID, outcome and counts, in whatever order they end and with either kind of transcription. What
// a provider does not say stays unknown, and a zero stays a zero.
#[test]
fn drafts_that_end_after_the_save_are_counted_once_each() {
    // What the replies say, and what follows from the output of the first.
    for (model, name, reports, billed) in [
        (
            Gpt,
            "groq openai/gpt-oss-20b",
            [
                [Some(36), Some(4), None, Some(16)],
                [Some(0), Some(0), None, Some(0)],
                [None, None, None, Some(5)],
            ],
            ["unavailable -"; 3],
        ),
        (
            Haiku,
            "anthropic claude-haiku-5-5",
            [
                [Some(36), Some(40), Some(7), Some(16)],
                [Some(0); 4],
                [None, Some(3), None, None],
            ],
            ["inferred 16", "inferred 0", "unavailable -"],
        ),
        (
            Luna,
            "openai gpt-6-luna",
            [
                [Some(36), Some(4), None, Some(16)],
                [Some(0), Some(0), None, Some(0)],
                [Some(9), None, None, None],
            ],
            ["inferred 16", "inferred 0", "unavailable -"],
        ),
    ] {
        for streamed in [false, true] {
            let case = format!("{model:?} {streamed}");
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("history.sqlite3");
            let storage = initialized(&path);
            let db = Connection::open(&path).unwrap();
            let usage = RecordingUsage::default();
            let mut record = openai("id");
            if streamed {
                record.provider_id = "elevenlabs-scribe-v3".into();
                record.provider_model = Some("scribe_v3_live".into());
                let scribe = HostedUsage {
                    multilingual: Some(true),
                    remove_fillers: Some(false),
                    ..HostedUsage::new(ProviderId::ElevenLabsScribeV3)
                };
                let mut stream = LiveStream::new(usage.clone());
                stream.dispatched("scribe_v3_live", scribe);
                stream.opened();
                stream.answered();
            } else {
                ask_openai(&usage).settle("succeeded", TOKENS);
            }
            // The first draft has ended before the save, and one never gets an answer.
            let first = send(&usage, model, Preview);
            let ends = ["succeeded", "failed", "succeeded"];
            first.settle(ends[0], counts(reports[0]));
            let second = send(&usage, model, Preview);
            let dropped = send(&usage, model, Preview);
            let last = send(&usage, model, Final);
            let sent = usage.snapshot(&record, streamed, None).corrections;
            let sent: [_; 4] = std::array::from_fn(|n| sent[n].id.to_string());

            let (result, late) = save_around(&storage, &record, streamed, &usage, || {});
            result.unwrap();
            assert_eq!(coverage(&db, "id"), ["complete", "incomplete"], "{case}");
            assert_eq!(pending(&db, "id"), 3, "{case}");
            assert_read(&storage, &db, &["id"]);
            let history = all_but_usage(&db);

            on_runtime(false, async {
                let late = tokio::spawn(late.unwrap().run());
                last.settle(ends[2], counts(reports[2]));
                until(|| pending(&db, "id") == 2).await;
                drop(dropped);
                until(|| pending(&db, "id") == 1).await;
                assert_eq!(coverage(&db, "id"), ["complete", "incomplete"], "{case}");
                second.settle(ends[1], counts(reports[1]));
                late.await.unwrap();
            });
            assert_eq!(coverage(&db, "id"), ["complete"; 2], "{case}");
            assert_eq!(all_but_usage(&db), history, "{case}");
            assert_read(&storage, &db, &["id"]);
            drop(storage);
            let storage = initialized(&path);
            assert_read(&storage, &db, &["id"]);

            let read = stored(&db, "id");
            assert_eq!(read.len(), 5, "{case}");
            let unknown = [None; 4];
            for (id, purpose, end, said, billed) in [
                (&sent[0], "preview", ends[0], reports[0], billed[0]),
                (&sent[1], "preview", ends[1], reports[1], billed[1]),
                (&sent[2], "preview", "canceled", unknown, "unavailable -"),
                (&sent[3], "final", ends[2], reports[2], billed[2]),
            ] {
                let words = format!("correction {name} live {purpose} {end} possible");
                let kinds = [
                    "input_tokens",
                    "cached_input_tokens",
                    "cache_write_tokens",
                    "output_tokens",
                ];
                let mut units: BTreeMap<_, _> = kinds
                    .into_iter()
                    .zip(said)
                    .filter(|(kind, _)| model == Haiku || *kind != "cache_write_tokens")
                    .map(|(kind, value)| {
                        let known = value.map(|value| format!("reported {value}"));
                        (kind.to_owned(), known.unwrap_or("unavailable -".into()))
                    })
                    .collect();
                units.insert("billable_output_tokens".into(), billed.into());
                assert_eq!(read[id], (words, [None; 3], units), "{case} {purpose}");
            }
        }
    }
}

// Keep: the most drafts a recording can have are saved and completed with its final text. One more,
// which was lost, keeps the correction incomplete for good. Both readers tell the two entries and
// their stages apart at every step.
#[test]
fn a_full_recording_is_completed_unless_a_draft_was_lost() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let start = |id: &str, drafts: usize, heard: bool| {
        let usage = RecordingUsage::default();
        let mut speech = Some(ask_openai(&usage));
        if heard {
            speech.take().unwrap().settle("succeeded", TOKENS);
        }
        let mut sent: Vec<_> = (0..drafts).map(|_| send(&usage, Luna, Preview)).collect();
        sent.push(send(&usage, Luna, Final));
        let late = save(&storage, &openai(id), &usage).unwrap();
        (speech, sent, late)
    };
    let end = |mut sent: Vec<Correcting>| {
        while let Some(last) = sent.pop() {
            last.settle("succeeded", counts([Some(1), None, None, Some(1)]));
        }
    };
    let check = |storage: &EchoStorage, open: [usize; 2], full: [&str; 2]| {
        assert_eq!(["full", "over"].map(|id| pending(&db, id)), open);
        assert_eq!(coverage(&db, "full"), full, "{open:?}");
        assert_eq!(coverage(&db, "over"), ["complete", "incomplete"]);
        assert_read(storage, &db, &["full", "over"]);
    };
    let (speech, full, full_late) = start("full", 120, false);
    let (_, over, over_late) = start("over", 121, true);
    check(&storage, [122, 121], ["incomplete"; 2]);
    end(over);
    on_runtime(false, over_late.run());
    check(&storage, [122, 0], ["incomplete"; 2]);
    on_runtime(false, async {
        let late = tokio::spawn(full_late.run());
        end(full);
        until(|| pending(&db, "full") == 1).await;
        check(&storage, [1, 0], ["incomplete", "complete"]);
        speech.unwrap().settle("succeeded", TOKENS);
        late.await.unwrap();
    });
    check(&storage, [0, 0], ["complete"; 2]);
    drop(storage);
    check(&initialized(&path), [0, 0], ["complete"; 2]);
}

// Keep: an outcome counts only for the draft that was saved. A row that says something else about it
// stays as it is, and the others still get theirs.
#[test]
fn a_draft_whose_row_says_something_else_gets_no_outcome() {
    for change in [
        "purpose='final'",
        "purpose='final',mode='final'",
        "model='gpt-oss'",
        "provider='openai'",
        "outcome='failed'",
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        let usage = RecordingUsage::default();
        ask_openai(&usage).settle("succeeded", TOKENS);
        let sent = [Preview, Final].map(|purpose| send(&usage, Haiku, purpose));
        let ids = usage.snapshot(&openai("id"), false, None).corrections;
        let [draft, last] = [0, 1].map(|n| ids[n].id.to_string());
        let late = save(&storage, &openai("id"), &usage).unwrap();
        let sql =
            format!("UPDATE transcript_usage_attempts SET {change} WHERE attempt_id='{draft}'");
        assert_eq!(db.execute(&sql, []), Ok(1));
        let before = stored(&db, "id");
        for sent in sent {
            sent.settle("succeeded", counts([Some(1); 4]));
        }
        on_runtime(false, late.run());
        let after = stored(&db, "id");
        assert_eq!(after[&draft], before[&draft], "{change}");
        assert!(after[&last].0.contains(" succeeded "), "{change}");
    }
}

// Keep: an ID stands for one request. Usage that has one twice, in a stage or in both, is refused
// before it is written. If it ever got further, SQLite would refuse it, and the entry is still saved
// once without any of it.
#[test]
fn a_repeated_id_costs_an_entry_only_its_usage() {
    for across in [false, true] {
        for checked in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("history.sqlite3");
            let storage = initialized(&path);
            let db = Connection::open(&path).unwrap();
            let usage = RecordingUsage::default();
            ask_openai(&usage).settle("succeeded", TOKENS);
            for purpose in [Preview, Preview, Final] {
                send(&usage, Gpt, purpose).settle("succeeded", counts([None; 4]));
            }
            let record = openai("id");
            let mut twice = usage.snapshot(&record, false, None);
            assert!(twice.is_valid(&record, false));
            twice.corrections[1].id = if across {
                twice.attempts[0].id
            } else {
                twice.corrections[0].id
            };
            assert!(!twice.is_valid(&record, false));
            let result = if checked {
                append_measured(&storage, (record, None, twice))
            } else {
                storage.corrected_transcript_writer("um hello".into(), None, Some(twice))(record)
            };
            let result = result.unwrap();
            assert_eq!((result.history_revision, result.affected_count), (1, 1));
            assert_eq!(super::usage(&db, "id"), NO_USAGE);
            assert_unmeasured(&storage.usage_for_entry("id").unwrap().unwrap());
            assert_eq!(storage.list_history(10, None).unwrap().total_count, 1);
        }
    }
}
