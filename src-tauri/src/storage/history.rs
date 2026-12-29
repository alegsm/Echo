use std::collections::BTreeMap;

use rusqlite::{named_params, params, Connection, OptionalExtension, Row};

use super::models::{
    HistoryCursor, HistoryMutation, HistoryPage, StorageError, StorageResult, StoredTranscript,
    TranscriptAudioMetadata, TranscriptRecord, TranscriptTiming, MAX_HISTORY_PAGE,
};
use super::usage::Attachment;
use super::EchoStorage;
use crate::services::dictation::usage::Unsettled;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RepeatRevision {
    history: u64,
    policy: u64,
}

#[derive(PartialEq, Eq)]
pub(crate) struct RepeatCandidate {
    id: String,
    revision: u64,
    pub text: String,
    pub restore: bool,
    retention: Option<u32>,
}

impl EchoStorage {
    pub(crate) fn repeat_revision(&self) -> Option<RepeatRevision> {
        self.repeat_enabled
            .load(Ordering::Acquire)
            .then(|| RepeatRevision {
                history: self.history_revision.load(Ordering::Acquire),
                policy: self.repeat_policy.load(Ordering::Acquire),
            })
    }

    // A writer may have committed SQLite but not published its revision yet, so nobody else may
    // have access to History meanwhile. Late usage has no revision to publish and does not count,
    // whether it takes the connection, writes or gives it back.
    pub(crate) fn repeat_current(&self, expected: RepeatRevision) -> bool {
        let Ok(_no_writer) = self.writer.history.try_lock() else {
            return false;
        };
        !self.writer.connection.is_poisoned() && self.repeat_revision() == Some(expected)
    }

    // A large History must never queue microphone settings behind a scan. Use
    // a short WAL read transaction and verify its revision against the writer.
    pub(crate) fn repeat_candidate(
        &self,
        expected: RepeatRevision,
        deadline: std::time::Instant,
    ) -> StorageResult<Option<RepeatCandidate>> {
        self.repeat_candidate_at(expected, deadline, "now")
    }

    fn repeat_candidate_at(
        &self,
        expected: RepeatRevision,
        deadline: std::time::Instant,
        now: &str,
    ) -> StorageResult<Option<RepeatCandidate>> {
        use rusqlite::OpenFlags;
        let mut reader = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        reader.busy_timeout(std::time::Duration::ZERO)?;
        let transaction = reader.transaction()?;
        let settings = super::settings::read(&transaction)?.settings;
        if self.repeat_revision() != Some(expected)
            || !settings.recopy_on_double_tap
            || history_revision(&transaction)? != expected.history
        {
            return Err(StorageError::Database);
        }
        let retention = settings.history_retention_days;
        let mut statement = transaction.prepare(&format!(
            "SELECT id,record_revision,insertion_mode,error_code,
                    CASE WHEN length(CAST(text AS BLOB)) <= :most THEN text END
             FROM transcripts WHERE {}
             ORDER BY julianday(created_at) DESC,id DESC",
            super::retention::RETAINED
        ))?;
        let mut rows = statement.query(named_params! {
            ":most": super::MAX_TRANSCRIPT_BYTES,
            ":now": now,
            ":age": super::retention::age(retention),
        })?;
        while let Some(row) = rows.next()? {
            if std::time::Instant::now() >= deadline {
                return Err(StorageError::Database);
            }
            let mode: String = row.get(2)?;
            let error: Option<String> = row.get(3)?;
            if !matches!(
                (mode.as_str(), error.as_deref()),
                ("manual" | "copied" | "pasted", None)
                    | ("failed", Some("clipboard_failed" | "insertion_failed"))
            ) {
                continue;
            }
            let Some(text) = row.get::<_, Option<String>>(4)? else {
                continue;
            };
            if text.trim().is_empty() || text.contains('\0') {
                continue;
            }
            return Ok(Some(RepeatCandidate {
                id: row.get(0)?,
                revision: row.get(1)?,
                text,
                restore: settings.restore_clipboard,
                retention,
            }));
        }
        Ok(None)
    }
}

impl EchoStorage {
    pub fn get_transcript(&self, id: &str) -> StorageResult<Option<StoredTranscript>> {
        validate_record_id(id)?;
        let connection = self.lock()?;
        find(&connection, id)
    }

