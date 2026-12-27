use super::test_support::{initialized, transcript};
use super::*;
use crate::providers::ProviderId;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::services::dictation::usage::Sending;
use crate::services::dictation::usage::{CorrectionStarts, LiveStream, RecordingUsage, Submitted};
use crate::services::polish::{HostedModel, ModelId};
use rusqlite::{ffi, types::Value};
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr};

mod live;
mod period;
mod read;

type Rows = Vec<Vec<Value>>;

/// The usage tables in name order, which is also parent before child.
pub(super) const USAGE_TABLES: [&str; 3] = [
    "transcript_usage",
    "transcript_usage_attempts",
    "transcript_usage_units",
];
pub(super) const NO_USAGE: [Rows; 3] = [vec![], vec![], vec![]];
/// Takes a database back to the schema before usage.
pub(super) const DROP_USAGE: &str = "DROP TABLE transcript_usage_units;
    DROP TABLE transcript_usage_attempts;
    DROP TABLE transcript_usage;";

fn rows(db: &Connection, sql: &str) -> Rows {
    let mut statement = db.prepare(sql).unwrap();
    let columns = statement.column_count();
    let rows = statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap();
    rows.map(Result::unwrap).collect()
}

pub(super) fn usage_tables(db: &Connection) -> Vec<String> {
    let mut statement = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name GLOB 'transcript_usage*' ORDER BY name")
        .unwrap();
    let names = statement.query_map([], |row| row.get(0)).unwrap();
    names.map(Result::unwrap).collect()
}

/// Every stored usage value of one entry, table by table, in the order of its IDs and kinds.
pub(super) fn usage(db: &Connection, id: &str) -> [Rows; 3] {
    USAGE_TABLES.map(|table| {
        rows(
            db,
            &format!("SELECT * FROM {table} WHERE transcript_id='{id}' ORDER BY 1,2,3"),
        )
    })
}

/// A dictation whose hosted request timed out, whose retry failed and which a local model
/// finished, followed by two correction drafts and a final pass.
pub(super) fn insert_usage(db: &Connection, id: &str) {
    db.execute_batch(
        &"BEGIN;
          INSERT INTO transcript_usage VALUES('$id','incomplete','incomplete','attempted');
          INSERT INTO transcript_usage_attempts VALUES
            ('$id','00000000-0000-4000-8000-000000000001','speech','deepgram-nova-3','nova-3','regular','whole','timeout','possible',1,1,0),
            ('$id','00000000-0000-4000-8000-000000000002','speech','deepgram-nova-3','nova-3','regular','whole','failed','unknown',1,1,0),
            ('$id','00000000-0000-4000-8000-000000000003','speech','local','parakeet','local','fallback','succeeded','free',NULL,NULL,NULL),
            ('$id','00000000-0000-4000-8000-000000000004','correction','openai','gpt','live','preview','succeeded','confirmed',NULL,NULL,NULL),
            ('$id','00000000-0000-4000-8000-000000000005','correction','openai','gpt','live','preview','canceled','unknown',NULL,NULL,NULL),
            ('$id','00000000-0000-4000-8000-000000000006','correction','openai','gpt','live','final','succeeded','possible',NULL,NULL,NULL);
          INSERT INTO transcript_usage_units VALUES
            ('$id','00000000-0000-4000-8000-000000000001','submitted_samples_16khz',160000,'measured'),
            ('$id','00000000-0000-4000-8000-000000000001','billable_ms',NULL,'unavailable'),
            ('$id','00000000-0000-4000-8000-000000000002','submitted_samples_16khz',160000,'measured'),
            ('$id','00000000-0000-4000-8000-000000000002','minimum_ms',1000,'inferred'),
            ('$id','00000000-0000-4000-8000-000000000003','submitted_samples_16khz',160000,'measured'),
            ('$id','00000000-0000-4000-8000-000000000004','input_tokens',120,'reported'),
            ('$id','00000000-0000-4000-8000-000000000004','cached_input_tokens',0,'reported'),
            ('$id','00000000-0000-4000-8000-000000000005','output_tokens',NULL,'unavailable'),
            ('$id','00000000-0000-4000-8000-000000000006','output_tokens',40,'reported');
          COMMIT;"
            .replace("$id", id),
    )
    .unwrap();
}

/// Everything in the database except usage: the schema, then each table's raw rows.
fn all_but_usage(db: &Connection) -> Vec<Rows> {
    let schema = "SELECT name,sql FROM sqlite_master WHERE tbl_name NOT GLOB 'transcript_usage*' ORDER BY name";
    let mut tables = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT GLOB 'transcript_usage*' ORDER BY name")
        .unwrap();
    let names = tables.query_map([], |row| row.get::<_, String>(0)).unwrap();
    std::iter::once(rows(db, schema))
        .chain(names.map(|name| {
            rows(
                db,
                &format!("SELECT * FROM {} ORDER BY rowid", name.unwrap()),
            )
        }))
        .collect()
}

// Keep: a database from before usage gains three empty tables and nothing else changes in it,
// so its entries read as unmeasured rather than as zero.
#[test]
fn a_database_without_usage_opens_unchanged_and_unmeasured() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let patch = SettingsPatch {
        history_retention_days: PatchValue::Value(Some(30)),
        restore_clipboard: Some(false),
        ..Default::default()
    };
    storage.update_settings(0, patch).unwrap();
    let mut fallback = transcript("fallback", "9998-01-01T00:00:00Z");
    fallback.provider_id = "local".into();
    fallback.provider_model = Some(LOCAL_MODEL.into());
    fallback.fallback_from = Some("groq-whisper-turbo".into());
    (fallback.language, fallback.prompt) = (None, None);
    let stages = LocalStages {
        load_ms: Some(3.),
        run_ms: 7.,
    };
    storage.corrected_transcript_writer("um hello".into(), Some(stages), None)(fallback).unwrap();
    storage
        .append_transcript(transcript("hosted", "9998-01-02T00:00:00Z"))
        .unwrap();
    storage
        .update_transcript_delivery("hosted", 1, "copied", None)
        .unwrap();
    drop(storage);

    let db = Connection::open(&path).unwrap();
    db.execute_batch(DROP_USAGE).unwrap();
    assert!(usage_tables(&db).is_empty());
    let before = all_but_usage(&db);
    for _ in 0..2 {
        drop(initialized(&path));
        assert_eq!(all_but_usage(&db), before);
        assert_eq!(usage_tables(&db), USAGE_TABLES);
        for table in USAGE_TABLES {
            assert_eq!(rows(&db, &format!("SELECT * FROM {table}")), Rows::new());
        }
    }
    let storage = initialized(&path);
    for (id, provider, fallback_from) in [
        ("fallback", "local", Some("groq-whisper-turbo")),
        ("hosted", "groq-whisper-turbo", None),
    ] {
        let read = storage.usage_for_entry(id).unwrap().unwrap();
        assert_eq!(
            (&*read.provider, read.fallback_from.as_deref()),
            (provider, fallback_from)
        );
        assert_unmeasured(&read);
    }
    assert_eq!(all_but_usage(&db), before);
}

/// Unmeasured says that nothing is known, not that nothing was used.
fn assert_unmeasured(read: &EntryUsage) {
    assert_eq!(read.recorded_ms, 1_000);
    assert_eq!(
        [read.speech, read.correction],
        [UsageCoverage::Unmeasured; 2]
    );
    assert_eq!(read.correction_state, "unknown");
    assert!(read.attempts.is_empty());
}

// Keep: every dispatch of an entry stays a separate row, and an unknown amount stays apart from
// a reported zero, through a replayed save, either delivery outcome and a restart.
#[test]
fn usage_survives_replay_delivery_and_restart_exactly() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let deliveries = [("copied", None), ("failed", Some("insertion_failed"))];
    let before = deliveries.map(|(id, _)| {
        let record = transcript(id, "9998-01-01T00:00:00Z");
        storage.append_transcript(record.clone()).unwrap();
        insert_usage(&db, id);
        let stored = usage(&db, id);
        let replayed = storage.append_transcript(record).unwrap();
        assert_eq!(replayed.affected_count, 0);
        assert_eq!(usage(&db, id), stored, "{id}");
        stored
    });
    for id in ["disabled", "skipped", "unknown", "unmeasured"] {
        storage
            .append_transcript(transcript(id, "9998-01-01T00:00:00Z"))
            .unwrap();
    }
    db.execute_batch(
        "INSERT INTO transcript_usage VALUES
           ('disabled','complete','complete','disabled'),
           ('skipped','complete','complete','skipped'),
           ('unknown','unmeasured','unmeasured','unknown')",
    )
    .unwrap();
    for (id, error) in deliveries {
        storage
            .update_transcript_delivery(id, 1, id, error)
            .unwrap();
    }
    assert_eq!(deliveries.map(|(id, _)| usage(&db, id)), before);
    drop((storage, db));

    let storage = initialized(&path);
    let db = storage.lock().unwrap();
    assert_eq!(deliveries.map(|(id, _)| usage(&db, id)), before);
    let text = |value: &str| Value::Text(value.into());
    assert_eq!(
        rows(
            &db,
            "SELECT kind,value,source FROM transcript_usage_units
             WHERE transcript_id='failed' AND coalesce(value,0)=0 ORDER BY kind"
        ),
        [
            [text("billable_ms"), Value::Null, text("unavailable")],
            [
                text("cached_input_tokens"),
                Value::Integer(0),
                text("reported")
            ],
            [text("output_tokens"), Value::Null, text("unavailable")],
        ]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT id,correction_state,(SELECT count(*) FROM transcript_usage_attempts a
               WHERE a.transcript_id=id)
             FROM transcripts LEFT JOIN transcript_usage ON transcript_id=id ORDER BY id"
        ),
        [
            [text("copied"), text("attempted"), Value::Integer(6)],
            [text("disabled"), text("disabled"), Value::Integer(0)],
            [text("failed"), text("attempted"), Value::Integer(6)],
            [text("skipped"), text("skipped"), Value::Integer(0)],
            [text("unknown"), text("unknown"), Value::Integer(0)],
            [text("unmeasured"), Value::Null, Value::Integer(0)],
        ]
    );
}

