//! What one entry says about its usage, and which entries say nothing or are refused.
use super::*;

/// Later than every entry here that is not from the year 9998.
pub(super) const NOW: &str = "2026-11-08T00:00:00.000Z";

/// A clock that stands still.
pub(super) fn at(now: &str) -> impl FnOnce(&Connection) -> StorageResult<String> + '_ {
    move |_| Ok(now.to_owned())
}

/// Keeps every entry, however old.
pub(super) fn keep_everything(storage: &EchoStorage) {
    let patch = SettingsPatch {
        history_retention_days: PatchValue::Value(None),
        ..Default::default()
    };
    let revision = storage.read_settings().unwrap().revision;
    storage.update_settings(revision, patch).unwrap();
}

/// Writes what the schema would refuse, as a damaged database could hold it.
pub(super) fn unchecked(path: &std::path::Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA ignore_check_constraints=ON; PRAGMA foreign_keys=OFF")
        .unwrap();
    db
}

/// Every engine and provider in each mode it has, with and without a local fallback, with each
/// combination of its options, and every correction model with each way a request can end.
pub(super) fn matrix() -> Vec<Measured> {
    use CorrectionPurpose::{Final, Preview};
    let mut all = vec![];
    let id = |all: &Vec<Measured>| format!("entry {:03}", all.len());
    for model in [LOCAL_MODEL, LOCAL_MODEL_Q8, APPLE_MODEL] {
        for hosted in [None, Some("groq-whisper-turbo")] {
            all.push(measured(&id(&all), model, hosted));
        }
    }
    let timed = report([Some(1_001), None, None, None, None]);
    let nothing = UsageReport::default();
    for (provider, live, reported) in [
        (ProviderId::GroqWhisperTurbo, false, nothing),
        (ProviderId::OpenAiTranscribe, false, TOKENS),
        (ProviderId::OpenAiTranscribe, false, timed),
        (ProviderId::ElevenLabsScribeV3, false, nothing),
        (ProviderId::ElevenLabsScribeV3, true, nothing),
        (ProviderId::DeepgramNova3, false, timed),
        (ProviderId::DeepgramNova3, true, timed),
    ] {
        for (taken_over, bits) in (0..4).flat_map(|bits| [(false, bits), (true, bits)]) {
            let make = if live { streamed } else { submitted };
            let mut new = make(&id(&all), provider, reported, taken_over);
            for hosted in new.2.attempts.iter_mut().filter_map(|a| a.hosted.as_mut()) {
                let [first, second] = [Some(bits & 1 == 1), Some(bits & 2 == 2)];
                hosted.multilingual = hosted.multilingual.and(first);
                hosted.training_opt_out = hosted.training_opt_out.and(second);
                hosted.remove_fillers = hosted.remove_fillers.and(second);
            }
            assert!(new.2.is_valid(&new.0, live));
            all.push(new);
        }
    }
    for outcome in ["succeeded", "failed", "timeout", "canceled", "pending"] {
        let read = matches!(outcome, "succeeded" | "failed");
        let said = |value| Some(value).filter(|_| read);
        let whole = [said(36), said(4), None, said(16)];
        // What Haiku reads from its cache and writes to it is no part of its input.
        let written = [said(36), said(40), said(0), said(16)];
        let hosted = |model, reported| {
            let request = CorrectionRequest::Hosted(model);
            vec![correction(request, outcome, reported)]
        };
        let live = |model, reported, purposes: &[CorrectionPurpose]| {
            let request = |purpose: &_| CorrectionRequest::HostedLive(model, *purpose);
            let purposes = purposes.iter();
            purposes
                .map(|purpose| correction(request(purpose), outcome, reported))
                .collect()
        };
        let local = |model, purposes: &[CorrectionPurpose]| {
            let request = |purpose: &_| CorrectionRequest::Local(model, *purpose);
            let purposes = purposes.iter();
            purposes
                .map(|purpose| correction(request(purpose), outcome, whole))
                .collect()
        };
        for corrections in [
            hosted(HostedModel::Gpt, whole),
            hosted(HostedModel::Luna, whole),
            hosted(HostedModel::Haiku, written),
            live(HostedModel::Gpt, whole, &[Preview, Preview, Final]),
            live(HostedModel::Luna, whole, &[Preview]),
            live(HostedModel::Haiku, written, &[Final]),
            local(ModelId::Onivo, &[Preview, Preview, Final]),
            // The draft became the final text, so nothing else was sent.
            local(ModelId::Onivo, &[Preview]),
            local(ModelId::S1, &[Final, Final]),
        ] {
            let mut new = submitted(&id(&all), ProviderId::GroqWhisperTurbo, nothing, true);
            new.2.started = CorrectionStarts::told_by(&corrections).unwrap();
            new.2.correction = UsageCorrection::Attempted { lost: false };
            new.2.corrections = corrections;
            assert!(new.2.is_valid(&new.0, false));
            all.push(new);
        }
    }
    all
}