    pub fn list_history(
        &self,
        limit: u32,
        cursor: Option<HistoryCursor>,
    ) -> StorageResult<HistoryPage> {
        if limit == 0 || limit > MAX_HISTORY_PAGE {
            return Err(StorageError::Validation("history.limit"));
        }
        if let Some(cursor) = cursor.as_ref() {
            validate_record_id(&cursor.id)?;
            super::record_validation::validate_rfc3339(&cursor.created_at)?;
        }
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        if let Some(cursor) = cursor.as_ref() {
            validate_sqlite_timestamp(&transaction, &cursor.created_at)?;
        }
        let retention = super::settings::read(&transaction)?
            .settings
            .history_retention_days;
        let purged = super::retention::purge_with_current_time(&transaction, retention)?;
        let revision = history_revision(&transaction)?;
        let total_count = count_history(&transaction)?;
        let mut records = read_page(&transaction, limit + 1, cursor.as_ref())?;
        let has_more = records.len() > limit as usize;
        if has_more {
            records.pop();
        }
        let originals = read_originals(&transaction, &records)?;
        let next_cursor = has_more
            .then(|| records.last())
            .flatten()
            .map(|stored| HistoryCursor {
                created_at: stored.record.created_at.clone(),
                id: stored.record.id.clone(),
            });
        transaction.commit()?;
        self.history_revision.store(revision, Ordering::Release);
        Ok(HistoryPage {
            cleanup_status: if purged
                || self
                    .cleanup_pending
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                self.cleanup_deleted_pages(&connection)
            } else {
                super::CleanupStatus::Complete
            },
            purged,
            revision,
            records,
            originals,
            next_cursor,
            total_count,
        })
    }

    #[cfg(test)]
    pub fn append_transcript(&self, record: TranscriptRecord) -> StorageResult<HistoryMutation> {
        self.append_with_stages(record, None)
    }

    #[cfg(test)]
    pub(crate) fn append_with_stages(
        &self,
        record: TranscriptRecord,
        stages: Option<super::LocalStages>,
    ) -> StorageResult<HistoryMutation> {
        self.transcript_writer(stages)(record)
    }

    #[cfg(test)]
    pub(crate) fn transcript_writer(
        &self,
        stages: Option<super::LocalStages>,
    ) -> impl FnOnce(TranscriptRecord) -> StorageResult<HistoryMutation> + '_ {
        let connection = self.lock();
        move |record| {
            let appended = self.append_locked(&mut *connection?, record, None, stages, None);
            appended.map(|appended| appended.mutation)
        }
    }

    /// The same as `measured_transcript_writer` for usage that nothing is added to later.
    #[cfg(test)]
    pub(crate) fn corrected_transcript_writer(
        &self,
        original: String,
        stages: Option<super::LocalStages>,
        usage: Option<super::UsageSnapshot>,
    ) -> impl FnOnce(TranscriptRecord) -> StorageResult<HistoryMutation> + '_ {
        self.measured_transcript_writer(original, stages, usage.map(|usage| (usage, None)), drop)
    }

    /// `original` is the text before AI Correction. The entry keeps it only if the record that
    /// is written holds another text. `usage` is saved with a new entry if it can be, and never
    /// keeps the entry from being saved. `reconcile` gets what that usage still waits for, once the
    /// entry is saved and the connection is free. Acquire the connection, by calling this, before
    /// entering the job registry's commit fence.
    pub(crate) fn measured_transcript_writer<'a>(
        &'a self,
        original: String,
        stages: Option<super::LocalStages>,
        usage: Option<(super::UsageSnapshot, Option<Unsettled>)>,
        reconcile: impl FnOnce(super::Reconciliation) + 'a,
    ) -> impl FnOnce(TranscriptRecord) -> StorageResult<HistoryMutation> + 'a {
        let connection = self.lock();
        move |record| {
            let mut connection = connection?;
            let original = Some(original).filter(|text| *text != record.text);
            let id = record.id.clone();
            let (usage, unsettled) = usage.unzip();
            let appended = self.append_locked(
                &mut connection,
                record,
                original.as_deref(),
                stages,
                usage.as_ref(),
            )?;
            let late = (unsettled.flatten())
                .filter(|_| appended.measured)
                .and_then(|rest| super::Reconciliation::new(&self.writer, &id, rest));
            drop(connection);
            late.map(reconcile);
            Ok(appended.mutation)
        }
    }

    fn append_locked(
        &self,
        connection: &mut Connection,
        mut record: TranscriptRecord,
        original: Option<&str>,
        stages: Option<super::LocalStages>,
        usage: Option<&super::UsageSnapshot>,
    ) -> StorageResult<Appended> {
        record.validate()?;
        original.map_or(Ok(()), super::validation::validate_transcript_text)?;
        if (record.provider_id == "local") != stages.is_some() {
            return Err(StorageError::Validation("transcript.stages"));
        }
        let transaction = connection.transaction()?;
        validate_sqlite_timestamp(&transaction, &record.created_at)?;
        if let Some(existing) = find(&transaction, &record.id)? {
            if existing.record == record {
                return Ok(Appended {
                    mutation: HistoryMutation {
                        cleanup_status: None,
                        history_revision: history_revision(&transaction)?,
                        transcript: Some(existing),
                        record_id: None,
                        affected_count: 0,
                    },
                    measured: false,
                });
            }
            return Err(StorageError::TranscriptConflict);
        }
        self.writer.receipts.replace(&record.id);
        insert(&transaction, &record)?;
        if let Some(original) = original {
            transaction.execute(
                "INSERT INTO transcript_originals(transcript_id,text) VALUES(?1,?2)",
                params![record.id, original],
            )?;
        }
        if let Some(stages) = stages {
            let mut stage = transaction
                .prepare("INSERT INTO transcript_stages(transcript_id,name,ms) VALUES(?1,?2,?3)")?;
            if let Some(load) = stages.load_ms {
                stage.execute(params![record.id, "engineLoadMs", load])?;
            }
            stage.execute(params![record.id, "localTranscribeMs", stages.run_ms])?;
        }
        let attached = usage.map(|usage| super::usage::attach(&transaction, &record.id, usage));
        if matches!(attached, Some(Attachment::Broken)) {
            // The entry is written again only once nothing of the first try can be left.
            if transaction.is_autocommit() {
                drop(transaction);
            } else {
                transaction.rollback()?;
            }
            if !connection.is_autocommit() {
                return Err(StorageError::Database);
            }
            return self.append_locked(connection, record, original, stages, None);
        }
        let history_revision = increment_history_revision(&transaction)?;
        transaction.commit()?;
        self.history_revision
            .store(history_revision, Ordering::Release);
        Ok(Appended {
            mutation: HistoryMutation {
                cleanup_status: None,
                history_revision,
                transcript: Some(StoredTranscript {
                    revision: 1,
                    record,
                }),
                record_id: None,
                affected_count: 1,
            },
            measured: matches!(attached, Some(Attachment::Attached)),
        })
    }

    pub fn delete_transcript(&self, id: &str, expected: u64) -> StorageResult<HistoryMutation> {
        validate_record_id(id)?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        // Read only the revision, so a row History refuses to show can still be deleted.
        let revision = transaction
            .query_row(
                "SELECT record_revision FROM transcripts WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StorageError::NotFound("transcript"))?;
        ensure_record_revision(expected, revision)?;
        transaction.execute("DELETE FROM transcripts WHERE id=?1", [id])?;
        let history_revision = increment_history_revision(&transaction)?;
        transaction.commit()?;
        self.history_revision
            .store(history_revision, Ordering::Release);
        Ok(HistoryMutation {
            cleanup_status: Some(self.cleanup_deleted_pages(&connection)),
            history_revision,
            transcript: None,
            record_id: Some(id.to_string()),
            affected_count: 1,
        })
    }

    pub fn clear_history(&self, expected: u64) -> StorageResult<HistoryMutation> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        ensure_history_revision(&transaction, expected)?;
        let changed = transaction.execute("DELETE FROM transcripts", [])?;
        let revision = if changed > 0 {
            increment_history_revision(&transaction)?
        } else {
            expected
        };
        transaction.commit()?;
        self.history_revision.store(revision, Ordering::Release);
        Ok(HistoryMutation {
            cleanup_status: Some(self.cleanup_deleted_pages(&connection)),
            history_revision: revision,
            transcript: None,
            record_id: None,
            affected_count: changed as u64,
        })
    }

    pub fn update_transcript_delivery(
        &self,
        id: &str,
        expected: u64,
        insertion_mode: &str,
        error_code: Option<&str>,
    ) -> StorageResult<HistoryMutation> {
        validate_record_id(id)?;
        validate_delivery(insertion_mode, error_code)?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let existing = find(&transaction, id)?.ok_or(StorageError::NotFound("transcript"))?;
        ensure_record_revision(expected, existing.revision)?;
        let next_revision = existing.revision + 1;
        let error_code = if existing.record.error_code.as_deref() == Some("provider_failed") {
            Some("provider_failed")
        } else {
            error_code
        };
        transaction.execute(
            "UPDATE transcripts SET insertion_mode=?1,error_code=?2,record_revision=?3,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?4",
            params![insertion_mode, error_code, next_revision, id],
        )?;
        let history_revision = increment_history_revision(&transaction)?;
        let transcript = find(&transaction, id)?;
        transaction.commit()?;
        self.history_revision
            .store(history_revision, Ordering::Release);
        Ok(HistoryMutation {
            cleanup_status: None,
            history_revision,
            transcript,
            record_id: None,
            affected_count: 1,
        })
    }
}