// Keep: SQLite itself refuses usage that contradicts its own row, whichever code writes it, and
// accepts every value the later writers need.
#[test]
fn usage_tables_accept_their_vocabulary_and_refuse_contradictions() {
    let root = tempfile::tempdir().unwrap();
    let storage = initialized(&root.path().join("history.sqlite3"));
    for id in ["entry", "other", "unmeasured"] {
        storage
            .append_transcript(transcript(id, "9998-01-01T00:00:00Z"))
            .unwrap();
    }
    let db = storage.lock().unwrap();
    // One row in each table, and an entry whose usage has no attempts.
    let attempt = uuid::Uuid::new_v4().to_string();
    db.execute_batch(&format!(
        "INSERT INTO transcript_usage VALUES
           ('entry','complete','complete','attempted'), ('other','complete','complete','disabled');
         INSERT INTO transcript_usage_attempts VALUES
           ('entry','{attempt}','speech','groq','whisper','regular','whole','succeeded','possible',NULL,NULL,NULL);
         INSERT INTO transcript_usage_units VALUES('entry','{attempt}','submitted_ms',1,'measured');"
    ))
    .unwrap();
    let [parents, attempts, units] = USAGE_TABLES;
    let set = |table: &str, change: &str| {
        db.execute(
            &format!("UPDATE {table} SET {change} WHERE transcript_id='entry'"),
            [],
        )
    };

    for (table, column, values) in [
        (parents, "speech_coverage", "incomplete unmeasured complete"),
        (
            parents,
            "correction_coverage",
            "incomplete unmeasured complete",
        ),
        (
            parents,
            "correction_state",
            "disabled skipped unknown attempted",
        ),
        (
            attempts,
            "outcome",
            "pending failed timeout canceled succeeded",
        ),
        (attempts, "charge_state", "confirmed unknown possible"),
        (units, "source", "reported inferred measured"),
        (
            units,
            "kind",
            "submitted_samples_16khz reported_ms billable_ms minimum_ms increment_ms \
             stream_minimum_ms stream_elapsed_ms effective_terms input_tokens \
             cached_input_tokens cache_write_tokens output_tokens billable_output_tokens \
             audio_input_tokens text_input_tokens text_output_tokens submitted_ms",
        ),
    ] {
        for value in values.split_whitespace() {
            assert_eq!(
                set(table, &format!("{column}='{value}'")),
                Ok(1),
                "{column}={value}"
            );
        }
    }
    for dispatch in [
        "speech regular segment groq",
        "speech regular repair groq",
        "speech regular fallback groq",
        "speech local segment local",
        "speech local repair local",
        "speech local whole local",
        "speech local fallback local",
        "speech live stream groq",
        "correction live preview groq",
        "correction live preview local",
        "correction live final groq",
        "correction live final local",
        "correction final final groq",
        "correction final final local",
        "speech regular whole groq",
    ] {
        assert_eq!(
            set(attempts, &dispatch_change(dispatch)),
            Ok(1),
            "{dispatch}"
        );
    }
    for change in [
        "multilingual=0,training_opt_out=0,remove_fillers=0",
        "multilingual=1,training_opt_out=1,remove_fillers=1",
    ] {
        assert_eq!(set(attempts, change), Ok(1), "{change}");
    }
    for change in [
        "value=0",
        "value=9223372036854775807",
        "value=NULL,source='unavailable'",
        "value=1,source='measured'",
    ] {
        assert_eq!(set(units, change), Ok(1), "{change}");
    }

    let before = USAGE_TABLES.map(|table| rows(&db, &format!("SELECT * FROM {table}")));
    let refuse = |result: rusqlite::Result<usize>, code: i32, case: &str| {
        let error = result.expect_err(case);
        let found = error.sqlite_error().map(|error| error.extended_code);
        assert_eq!(found, Some(code), "{case}: {error}");
        error
    };
    // Every check has the same code, so its own name tells which one refused.
    let refuse_check = |result, constraint: &str, case: &str| {
        let error = refuse(result, ffi::SQLITE_CONSTRAINT_CHECK, case).to_string();
        assert!(error.contains(constraint), "{case}: {error}");
    };
    let required = [
        (
            parents,
            "transcript_id speech_coverage correction_coverage correction_state",
        ),
        (
            attempts,
            "transcript_id attempt_id stage provider model mode purpose outcome charge_state",
        ),
        (units, "transcript_id attempt_id kind source"),
    ];
    for (table, columns) in required {
        for column in columns.split_whitespace() {
            let change = format!("{column}=NULL");
            refuse(
                set(table, &change),
                ffi::SQLITE_CONSTRAINT_NOTNULL,
                &format!("{table}.{change}"),
            );
        }
    }
    let too_long = "printf('%0129d',0)";
    for (table, constraint, column, values) in [
        (
            parents,
            "usage_transcript_id",
            "transcript_id",
            vec!["''", "x'61'", too_long],
        ),
        (
            parents,
            "usage_speech_coverage",
            "speech_coverage",
            vec!["'none'", "''", "0"],
        ),
        (
            parents,
            "usage_correction_coverage",
            "correction_coverage",
            vec!["'none'"],
        ),
        (
            parents,
            "usage_correction_state",
            "correction_state",
            vec!["'off'"],
        ),
        (
            attempts,
            "usage_attempt_id",
            "attempt_id",
            vec![
                "''",
                "CAST(attempt_id AS BLOB)",
                "'00000000-0000-4000-8000-00000000000A'",
                "'00000000-0000-4000-8000-00000000000g'",
                "'00000000-0000-4000-8000-00000000000-'",
                "'00000000-0000-1000-8000-000000000001'",
                "'00000000-0000-4000-c000-000000000001'",
                "'00000000000040008000000000000001'",
                "'{00000000-0000-4000-8000-000000000001}'",
                "attempt_id||char(0)||'x'",
            ],
        ),
        (
            attempts,
            "usage_attempt_provider",
            "provider",
            vec!["''", "x'61'", too_long],
        ),
        (
            attempts,
            "usage_attempt_model",
            "model",
            vec!["''", "x'61'", too_long],
        ),
        (attempts, "usage_attempt_outcome", "outcome", vec!["'done'"]),
        (
            attempts,
            "usage_attempt_charge",
            "charge_state",
            vec!["'paid'"],
        ),
        (
            attempts,
            "usage_attempt_multilingual",
            "multilingual",
            vec!["2", "'1'", "1.0"],
        ),
        (
            attempts,
            "usage_attempt_training_opt_out",
            "training_opt_out",
            vec!["2", "'1'", "1.0"],
        ),
        (
            attempts,
            "usage_attempt_remove_fillers",
            "remove_fillers",
            vec!["2", "'1'", "1.0"],
        ),
        (
            units,
            "usage_unit_kind",
            "kind",
            vec!["'price'", "'recorded_ms'"],
        ),
        (
            units,
            "usage_unit_quantity",
            "value",
            vec!["-1", "'1'", "1.0", "1.5", "x'01'", "NULL"],
        ),
        (
            units,
            "usage_unit_quantity",
            "source",
            vec!["'guessed'", "'unavailable'"],
        ),
    ] {
        for value in values {
            let change = format!("{column}={value}");
            refuse_check(set(table, &change), constraint, &change);
        }
    }
    for (constraint, dispatches) in [
        (
            "usage_attempt_dispatch",
            vec![
                "speech regular stream groq",
                "speech local stream local",
                "speech live segment groq",
                "speech live repair groq",
                "speech live whole groq",
                "speech live fallback groq",
                "speech final whole groq",
                "speech regular preview groq",
                "correction final preview groq",
                "correction regular final groq",
                "correction live stream groq",
                "polish final final groq",
            ],
        ),
        (
            "usage_attempt_speech_provider",
            vec![
                "speech local segment groq",
                "speech local whole groq",
                "speech regular whole local",
                "speech live stream local",
            ],
        ),
    ] {
        for dispatch in dispatches {
            refuse_check(
                set(attempts, &dispatch_change(dispatch)),
                constraint,
                dispatch,
            );
        }
    }
    // Each dispatch here is valid, so only the charge is wrong.
    for (dispatch, charges) in [
        ("speech regular whole groq", "free"),
        ("speech live stream groq", "free"),
        ("correction final final groq", "free"),
        ("speech local whole local", "possible confirmed unknown"),
        ("correction final final local", "possible confirmed unknown"),
    ] {
        for charge in charges.split(' ') {
            refuse_check(
                set(attempts, &attempt_change(dispatch, charge)),
                "usage_attempt_charge",
                &format!("{dispatch} {charge}"),
            );
        }
    }
    // The same dispatch and the same quantity are recorded once.
    for table in USAGE_TABLES {
        refuse(
            db.execute(&format!("INSERT INTO {table} SELECT * FROM {table}"), []),
            ffi::SQLITE_CONSTRAINT_PRIMARYKEY,
            table,
        );
    }
    // Usage needs its entry, an attempt its usage, and a quantity an attempt of the same entry.
    for orphan in [
        "INSERT INTO transcript_usage VALUES('absent','complete','complete','disabled')",
        "INSERT INTO transcript_usage_attempts SELECT 'unmeasured',attempt_id,stage,provider,model,mode,purpose,outcome,charge_state,NULL,NULL,NULL FROM transcript_usage_attempts",
        "INSERT INTO transcript_usage_units SELECT 'other',attempt_id,kind,value,source FROM transcript_usage_units",
    ] {
        refuse(db.execute(orphan, []), ffi::SQLITE_CONSTRAINT_FOREIGNKEY, orphan);
    }
    assert_eq!(
        USAGE_TABLES.map(|table| rows(&db, &format!("SELECT * FROM {table}"))),
        before
    );
}

/// "stage mode purpose provider" as an assignment, with a charge that provider allows.
fn dispatch_change(dispatch: &str) -> String {
    let charge = if dispatch.ends_with(" local") {
        "free"
    } else {
        "possible"
    };
    attempt_change(dispatch, charge)
}

fn attempt_change(dispatch: &str, charge: &str) -> String {
    let words: Vec<_> = dispatch.split(' ').collect();
    format!(
        "stage='{}',mode='{}',purpose='{}',provider='{}',charge_state='{charge}'",
        words[0], words[1], words[2], words[3]
    )
}

// Keep: usage that fails half way takes its new entry and the History revision back with it.
#[test]
fn a_failed_usage_transaction_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let storage = initialized(&root.path().join("history.sqlite3"));
    storage
        .append_transcript(transcript("saved", "9998-01-01T00:00:00Z"))
        .unwrap();
    let mut connection = storage.lock().unwrap();
    insert_usage(&connection, "saved");
    let before = (all_but_usage(&connection), usage(&connection, "saved"));

    let transaction = connection.transaction().unwrap();
    history::insert(&transaction, &transcript("new", "9998-01-02T00:00:00Z")).unwrap();
    history::increment_history_revision(&transaction).unwrap();
    transaction
        .execute_batch(
            "INSERT INTO transcript_usage SELECT 'new',speech_coverage,correction_coverage,correction_state FROM transcript_usage;
             INSERT INTO transcript_usage_attempts SELECT 'new',attempt_id,stage,provider,model,mode,purpose,outcome,charge_state,multilingual,training_opt_out,remove_fillers FROM transcript_usage_attempts;",
        )
        .unwrap();
    assert_eq!(usage(&transaction, "new")[1].len(), 6);
    transaction
        .execute(
            "INSERT INTO transcript_usage_units SELECT 'new',attempt_id,kind,-1,source FROM transcript_usage_units",
            [],
        )
        .unwrap_err();
    drop(transaction);

    assert_eq!(usage(&connection, "new"), NO_USAGE);
    assert_eq!(
        (all_but_usage(&connection), usage(&connection, "saved")),
        before
    );
}

/// An entry with the stages of its local engine and the usage of its recording.
type Measured = (TranscriptRecord, Option<LocalStages>, UsageSnapshot);

/// A dictation that `model` transcribed, with a RUN for each way one can end. It ran as the
/// fallback of `hosted` if there is one.
fn measured(id: &str, model: &'static str, hosted: Option<&str>) -> Measured {
    let mut record = transcript(id, "9998-01-01T00:00:00Z");
    record.provider_id = "local".into();
    record.provider_model = Some(model.into());
    record.fallback_from = hosted.map(str::to_owned);
    record.language = (model == APPLE_MODEL).then(|| "en-US".into());
    record.prompt = None;
    let stages = LocalStages {
        load_ms: Some(3.),
        run_ms: 7.,
    };
    let runs = [
        (UsagePurpose::Segment, "failed", 1),
        (UsagePurpose::Segment, "pending", 16_000),
        (UsagePurpose::Repair, "canceled", 320),
        (UsagePurpose::Whole, "succeeded", 976_000),
    ];
    let usage = UsageSnapshot {
        speech: UsageCoverage::Incomplete,
        correction: UsageCorrection::Disabled,
        attempts: runs
            .map(|(purpose, outcome, samples)| UsageAttempt {
                id: uuid::Uuid::new_v4(),
                model,
                purpose: hosted.map_or(purpose, |_| UsagePurpose::Fallback),
                outcome,
                samples: Some(samples),
                hosted: None,
            })
            .into(),
        corrections: vec![],
        started: CorrectionStarts::Nothing,
    };
    assert!(usage.is_valid(&record, false));
    (record, Some(stages), usage)
}

/// A dictation that was sent to `provider`. Its entry comes from there, or from the local model
/// that took over. The reply to the first request said `reported` about its usage.
fn submitted(id: &str, provider: ProviderId, reported: UsageReport, taken_over: bool) -> Measured {
    let (mut record, mut stages, mut usage) = measured(id, LOCAL_MODEL, Some(provider.as_str()));
    let purposes = if taken_over {
        [UsagePurpose::Segment; 3]
    } else {
        record = transcript(id, "9998-01-01T00:00:00Z");
        record.provider_id = provider.as_str().into();
        record.provider_model = Some(provider.model().into());
        usage.attempts.clear();
        stages = None;
        [
            UsagePurpose::Segment,
            UsagePurpose::Repair,
            UsagePurpose::Whole,
        ]
    };
    let full = HostedUsage {
        multilingual: (provider == ProviderId::DeepgramNova3).then_some(true),
        training_opt_out: (provider == ProviderId::DeepgramNova3).then_some(false),
        remove_fillers: (provider == ProviderId::ElevenLabsScribeV3).then_some(true),
        terms: Some(0),
        stream_elapsed_ms: None,
        reported,
        provider,
    };
    let bare = HostedUsage {
        terms: None,
        reported: UsageReport::default(),
        ..full
    };
    let requests = [
        ("succeeded", Some(16_000), full),
        ("timeout", None, bare),
        ("canceled", Some(320), bare),
    ];
    let requests = requests.into_iter().zip(purposes);
    let requests = requests.map(|((outcome, samples, hosted), purpose)| UsageAttempt {
        id: uuid::Uuid::new_v4(),
        model: provider.model(),
        purpose,
        outcome,
        samples,
        hosted: Some(hosted),
    });
    usage.attempts.splice(0..0, requests);
    (record, stages, usage)
}