/// By ID, the words, the options and the quantities of an attempt.
pub(super) type Told = BTreeMap<String, (String, [Option<bool>; 3], BTreeMap<String, String>)>;

/// What the tables hold about the attempts of an entry.
pub(super) fn stored(db: &Connection, id: &str) -> Told {
    let mut query = db
        .prepare(
            "SELECT attempt_id,stage||' '||provider||' '||model||' '||mode||' '||purpose||' '
                    ||outcome||' '||charge_state,multilingual,training_opt_out,remove_fillers
             FROM transcript_usage_attempts WHERE transcript_id=?1",
        )
        .unwrap();
    let rows = query.query_map([id], |row| {
        let attempt: String = row.get(0)?;
        let quantities = units(db, &attempt);
        let options = [row.get(2)?, row.get(3)?, row.get(4)?];
        Ok((attempt, (row.get(1)?, options, quantities)))
    });
    rows.unwrap().map(Result::unwrap).collect()
}

/// The same from what was read.
pub(super) fn told(entry: &EntryUsage) -> Told {
    let attempts = entry.attempts.iter().map(|attempt| {
        let group = &attempt.group;
        let words = [
            group.stage,
            &group.provider,
            &group.model,
            group.mode,
            group.purpose,
            group.outcome,
            group.charge_state,
        ];
        let options = [
            group.multilingual,
            group.training_opt_out,
            group.remove_fillers,
        ];
        let units = attempt.units.iter().map(|(kind, unit)| {
            let value = unit.value.map_or("-".into(), |value| value.to_string());
            ((*kind).to_owned(), format!("{} {value}", unit.source))
        });
        let told = (words.join(" "), options, units.collect());
        (attempt.id.to_string(), told)
    });
    attempts.collect()
}

// Keep: an entry gives back everything that was saved about its usage and nothing that was not,
// whichever engine, provider, option or correction it used and however its text was delivered.
#[test]
fn an_entry_tells_every_attempt_and_quantity_it_was_saved_with() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    for (n, new) in matrix().into_iter().enumerate() {
        let (record, _, usage) = &new;
        let (record, sent) = (
            record.clone(),
            usage.attempts.len() + usage.corrections.len(),
        );
        let ended = usage.corrections.iter().all(|a| a.outcome != "pending");
        let corrected = !usage.corrections.is_empty();
        append_measured(&storage, new).unwrap();
        let read = storage.usage_for_entry(&record.id).unwrap().unwrap();
        assert_eq!(told(&read), stored(&db, &record.id), "{n}");
        assert_eq!(read.attempts.len(), sent, "{n}");
        assert_eq!(
            (&read.id, &read.created_at, read.recorded_ms),
            (&record.id, &record.created_at, 1_000)
        );
        assert_eq!(
            (&read.provider, &read.model, &read.fallback_from),
            (
                &record.provider_id,
                &record.provider_model,
                &record.fallback_from
            )
        );
        let state = if corrected { "attempted" } else { "disabled" };
        assert_eq!(read.correction_state, state, "{n}");
        // The fixtures of speech are all saved as incomplete.
        assert_eq!(read.speech, UsageCoverage::Incomplete, "{n}");
        let correction = if ended {
            UsageCoverage::Complete
        } else {
            UsageCoverage::Incomplete
        };
        assert_eq!(read.correction, correction, "{n}");
        storage
            .update_transcript_delivery(&record.id, 1, "failed", Some("insertion_failed"))
            .unwrap();
        assert_eq!(storage.usage_for_entry(&record.id), Ok(Some(read)), "{n}");
    }

    // The provider that failed can be one that Echo no longer offers.
    let retired = "UPDATE transcript_fallbacks SET hosted_provider_id='retired'
                   WHERE transcript_id='entry 001'";
    let mut read = storage.usage_for_entry("entry 001").unwrap().unwrap();
    assert_eq!(db.execute(retired, []), Ok(1));
    read.fallback_from = Some("retired".into());
    assert_eq!(storage.usage_for_entry("entry 001"), Ok(Some(read)));
}