struct Appended {
    mutation: HistoryMutation,
    /// Whether this call added the entry together with its usage.
    measured: bool,
}

fn validate_delivery(insertion_mode: &str, error_code: Option<&str>) -> StorageResult<()> {
    let valid = matches!((insertion_mode, error_code), ("pasted" | "copied", None))
        || matches!(
            (insertion_mode, error_code),
            ("failed", Some("clipboard_failed" | "insertion_failed"))
        );
    valid
        .then_some(())
        .ok_or(StorageError::Validation("transcript.delivery"))
}

pub(super) fn count_history(connection: &Connection) -> StorageResult<u64> {
    Ok(connection.query_row("SELECT COUNT(*) FROM transcripts", [], |row| row.get(0))?)
}

pub(super) fn history_revision(connection: &Connection) -> StorageResult<u64> {
    Ok(
        connection.query_row("SELECT revision FROM history_meta WHERE id=1", [], |row| {
            row.get(0)
        })?,
    )
}

pub(super) fn increment_history_revision(connection: &Connection) -> StorageResult<u64> {
    connection.execute("UPDATE history_meta SET revision=revision+1 WHERE id=1", [])?;
    history_revision(connection)
}

pub(super) fn find(connection: &Connection, id: &str) -> StorageResult<Option<StoredTranscript>> {
    Ok(connection
        .query_row(
            &format!("{} WHERE id=?1", select_columns()),
            [id],
            map_transcript,
        )
        .optional()?)
}