fn live_model(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::ElevenLabsScribeV3 => "scribe_v3_live",
        _ => "nova-3-live",
    }
}

/// A dictation that was streamed to `provider`, which wrote its text, or which took too long and
/// left it to the local model.
fn streamed(id: &str, provider: ProviderId, reported: UsageReport, taken_over: bool) -> Measured {
    let (mut record, stages, mut usage) = submitted(id, provider, reported, taken_over);
    let runs = usage.attempts.split_off(3);
    usage.attempts.truncate(1);
    let stream = &mut usage.attempts[0];
    stream.model = live_model(provider);
    stream.purpose = UsagePurpose::Stream;
    let hosted = stream.hosted.as_mut().unwrap();
    hosted.multilingual = Some(true);
    hosted.stream_elapsed_ms = Some(2_500);
    if taken_over {
        stream.outcome = "timeout";
    } else {
        record.provider_model = Some(stream.model.into());
    }
    usage.attempts.extend(runs);
    (record, stages, usage)
}

/// The quantities a reply can report, in the order of [`report`].
const REPORTED: [&str; 5] = [
    "reported_ms",
    "input_tokens",
    "output_tokens",
    "audio_input_tokens",
    "text_input_tokens",
];

const fn report(values: [Option<u64>; 5]) -> UsageReport {
    let [ms, input_tokens, output_tokens, audio_input_tokens, text_input_tokens] = values;
    UsageReport {
        ms,
        input_tokens,
        output_tokens,
        audio_input_tokens,
        text_input_tokens,
    }
}

fn ids(measured: &Measured) -> Vec<String> {
    let attempts = measured.2.attempts.iter();
    attempts.map(|attempt| attempt.id.to_string()).collect()
}

/// The source and the value of each kind of quantity that an attempt has.
fn units(db: &Connection, attempt: &str) -> BTreeMap<String, String> {
    let sql = format!(
        "SELECT kind, source||' '||ifnull(value,'-') FROM transcript_usage_units
         WHERE attempt_id='{attempt}'"
    );
    let mut query = db.prepare(&sql).unwrap();
    let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
    rows.unwrap().map(Result::unwrap).collect()
}

/// What [`units`] gives for a request to `provider`.
fn request_units(
    provider: ProviderId,
    [samples, terms]: [Option<u64>; 2],
    reported: [Option<u64>; 5],
) -> BTreeMap<String, String> {
    let groq = provider == ProviderId::GroqWhisperTurbo;
    let tokens = provider == ProviderId::OpenAiTranscribe;
    let reported = REPORTED.into_iter().zip(reported);
    let reported = reported.take(if tokens { 5 } else { 1 });
    [
        ("submitted_samples_16khz", "measured", samples),
        ("effective_terms", "measured", terms),
        ("minimum_ms", "inferred", groq.then_some(10_000)),
        ("increment_ms", "", None),
        ("billable_ms", "", None),
    ]
    .into_iter()
    .chain(reported.map(|(kind, value)| (kind, "reported", value)))
    .map(|(kind, source, value)| {
        let known = value.map(|value| format!("{source} {value}"));
        (kind.into(), known.unwrap_or("unavailable -".into()))
    })
    .collect()
}

/// What [`units`] gives for a live connection to `provider`.
fn stream_units(
    provider: ProviderId,
    [samples, terms, elapsed]: [Option<u64>; 3],
    reported: [Option<u64>; 5],
) -> BTreeMap<String, String> {
    let mut units = request_units(provider, [samples, terms], reported);
    let elapsed = elapsed.map(|ms| format!("measured {ms}"));
    let unknown = || "unavailable -".to_owned();
    units.insert("stream_minimum_ms".into(), unknown());
    units.insert("stream_elapsed_ms".into(), elapsed.unwrap_or_else(unknown));
    units
}

/// Saves an entry whose text was "um hello" before AI Correction, with its usage if that is valid,
/// as a finished dictation does. One with a stream was made for a live session.
fn append_measured(storage: &EchoStorage, measured: Measured) -> StorageResult<HistoryMutation> {
    let (record, stages, usage) = measured;
    let mut attempts = usage.attempts.iter();
    let live = attempts.any(|attempt| attempt.purpose == UsagePurpose::Stream);
    let usage = Some(usage).filter(|usage| usage.is_valid(&record, live));
    storage.corrected_transcript_writer("um hello".into(), stages, usage)(record)
}

// Keep: History saves what was measured with the new entry, and the same save again, a save of
// another entry under its ID, both delivery outcomes and a restart leave it as it was.
#[test]
fn measured_usage_is_saved_once_with_its_entry() {
    let local = ["segment", "segment", "repair", "whole"];
    for (model, hosted, purposes) in [
        (LOCAL_MODEL, None, local),
        (APPLE_MODEL, None, local),
        (LOCAL_MODEL_Q8, Some("groq-whisper-turbo"), ["fallback"; 4]),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        let new = measured("entry", model, hosted);
        let ids = ids(&new);
        append_measured(&storage, new).unwrap();

        let text = |value: &str| Value::Text(value.into());
        let row = |values: &[&str]| -> Vec<Value> {
            let entry = std::iter::once(text("entry"));
            entry
                .chain(values.iter().map(|value| text(value)))
                .collect()
        };
        let attempt = |n: usize, outcome: &str| {
            let (id, purpose) = (&ids[n], purposes[n]);
            let mut row = row(&[
                id, "speech", "local", model, "local", purpose, outcome, "free",
            ]);
            row.extend([Value::Null, Value::Null, Value::Null]);
            row
        };
        let unit = |n: usize, samples: i64| {
            let mut row = row(&[&ids[n], "submitted_samples_16khz"]);
            row.extend([Value::Integer(samples), text("measured")]);
            row
        };
        let mut order = [0, 1, 2, 3];
        order.sort_by_key(|n| &ids[*n]);
        let saved = [
            vec![row(&["incomplete", "complete", "disabled"])],
            order
                .map(|n| attempt(n, ["failed", "pending", "canceled", "succeeded"][n]))
                .into(),
            order.map(|n| unit(n, [1, 16_000, 320, 976_000][n])).into(),
        ];
        assert_eq!(usage(&db, "entry"), saved);

        // Neither of these saves gets to write the usage it brings.
        let again = append_measured(&storage, measured("entry", model, hosted));
        assert_eq!(again.unwrap().affected_count, 0);
        let mut other = measured("entry", model, hosted);
        other.0.text = "another text".into();
        let conflict = append_measured(&storage, other).unwrap_err();
        assert_eq!(conflict, StorageError::TranscriptConflict);
        assert_eq!(usage(&db, "entry"), saved);
        storage
            .update_transcript_delivery("entry", 1, "failed", Some("insertion_failed"))
            .unwrap();
        storage
            .update_transcript_delivery("entry", 2, "copied", None)
            .unwrap();
        drop(storage);
        let storage = initialized(&path);
        assert_eq!(usage(&db, "entry"), saved);
        assert_eq!(storage.list_history(10, None).unwrap().revision, 3);
    }
}

// Keep: History keeps every request and every live connection of a dictation with what was sent, what the provider reported
// and what stays unknown, next to the RUNs of a local model that took over. Saving again, a
// conflict, a delivery and a restart change nothing, and the entry takes all of it with it when it
// goes.
#[test]
fn requests_to_a_provider_are_saved_once_and_leave_with_their_entry() {
    let attempts = "SELECT attempt_id, provider||' '||model||' '||stage||' '||mode||' '||purpose||' '||outcome||' '||charge_state,
            multilingual, training_opt_out, remove_fillers
         FROM transcript_usage_attempts WHERE transcript_id='entry' ORDER BY attempt_id";
    let flag = |value: Option<bool>| value.map_or(Value::Null, |on| Value::Integer(on.into()));
    let seconds = [Some(1_001), None, None, None, None];
    for (mode, provider, flags, reported) in [
        (
            "regular",
            ProviderId::GroqWhisperTurbo,
            [None; 3],
            [None; 5],
        ),
        ("regular", ProviderId::OpenAiTranscribe, [None; 3], seconds),
        (
            "regular",
            ProviderId::OpenAiTranscribe,
            [None; 3],
            [None, Some(14), Some(0), Some(10), Some(4)],
        ),
        (
            "regular",
            ProviderId::ElevenLabsScribeV3,
            [None, None, Some(true)],
            [None; 5],
        ),
        (
            "regular",
            ProviderId::DeepgramNova3,
            [Some(true), Some(false), None],
            seconds,
        ),
        (
            "live",
            ProviderId::ElevenLabsScribeV3,
            [Some(true), None, Some(true)],
            [None; 5],
        ),
        (
            "live",
            ProviderId::DeepgramNova3,
            [Some(true), Some(false), None],
            seconds,
        ),
    ] {
        let live = mode == "live";
        let make = if live { streamed } else { submitted };
        let new = |taken_over| make("entry", provider, report(reported), taken_over);
        for (taken_over, end) in [(false, "delete"), (true, "clear"), (true, "expiry")] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("history.sqlite3");
            let storage = initialized(&path);
            let db = Connection::open(&path).unwrap();
            let first = new(taken_over);
            let ids = ids(&first);
            append_measured(&storage, first).unwrap();

            let purposes: &[_] = match (live, taken_over) {
                (true, true) => &[("stream", "timeout")],
                (true, false) => &[("stream", "succeeded")],
                (false, true) => &[
                    ("segment", "succeeded"),
                    ("segment", "timeout"),
                    ("segment", "canceled"),
                ],
                (false, false) => &[
                    ("segment", "succeeded"),
                    ("repair", "timeout"),
                    ("whole", "canceled"),
                ],
            };
            let model = if live {
                live_model(provider)
            } else {
                provider.model()
            };
            let mut expected: Vec<_> = (purposes.iter())
                .map(|(purpose, outcome)| {
                    let id = provider.as_str();
                    let row = format!("{id} {model} speech {mode} {purpose} {outcome} possible");
                    (row, flags.map(flag))
                })
                .collect();
            if taken_over {
                for outcome in ["failed", "pending", "canceled", "succeeded"] {
                    let row = format!("local {LOCAL_MODEL} speech local fallback {outcome} free");
                    expected.push((row, [Value::Null, Value::Null, Value::Null]));
                }
            }
            // The IDs are random, so the map puts the rows in the order of the query.
            let expected: BTreeMap<_, _> = ids.iter().zip(expected).collect();
            let expected: Vec<_> = expected
                .into_iter()
                .map(|(id, (row, flags))| {
                    let mut row = vec![Value::Text(id.clone()), Value::Text(row)];
                    row.extend(flags);
                    row
                })
                .collect();
            assert_eq!(rows(&db, attempts), expected);
            if live {
                let measured = [Some(16_000), Some(0), Some(2_500)];
                let expected = stream_units(provider, measured, reported);
                assert_eq!(units(&db, &ids[0]), expected, "{provider:?}");
            } else {
                for (id, measured, reported) in [
                    (&ids[0], [Some(16_000), Some(0)], reported),
                    (&ids[1], [None; 2], [None; 5]),
                ] {
                    let expected = request_units(provider, measured, reported);
                    assert_eq!(units(&db, id), expected, "{provider:?}");
                }
            }
            if taken_over {
                let samples = ("submitted_samples_16khz".into(), "measured 1".into());
                let first = &ids[purposes.len()];
                assert_eq!(units(&db, first), BTreeMap::from([samples]));
            }

            let saved = usage(&db, "entry");
            let again = append_measured(&storage, new(taken_over));
            assert_eq!(again.unwrap().affected_count, 0);
            let mut other = new(taken_over);
            other.0.text = "another text".into();
            let conflict = append_measured(&storage, other).unwrap_err();
            assert_eq!(conflict, StorageError::TranscriptConflict);
            storage
                .update_transcript_delivery("entry", 1, "failed", Some("insertion_failed"))
                .unwrap();
            drop(storage);
            let storage = initialized(&path);
            assert_eq!(usage(&db, "entry"), saved);
            match end {
                "delete" => drop(storage.delete_transcript("entry", 2).unwrap()),
                "clear" => drop(storage.clear_history(2).unwrap()),
                _ => {
                    let old = "UPDATE transcripts SET created_at='2000-01-01T00:00:00Z'";
                    db.execute(old, []).unwrap();
                    drop(storage);
                    let storage = initialized(&path);
                    assert_eq!(storage.list_history(10, None).unwrap().total_count, 0);
                }
            }
            assert_eq!(usage(&db, "entry"), NO_USAGE, "{end}");
        }
    }
}