// Keep: a charge that is free, possible, confirmed or unknown, a zero, an unknown amount and a
// quantity that was never noted stay different things.
#[test]
fn charges_zeros_and_gaps_stay_apart() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    storage
        .append_transcript(transcript("entry", "9998-01-01T00:00:00Z"))
        .unwrap();
    insert_usage(&db, "entry");
    let read = storage.usage_for_entry("entry").unwrap().unwrap();
    let charges: Vec<_> = (read.attempts.iter())
        .map(|attempt| (attempt.group.outcome, attempt.group.charge_state))
        .collect();
    assert_eq!(
        charges,
        [
            ("timeout", "possible"),
            ("failed", "unknown"),
            ("succeeded", "free"),
            ("succeeded", "confirmed"),
            ("canceled", "unknown"),
            ("succeeded", "possible"),
        ]
    );
    let unit = |n: usize, kind| read.attempts[n].units.get(kind).copied();
    let quantity = |source, value| Some(UsageQuantity { source, value });
    assert_eq!(unit(0, "billable_ms"), quantity("unavailable", None));
    assert_eq!(unit(1, "billable_ms"), None);
    assert_eq!(unit(1, "minimum_ms"), quantity("inferred", Some(1_000)));
    assert_eq!(unit(3, "input_tokens"), quantity("reported", Some(120)));
    assert_eq!(
        unit(3, "cached_input_tokens"),
        quantity("reported", Some(0))
    );

    // An attempt without any quantity and one with every kind the schema has.
    let kinds = "submitted_samples_16khz submitted_ms reported_ms billable_ms minimum_ms \
        increment_ms stream_minimum_ms stream_elapsed_ms effective_terms input_tokens \
        cached_input_tokens cache_write_tokens output_tokens billable_output_tokens \
        audio_input_tokens text_input_tokens text_output_tokens";
    db.execute_batch("DELETE FROM transcript_usage_units")
        .unwrap();
    for (n, kind) in kinds.split_whitespace().enumerate() {
        db.execute(
            "INSERT INTO transcript_usage_units
             VALUES('entry','00000000-0000-4000-8000-000000000003',?1,?2,'measured')",
            rusqlite::params![kind, n as i64],
        )
        .unwrap();
    }
    let read = storage.usage_for_entry("entry").unwrap().unwrap();
    assert!(read.attempts[0].units.is_empty());
    let every: BTreeMap<_, _> = (kinds.split_whitespace().enumerate())
        .map(|(n, kind)| (kind, quantity("measured", Some(n as u64)).unwrap()))
        .collect();
    assert_eq!(read.attempts[2].units, every);
}

