//! Reads the saved usage of the entries that History keeps, one by one or for a period. Each read
//! has a connection and a snapshot of its own and never waits for the writer. The writer can commit
//! meanwhile, and only its cleanup of old pages waits. A read answers once the whole snapshot was read
//! and let go.
mod decode;
mod totals;

use rusqlite::{Connection, OpenFlags, ToSql};
use serde::Deserialize;

use decode::Decoder;
pub(crate) use decode::{AttemptUsage, EntryUsage, UsageGroup, UsageQuantity};
pub(crate) use totals::{GroupTotals, KindTotals, KnownTotal, UsageTotals};

use crate::storage::{
    database, history, record_validation, retention, EchoStorage, HistoryCursor, StorageError,
    StorageResult, MAX_HISTORY_PAGE,
};

/// Which entries a read selects, and the values that its condition names.
type Scope<'a> = (&'a str, &'a [(&'a str, &'a dyn ToSql)]);

impl EchoStorage {
    /// The usage of the entry `id`, or `None` when History does not keep it, also when it only waits
    /// to be purged.
    pub(crate) fn usage_for_entry(&self, id: &str) -> StorageResult<Option<EntryUsage>> {
        self.read_entry(id, database::current_timestamp)
    }

    /// The usage of all entries from `start` on and before `end`, with one page of the entries that
    /// it comes from, in the order of History. `group` limits the page to the entries with an
    /// attempt in that group, and `after` to those after it. Neither changes the totals. Every call
    /// reads anew, so two pages can come from different states of History.
    pub(crate) fn usage_for_period(
        &self,
        start: &str,
        end: &str,
        group: Option<&UsageGroup>,
        after: Option<&HistoryCursor>,
    ) -> StorageResult<UsageTotals> {
        self.read_period(start, end, group, after, database::current_timestamp)
    }

    /// `clock` tells the time once, when the snapshot is already taken.
    fn read_entry(
        &self,
        id: &str,
        clock: impl FnOnce(&Connection) -> StorageResult<String>,
    ) -> StorageResult<Option<EntryUsage>> {
        history::validate_record_id(id)?;
        let mut found = None;
        let scope: Scope = ("id=:id", &[(":id", &id)]);
        scan(&mut self.reader()?, clock, scope, None, |entry, _| {
            found = Some(entry);
            Ok(())
        })?;
        Ok(found)
    }

    fn read_period(
        &self,
        start: &str,
        end: &str,
        group: Option<&UsageGroup>,
        after: Option<&HistoryCursor>,
        clock: impl FnOnce(&Connection) -> StorageResult<String>,
    ) -> StorageResult<UsageTotals> {
        let instants = || {
            [start, end]
                .into_iter()
                .chain(after.map(|c| &*c.created_at))
        };
        instants().try_for_each(record_validation::validate_rfc3339)?;
        after.map_or(Ok(()), |cursor| history::validate_record_id(&cursor.id))?;
        let mut reader = self.reader()?;
        instants().try_for_each(|at| history::validate_sqlite_timestamp(&reader, at))?;
        let reversed = "SELECT julianday(?1)>julianday(?2)";
        if reader.query_row(reversed, [start, end], |row| row.get(0))? {
            return Err(StorageError::Validation("usage.period"));
        }

        let mut totals = UsageTotals::default();
        let (mut last, mut more) = (String::new(), false);
        let scope: Scope = (
            "julianday(created_at)>=julianday(:start) AND julianday(created_at)<julianday(:end)",
            &[(":start", &start), (":end", &end)],
        );
        scan(&mut reader, clock, scope, after, |entry, listed| {
            totals.add(&entry)?;
            if listed && group.is_none_or(|group| entry.has(group)) {
                if totals.contributors.len() < MAX_HISTORY_PAGE as usize {
                    totals.contributors.push(entry.id);
                    last = entry.created_at;
                } else {
                    more = true;
                }
            }
            Ok(())
        })?;
        let id = totals.contributors.last().filter(|_| more).cloned();
        totals.next = id.map(|id| HistoryCursor {
            created_at: last,
            id,
        });
        Ok(totals)
    }