// Keep: a zero is a measurement and nothing more. That no audio is known to have left does not say
// that the connection was open, and one without an end says nothing at all.
#[test]
fn a_live_connection_keeps_zero_and_unknown_apart() {
    const MOST: u64 = i64::MAX as u64;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let scribe = ProviderId::ElevenLabsScribeV3;
    let nova = ProviderId::DeepgramNova3;
    for (provider, outcome, [samples, elapsed, reported], valid) in [
        (scribe, "failed", [Some(0), None, None], true),
        (nova, "timeout", [Some(0), None, None], true),
        (nova, "canceled", [Some(0), Some(0), None], true),
        (nova, "failed", [Some(1_600), Some(0), Some(0)], true),
        (nova, "pending", [None, None, None], true),
        (nova, "failed", [Some(1), Some(MOST), Some(MOST)], true),
        // One that is over has a count, and one that is not has none.
        (nova, "failed", [None, Some(7), None], false),
        (nova, "pending", [Some(0), None, None], false),
        (nova, "pending", [None, Some(7), None], false),
        (nova, "pending", [None, None, Some(7)], false),
        // Nothing leaves or comes back before the connection is open.
        (nova, "failed", [Some(1_600), None, None], false),
        (nova, "failed", [Some(0), None, Some(7)], false),
        (nova, "succeeded", [Some(0), None, None], false),
        // Scribe reports nothing.
        (scribe, "failed", [Some(0), Some(7), Some(7)], false),
        (nova, "failed", [Some(MOST + 1), Some(7), None], false),
        (nova, "failed", [Some(0), Some(MOST + 1), None], false),
    ] {
        let case = format!("{provider:?} {outcome} {samples:?} {elapsed:?} {reported:?}");
        let mut new = streamed(&case, provider, UsageReport::default(), true);
        let stream = &mut new.2.attempts[0];
        (stream.outcome, stream.samples) = (outcome, samples);
        let hosted = stream.hosted.as_mut().unwrap();
        hosted.stream_elapsed_ms = elapsed;
        hosted.reported.ms = reported;
        assert_eq!(new.2.is_valid(&new.0, true), valid, "{case}");
        assert!(!new.2.is_valid(&new.0, false), "{case} in Regular");
        let id = ids(&new).remove(0);
        append_measured(&storage, new).unwrap();
        if valid {
            let reported = [reported, None, None, None, None];
            let expected = stream_units(provider, [samples, Some(0), elapsed], reported);
            assert_eq!(units(&db, &id), expected, "{case}");
            assert_eq!(usage(&db, &case)[1].len(), 5, "{case}");
        } else {
            assert_eq!(usage(&db, &case), NO_USAGE, "{case}");
        }
    }
    assert_eq!(storage.list_history(1, None).unwrap().total_count, 16);
}

// Keep: numbers that the provider cannot have given together never reach History, and the entry is
// saved without usage. Numbers that are only missing contradict nothing.
#[test]
fn a_report_its_provider_cannot_give_costs_the_entry_only_its_usage() {
    const MOST: u64 = i64::MAX as u64;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let mut saved = 0;
    // The values are in the order of `REPORTED`.
    for (reported, valid_for) in [
        ([None; 5], "groq openai scribe nova"),
        ([Some(0), None, None, None, None], "openai nova"),
        ([Some(MOST), None, None, None, None], "openai nova"),
        ([Some(MOST + 1), None, None, None, None], ""),
        ([None, Some(0), None, None, None], "openai"),
        ([None, None, Some(MOST), None, None], "openai"),
        ([None, None, None, Some(10), None], "openai"),
        ([None, None, None, None, Some(4)], "openai"),
        ([None, None, None, Some(MOST), Some(MOST)], "openai"),
        ([None, Some(14), Some(0), Some(10), Some(4)], "openai"),
        // The parts need not explain the whole input.
        ([None, Some(14), Some(0), Some(10), Some(3)], "openai"),
        ([None, Some(14), None, Some(14), None], "openai"),
        ([None, Some(14), None, Some(15), None], ""),
        ([None, Some(14), None, None, Some(15)], ""),
        ([None, Some(14), None, Some(10), Some(5)], ""),
        ([None, Some(MOST), None, Some(MOST), Some(1)], ""),
        ([None, Some(MOST + 1), None, None, None], ""),
        ([None, None, Some(MOST + 1), None, None], ""),
        ([None, None, None, Some(MOST + 1), None], ""),
        ([None, None, None, None, Some(MOST + 1)], ""),
        // Either a length or tokens.
        ([Some(1_001), Some(14), None, None, None], ""),
        ([Some(1_001), None, Some(0), None, None], ""),
        ([Some(1_001), None, None, Some(10), None], ""),
        ([Some(1_001), None, None, None, Some(4)], ""),
    ] {
        for (name, provider) in [
            ("groq", ProviderId::GroqWhisperTurbo),
            ("openai", ProviderId::OpenAiTranscribe),
            ("scribe", ProviderId::ElevenLabsScribeV3),
            ("nova", ProviderId::DeepgramNova3),
        ] {
            for taken_over in [false, true] {
                let case = format!("{name} {taken_over} {reported:?}");
                let valid = valid_for.split(' ').any(|valid| valid == name);
                let new = submitted(&case, provider, report(reported), taken_over);
                assert_eq!(new.2.is_valid(&new.0, false), valid, "{case}");
                let ids = ids(&new);
                let result = append_measured(&storage, new).unwrap();
                saved += 1;
                assert_eq!(result.affected_count, 1, "{case}");
                if valid {
                    let expected = request_units(provider, [Some(16_000), Some(0)], reported);
                    assert_eq!(units(&db, &ids[0]), expected, "{case}");
                    assert_eq!(usage(&db, &case)[1].len(), ids.len(), "{case}");
                } else {
                    assert_eq!(usage(&db, &case), NO_USAGE, "{case}");
                }
            }
        }
    }
    let page = storage.list_history(1, None).unwrap();
    assert_eq!(page.total_count, saved);
}

/// A correction that `request` asked for, whose reply gave `reported`: the input, its cached part,
/// what was written to the cache and the output.
fn correction(
    request: CorrectionRequest,
    outcome: &'static str,
    reported: [Option<u64>; 4],
) -> CorrectionAttempt {
    let [input, cached_input, cache_write, output] = reported;
    CorrectionAttempt {
        id: uuid::Uuid::new_v4(),
        request,
        outcome,
        reported: CorrectionReport {
            input,
            cached_input,
            cache_write,
            output,
        },
    }
}