// Keep: a read hides an entry at the millisecond at which a purge would delete it, whether or not
// one ran, and keeps to the retention that the settings hold. One that cannot be right is an error
// and never means that everything is kept, and so is one that is there twice. Nothing else in the
// settings matters.
#[test]
fn a_read_keeps_to_the_retention_of_history() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    // The default is 30 days.
    let record = transcript("entry", "2026-10-09T02:00:00.000+02:00");
    storage.append_transcript(record).unwrap();
    let period = ("2026-10-01T00:00:00Z", "2026-11-01T00:00:00Z");
    let seen = |now: &str| {
        let entry = storage.usage_for_entry_at("entry", at(now))?;
        let totals = storage.usage_for_period_at(period.0, period.1, None, None, at(now))?;
        assert_eq!(totals.entries, u64::from(entry.is_some()));
        assert_eq!(totals.contributors.len(), usize::from(entry.is_some()));
        Ok(entry.is_some())
    };
    let late = "2026-11-08T00:00:00.001Z";
    assert_eq!((seen(NOW), seen(late)), (Ok(true), Ok(false)));
    let db = Connection::open(&path).unwrap();
    assert_eq!(rows(&db, "SELECT id FROM transcripts").len(), 1);

    let settings = |json: &str| {
        db.execute("UPDATE settings SET value_json=?1", [json])
            .unwrap();
    };
    let deep = "[".repeat(1_000) + &"]".repeat(1_000);
    for (json, expected) in [
        (
            &*format!(r#"{{"prompt":{deep},"historyRetentionDays":31}}"#),
            true,
        ),
        (
            &format!(r#"{{"historyRetentionDays":30,"prompt":{deep}}}"#),
            false,
        ),
        (r#"{"history\u0052etentionDays":30}"#, false),
        (r#"{"historyRetentionDays":31}"#, true),
        (r#"{"historyRetentionDays":1}"#, false),
        (r#"{"historyRetentionDays":null}"#, true),
        // For a purge this means the same.
        ("{}", true),
        (r#"{"historyRetentionDays":30,"providerId":7}"#, false),
    ] {
        settings(json);
        assert_eq!(seen(late), Ok(expected), "{json}");
    }
    for value in [
        "0",
        "3651",
        "-1",
        "30.0",
        "true",
        r#""30""#,
        "[30]",
        "4294967326",
    ] {
        settings(&format!(r#"{{"historyRetentionDays":{value}}}"#));
        assert_eq!(
            seen(late),
            Err(StorageError::Validation("historyRetentionDays")),
            "{value}"
        );
    }
    for json in [
        "",
        "[30]",
        "null",
        r#"{"historyRetentionDays":30"#,
        r#"{"historyRetentionDays":"30""#,
        r#"{"historyRetentionDays":30,"historyRetentionDays":null}"#,
        r#"{"historyRetentionDays":null,"historyRetentionDays":30}"#,
        r#"{"historyRetentionDays":30,"historyRetentionDays":30}"#,
        r#"{"historyRetentionDays":30,"history\u0052etentionDays":31}"#,
        r#"{"history\u0052etentionDays":null,"historyRetentionDays":31}"#,
    ] {
        settings(json);
        assert_eq!(seen(late), Err(StorageError::Database), "{json}");
    }
    db.execute("UPDATE settings SET value_json=CAST('{}' AS BLOB)", [])
        .unwrap();
    assert_eq!(seen(late), Err(StorageError::Database));
    db.execute("DELETE FROM settings", []).unwrap();
    assert_eq!(seen(late), Err(StorageError::Database));
}

// Keep: damaged evidence is an error for whoever asks for that entry and for nobody else. Nothing
// that is private to an entry is read at all.
#[test]
fn damaged_evidence_is_refused_only_where_it_is_asked_for() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    keep_everything(&storage);
    let db = unchecked(&path);
    let add = |id: &str, created_at: &str| {
        storage
            .append_transcript(transcript(id, created_at))
            .unwrap();
        insert_usage(&db, id);
    };
    // The bad one is read last.
    add("good", "2026-11-02T00:00:00Z");
    let good = storage.usage_for_entry("good").unwrap().unwrap();
    let period = |start| storage.usage_for_period(start, "2026-11-03T00:00:00Z", None, None);
    let alone = period("2026-11-02T00:00:00Z").unwrap();
    assert_eq!(alone.contributors, ["good"]);

    let [usage, attempts, units] = USAGE_TABLES;
    let too_long = "printf('%0129d',0)";
    let not_utf8 = "CAST(x'ff' AS TEXT)";
    let first = "attempt_id GLOB '*1'";
    let cached = "kind='cached_input_tokens'";
    let mut cases = vec![];
    let mut set = |field, table: &str, only: &str, changes: &[&str]| {
        for change in changes {
            let own = if table == "transcripts" {
                "id"
            } else {
                "transcript_id"
            };
            let sql = format!("UPDATE {table} SET {change} WHERE {own}='bad' AND {only}");
            cases.push((field, sql));
        }
    };
    for column in ["provider_id", "provider_model"] {
        let bad = ["''", "x'61'", too_long, not_utf8].map(|value| format!("{column}={value}"));
        let bad = bad.each_ref().map(|change| &**change);
        set("usage.entry", "transcripts", "1", &bad);
    }
    set(
        "usage.entry",
        "transcripts",
        "1",
        &[
            "duration_ms=-1",
            "duration_ms='long'",
            "duration_ms=1.5",
            "duration_ms=x'01'",
            // SQLite can read these.
            "created_at='2026-11-01 00:00:00'",
            "created_at='2026-11-01T00:00:00.'||printf('%0200d',0)||'Z'",
        ],
    );
    set(
        "usage.entry",
        usage,
        "1",
        &[
            "speech_coverage='none'",
            "speech_coverage=CAST('complete' AS BLOB)",
            "correction_coverage=''",
            "correction_state='off'",
        ],
    );
    set(
        "usage.coverage",
        usage,
        "1",
        &[
            "speech_coverage='unmeasured'",
            "correction_coverage='unmeasured'",
            "correction_state='disabled',correction_coverage='complete'",
            "correction_state='skipped',correction_coverage='complete'",
            "correction_state='unknown',correction_coverage='unmeasured'",
        ],
    );
    set(
        "usage.attempt",
        attempts,
        first,
        &[
            "attempt_id=CAST(attempt_id AS BLOB)",
            "attempt_id=x'ff'",
            "attempt_id='00000000-0000-4000-8000-00000000000A'",
            "attempt_id='00000000-0000-1000-8000-000000000001'",
            "attempt_id='00000000-0000-4000-c000-000000000001'",
            "attempt_id='00000000000040008000000000000001'",
            "attempt_id='{00000000-0000-4000-8000-000000000001}'",
            "stage='polish'",
            "stage='correction'",
            "provider=''",
            "provider='local'",
            "model=x'61'",
            "model=printf('%0129d',0)",
            "mode='local'",
            "mode='live'",
            "mode='final'",
            "purpose='stream'",
            "purpose='preview'",
            "purpose=x'77'",
            "outcome='done'",
            "charge_state='paid'",
            "charge_state='free'",
            "multilingual=2",
            "multilingual='1'",
            "training_opt_out=1.0",
            "remove_fillers=x'01'",
        ],
    );
    let local = "attempt_id GLOB '*3'";
    let charged = ["possible", "confirmed", "unknown"].map(|it| format!("charge_state='{it}'"));
    let charged = charged.each_ref().map(|change| &**change);
    set("usage.attempt", attempts, local, &charged);
    set(
        "usage.units",
        units,
        cached,
        &[
            "kind='price'",
            "kind=x'61'",
            "source='guessed'",
            "source='unavailable'",
            "value=NULL",
            "value=-1",
            "value='0'",
            "value=0.0",
            "value=x'00'",
        ],
    );
    let complete = |stage: &str, column: &str| {
        format!(
            "UPDATE {usage} SET {column}='complete' WHERE transcript_id='bad';
             UPDATE {attempts} SET outcome='pending'
             WHERE transcript_id='bad' AND stage='{stage}' AND purpose<>'preview'"
        )
    };
    let bad = |table: &str| format!("DELETE FROM {table} WHERE transcript_id='bad'");
    let lost = format!("{} AND {first}", bad(attempts));
    cases.extend([
        ("usage.coverage", complete("speech", "speech_coverage")),
        (
            "usage.coverage",
            complete("correction", "correction_coverage"),
        ),
        (
            "usage.coverage",
            format!(
                "UPDATE {usage} SET correction_coverage='complete' WHERE transcript_id='bad';
                 {} AND stage='correction'",
                bad(attempts)
            ),
        ),
        // Its attempts are still there.
        ("usage.coverage", bad(usage)),
        // Only a local model can finish for a provider.
        (
            "usage.entry",
            "INSERT INTO transcript_fallbacks VALUES('bad','groq-whisper-turbo')".into(),
        ),
        // And not for another local one.
        (
            "usage.entry",
            "UPDATE transcripts SET provider_id='local' WHERE id='bad';
             INSERT INTO transcript_fallbacks VALUES('bad','local')"
                .into(),
        ),
        // Quantities without their attempt, although the good entry has one with the same ID.
        ("usage.units", lost.clone()),
        ("usage.units", format!("{};{}", bad(attempts), bad(usage))),
    ]);
    for (field, sql) in cases {
        add("bad", "2026-11-01T00:00:00Z");
        assert_eq!(period("2026-11-01T00:00:00Z").unwrap().entries, 2);
        db.execute_batch(&sql).unwrap();
        let refused = || Some(StorageError::Validation(field));
        let entry = storage.usage_for_entry("bad");
        assert_eq!(entry.err(), refused(), "{sql}");
        let both = period("2026-11-01T00:00:00Z");
        assert_eq!(both.err(), refused(), "{sql}");
        assert_eq!(storage.usage_for_entry("good"), Ok(Some(good.clone())));
        assert_eq!(period("2026-11-02T00:00:00Z"), Ok(alone.clone()), "{sql}");
        for table in USAGE_TABLES.into_iter().chain(["transcript_fallbacks"]) {
            db.execute(&bad(table), []).unwrap();
        }
        let gone = "DELETE FROM transcripts WHERE id='bad'";
        assert_eq!(db.execute(gone, []), Ok(1));
    }

    // Damage in an entry that is past its retention does not matter either.
    add("bad", "2026-11-01T00:00:00Z");
    db.execute(&lost, []).unwrap();
    let kept = "UPDATE settings SET value_json=json_set(value_json,'$.historyRetentionDays',?1)";
    db.execute(kept, [30]).unwrap();
    let (start, end) = ("2026-11-01T00:00:00Z", "2026-11-03T00:00:00Z");
    let both = |now| storage.usage_for_period_at(start, end, None, None, at(now));
    let refused = || Some(StorageError::Validation("usage.units"));
    let (last, over) = ("2026-12-01T00:00:00.000Z", "2026-12-01T00:00:00.001Z");
    let entry = storage.usage_for_entry_at("bad", at(last));
    assert_eq!((entry.err(), both(last).err()), (refused(), refused()));
    assert_eq!(storage.usage_for_entry_at("bad", at(over)), Ok(None));
    assert_eq!(both(over), Ok(alone.clone()));
    db.execute(kept, [None::<u32>]).unwrap();
    db.execute("DELETE FROM transcripts WHERE id='bad'", [])
        .unwrap();

    // Without a retention History keeps an entry whose time nobody can read. It is in no period.
    add("timeless", "2026-11-02T00:00:00Z");
    let break_time = "UPDATE transcripts SET created_at='?' WHERE id='timeless'";
    db.execute(break_time, []).unwrap();
    let timeless = storage.usage_for_entry("timeless");
    assert_eq!(timeless, Err(StorageError::Validation("usage.entry")));
    assert_eq!(period("0001-01-01T00:00:00Z"), Ok(alone.clone()));

    db.execute_batch(
        "UPDATE transcripts SET text=x'ff',language=x'ff',prompt=x'ff',timings_json='?',
             audio_mime_type=x'ff',audio_byte_size='?',insertion_mode='?',source='?',
             error_code='?',updated_at='?',record_revision='?' WHERE id='good';
         INSERT INTO transcript_originals VALUES('good',x'ff');
         INSERT INTO transcript_stages VALUES('good','?','?');",
    )
    .unwrap();
    assert!(storage.get_transcript("good").is_err());
    assert_eq!(storage.usage_for_entry("good"), Ok(Some(good)));
    assert_eq!(period("2026-11-02T00:00:00Z"), Ok(alone));
    db.execute_batch(&format!("DROP TABLE {units}")).unwrap();
    assert_eq!(storage.usage_for_entry("good"), Err(StorageError::Database));
    assert_eq!(period("2026-11-02T00:00:00Z"), Err(StorageError::Database));
}

// Keep: the most that a recording can note in both stages is read, hosted drafts included, and one
// attempt more in either stage is refused. So is a further group once there are too many.
#[test]
fn an_entry_and_a_period_have_a_limit() {
    use crate::services::dictation::usage::{MAX_ATTEMPTS, MAX_LOCAL_CORRECTIONS};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let start = |id: &str| {
        storage
            .append_transcript(transcript(id, "9998-01-01T00:00:00Z"))
            .unwrap();
        db.execute(
            "INSERT INTO transcript_usage VALUES(?1,'incomplete','incomplete','attempted')",
            [id],
        )
        .unwrap();
    };
    // `count` attempts from the number `from` on, whose columns from the stage to the charge are
    // `columns`. In those, `i` is the number.
    let fill = |id: &str, columns: &str, from: usize, count: usize| {
        let sql = format!(
            "WITH RECURSIVE n(i) AS (SELECT {from} UNION ALL SELECT i+1 FROM n LIMIT {count})
             INSERT INTO transcript_usage_attempts
             SELECT '{id}',printf('00000000-0000-4000-8000-%012x',i),{columns},NULL,NULL,NULL
             FROM n"
        );
        db.execute(&sql, []).unwrap();
    };
    let speech =
        |model: &str| format!("'speech','groq',{model},'regular','segment','succeeded','possible'");
    let one = speech("'one'");
    let draft = "'correction','openai','one','live','preview','succeeded','possible'";
    for (extra, more) in [("speech", &*one), ("correction", draft)] {
        start(extra);
        fill(extra, &one, 0, MAX_ATTEMPTS);
        fill(extra, draft, 10_000, MAX_LOCAL_CORRECTIONS);
        let read = storage.usage_for_entry(extra).unwrap().unwrap();
        assert_eq!(read.attempts.len(), MAX_ATTEMPTS + MAX_LOCAL_CORRECTIONS);
        fill(extra, more, 20_000, 1);
        assert_eq!(
            storage.usage_for_entry(extra),
            Err(StorageError::Validation("usage.attempt"))
        );
        storage.delete_transcript(extra, 1).unwrap();
    }

    const GROUPS: usize = 16_384;
    let mut left = GROUPS;
    while left > 0 {
        let id = format!("{left:05}");
        let count = left.min(MAX_ATTEMPTS);
        start(&id);
        fill(&id, &speech("'model '||i"), left - count, count);
        left -= count;
    }
    let period = || {
        let all = ("9998-01-01T00:00:00Z", "9998-01-02T00:00:00Z");
        storage.usage_for_period(all.0, all.1, None, None)
    };
    assert_eq!(period().unwrap().groups.len(), GROUPS);
    start("known");
    fill("known", &speech("'model 0'"), 0, 2);
    let dispatches =
        |totals: UsageTotals| -> u64 { totals.groups.values().map(|group| group.dispatches).sum() };
    assert_eq!(dispatches(period().unwrap()), GROUPS as u64 + 2);
    start("new");
    fill("new", &one, 0, 1);
    assert_eq!(period(), Err(StorageError::Validation("usage.groups")));
}