    fn reader(&self) -> StorageResult<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let reader = Connection::open_with_flags(&self.path, flags)?;
        reader.busy_timeout(std::time::Duration::ZERO)?;
        Ok(reader)
    }
}

/// Lets a test stop the clock, or do something else while the snapshot is held.
#[cfg(test)]
impl EchoStorage {
    pub(in crate::storage) fn usage_for_entry_at(
        &self,
        id: &str,
        clock: impl FnOnce(&Connection) -> StorageResult<String>,
    ) -> StorageResult<Option<EntryUsage>> {
        self.read_entry(id, clock)
    }

    pub(in crate::storage) fn usage_for_period_at(
        &self,
        start: &str,
        end: &str,
        group: Option<&UsageGroup>,
        after: Option<&HistoryCursor>,
        clock: impl FnOnce(&Connection) -> StorageResult<String>,
    ) -> StorageResult<UsageTotals> {
        self.read_period(start, end, group, after, clock)
    }
}

/// Gives `each` every entry in `scope` that History keeps, newest first, and whether it comes after
/// the cursor. What `each` collects counts only if this succeeds. By then the snapshot is gone.
fn scan(
    reader: &mut Connection,
    clock: impl FnOnce(&Connection) -> StorageResult<String>,
    (condition, values): Scope,
    after: Option<&HistoryCursor>,
    mut each: impl FnMut(EntryUsage, bool) -> StorageResult<()>,
) -> StorageResult<()> {
    let transaction = reader.transaction()?;
    let age = retention::age(retention_days(&transaction)?);
    let now = clock(&transaction)?;
    let (after, after_id) = after.map(|cursor| (&cursor.created_at, &cursor.id)).unzip();
    {
        let mut decoder = Decoder::new(&transaction)?;
        let mut entries = transaction.prepare(&format!(
            "SELECT {},
                    :after IS NULL OR julianday(created_at)<julianday(:after)
                      OR (julianday(created_at)=julianday(:after) AND id<:after_id) AS listed
             FROM transcripts
             LEFT JOIN transcript_fallbacks f ON f.transcript_id=id
             LEFT JOIN transcript_usage u ON u.transcript_id=id
             WHERE {} AND {condition}
             ORDER BY julianday(created_at) DESC,id DESC",
            decode::COLUMNS,
            retention::RETAINED
        ))?;
        let mut values = Vec::from(values);
        values.extend::<[(&str, &dyn ToSql); 4]>([
            (":now", &now),
            (":age", &age),
            (":after", &after),
            (":after_id", &after_id),
        ]);
        let mut rows = entries.query(&*values)?;
        while let Some(row) = rows.next()? {
            each(decoder.entry(row)?, row.get("listed")?)?;
        }
    }
    Ok(transaction.commit()?)
}

/// The one setting that a read needs. The others are skipped. Having this one twice is an error.
#[derive(Deserialize)]
struct Retention {
    #[serde(rename = "historyRetentionDays")]
    days: Option<serde_json::Value>,
}

/// How long History keeps an entry. Of the settings only this one has to be readable. As for a purge,
/// a row without it keeps everything. A value that cannot be right is refused.
fn retention_days(connection: &Connection) -> StorageResult<Option<u32>> {
    let days = connection.query_row("SELECT value_json FROM settings WHERE id=1", [], |row| {
        let settings = row.get_ref(0)?.as_str().ok();
        // Serde would also take the fields from an array.
        let settings = settings.filter(|json| json.trim_start().starts_with('{'));
        Ok(settings.and_then(|json| serde_json::from_str::<Retention>(json).ok()))
    })?;
    let days = days.ok_or(StorageError::Database)?.days.unwrap_or_default();
    let days = serde_json::from_value(days)
        .map_err(|_| StorageError::Validation("historyRetentionDays"))?;
    retention::validate_retention(days)?;
    Ok(days)
}