// Keep: a correction is saved apart from the speech, under the provider and model it was sent to.
// Its raw counts, the one derived from them and what nobody knows keep their sources, and a zero
// stays a zero. A local model costs nothing, and a draft says so. All of it stays with its entry and
// leaves with it.
#[test]
fn corrections_are_saved_once_beside_the_speech_and_leave_with_their_entry() {
    use CorrectionPurpose::{Final, Preview};
    use HostedModel::{Gpt, Haiku, Luna};
    let hosted = |model, outcome, reported| {
        vec![correction(
            CorrectionRequest::Hosted(model),
            outcome,
            reported,
        )]
    };
    let live = |model, purpose, outcome, reported| {
        correction(
            CorrectionRequest::HostedLive(model, purpose),
            outcome,
            reported,
        )
    };
    let drafted = |model, drafted| CorrectionStarts::Local { model, drafted };
    let local = |model, purpose, outcome, [input, cached, output]: [Option<u64>; 3]| {
        let request = CorrectionRequest::Local(model, purpose);
        correction(request, outcome, [input, cached, None, output])
    };
    let text = |value: &str| Value::Text(value.into());
    let whole = [Some(36), Some(4), None, Some(16)];
    let written = [Some(36), Some(40), Some(0), Some(16)];
    let input = |value| ("input_tokens", "reported", value);
    let cached = |value| ("cached_input_tokens", "reported", value);
    let write = |value| ("cache_write_tokens", "reported", value);
    let output = |value| ("output_tokens", "reported", value);
    let billed = |value| ("billable_output_tokens", "inferred", value);
    let free = |[all, part, written]: [Option<u64>; 3]| {
        vec![input(all), cached(part), output(written), billed(None)]
    };
    let counted = [Some(36), Some(0), Some(16)];
    for ((sent, started), lost, coverage, dispatch, expected) in [
        (
            (
                hosted(Gpt, "succeeded", whole),
                CorrectionStarts::Final(Gpt),
            ),
            false,
            "complete",
            "groq openai/gpt-oss-20b final possible",
            vec![vec![
                input(Some(36)),
                cached(Some(4)),
                output(Some(16)),
                billed(None),
            ]],
        ),
        (
            (hosted(Luna, "failed", whole), CorrectionStarts::Final(Luna)),
            false,
            "complete",
            "openai gpt-6-luna final possible",
            vec![vec![
                input(Some(36)),
                cached(Some(4)),
                output(Some(16)),
                billed(Some(16)),
            ]],
        ),
        (
            (
                hosted(Haiku, "succeeded", written),
                CorrectionStarts::Final(Haiku),
            ),
            false,
            "complete",
            "anthropic claude-haiku-5-5 final possible",
            vec![vec![
                input(Some(36)),
                cached(Some(40)),
                write(Some(0)),
                output(Some(16)),
                billed(Some(16)),
            ]],
        ),
        (
            (
                hosted(Haiku, "timeout", [None; 4]),
                CorrectionStarts::Final(Haiku),
            ),
            false,
            "complete",
            "anthropic claude-haiku-5-5 final possible",
            vec![vec![
                input(None),
                cached(None),
                write(None),
                output(None),
                billed(None),
            ]],
        ),
        (
            (
                hosted(Luna, "canceled", [None; 4]),
                CorrectionStarts::Final(Luna),
            ),
            false,
            "complete",
            "openai gpt-6-luna final possible",
            vec![vec![input(None), cached(None), output(None), billed(None)]],
        ),
        (
            (
                hosted(Luna, "pending", [None; 4]),
                CorrectionStarts::Final(Luna),
            ),
            false,
            "incomplete",
            "openai gpt-6-luna final possible",
            vec![vec![input(None), cached(None), output(None), billed(None)]],
        ),
        (
            (
                hosted(Luna, "succeeded", [None, None, None, Some(0)]),
                CorrectionStarts::Final(Luna),
            ),
            true,
            "incomplete",
            "openai gpt-6-luna final possible",
            vec![vec![
                input(None),
                cached(None),
                output(Some(0)),
                billed(Some(0)),
            ]],
        ),
        (
            (vec![], CorrectionStarts::Final(Luna)),
            true,
            "incomplete",
            "",
            vec![],
        ),
        // Of a hosted model that got drafts too, each row says so itself.
        (
            (
                vec![
                    live(Luna, Preview, "succeeded", whole),
                    live(Luna, Preview, "timeout", [None; 4]),
                    live(Luna, Final, "failed", [Some(0), None, None, Some(0)]),
                ],
                CorrectionStarts::Live {
                    model: Luna,
                    previews: 2,
                    ended: true,
                },
            ),
            false,
            "complete",
            "openai gpt-6-luna live possible",
            vec![
                vec![
                    input(Some(36)),
                    cached(Some(4)),
                    output(Some(16)),
                    billed(Some(16)),
                ],
                vec![input(None), cached(None), output(None), billed(None)],
                vec![
                    input(Some(0)),
                    cached(None),
                    output(Some(0)),
                    billed(Some(0)),
                ],
            ],
        ),
        // All its drafts are lost.
        (
            (
                vec![live(Haiku, Final, "succeeded", written)],
                CorrectionStarts::Live {
                    model: Haiku,
                    previews: 3,
                    ended: true,
                },
            ),
            true,
            "incomplete",
            "anthropic claude-haiku-5-5 live possible",
            vec![vec![
                input(Some(36)),
                cached(Some(40)),
                write(Some(0)),
                output(Some(16)),
                billed(Some(16)),
            ]],
        ),
        (
            (
                vec![
                    local(ModelId::Onivo, Preview, "succeeded", counted),
                    local(ModelId::Onivo, Preview, "canceled", [None; 3]),
                    local(ModelId::Onivo, Preview, "failed", [None, Some(4), None]),
                    local(ModelId::Onivo, Final, "timeout", [None; 3]),
                    local(ModelId::Onivo, Final, "succeeded", [Some(0); 3]),
                ],
                drafted(ModelId::Onivo, true),
            ),
            false,
            "complete",
            "local cleanup.fast live free",
            vec![
                free(counted),
                free([None; 3]),
                free([None, Some(4), None]),
                free([None; 3]),
                free([Some(0); 3]),
            ],
        ),
        (
            (
                vec![
                    local(ModelId::S1, Final, "succeeded", counted),
                    local(ModelId::S1, Final, "pending", [None; 3]),
                ],
                drafted(ModelId::S1, false),
            ),
            false,
            "incomplete",
            "local s1-mini final free",
            vec![free(counted), free([None; 3])],
        ),
        // The draft itself is lost, and the rest still says that there was one.
        (
            (
                vec![local(ModelId::S1, Final, "succeeded", counted)],
                drafted(ModelId::S1, true),
            ),
            true,
            "incomplete",
            "local s1-mini live free",
            vec![free(counted)],
        ),
    ] {
        for end in ["delete", "clear", "expiry"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("history.sqlite3");
            let storage = initialized(&path);
            let db = Connection::open(&path).unwrap();
            let mut new = submitted(
                "entry",
                ProviderId::OpenAiTranscribe,
                report([None; 5]),
                true,
            );
            new.2.correction = UsageCorrection::Attempted { lost };
            new.2.corrections = sent.clone();
            new.2.started = started;
            assert!(new.2.is_valid(&new.0, false));
            let speech = new.2.attempts.len();
            append_measured(&storage, new).unwrap();

            let state =
                "SELECT speech_coverage,correction_coverage,correction_state FROM transcript_usage";
            assert_eq!(
                rows(&db, state),
                [[text("incomplete"), text(coverage), text("attempted")]]
            );
            let stages = format!(
                "SELECT count(*) FROM {} WHERE stage='speech'",
                USAGE_TABLES[1]
            );
            assert_eq!(rows(&db, &stages), [[Value::Integer(speech as i64)]]);
            let corrections =
                "SELECT attempt_id,provider||' '||model||' '||mode||' '||charge_state,purpose,
                    outcome,multilingual,training_opt_out,remove_fillers
                 FROM transcript_usage_attempts WHERE stage='correction' ORDER BY rowid";
            let expected_rows: Rows = (sent.iter())
                .map(|sent| {
                    let id = sent.id.to_string();
                    let purpose = match sent.request {
                        CorrectionRequest::HostedLive(_, Preview)
                        | CorrectionRequest::Local(_, Preview) => "preview",
                        _ => "final",
                    };
                    let words = [&id, dispatch, purpose, sent.outcome];
                    let mut row = Vec::from(words.map(text));
                    row.extend([Value::Null, Value::Null, Value::Null]);
                    row
                })
                .collect();
            assert_eq!(rows(&db, corrections), expected_rows);
            assert_eq!(sent.len(), expected.len());
            for (sent, expected) in sent.iter().zip(&expected) {
                let expected = expected.iter().map(|(kind, source, value)| {
                    let known = value.map(|value| format!("{source} {value}"));
                    ((*kind).into(), known.unwrap_or("unavailable -".into()))
                });
                let expected = BTreeMap::from_iter(expected);
                assert_eq!(units(&db, &sent.id.to_string()), expected);
            }

            let saved = usage(&db, "entry");
            let mut again = submitted(
                "entry",
                ProviderId::OpenAiTranscribe,
                report([None; 5]),
                true,
            );
            again.2.correction = UsageCorrection::Attempted { lost: true };
            let again = append_measured(&storage, again);
            assert_eq!(again.unwrap().affected_count, 0);
            storage
                .update_transcript_delivery("entry", 1, "failed", Some("insertion_failed"))
                .unwrap();
            drop(storage);
            let mut storage = initialized(&path);
            assert_eq!(usage(&db, "entry"), saved);
            match end {
                "delete" => drop(storage.delete_transcript("entry", 2).unwrap()),
                "clear" => drop(storage.clear_history(2).unwrap()),
                _ => {
                    let old = "UPDATE transcripts SET created_at='2000-01-01T00:00:00Z'";
                    db.execute(old, []).unwrap();
                    drop(storage);
                    storage = initialized(&path);
                }
            }
            for table in USAGE_TABLES {
                assert_eq!(
                    rows(&db, &format!("SELECT * FROM {table}")),
                    Rows::new(),
                    "{end}"
                );
            }
            // The next entry with this ID gets nothing of the old one.
            append_measured(&storage, measured("entry", LOCAL_MODEL, None)).unwrap();
            let [parent, attempts, _] = usage(&db, "entry");
            assert_eq!(
                parent[0][2..],
                [text("complete"), text("disabled")],
                "{end}"
            );
            assert_eq!(attempts.len(), 4, "{end}");
        }
    }
}

/// Refuses the savepoint operations that `data`, a `Vec<&str>`, names.
unsafe extern "C" fn refuse_savepoint(
    data: *mut c_void,
    action: c_int,
    operation: *const c_char,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
) -> c_int {
    if action == ffi::SQLITE_SAVEPOINT {
        // SAFETY: SQLite names the operation with a NUL-terminated string that is valid during
        // the callback, and the test keeps the list alive until it removes the callback.
        let (operation, refused) =
            unsafe { (CStr::from_ptr(operation), &*data.cast::<Vec<&str>>()) };
        if refused.contains(&operation.to_str().unwrap()) {
            return ffi::SQLITE_DENY;
        }
    }
    ffi::SQLITE_OK
}

// Keep: usage that cannot be written costs only itself. Its entry, the text before AI Correction
// and the timings are saved once with one new revision, also when SQLite ends the whole
// transaction, skips a row or cannot undo the savepoint. When History itself fails, nothing is saved.
#[test]
fn an_entry_is_saved_once_without_the_usage_that_failed() {
    let [parents, attempts, units] = USAGE_TABLES;
    let refuse = |table: &str, action: &str| {
        // IGNORE skips the row and reports no error. The others take a message.
        let message = if action == "IGNORE" { "" } else { ",'fixture'" };
        let raise = format!("SELECT RAISE({action}{message}); END;");
        format!("CREATE TRIGGER refuse BEFORE INSERT ON {table} BEGIN {raise}")
    };
    let refuse_kind = |kind: &str, action| {
        let refused = format!(" WHEN NEW.kind='{kind}' BEGIN ");
        refuse(units, action).replacen(" BEGIN ", &refused, 1)
    };
    // Only the correction by Haiku has the first kind, and only a correction has the second.
    let cache_write = |action| refuse_kind("cache_write_tokens", action);
    let billable = |action| refuse_kind("billable_output_tokens", action);
    let history = "CREATE TRIGGER refuse BEFORE UPDATE ON history_meta
        BEGIN SELECT RAISE(ABORT,'fixture'); END;";
    for ((trigger, mut savepoint, saved), live) in [
        (refuse(parents, "ABORT"), vec![], true),
        (refuse(attempts, "FAIL"), vec![], true),
        (refuse(units, "ABORT"), vec![], true),
        (refuse(units, "ROLLBACK"), vec![], true),
        // The rows of the speech and of the correction itself are already written then.
        (cache_write("ABORT"), vec![], true),
        (cache_write("ROLLBACK"), vec![], true),
        (billable("ABORT"), vec![], true),
        (billable("ROLLBACK"), vec![], true),
        (refuse(parents, "IGNORE"), vec![], true),
        (refuse(attempts, "IGNORE"), vec![], true),
        (refuse(units, "IGNORE"), vec![], true),
        (String::new(), vec!["BEGIN"], true),
        (String::new(), vec!["RELEASE"], true),
        (refuse(units, "ABORT"), vec!["ROLLBACK"], true),
        (history.into(), vec![], false),
    ]
    .into_iter()
    .flat_map(|case| [(case.clone(), false), (case, true)])
    {
        let case = format!("{trigger} {savepoint:?} {live}");
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&trigger).unwrap();
        // SAFETY: the connection and the list outlive the callback, which is removed below, and
        // nothing else touches the list until then.
        let set = |callback, data| unsafe {
            let connection = storage.lock().unwrap();
            ffi::sqlite3_set_authorizer(connection.handle(), callback, data)
        };
        let refused = (&mut savepoint as *mut Vec<&str>).cast();
        assert_eq!(set(Some(refuse_savepoint), refused), ffi::SQLITE_OK);
        // One entry that holds both kinds of rows, those of the provider first.
        let mut mixed = if live {
            let nothing = UsageReport::default();
            streamed("entry", ProviderId::ElevenLabsScribeV3, nothing, true)
        } else {
            let tokens = report([None, Some(14), Some(0), Some(10), Some(4)]);
            submitted("entry", ProviderId::OpenAiTranscribe, tokens, true)
        };
        mixed.2.correction = UsageCorrection::Attempted { lost: false };
        mixed.2.corrections = if trigger.contains("billable") {
            // No local model gets the drafts of a live session.
            let first = if live {
                CorrectionPurpose::Final
            } else {
                CorrectionPurpose::Preview
            };
            let local = |purpose| {
                let request = CorrectionRequest::Local(ModelId::Onivo, purpose);
                correction(request, "succeeded", [Some(1), Some(1), None, Some(1)])
            };
            vec![local(first), local(CorrectionPurpose::Final)]
        } else {
            let haiku = CorrectionRequest::Hosted(HostedModel::Haiku);
            vec![correction(haiku, "succeeded", [Some(1); 4])]
        };
        mixed.2.started = CorrectionStarts::told_by(&mixed.2.corrections).unwrap();
        assert!(mixed.2.is_valid(&mixed.0, live));
        let result = append_measured(&storage, mixed);
        assert_eq!(set(None, std::ptr::null_mut()), ffi::SQLITE_OK);

        assert_eq!(result.is_ok(), saved, "{case}");
        assert_eq!(usage(&db, "entry"), NO_USAGE, "{case}");
        let page = storage.list_history(10, None).unwrap();
        let count = u64::from(saved);
        assert_eq!((page.revision, page.total_count), (count, count), "{case}");
        assert_eq!(page.originals.len(), usize::from(saved), "{case}");
        let stages = rows(&db, "SELECT * FROM transcript_stages").len();
        assert_eq!(stages, if saved { 2 } else { 0 }, "{case}");
        let read = storage.usage_for_entry("entry").unwrap();
        assert_eq!(read.is_some(), saved, "{case}");
        read.iter().for_each(assert_unmeasured);
        if let Ok(result) = result {
            assert_eq!((result.history_revision, result.affected_count), (1, 1));
        }

        // The connection is left as it was, so the next dictation is saved with its usage.
        db.execute_batch("DROP TRIGGER IF EXISTS refuse").unwrap();
        append_measured(&storage, measured("next", LOCAL_MODEL, None)).unwrap();
        assert_eq!(usage(&db, "next")[2].len(), 4, "{case}");
    }
}