pub(super) fn insert(connection: &Connection, record: &TranscriptRecord) -> StorageResult<()> {
    let timings = serde_json::to_string(&record.timings).map_err(|_| StorageError::Database)?;
    connection.execute(
        "INSERT INTO transcripts(id,record_revision,created_at,text,duration_ms,provider_id,provider_model,language,prompt,timings_json,audio_mime_type,audio_byte_size,insertion_mode,source,error_code,updated_at)
         VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![record.id, record.created_at, record.text, record.duration_ms, record.provider_id, record.provider_model, record.language, record.prompt, timings, record.audio.mime_type, record.audio.byte_size, record.insertion_mode, record.source, record.error_code],
    )?;
    if let Some(hosted) = &record.fallback_from {
        connection.execute(
            "INSERT INTO transcript_fallbacks(transcript_id,hosted_provider_id) VALUES(?1,?2)",
            params![record.id, hosted],
        )?;
    }
    Ok(())
}

fn read_page(
    connection: &Connection,
    limit: u32,
    cursor: Option<&HistoryCursor>,
) -> StorageResult<Vec<StoredTranscript>> {
    let order = " ORDER BY julianday(created_at) DESC,id DESC LIMIT ?1";
    let sql = match cursor {
        Some(_) => format!(
            "{} WHERE julianday(created_at)<julianday(?2) OR \
             (julianday(created_at)=julianday(?2) AND id<?3){order}",
            select_columns()
        ),
        None => format!("{}{order}", select_columns()),
    };
    let mut statement = connection.prepare(&sql)?;
    let rows = match cursor {
        Some(cursor) => {
            statement.query_map(params![limit, cursor.created_at, cursor.id], map_transcript)?
        }
        None => statement.query_map(params![limit], map_transcript)?,
    };
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn read_originals(
    connection: &Connection,
    records: &[StoredTranscript],
) -> StorageResult<BTreeMap<String, String>> {
    let mut statement =
        connection.prepare("SELECT text FROM transcript_originals WHERE transcript_id=?1")?;
    let mut originals = BTreeMap::new();
    for StoredTranscript { record, .. } in records {
        if let Some(text) = statement
            .query_row([&record.id], |row| row.get(0))
            .optional()?
        {
            originals.insert(record.id.clone(), text);
        }
    }
    Ok(originals)
}

fn map_transcript(row: &Row<'_>) -> rusqlite::Result<StoredTranscript> {
    let timings_json: String = row.get(10)?;
    let timings: TranscriptTiming = serde_json::from_str(&timings_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let stored = StoredTranscript {
        revision: row.get(1)?,
        record: TranscriptRecord {
            id: row.get(0)?,
            created_at: row.get(2)?,
            text: row.get(3)?,
            duration_ms: row.get(4)?,
            provider_id: row.get(5)?,
            provider_model: row.get(6)?,
            fallback_from: row.get(16)?,
            language: row.get(7)?,
            prompt: row.get(8)?,
            timings,
            audio: TranscriptAudioMetadata {
                mime_type: row.get(11)?,
                byte_size: row.get(12)?,
            },
            insertion_mode: row.get(13)?,
            source: row.get(14)?,
            error_code: row.get(15)?,
        },
    };
    stored.record.validate_fallback_from().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(16, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(stored)
}

fn select_columns() -> &'static str {
    "SELECT id,record_revision,created_at,text,duration_ms,provider_id,provider_model,language,prompt,updated_at,timings_json,audio_mime_type,audio_byte_size,insertion_mode,source,error_code,hosted_provider_id FROM transcripts LEFT JOIN transcript_fallbacks ON transcript_id=id"
}

fn ensure_record_revision(expected: u64, actual: u64) -> StorageResult<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(StorageError::RevisionConflict {
            resource: "transcript",
            expected,
            actual,
        })
    }
}

