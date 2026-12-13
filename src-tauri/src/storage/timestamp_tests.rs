use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

use rusqlite::{ffi, params, Connection};

use super::test_support::{cleanup, initialized, test_database, transcript};
use super::*;

fn placeholder_transcript(id: &str, created_at: &str) -> TranscriptRecord {
    let mut record = transcript(id, created_at);
    record.text = format!("placeholder-{id}");
    record.prompt = None;
    record
}

/// Captures the unexpanded SQL statements executed on `connection` while `run` runs.
fn trace_history_page_sql<T>(storage: &EchoStorage, run: impl FnOnce() -> T) -> (T, Vec<String>) {
    unsafe extern "C" fn collect_sql(
        reason: c_uint,
        context: *mut c_void,
        _stmt: *mut c_void,
        sql: *mut c_void,
    ) -> c_int {
        if reason == ffi::SQLITE_TRACE_STMT && !sql.is_null() {
            // SAFETY: SQLite passes a NUL-terminated SQL string for SQLITE_TRACE_STMT.
            let text = unsafe { CStr::from_ptr(sql.cast::<c_char>()) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `context` points to the heap-allocated Vec kept alive until tracing stops,
            // and the storage mutex serializes connection access on this thread.
            let captured = unsafe { &mut *context.cast::<Vec<String>>() };
            captured.push(text);
        }
        0
    }

    struct TraceCapture {
        handle: *mut ffi::sqlite3,
        statements: *mut Vec<String>,
    }

    impl TraceCapture {
        fn finish(mut self) -> Vec<String> {
            // SAFETY: the SQLite connection handle stays open for the lifetime of `storage`.
            unsafe {
                ffi::sqlite3_trace_v2(self.handle, 0, None, std::ptr::null_mut());
            }
            let ptr = std::mem::replace(&mut self.statements, std::ptr::null_mut());
            // SAFETY: tracing is disabled above, so no callback can access `ptr` again.
            unsafe { *Box::from_raw(ptr) }
        }
    }

    impl Drop for TraceCapture {
        fn drop(&mut self) {
            if !self.statements.is_null() {
                // SAFETY: disable tracing before freeing the Vec on unwind.
                unsafe {
                    ffi::sqlite3_trace_v2(self.handle, 0, None, std::ptr::null_mut());
                    drop(Box::from_raw(self.statements));
                }
            }
        }
    }

    let statements = Box::into_raw(Box::new(Vec::<String>::new()));
    let handle = {
        let connection = storage.lock().unwrap();
        // SAFETY: `storage` owns the live SQLite connection for the duration of this helper.
        let handle = unsafe { connection.handle() };
        // SAFETY: `statements` stays valid until `TraceCapture::finish` or `Drop` disables tracing.
        let status = unsafe {
            ffi::sqlite3_trace_v2(
                handle,
                ffi::SQLITE_TRACE_STMT,
                Some(collect_sql),
                statements.cast(),
            )
        };
        assert_eq!(status, ffi::SQLITE_OK);
        handle
    };
    let capture = TraceCapture { handle, statements };
    let result = run();
    let statements = capture.finish();

    let page_queries = statements
        .into_iter()
        .filter(|sql| {
            sql.starts_with("SELECT ")
                && sql.contains(" FROM transcripts")
                && sql.contains("ORDER BY")
        })
        .collect();
    (result, page_queries)
}

fn explain_query_plan(
    connection: &Connection,
    sql: &str,
    cursor: Option<&HistoryCursor>,
    limit: u32,
) -> Vec<String> {
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut statement = connection.prepare(&explain_sql).unwrap();
    let detail = |row: &rusqlite::Row<'_>| row.get::<_, String>(3);
    let rows = match cursor {
        Some(cursor) => statement
            .query_map(params![limit, cursor.created_at, cursor.id], detail)
            .unwrap(),
        None => statement.query_map(params![limit], detail).unwrap(),
    };
    rows.collect::<Result<Vec<_>, _>>().unwrap()
}

fn seed_offset_and_tied_history(storage: &EchoStorage) {
    for (id, created_at) in [
        ("oldest", "9998-09-09T10:00:00+05:00"),
        ("tie-a", "9998-09-09T08:00:00+02:00"),
        ("tie-b", "9998-09-09T06:00:00Z"),
        ("newest", "9998-09-09T03:00:00-04:00"),
    ] {
        storage
            .append_transcript(placeholder_transcript(id, created_at))
            .unwrap();
    }
}

#[test]
fn history_orders_offset_timestamps_by_their_instant() {
    let path = test_database("ordering");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("earlier", "9998-09-09T10:00:00+05:00"))
        .unwrap();
    storage
        .append_transcript(transcript("later", "9998-09-09T06:00:00Z"))
        .unwrap();

    let page = storage.list_history(10, None).unwrap();
    let ids: Vec<_> = page
        .records
        .iter()
        .map(|stored| stored.record.id.as_str())
        .collect();
    assert_eq!(ids, ["later", "earlier"]);
    cleanup(&path);
}