type Late = Option<Reconciliation>;
/// Ends one request of a recording.
type End = Box<dyn FnOnce()>;

/// Saves an entry with the usage of its recording so far, and answers what it still waits for.
/// `gap` runs between the look at that usage and the save.
fn save_around(
    storage: &EchoStorage,
    record: &TranscriptRecord,
    live: bool,
    usage: &RecordingUsage,
    gap: impl FnOnce(),
) -> (StorageResult<HistoryMutation>, Late) {
    let evidence = usage.evidence(record, live, None);
    assert!(evidence.0.is_valid(record, live));
    let stages = (record.provider_id == "local").then_some(LocalStages {
        load_ms: None,
        run_ms: 7.,
    });
    let late = std::cell::Cell::new(None);
    let write =
        storage.measured_transcript_writer("um hello".into(), stages, Some(evidence), |rest| {
            // The connection is free by now.
            assert!(storage.get_transcript(&record.id).unwrap().is_some());
            late.set(Some(rest));
        });
    gap();
    let result = write(record.clone());
    (result, late.into_inner())
}

fn save(storage: &EchoStorage, record: &TranscriptRecord, usage: &RecordingUsage) -> Late {
    let (result, late) = save_around(storage, record, false, usage, || {});
    result.unwrap();
    late
}

fn on_runtime<T>(paused: bool, work: impl std::future::Future<Output = T>) -> T {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    let runtime = runtime.enable_all().start_paused(paused).build().unwrap();
    runtime.block_on(work)
}

/// The longest a test waits for another thread, so a failure ends it instead of hanging it.
const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

async fn until(done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(LIMIT, wait).await.expect("a change");
}

/// The entry of a recording that OpenAI transcribed.
fn openai(id: &str) -> TranscriptRecord {
    let mut record = transcript(id, "9998-01-01T00:00:00Z");
    record.provider_id = "openai-gpt-4o-mini-transcribe".into();
    record.provider_model = Some(ProviderId::OpenAiTranscribe.model().into());
    record
}

fn ask_openai(usage: &RecordingUsage) -> Submitted {
    let hosted = HostedUsage::new(ProviderId::OpenAiTranscribe);
    usage.submitted(UsagePurpose::Segment, Some(320), hosted)
}

const TOKENS: UsageReport = report([None, Some(14), Some(0), Some(10), Some(4)]);

fn later() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(3_600)
}

/// The rows of an entry without its ID.
fn usage_of(db: &Connection, id: &str) -> [Rows; 3] {
    usage(db, id).map(|rows| rows.into_iter().map(|row| row[1..].to_vec()).collect())
}

/// How complete the speech and the correction are.
fn coverage(db: &Connection, id: &str) -> [String; 2] {
    let sql =
        "SELECT speech_coverage,correction_coverage FROM transcript_usage WHERE transcript_id=?1";
    db.query_row(sql, [id], |row| Ok([row.get(0)?, row.get(1)?]))
        .unwrap()
}

fn pending(db: &Connection, id: &str) -> usize {
    let sql = "SELECT count(*) FROM transcript_usage_attempts WHERE transcript_id=?1 AND outcome='pending'";
    db.query_row(sql, [id], |row| row.get(0)).unwrap()
}

/// Every way a recording can be measured, with requests that are still under way.
fn recordings() -> Vec<(TranscriptRecord, bool, RecordingUsage, Vec<End>)> {
    let nothing = UsageReport::default();
    let mut all: Vec<(TranscriptRecord, bool, RecordingUsage, Vec<End>)> = vec![];

    let usage = RecordingUsage::default();
    let [first, second, third] = std::array::from_fn(|_| ask_openai(&usage));
    let luna = usage.correcting(HostedModel::Luna, later());
    let counted = CorrectionReport {
        input: Some(9),
        cached_input: Some(0),
        cache_write: None,
        output: Some(0),
    };
    let ends: Vec<End> = vec![
        Box::new(move || first.settle("succeeded", TOKENS)),
        Box::new(move || second.settle("timeout", nothing)),
        Box::new(|| drop(third)),
        Box::new(move || luna.settle("succeeded", counted)),
    ];
    all.push((openai("tokens"), false, usage, ends));

    let usage = RecordingUsage::default();
    let mut record = openai("milliseconds");
    record.provider_id = "deepgram-nova-3".into();
    record.provider_model = Some(ProviderId::DeepgramNova3.model().into());
    let nova = HostedUsage {
        multilingual: Some(true),
        training_opt_out: Some(false),
        terms: Some(0),
        ..HostedUsage::new(ProviderId::DeepgramNova3)
    };
    let heard = usage.submitted(UsagePurpose::Segment, Some(320), nova);
    let zero = report([Some(0), None, None, None, None]);
    let ends: Vec<End> = vec![Box::new(move || heard.settle("failed", zero))];
    all.push((record.clone(), false, usage, ends));

    // The final answer of a live session counts, whatever ends its connection.
    let usage = RecordingUsage::default();
    record.id = "live".into();
    record.provider_model = Some("nova-3-live".into());
    let mut stream = LiveStream::new(usage.clone());
    stream.dispatched("nova-3-live", nova);
    stream.opened();
    stream.flushed(1_600);
    stream.reported(Some(100));
    stream.answered();
    let haiku = usage.correcting(HostedModel::Haiku, later());
    let counted = CorrectionReport {
        input: Some(36),
        cached_input: Some(40),
        cache_write: Some(0),
        output: None,
    };
    let ends: Vec<End> = vec![
        Box::new(move || stream.settle("timeout")),
        Box::new(move || haiku.settle("failed", counted)),
    ];
    all.push((record, true, usage, ends));

    // Speech of a local engine is measured where one can run.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let usage = RecordingUsage::default();
        let mut record = openai("fallback");
        record.fallback_from = Some(std::mem::replace(&mut record.provider_id, "local".into()));
        record.provider_model = Some(LOCAL_MODEL.into());
        (record.language, record.prompt) = (None, None);
        let abandoned = ask_openai(&usage);
        let run = |usage: &RecordingUsage| {
            let sending = usage.sending();
            sending.sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640])
        };
        let (lost, heard) = (run(&usage), run(&usage));
        let ask = |purpose| usage.correcting_locally(ModelId::Onivo, purpose, later());
        let draft = ask(CorrectionPurpose::Preview);
        let last = ask(CorrectionPurpose::Final);
        let ends: Vec<End> = vec![
            Box::new(|| drop(abandoned)),
            Box::new(|| drop(lost)),
            Box::new(|| heard.succeeded()),
            Box::new(|| drop(draft)),
            Box::new(move || last.settle("succeeded", CorrectionReport::default())),
        ];
        all.push((record, false, usage, ends));
    }
    all
}

// Keep: an entry that was saved while requests were under way ends up with exactly the rows it would
// have had if it had been saved after them, whatever their order. Its text, its History revision and
// what a repeated paste may use stay as they were, and a stage is complete only with its last row.
#[test]
fn requests_that_end_after_the_save_complete_their_own_entry() {
    for (record, live, usage, mut ends) in recordings() {
        let id = &*record.id;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        // Another entry waits for the same requests with rows of its own.
        let mut other = record.clone();
        other.id = "other".into();
        let (_, other_late) = save_around(&storage, &other, live, &usage, || {});
        let gap = ends.pop().unwrap();
        let (result, late) = save_around(&storage, &record, live, &usage, gap);
        result.unwrap();
        // Nothing is there yet, not even what ended before the entry was written.
        assert_eq!(pending(&db, id), ends.len() + 1, "{id}");
        assert!(coverage(&db, id).contains(&"incomplete".into()), "{id}");
        let history = all_but_usage(&db);
        let bound = storage.repeat_revision().unwrap();
        let read = |storage: &EchoStorage, id: &str| {
            let mut read = storage.usage_for_entry(id).unwrap().unwrap();
            read.id.clear();
            read
        };
        let unfinished = read(&storage, id);
        let waiting = |entry: &EntryUsage| {
            let attempts = entry.attempts.iter();
            attempts.filter(|a| a.group.outcome == "pending").count()
        };
        assert_eq!(waiting(&unfinished), ends.len() + 1, "{id}");

        on_runtime(false, async {
            let late = tokio::spawn(late.unwrap().run());
            let first = (!ends.is_empty()).then(|| ends.remove(0));
            while let Some(end) = ends.pop() {
                end();
            }
            if let Some(first) = first {
                until(|| pending(&db, id) == 1).await;
                assert_eq!(coverage(&db, id)[0], "incomplete", "{id}");
                assert_ne!(coverage(&db, id)[1], "incomplete", "{id}");
                first();
            }
            late.await.unwrap();
            assert_ne!(usage_of(&db, "other"), usage_of(&db, id), "{id}");
            other_late.unwrap().run().await;
        });
        assert_eq!(all_but_usage(&db), history, "{id}");
        assert!(storage.repeat_current(bound), "{id}");
        let saved = usage_of(&db, id);
        assert_eq!(usage_of(&db, "other"), saved, "{id}");
        // The next read has it, although History has the same revision.
        let finished = read(&storage, id);
        assert_eq!(waiting(&finished), 0, "{id}");
        assert_eq!(finished.attempts.len(), unfinished.attempts.len(), "{id}");
        assert_ne!(finished.speech, UsageCoverage::Incomplete, "{id}");
        assert_ne!(finished.correction, UsageCoverage::Incomplete, "{id}");
        assert_eq!(read(&storage, "other"), finished, "{id}");

        let mut after = record.clone();
        after.id = "after".into();
        let (_, late) = save_around(&storage, &after, live, &usage, || {});
        assert!(late.is_none(), "{id}");
        assert_eq!(pending(&db, "after"), 0, "{id}");
        assert_eq!(usage_of(&db, "after"), saved, "{id}");
        drop(storage);
        let storage = initialized(&path);
        assert_eq!(usage_of(&db, id), saved, "{id}");
        assert_eq!(read(&storage, id), finished, "{id}");
        assert_eq!(read(&storage, "after"), finished, "{id}");
        assert_eq!(storage.get_transcript(id).unwrap().unwrap().record, record);
    }
}

// Keep: what was lost before the save stays lost. The other stage does not suffer from it, and a RUN
// that a worker was still writing is neither added later nor forgotten.
#[test]
fn a_stage_that_lost_something_never_becomes_complete() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let usage = RecordingUsage::default();
    let (speech, corrected) = (
        ask_openai(&usage),
        usage.correcting(HostedModel::Haiku, later()),
    );
    // Only one correction of a recording can be noted.
    drop(usage.correcting(HostedModel::Haiku, later()));
    let late = save(&storage, &openai("correction"), &usage).unwrap();
    speech.settle("succeeded", TOKENS);
    corrected.settle("succeeded", CorrectionReport::default());
    on_runtime(false, late.run());
    assert_eq!(pending(&db, "correction"), 0);
    assert_eq!(coverage(&db, "correction"), ["complete", "incomplete"]);

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    for ends in ["written", "refused"] {
        let usage = RecordingUsage::default();
        let mut record = openai(ends);
        record.fallback_from = Some(std::mem::replace(&mut record.provider_id, "local".into()));
        record.provider_model = Some(LOCAL_MODEL.into());
        (record.language, record.prompt) = (None, None);
        let open = ask_openai(&usage);
        let run = |sending: Sending| sending.sent(LOCAL_MODEL, UsagePurpose::Fallback, &[0; 640]);
        run(usage.sending()).succeeded();
        let sending = usage.sending();
        let draft = usage.correcting_locally(ModelId::Onivo, CorrectionPurpose::Preview, later());
        let late = save(&storage, &record, &usage).unwrap();
        match ends {
            "written" => run(sending).succeeded(),
            _ => drop(sending),
        }
        drop((open, draft));
        on_runtime(false, late.run());
        assert_eq!(pending(&db, ends), 0);
        assert_eq!(coverage(&db, ends), ["incomplete", "complete"], "{ends}");
        assert_eq!(usage_of(&db, ends)[1].len(), 3, "{ends}");
        // An entry that is saved now knows how the worker ended.
        record.id = format!("{ends} and saved again");
        assert!(save(&storage, &record, &usage).is_none());
        assert_eq!(coverage(&db, &record.id), ["complete", "complete"]);
    }
}