fn ensure_history_revision(connection: &Connection, expected: u64) -> StorageResult<()> {
    let actual = history_revision(connection)?;
    if expected == actual {
        Ok(())
    } else {
        Err(StorageError::RevisionConflict {
            resource: "history",
            expected,
            actual,
        })
    }
}

pub(super) fn validate_sqlite_timestamp(connection: &Connection, value: &str) -> StorageResult<()> {
    let parsed: Option<f64> =
        connection.query_row("SELECT julianday(?1)", [value], |row| row.get(0))?;
    parsed
        .is_some()
        .then_some(())
        .ok_or(StorageError::Validation("transcript.createdAt"))
}

pub(super) fn validate_record_id(id: &str) -> StorageResult<()> {
    if !id.is_empty() && id.len() <= 128 {
        Ok(())
    } else {
        Err(StorageError::Validation("transcript.id"))
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::*;
    use crate::storage::{
        test_support::{initialized, transcript},
        PatchValue, SettingsPatch,
    };
    use std::time::{Duration, Instant};
    fn latest(storage: &EchoStorage) -> Option<RepeatCandidate> {
        storage
            .repeat_candidate(
                storage.repeat_revision().unwrap(),
                Instant::now() + Duration::from_secs(2),
            )
            .unwrap()
    }

    #[test]
    fn repeat_reads_retained_history_after_restart_and_never_replaces_a_bound_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let storage = initialized(&path);
        storage
            .update_settings(
                0,
                SettingsPatch {
                    history_retention_days: PatchValue::Value(None),
                    paste_after_transcription: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(latest(&storage).is_none());
        let original = "  Mañana 🎧\r\nExactly as saved.\t";
        let mut first = transcript("a", "2001-01-01T01:00:00+01:00");
        first.insertion_mode = "manual".into();
        storage.append_transcript(first).unwrap();
        let mut winner = transcript("b", "2001-01-01T00:00:00Z");
        winner.text = original.into();
        storage.append_transcript(winner).unwrap();
        storage
            .update_transcript_delivery("b", 1, "failed", Some("insertion_failed"))
            .unwrap();
        for i in 0..=MAX_HISTORY_PAGE {
            let mut bad = transcript(&format!("failed-{i}"), "2002-01-01T00:00:00Z");
            bad.text = "partial speech [Transcription gap]".into();
            bad.error_code = Some("provider_failed".into());
            bad.insertion_mode = "failed".into();
            storage.append_transcript(bad).unwrap();
        }
        for (id, text) in [("blank", " \n\t"), ("nul", "a\0b")] {
            let mut bad = transcript(id, "2003-01-01T00:00:00Z");
            bad.text = text.into();
            storage.append_transcript(bad).unwrap();
        }
        drop(storage);
        let storage = initialized(&path);
        let before = storage.list_history(1, None).unwrap();
        let winner = latest(&storage).unwrap();
        assert_eq!(
            (winner.id.as_str(), winner.text.as_str(), winner.revision),
            ("b", original, 2)
        );
        let after = storage.list_history(1, None).unwrap();
        assert_eq!(
            (before.revision, before.total_count),
            (after.revision, after.total_count)
        );
        let bound = storage.repeat_revision().unwrap();
        storage
            .update_transcript_delivery("b", 2, "failed", Some("clipboard_failed"))
            .unwrap();
        assert!(storage
            .repeat_candidate(bound, Instant::now() + Duration::from_secs(1))
            .is_err());
        assert_eq!(latest(&storage).unwrap().text, original);
        let bound = storage.repeat_revision().unwrap();
        storage.delete_transcript("b", 3).unwrap();
        assert!(storage
            .repeat_candidate(bound, Instant::now() + Duration::from_secs(1))
            .is_err());
        assert_eq!(latest(&storage).unwrap().id, "a");
        storage.delete_transcript("a", 1).unwrap();
        assert!(latest(&storage).is_none());
        let revision = storage.list_history(1, None).unwrap().revision;
        storage.clear_history(revision).unwrap();
        assert!(latest(&storage).is_none());
        storage
            .lock()
            .unwrap()
            .execute("DROP TABLE transcripts", [])
            .unwrap();
        assert!(storage
            .repeat_candidate(
                storage.repeat_revision().unwrap(),
                Instant::now() + Duration::from_secs(1)
            )
            .is_err());
    }

    #[test]
    fn repeat_applies_retention_without_purging_and_latches_policy_changes() {
        let dir = tempfile::tempdir().unwrap();
        let storage = initialized(&dir.path().join("fixture.db"));
        storage
            .append_transcript(transcript("old", "2001-01-01T00:00:00Z"))
            .unwrap();
        assert!(latest(&storage).is_none());
        assert!(storage.get_transcript("old").unwrap().is_some());
        let at = |now| {
            storage
                .repeat_candidate_at(
                    storage.repeat_revision().unwrap(),
                    Instant::now() + Duration::from_secs(1),
                    now,
                )
                .unwrap()
        };
        assert_eq!(at("2001-01-31T00:00:00.000Z").unwrap().id, "old");
        assert!(at("2001-01-31T00:00:00.001Z").is_none());
        let before = storage.repeat_revision();
        storage
            .update_settings(
                0,
                SettingsPatch {
                    history_retention_days: PatchValue::Value(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(before != storage.repeat_revision());
        assert_eq!(latest(&storage).unwrap().id, "old");
        storage
            .update_settings(
                1,
                SettingsPatch {
                    history_retention_days: PatchValue::Value(Some(1)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(latest(&storage).is_none());
        assert!(storage.get_transcript("old").unwrap().is_none());
        let before = storage.repeat_revision();
        for (revision, on) in [(2, false), (3, true)] {
            storage
                .update_settings(
                    revision,
                    SettingsPatch {
                        recopy_on_double_tap: Some(on),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(storage.repeat_revision().is_some(), on);
        }
        assert!(before != storage.repeat_revision());
    }
}