// Keep: the first History page query must read transcripts_created_instant without a temp sort.
#[test]
fn history_first_page_uses_created_instant_index_without_temp_sort() {
    let path = test_database("plan-first-page");
    let storage = initialized(&path);
    seed_offset_and_tied_history(&storage);

    let (page, queries) =
        trace_history_page_sql(&storage, || storage.list_history(2, None).unwrap());
    let ids: Vec<_> = page
        .records
        .iter()
        .map(|stored| stored.record.id.as_str())
        .collect();
    assert_eq!(ids, ["newest", "tie-b"]);
    assert_eq!(
        page.next_cursor,
        Some(HistoryCursor {
            created_at: "9998-09-09T06:00:00Z".into(),
            id: "tie-b".into(),
        })
    );
    assert_eq!(
        queries.len(),
        1,
        "expected one History page query: {queries:?}"
    );
    assert!(!queries[0].contains(" WHERE "));

    let plan = {
        let connection = storage.lock().unwrap();
        explain_query_plan(&connection, &queries[0], None, 3)
    };
    let joined = plan.join("\n");
    assert!(
        joined.contains("transcripts_created_instant"),
        "first-page plan did not use transcripts_created_instant:\n{joined}"
    );
    assert!(
        !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
        "first-page plan used a temp B-tree for ORDER BY:\n{joined}"
    );

    drop(storage);
    cleanup(&path);
}

// Keep: the cursor History page query must read transcripts_created_instant without a temp sort.
#[test]
fn history_cursor_page_uses_created_instant_index_without_temp_sort() {
    let path = test_database("plan-cursor-page");
    let storage = initialized(&path);
    seed_offset_and_tied_history(&storage);

    let first_page = storage.list_history(2, None).unwrap();
    let cursor = first_page.next_cursor.expect("first page cursor");
    let (second_page, queries) = trace_history_page_sql(&storage, || {
        storage.list_history(2, Some(cursor.clone())).unwrap()
    });
    let ids: Vec<_> = second_page
        .records
        .iter()
        .map(|stored| stored.record.id.as_str())
        .collect();
    assert_eq!(ids, ["tie-a", "oldest"]);
    assert_eq!(second_page.next_cursor, None);
    assert_eq!(
        queries.len(),
        1,
        "expected one History cursor query: {queries:?}"
    );
    assert!(queries[0].contains(" WHERE "));

    let plan = {
        let connection = storage.lock().unwrap();
        explain_query_plan(&connection, &queries[0], Some(&cursor), 3)
    };
    let joined = plan.join("\n");
    assert!(
        joined.contains("transcripts_created_instant"),
        "cursor-page plan did not use transcripts_created_instant:\n{joined}"
    );
    assert!(
        !joined.contains("USE TEMP B-TREE FOR ORDER BY"),
        "cursor-page plan used a temp B-tree for ORDER BY:\n{joined}"
    );

    drop(storage);
    cleanup(&path);
}

#[test]
fn append_rejects_unicode_and_leap_second_timestamps() {
    for (index, created_at) in ["2026-09-09T10:00:00Zé", "2026-09-09T10:00:60Z"]
        .into_iter()
        .enumerate()
    {
        let path = test_database(&format!("invalid-time-{index}"));
        let storage = initialized(&path);
        assert_eq!(
            storage
                .append_transcript(transcript("invalid", created_at))
                .unwrap_err(),
            StorageError::Validation("transcript.createdAt")
        );
        assert_eq!(storage.read_settings().unwrap().revision, 0);
        let page = storage.list_history(10, None).unwrap();
        assert_eq!(page.revision, 0);
        assert!(page.records.is_empty());
        cleanup(&path);
    }
}