// Keep: a stage is complete only while it holds exactly the attempts it was saved with. One that is
// gone or was replaced by another keeps it incomplete, also when all that is left has ended. The
// others still get their outcome, and the other stage does not suffer from it.
#[test]
fn a_stage_that_misses_an_attempt_never_becomes_complete() {
    let [_, attempts, _] = USAGE_TABLES;
    let gone = format!("DELETE FROM {attempts} WHERE attempt_id='$a';");
    let replaced = format!(
        "INSERT INTO {attempts} SELECT transcript_id,'00000000-0000-4000-8000-000000000001',
             stage,provider,model,mode,purpose,'failed',charge_state,multilingual,
             training_opt_out,remove_fillers
         FROM {attempts} WHERE attempt_id='$a'; {gone}"
    );
    for (stage, position, change) in [0, 1]
        .into_iter()
        // The first attempt of each stage has ended before the save, and the second one ends later.
        .flat_map(|stage| [(stage, 0), (stage, 1)])
        .flat_map(|(stage, position)| {
            ["", &gone, &replaced].map(|change| (stage, position, change))
        })
    {
        let case = format!("{stage} {position} {change}");
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        let usage = RecordingUsage::default();
        let [ended, second, third] = std::array::from_fn(|_| ask_openai(&usage));
        ended.settle("succeeded", TOKENS);
        let correct = || {
            let purpose = CorrectionPurpose::Final;
            usage.correcting_locally(ModelId::Onivo, purpose, later())
        };
        let [corrected, next, last] = std::array::from_fn(|_| correct());
        let nothing = CorrectionReport::default();
        corrected.settle("succeeded", nothing);
        let evidence = usage.snapshot(&openai("id"), false, None);
        let ids = [
            evidence.attempts.iter().map(|sent| sent.id).collect(),
            evidence.corrections.iter().map(|sent| sent.id).collect(),
        ];
        let ids: [Vec<uuid::Uuid>; 2] = ids;
        let late = save(&storage, &openai("id"), &usage).unwrap();
        let target = ids[stage][position].to_string();
        db.execute_batch(&change.replace("$a", &target)).unwrap();

        second.settle("failed", UsageReport::default());
        next.settle("failed", nothing);
        third.settle("succeeded", TOKENS);
        last.settle("succeeded", nothing);
        on_runtime(false, late.run());
        assert_eq!(pending(&db, "id"), 0, "{case}");
        for id in [ids[0][2], ids[1][2]] {
            let sql = format!("SELECT outcome FROM {attempts} WHERE attempt_id='{id}'");
            assert_eq!(
                rows(&db, &sql),
                [[Value::Text("succeeded".into())]],
                "{case}"
            );
        }
        let mut expected = ["complete"; 2];
        if !change.is_empty() {
            expected[stage] = "incomplete";
        }
        assert_eq!(coverage(&db, "id"), expected, "{case}");
    }
}

// Keep: an outcome that does not fit what is stored changes nothing of it, and neither does one that
// SQLite refuses or skips half way. The other requests of the entry still get theirs.
#[test]
fn an_outcome_that_does_not_fit_its_entry_changes_nothing() {
    let [parents, attempts, units] = USAGE_TABLES;
    let set = |change: &str| format!("UPDATE {attempts} SET {change} WHERE attempt_id='$a'");
    let unit = |kind: &str, change: &str| {
        format!("UPDATE {units} SET {change} WHERE attempt_id='$a' AND kind='{kind}'")
    };
    let mut cases = vec![
        // Somebody else knows the outcome already, the same one or another.
        (set("outcome='succeeded'"), true),
        (set("outcome='failed'"), true),
        (set("provider='groq-whisper-turbo'"), true),
        (set("model='another'"), true),
        (set("mode='live',purpose='stream'"), true),
        (set("purpose='whole'"), true),
        (set("charge_state='confirmed'"), true),
        (set("multilingual=1"), true),
        (set("training_opt_out=0"), true),
        (set("remove_fillers=0"), true),
        (unit("submitted_samples_16khz", "value=321"), true),
        (unit("input_tokens", "value=13,source='reported'"), true),
        (unit("input_tokens", "value=14,source='measured'"), true),
        (unit("reported_ms", "value=0,source='reported'"), true),
        (
            format!("DELETE FROM {units} WHERE attempt_id='$a' AND kind='input_tokens'"),
            true,
        ),
        (
            format!("INSERT INTO {units} VALUES('id','$a','submitted_ms',NULL,'unavailable')"),
            true,
        ),
        (
            format!("DELETE FROM {attempts} WHERE attempt_id='$a'"),
            true,
        ),
        (
            format!("UPDATE {parents} SET speech_coverage='complete'"),
            false,
        ),
        (
            format!("UPDATE {parents} SET correction_state='skipped'"),
            false,
        ),
        (format!("DELETE FROM {parents}"), false),
        ("a report that cannot be".into(), true),
    ];
    for table in USAGE_TABLES {
        for action in ["IGNORE", "ABORT", "FAIL", "ROLLBACK"] {
            let message = if action == "IGNORE" { "" } else { ",'fixture'" };
            let sql = format!(
                "CREATE TRIGGER refuse BEFORE UPDATE ON {table}
                 BEGIN SELECT RAISE({action}{message}); END"
            );
            // The other request has nothing to fill in.
            cases.push((sql, table == units));
        }
    }
    for (change, other) in cases {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "foreign_keys", true).unwrap();
        let usage = RecordingUsage::default();
        let (wrong, fine) = (ask_openai(&usage), ask_openai(&usage));
        let evidence = usage.snapshot(&openai("id"), false, None);
        let [a, b] = [0, 1].map(|n| evidence.attempts[n].id.to_string());
        let late = save(&storage, &openai("id"), &usage).unwrap();
        let impossible = change.starts_with("a report");
        if !impossible {
            db.execute_batch(&change.replace("$a", &a)).unwrap();
        }
        let before = (usage_of(&db, "id"), all_but_usage(&db));
        let mut reported = TOKENS;
        reported.ms = impossible.then_some(1);
        on_runtime(false, async {
            let late = tokio::spawn(late.run());
            wrong.settle("succeeded", reported);
            // Its write is over once the connection was free for a while.
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            assert_eq!((usage_of(&db, "id"), all_but_usage(&db)), before);
            fine.settle("failed", UsageReport::default());
            late.await.unwrap();
        });
        let of = |rows: &[Rows; 3], id: &str| {
            let own = |rows: &Rows| {
                let id = Value::Text(id.into());
                rows.iter()
                    .filter(|row| row[0] == id)
                    .cloned()
                    .collect::<Rows>()
            };
            [own(&rows[1]), own(&rows[2])]
        };
        let after = usage_of(&db, "id");
        assert_eq!(of(&after, &a), of(&before.0, &a), "{change}");
        assert_eq!(of(&after, &b) != of(&before.0, &b), other, "{change}");
        if change.starts_with("DELETE") && change.contains(attempts) {
            assert_eq!(coverage(&db, "id")[0], "incomplete");
        }
        assert_eq!(all_but_usage(&db), before.1, "{change}");
        assert!(storage.lock().unwrap().is_autocommit());
    }
}

// Keep: an outcome belongs to the entry that was saved for it. Once that is deleted, cleared, expired
// or replaced it goes nowhere, also when the new entry has the same ID or the same requests.
#[test]
fn an_entry_that_is_gone_or_replaced_gets_nothing_from_before() {
    for (case, running) in [
        "deleted",
        "cleared",
        "expired",
        "purged",
        "unmeasured",
        "same requests",
        "other requests",
    ]
    .into_iter()
    .flat_map(|case| [(case, false), (case, true)])
    {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        let mut record = openai("id");
        if matches!(case, "expired" | "purged") {
            // History keeps an entry for 30 days, and drops it when it next looks.
            record.created_at = "2001-01-01T00:00:00Z".into();
        }
        let usage = RecordingUsage::default();
        let request = ask_openai(&usage);
        let late = save(&storage, &record, &usage).unwrap();
        let other = RecordingUsage::default();
        let _open = ask_openai(&other);
        on_runtime(false, async {
            let (mut waiting, mut next) = (Some(late), None);
            let mut run = None;
            if running {
                run = waiting.take().map(|late| tokio::spawn(late.run()));
                tokio::task::yield_now().await;
            }
            match case {
                "expired" => {}
                "purged" => drop(storage.list_history(10, None).unwrap()),
                "cleared" => drop(storage.clear_history(1).unwrap()),
                _ => drop(storage.delete_transcript("id", 1).unwrap()),
            }
            match case {
                "unmeasured" => drop(storage.append_transcript(record.clone()).unwrap()),
                "same requests" => next = save(&storage, &record, &usage),
                "other requests" => next = save(&storage, &record, &other),
                _ => {}
            }
            let before = (self::usage(&db, "id"), all_but_usage(&db));
            request.settle("succeeded", TOKENS);
            if let Some(late) = waiting {
                late.run().await;
            }
            if let Some(run) = run {
                run.await.unwrap();
            }
            assert_eq!((self::usage(&db, "id"), all_but_usage(&db)), before);
            let measured = matches!(case, "expired" | "same requests" | "other requests");
            assert_eq!(before.0 == NO_USAGE, !measured, "{case}");
            // An expired entry is still there, but not for a reader.
            let read = storage.usage_for_entry("id").unwrap();
            match case {
                "unmeasured" => assert_unmeasured(&read.unwrap()),
                "same requests" | "other requests" => {
                    let read = read.unwrap();
                    assert_eq!(read.attempts.len(), 1, "{case}");
                    assert_eq!(read.attempts[0].group.outcome, "pending", "{case}");
                }
                _ => assert_eq!(read, None, "{case}"),
            }
            if case == "same requests" {
                next.unwrap().run().await;
                assert_eq!(pending(&db, "id"), 0);
                assert_eq!(coverage(&db, "id")[0], "complete");
            }
        });
    }
}

// Keep: only the save that wrote an entry with usage may complete it. A save that failed, that left
// the usage out or that found the entry already there may not, and takes nothing from one that may.
#[test]
fn only_a_save_that_wrote_unfinished_usage_can_add_to_it() {
    let refuse = |table: &str, action: &str| {
        format!(
            "CREATE TRIGGER refuse BEFORE INSERT ON {table}
             BEGIN SELECT RAISE({action},'fixture'); END"
        )
    };
    for (case, saved) in [
        (refuse("transcripts", "ABORT"), false),
        (refuse("transcript_usage_units", "ABORT"), true),
        (refuse("transcript_usage_units", "ROLLBACK"), true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        let usage = RecordingUsage::default();
        let request = ask_openai(&usage);
        db.execute_batch(&case).unwrap();
        let (result, late) = save_around(&storage, &openai("id"), false, &usage, || {});
        assert_eq!((result.is_ok(), late.is_none()), (saved, true), "{case}");
        assert_eq!(self::usage(&db, "id"), NO_USAGE, "{case}");
        db.execute_batch("DROP TRIGGER refuse").unwrap();
        // The same recording can be saved again, under another ID if the first one is taken.
        let record = openai(if saved { "next" } else { "id" });
        let late = save(&storage, &record, &usage).expect("the right to add");
        let revision = storage.list_history(1, None).unwrap().revision;
        assert!(save(&storage, &record, &usage).is_none(), "a replay");
        let mut conflict = record.clone();
        conflict.text = "another".into();
        let (result, none) = save_around(&storage, &conflict, false, &usage, || {});
        assert_eq!(result.unwrap_err(), StorageError::TranscriptConflict);
        assert!(none.is_none());
        request.settle("succeeded", TOKENS);
        on_runtime(false, late.run());
        assert_eq!(coverage(&db, &record.id)[0], "complete", "{case}");
        assert_eq!(storage.list_history(1, None).unwrap().revision, revision);
    }
    let root = tempfile::tempdir().unwrap();
    let storage = initialized(&root.path().join("history.sqlite3"));
    let usage = RecordingUsage::default();
    drop(ask_openai(&usage));
    assert!(save(&storage, &openai("finished"), &usage).is_none());
}

/// Calls `act` whenever the storage commits a change, while it still holds its connection.
struct OnCommit<'a>(&'a EchoStorage, *mut Box<dyn Fn() + Send + Sync>);

