use super::test_support::{initialized, transcript};
use super::*;
use rusqlite::{ffi, types::Value};
use std::ffi::{c_char, c_int, c_void, CStr};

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

/// Every stored usage value of one entry, table by table.
pub(super) fn usage(db: &Connection, id: &str) -> [Rows; 3] {
    USAGE_TABLES.map(|table| {
        rows(
            db,
            &format!("SELECT * FROM {table} WHERE transcript_id='{id}' ORDER BY rowid"),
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

/// An entry with its stages and the usage its engine measured.
type Measured = (TranscriptRecord, LocalStages, UsageSnapshot);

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
                samples,
            })
            .into(),
    };
    assert!(usage.is_valid(&record));
    (record, stages, usage)
}

/// Saves an entry whose text was "um hello" before AI Correction.
fn append_measured(storage: &EchoStorage, measured: Measured) -> StorageResult<HistoryMutation> {
    let (record, stages, usage) = measured;
    storage.corrected_transcript_writer("um hello".into(), Some(stages), Some(usage))(record)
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
        let ids: Vec<_> = (new.2.attempts.iter())
            .map(|attempt| attempt.id.to_string())
            .collect();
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
        let saved = [
            vec![row(&["incomplete", "complete", "disabled"])],
            vec![
                attempt(0, "failed"),
                attempt(1, "pending"),
                attempt(2, "canceled"),
                attempt(3, "succeeded"),
            ],
            vec![unit(0, 1), unit(1, 16_000), unit(2, 320), unit(3, 976_000)],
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
    let history = "CREATE TRIGGER refuse BEFORE UPDATE ON history_meta
        BEGIN SELECT RAISE(ABORT,'fixture'); END;";
    for (trigger, mut savepoint, saved) in [
        (refuse(parents, "ABORT"), vec![], true),
        (refuse(attempts, "FAIL"), vec![], true),
        (refuse(units, "ABORT"), vec![], true),
        (refuse(units, "ROLLBACK"), vec![], true),
        (refuse(parents, "IGNORE"), vec![], true),
        (refuse(attempts, "IGNORE"), vec![], true),
        (refuse(units, "IGNORE"), vec![], true),
        (String::new(), vec!["BEGIN"], true),
        (String::new(), vec!["RELEASE"], true),
        (refuse(units, "ABORT"), vec!["ROLLBACK"], true),
        (history.into(), vec![], false),
    ] {
        let case = format!("{trigger} {savepoint:?}");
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
        let result = append_measured(&storage, measured("entry", LOCAL_MODEL, None));
        assert_eq!(set(None, std::ptr::null_mut()), ffi::SQLITE_OK);

        assert_eq!(result.is_ok(), saved, "{case}");
        assert_eq!(usage(&db, "entry"), NO_USAGE, "{case}");
        let page = storage.list_history(10, None).unwrap();
        let count = u64::from(saved);
        assert_eq!((page.revision, page.total_count), (count, count), "{case}");
        assert_eq!(page.originals.len(), usize::from(saved), "{case}");
        let stages = rows(&db, "SELECT * FROM transcript_stages").len();
        assert_eq!(stages, if saved { 2 } else { 0 }, "{case}");
        if let Ok(result) = result {
            assert_eq!((result.history_revision, result.affected_count), (1, 1));
        }

        // The connection is left as it was, so the next dictation is saved with its usage.
        db.execute_batch("DROP TRIGGER IF EXISTS refuse").unwrap();
        append_measured(&storage, measured("next", LOCAL_MODEL, None)).unwrap();
        assert_eq!(usage(&db, "next")[2].len(), 4, "{case}");
    }
}
