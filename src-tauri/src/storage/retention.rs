use rusqlite::{named_params, Connection, OptionalExtension};

use super::models::{RetentionPreview, StorageError, StorageResult};
use super::EchoStorage;

/// The oldest instant that History keeps. `:now` is a timestamp or 'now', and `:age` comes from
/// `age`. With an age, a row whose own time is unreadable is neither `RETAINED` nor `EXPIRED`.
macro_rules! cutoff {
    () => {
        "julianday(:now,:age)"
    };
}

/// The rows that History keeps, which are all of them without an age.
pub(super) const RETAINED: &str =
    concat!("(:age IS NULL OR julianday(created_at)>=", cutoff!(), ")");
/// The rows that a purge deletes, which are none without an age.
const EXPIRED: &str = concat!("julianday(created_at)<", cutoff!());

/// How far back `days` reaches, in the words of SQLite.
pub(super) fn age(days: Option<u32>) -> Option<String> {
    days.map(|days| format!("-{days} days"))
}

/// Whether the entry is there and `days` still keep it at `now`.
pub(super) fn is_retained(
    connection: &Connection,
    id: &str,
    days: Option<u32>,
    now: &str,
) -> StorageResult<bool> {
    let retained = connection.query_row(
        &format!("SELECT {RETAINED} FROM transcripts WHERE id=:id"),
        named_params! {":id": id, ":now": now, ":age": age(days)},
        |row| row.get::<_, Option<bool>>(0),
    );
    Ok(retained.optional()?.flatten().unwrap_or(false))
}

impl EchoStorage {
    #[cfg(test)]
    pub(super) fn purge_history(
        &self,
        retention_days: Option<u32>,
        now: &str,
    ) -> StorageResult<u64> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        purge(&transaction, retention_days, now)?;
        let revision = super::history::history_revision(&transaction)?;
        transaction.commit()?;
        self.history_revision
            .store(revision, std::sync::atomic::Ordering::Release);
        self.cleanup_deleted_pages(&connection);
        Ok(revision)
    }

    pub fn preview_retention(
        &self,
        retention_days: Option<u32>,
    ) -> StorageResult<RetentionPreview> {
        validate_retention(retention_days)?;
        let connection = self.lock()?;
        let total_count = super::history::count_history(&connection)?;
        let now = super::database::current_timestamp(&connection)?;
        let delete_count = count_expired(&connection, retention_days, &now)?;
        Ok(RetentionPreview {
            history_revision: super::history::history_revision(&connection)?,
            retention_days,
            delete_count,
            retain_count: total_count.saturating_sub(delete_count),
        })
    }
}

pub(super) fn purge_with_current_time(
    connection: &Connection,
    days: Option<u32>,
) -> StorageResult<bool> {
    let now = super::database::current_timestamp(connection)?;
    purge(connection, days, &now)
}

pub(super) fn purge(connection: &Connection, days: Option<u32>, now: &str) -> StorageResult<bool> {
    validate_retention(days)?;
    if days.is_none() {
        return Ok(false);
    }
    validate_now(connection, now)?;
    let changed = connection.execute(
        &format!("DELETE FROM transcripts WHERE {EXPIRED}"),
        named_params! {":now": now, ":age": age(days)},
    )?;
    if changed > 0 {
        super::history::increment_history_revision(connection)?;
    }
    Ok(changed > 0)
}

fn count_expired(connection: &Connection, days: Option<u32>, now: &str) -> StorageResult<u64> {
    Ok(connection.query_row(
        &format!("SELECT COUNT(*) FROM transcripts WHERE {EXPIRED}"),
        named_params! {":now": now, ":age": age(days)},
        |row| row.get(0),
    )?)
}

pub(super) fn validate_retention(days: Option<u32>) -> StorageResult<()> {
    if days.is_some_and(|value| !(1..=3650).contains(&value)) {
        Err(StorageError::Validation("historyRetentionDays"))
    } else {
        Ok(())
    }
}

fn validate_now(connection: &Connection, now: &str) -> StorageResult<()> {
    let parsed: Option<f64> =
        connection.query_row("SELECT julianday(?1)", [now], |row| row.get(0))?;
    parsed
        .is_some()
        .then_some(())
        .ok_or(StorageError::Validation("history.now"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_support::{cleanup, initialized, test_database, transcript};
    use std::sync::atomic::Ordering;

    // Keep: whether an entry is still there for a purge, for its preview and for late usage turns at
    // the same millisecond. A time that SQLite cannot read is never purged and never used.
    #[test]
    fn every_use_of_retention_ends_at_the_same_instant() {
        const NOW: &str = "2026-11-08T00:00:00.000Z";
        let root = tempfile::tempdir().unwrap();
        let storage = initialized(&root.path().join("history.sqlite3"));
        for (id, created_at) in [
            ("at the cutoff", "2026-11-01T02:00:00.000+02:00"),
            ("too old", "2026-10-31T23:59:59.999Z"),
            ("unreadable", NOW),
        ] {
            storage
                .append_transcript(transcript(id, created_at))
                .unwrap();
        }
        let break_time = "UPDATE transcripts SET created_at='?' WHERE id='unreadable'";
        storage.lock().unwrap().execute(break_time, []).unwrap();
        let kept = |days| {
            let db = storage.lock().unwrap();
            let ids = ["at the cutoff", "too old", "unreadable", "gone"];
            ids.map(|id| is_retained(&db, id, days, NOW).unwrap())
        };
        let expired = |days| count_expired(&storage.lock().unwrap(), days, NOW).unwrap();
        assert_eq!(kept(None), [true, true, true, false]);
        assert_eq!(kept(Some(7)), [true, false, false, false]);
        assert_eq!((expired(None), expired(Some(7))), (0, 1));
        let revision = storage.purge_history(None, NOW).unwrap();
        assert_eq!(kept(None), [true, true, true, false]);
        assert_eq!(storage.purge_history(Some(7), NOW).unwrap(), revision + 1);
        assert_eq!(kept(None), [true, false, true, false]);
        assert_eq!((expired(Some(7)), expired(Some(6))), (0, 1));
    }

    // Keep: test-only retention purges must track and clear pending WAL cleanup
    // just like production purges, using a real reader that blocks truncation.
    #[test]
    fn retention_test_purge_tracks_pending_cleanup_and_retry() {
        let path = test_database("retention-cleanup");
        let storage = initialized(&path);
        storage
            .lock()
            .unwrap()
            .busy_timeout(std::time::Duration::from_millis(1))
            .unwrap();
        storage
            .append_transcript(transcript("expired", "2000-01-01T00:00:00Z"))
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM transcripts;")
            .unwrap();
        assert_eq!(
            storage
                .purge_history(Some(7), "2026-11-08T00:00:00Z")
                .unwrap(),
            2
        );
        assert!(storage.cleanup_pending.load(Ordering::Relaxed));
        reader.execute_batch("ROLLBACK").unwrap();
        drop(reader);
        assert_eq!(
            storage
                .purge_history(Some(7), "2026-11-08T00:00:00Z")
                .unwrap(),
            2
        );
        assert!(!storage.cleanup_pending.load(Ordering::Relaxed));
        drop(storage);
        cleanup(&path);
    }
}