impl<'a> OnCommit<'a> {
    fn new(storage: &'a EchoStorage, act: impl Fn() + Send + Sync + 'static) -> Self {
        unsafe extern "C" fn call(act: *mut c_void) -> c_int {
            // SAFETY: `act` is the box below, which is freed only after the hook is gone.
            unsafe { (*act.cast::<Box<dyn Fn() + Send + Sync>>())() };
            0
        }
        let act = Box::into_raw(Box::new(Box::new(act) as Box<dyn Fn() + Send + Sync>));
        let connection = storage.lock().unwrap();
        // SAFETY: the connection is open and held.
        unsafe { ffi::sqlite3_commit_hook(connection.handle(), Some(call), act.cast()) };
        Self(storage, act)
    }
}

impl Drop for OnCommit<'_> {
    fn drop(&mut self) {
        // This also runs after a failure, which may have poisoned the connection.
        let connection = self.0.writer.connection.lock();
        let connection = connection.unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: nothing runs the hook while the connection is held here, and nothing can later.
        unsafe {
            ffi::sqlite3_commit_hook(connection.handle(), None, std::ptr::null_mut());
            drop(Box::from_raw(self.1));
        }
    }
}

/// Stops every commit until it is let go, or for `LIMIT` if nobody does that. Answers when one stops,
/// and what lets it go.
fn hold_commits(
    storage: &EchoStorage,
) -> (
    OnCommit<'_>,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (stopped, at) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let hook = OnCommit::new(storage, move || {
        // A test that failed holds nothing up any more. Nothing here may panic inside SQLite.
        let _ = stopped.send(());
        let _ = wait.lock().map(|wait| wait.recv_timeout(LIMIT));
    });
    (hook, at, go)
}

/// The longest that anything takes which waits for nobody. It is over before `hold_commits` lets a
/// commit go by itself, so an answer that had to wait for that one comes too late.
const PROMPT: std::time::Duration = std::time::Duration::from_secs(10);

/// What `work` answers on a thread of its own, or an error if it panics or takes longer than
/// `PROMPT`. Let go of what it may wait for before `scope` ends, because that joins the thread. What
/// the scope itself owns goes also after a failure.
fn promptly<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    work: impl FnOnce() -> T + Send + 'scope,
) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
    let (done, answer) = std::sync::mpsc::channel();
    scope.spawn(move || done.send(work()));
    answer.recv_timeout(PROMPT)
}

// Keep: late usage never stops a repeated paste, also not while it takes the connection or gives it
// back.
#[test]
fn a_repeated_paste_goes_on_while_late_usage_comes_and_goes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let usage = RecordingUsage::default();
    let requests: Vec<_> = (0..200).map(|_| ask_openai(&usage)).collect();
    let late = save(&storage, &openai("id"), &usage).unwrap();
    let bound = storage.repeat_revision().unwrap();
    drop(requests);
    // Late usage has the connection a little longer than its write takes, at both ends.
    let before = std::thread::scope(|scope| {
        let held = storage.writer.connection.lock().unwrap();
        let before = promptly(scope, || storage.repeat_current(bound));
        drop(held);
        before
    });
    // Every write takes the connection and gives it back while the paste keeps asking.
    let refused = std::thread::scope(|scope| {
        let adding = scope.spawn(|| on_runtime(false, late.run()));
        let mut refused = 0;
        while !adding.is_finished() {
            refused += usize::from(!storage.repeat_current(bound));
        }
        refused
    });
    assert_eq!((before, refused), (Ok(true), 0));
    assert_eq!(pending(&Connection::open(&path).unwrap(), "id"), 0);
}

// Keep: a repeated paste goes on while late usage is written, because that changes no text. It still
// refuses to run beside a writer that may change History, from before that one has the connection
// until it has said what it changed, and after any writer failed half way.
#[test]
fn a_repeated_paste_waits_for_history_and_not_for_late_usage() {
    let root = tempfile::tempdir().unwrap();
    let storage = initialized(&root.path().join("history.sqlite3"));
    let usage = RecordingUsage::default();
    let request = ask_openai(&usage);
    let late = save(&storage, &openai("id"), &usage).unwrap();
    let bound = storage.repeat_revision().unwrap();
    request.settle("succeeded", TOKENS);
    let (hook, mut at, go) = hold_commits(&storage);
    std::thread::scope(|scope| {
        // It goes with this scope, so a failure here lets the threads end.
        let go = go;
        let adding = scope.spawn(|| on_runtime(false, late.run()));
        at.recv_timeout(LIMIT).expect("a commit of late usage");
        let during = promptly(scope, || storage.repeat_current(bound));
        assert_eq!(during, Ok(true));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        assert!(storage.repeat_candidate(bound, deadline).unwrap().is_some());
        go.send(()).unwrap();
        adding.join().unwrap();
        assert!(storage.repeat_current(bound));

        // The next writer still waits for the connection, which late usage has.
        let held = storage.writer.connection.lock().unwrap();
        let saving = scope.spawn(|| storage.append_transcript(openai("next")).unwrap());
        let refused = promptly(scope, || {
            let start = std::time::Instant::now();
            while storage.repeat_current(bound) {
                assert!(start.elapsed() < PROMPT, "a writer that waits");
                std::thread::yield_now();
            }
        });
        drop(held);
        refused.expect("a refusal while a writer waits");
        let during = promptly(scope, || {
            // Only one thread at a time can use a receiver.
            let at = &mut at;
            let start = std::time::Instant::now();
            while at.try_recv().is_err() {
                assert!(!storage.repeat_current(bound));
                assert!(start.elapsed() < PROMPT, "a commit of an entry");
            }
            storage.repeat_current(bound)
        });
        assert_eq!(during, Ok(false));
        // From here on the writer waits for nobody, so nothing can wait for it for long.
        go.send(()).unwrap();
        while !saving.is_finished() {
            assert!(!storage.repeat_current(bound));
        }
        saving.join().unwrap();
        assert!(!storage.repeat_current(bound));
        assert!(storage.repeat_current(storage.repeat_revision().unwrap()));
    });
    assert!(at.try_recv().is_err(), "a commit that nobody let go");
    drop(hook);

    for late in [true, false] {
        let storage = initialized(&root.path().join(format!("{late}.sqlite3")));
        let bound = storage.repeat_revision().unwrap();
        assert!(storage.repeat_current(bound));
        let failed = std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let _late = late.then(|| storage.writer.connection.lock().unwrap());
                let _history = (!late).then(|| storage.lock().unwrap());
                panic!("fixture");
            });
            writer.join().is_err()
        });
        assert!(failed);
        assert!(!storage.repeat_current(bound), "{late}");
        let refused = storage.current_timestamp().unwrap_err();
        assert_eq!(refused, StorageError::LockUnavailable, "{late}");
    }
}

// Keep: six entries can wait at once. A further one is saved like any other and stays incomplete. An
// entry whose task was aborted keeps its place until its write is over, and that write is whole.
#[test]
fn at_most_six_entries_wait_at_once() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let usage = RecordingUsage::default();
    let request = ask_openai(&usage);
    let mut held: Vec<_> = (0..6)
        .map(|n| save(&storage, &openai(&n.to_string()), &usage).expect("a place"))
        .collect();
    let open = RecordingUsage::default();
    let _open = ask_openai(&open);
    let rest = || open.evidence(&openai("any"), false, None).1.unwrap();
    assert!(save(&storage, &openai("seventh"), &open).is_none());
    assert_eq!(coverage(&db, "seventh")[0], "incomplete");
    // A place that lost its entry is still taken.
    storage.delete_transcript("5", 1).unwrap();
    assert!(Reconciliation::new(&storage.writer, "any", rest()).is_none());

    let (hook, at, go) = hold_commits(&storage);
    request.settle("succeeded", TOKENS);
    on_runtime(false, async {
        let go = go;
        let adding = tokio::spawn(held.remove(0).run());
        let stopped = tokio::task::spawn_blocking(move || at.recv_timeout(LIMIT));
        stopped.await.unwrap().expect("a commit of late usage");
        adding.abort();
        assert!(adding.await.unwrap_err().is_cancelled());
        assert!(Reconciliation::new(&storage.writer, "any", rest()).is_none());
        go.send(()).unwrap();
        until(|| pending(&db, "0") == 0).await;
        until(|| Reconciliation::new(&storage.writer, "any", rest()).is_some()).await;
    });
    drop(hook);
    assert_eq!(coverage(&db, "0")[0], "complete");
    assert!(save(&storage, &openai("eighth"), &open).is_some());
}

/// Closes the storage to late usage as soon as a row changes, which is before that is committed.
unsafe extern "C" fn close_on_change(
    storage: *mut c_void,
    _: c_int,
    _: *const c_char,
    _: *const c_char,
    _: i64,
) {
    // SAFETY: the test takes the hook away before it lets go of its storage.
    unsafe { (*storage.cast::<EchoStorage>()).close_usage() }
}

// Keep: late usage waits for a busy connection without holding anything up, and for one minute at
// most. After that, and once Echo quits or the storage is gone, nothing is added to any entry.
#[test]
fn late_usage_ends_with_its_minute_or_with_the_app() {
    const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);
    for case in [
        "busy for a while",
        "busy for a minute",
        "no outcome",
        "outcome too late",
        "closed",
        "closed while waiting",
        "closed while writing",
        "storage gone",
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.sqlite3");
        let storage = initialized(&path);
        let db = Connection::open(&path).unwrap();
        on_runtime(true, async {
            let usage = RecordingUsage::default();
            let request = ask_openai(&usage);
            let settle = || request.settle("succeeded", TOKENS);
            let start = tokio::time::Instant::now();
            let late = save(&storage, &openai("id"), &usage).unwrap();
            match case {
                "busy for a while" => {
                    // Keeps the connection the way a slow save does.
                    let busy = storage.transcript_writer(None);
                    settle();
                    let late = tokio::spawn(late.run());
                    tokio::time::sleep(MINUTE / 2).await;
                    assert_eq!(pending(&db, "id"), 1);
                    drop(busy);
                    late.await.unwrap();
                    assert!(start.elapsed() < MINUTE / 2 + MINUTE / 60);
                }
                "busy for a minute" => {
                    let _busy = storage.transcript_writer(None);
                    settle();
                    late.run().await;
                    assert_eq!(start.elapsed(), MINUTE);
                }
                "no outcome" => {
                    late.run().await;
                    assert_eq!(start.elapsed(), MINUTE);
                    settle();
                }
                "outcome too late" => {
                    settle();
                    tokio::time::advance(MINUTE).await;
                    late.run().await;
                }
                "closed" => {
                    storage.close_usage();
                    settle();
                    late.run().await;
                    let open = RecordingUsage::default();
                    let _open = ask_openai(&open);
                    assert!(save(&storage, &openai("next"), &open).is_none());
                }
                "closed while waiting" => {
                    let late = tokio::spawn(late.run());
                    tokio::task::yield_now().await;
                    storage.close_usage();
                    late.await.unwrap();
                    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
                    settle();
                }
                "closed while writing" => {
                    // SAFETY: the connection is held while the hook changes.
                    let hook = |call, storage: &EchoStorage, to: *const EchoStorage| unsafe {
                        let connection = storage.lock().unwrap();
                        ffi::sqlite3_update_hook(connection.handle(), call, to.cast_mut().cast());
                    };
                    hook(Some(close_on_change), &storage, &storage);
                    settle();
                    late.run().await;
                    hook(None, &storage, std::ptr::null());
                }
                _ => {
                    drop(storage);
                    settle();
                    late.run().await;
                    // The next start of Echo does not look for it.
                    drop(initialized(&path));
                }
            }
        });
        let done = case == "busy for a while";
        assert_eq!(pending(&db, "id"), usize::from(!done), "{case}");
        let expected = if done { "complete" } else { "incomplete" };
        assert_eq!(coverage(&db, "id")[0], expected, "{case}");
        let filled = "SELECT count(*) FROM transcript_usage_units WHERE source='reported'";
        let filled: usize = db.query_row(filled, [], |row| row.get(0)).unwrap();
        assert_eq!(filled, if done { 4 } else { 0 }, "{case}");
    }
}
