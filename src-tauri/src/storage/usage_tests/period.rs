//! What the entries of a period add up to, and which entries that comes from.
use super::read::{at, keep_everything, matrix, unchecked, NOW};
use super::*;

pub(super) const YEAR: (&str, &str) = ("9998-01-01T00:00:00Z", "9999-01-01T00:00:00Z");

/// A group in words, its attempts, and per kind the attempts and the sum of each source. An
/// unavailable one has no sum.
pub(super) type Summed = BTreeMap<String, (u64, BTreeMap<(String, String), (u64, Option<u64>)>)>;

/// The words of a group in SQL. An option that does not apply is a dash.
const WORDS: &str = "stage||' '||provider||' '||model||' '||mode||' '||purpose||' '||outcome||' '
    ||charge_state||' '||ifnull(multilingual,'-')||ifnull(training_opt_out,'-')
    ||ifnull(remove_fillers,'-')";

fn words(group: &UsageGroup) -> String {
    let option = |on: Option<bool>| on.map_or("-", |on| if on { "1" } else { "0" });
    let options = [
        group.multilingual,
        group.training_opt_out,
        group.remove_fillers,
    ];
    let words = [
        group.stage,
        &group.provider,
        &group.model,
        group.mode,
        group.purpose,
        group.outcome,
        group.charge_state,
        &options.map(option).concat(),
    ];
    words.join(" ")
}

/// What SQLite adds up, apart from the code under test.
pub(super) fn summed(db: &Connection) -> Summed {
    let mut all = Summed::new();
    let sql = format!("SELECT {WORDS},count(*) FROM transcript_usage_attempts GROUP BY 1");
    for row in rows(db, &sql) {
        let [Value::Text(group), Value::Integer(count)] = &row[..] else {
            panic!("{row:?}");
        };
        all.insert(group.clone(), (*count as u64, BTreeMap::new()));
    }
    let sql = format!(
        "SELECT {WORDS},kind,source,count(*),sum(value) FROM transcript_usage_attempts
         JOIN transcript_usage_units USING(transcript_id,attempt_id)
         WHERE kind NOT IN ('minimum_ms','stream_minimum_ms','increment_ms') GROUP BY 1,2,3"
    );
    for row in rows(db, &sql) {
        let [Value::Text(group), Value::Text(kind), Value::Text(source), Value::Integer(count), sum] =
            &row[..]
        else {
            panic!("{row:?}");
        };
        let sum = match sum {
            Value::Integer(sum) => Some(*sum as u64),
            _ => None,
        };
        let kinds = &mut all.get_mut(group).unwrap().1;
        kinds.insert((kind.clone(), source.clone()), (*count as u64, sum));
    }
    all
}

/// The same from what was read. Checks that no attempt is missing from any kind.
pub(super) fn told(totals: &UsageTotals) -> Summed {
    let groups = totals.groups.iter().map(|(group, of)| {
        let mut kinds = BTreeMap::new();
        assert_eq!(of.kinds.len(), 14);
        for (kind, amounts) in &of.kinds {
            let known: u64 = amounts.known.values().map(|known| known.attempts).sum();
            assert_eq!(known + amounts.unavailable + amounts.absent, of.dispatches);
            for (source, known) in &amounts.known {
                let key = ((*kind).to_owned(), (*source).to_owned());
                kinds.insert(key, (known.attempts, Some(known.sum)));
            }
            if amounts.unavailable > 0 {
                let key = ((*kind).to_owned(), "unavailable".to_owned());
                kinds.insert(key, (amounts.unavailable, None));
            }
        }
        (words(group), (of.dispatches, kinds))
    });
    groups.collect()
}

fn ids(db: &Connection, condition: &str) -> Vec<String> {
    let order = "ORDER BY julianday(created_at) DESC,id DESC";
    let sql = format!("SELECT id FROM transcripts WHERE {condition} {order}");
    let ids = rows(db, &sql).into_iter().map(|row| match &row[0] {
        Value::Text(id) => id.clone(),
        other => panic!("{other:?}"),
    });
    ids.collect()
}

/// The same without the page of entries.
fn sums(mut totals: UsageTotals) -> UsageTotals {
    (totals.contributors, totals.next) = (vec![], None);
    totals
}

// Keep: a period counts every recording once and every request once, in the group it belongs to,
// and says which entries each group comes from. Free and hosted, known and unknown never mix, and
// what sent nothing adds nothing.
#[test]
fn a_period_adds_up_to_the_entries_it_names() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    for new in matrix() {
        append_measured(&storage, new).unwrap();
    }
    // Two entries can hold the same IDs of attempts, which are still different attempts.
    for id in ["one", "two"] {
        storage
            .append_transcript(transcript(id, "9998-02-01T00:00:00Z"))
            .unwrap();
        insert_usage(&db, id);
    }
    // A hosted model that gets every draft whole, with and without a final request after them.
    for (id, last) in [("drafts", "preview"), ("drafts and a final", "final")] {
        storage
            .append_transcript(transcript(id, "9998-02-01T00:00:00Z"))
            .unwrap();
        db.execute_batch(
            &"INSERT INTO transcript_usage VALUES('$id','complete','complete','attempted');
              INSERT INTO transcript_usage_attempts VALUES
                ('$id','00000000-0000-4000-8000-000000000001','correction','openai','later','live','preview','succeeded','possible',NULL,NULL,NULL),
                ('$id','00000000-0000-4000-8000-000000000002','correction','openai','later','live','preview','succeeded','possible',NULL,NULL,NULL),
                ('$id','00000000-0000-4000-8000-000000000003','correction','openai','later','live','$last','succeeded','possible',NULL,NULL,NULL);
              INSERT INTO transcript_usage_units VALUES
                ('$id','00000000-0000-4000-8000-000000000001','input_tokens',10,'reported'),
                ('$id','00000000-0000-4000-8000-000000000002','input_tokens',NULL,'unavailable'),
                ('$id','00000000-0000-4000-8000-000000000002','cached_input_tokens',10,'reported'),
                ('$id','00000000-0000-4000-8000-000000000003','input_tokens',30,'inferred');"
                .replace("$id", id)
                .replace("$last", last),
        )
        .unwrap();
    }
    for (id, state) in [("off", "disabled"), ("skipped", "skipped"), ("none", "")] {
        storage
            .append_transcript(transcript(id, "9998-01-01T00:00:00Z"))
            .unwrap();
        if !state.is_empty() {
            let sql = "INSERT INTO transcript_usage VALUES(?1,'complete','complete',?2)";
            db.execute(sql, [id, state]).unwrap();
        }
    }
    storage
        .update_transcript_delivery("one", 1, "failed", Some("insertion_failed"))
        .unwrap();
    let period = |group: Option<&UsageGroup>| {
        storage
            .usage_for_period(YEAR.0, YEAR.1, group, None)
            .unwrap()
    };
    let totals = period(None);
    let all = ids(&db, "1");
    assert!(all.len() < MAX_HISTORY_PAGE as usize);
    assert_eq!((&totals.contributors, &totals.next), (&all, &None));
    assert_eq!(
        (totals.entries, totals.recorded_ms),
        (all.len() as u64, all.len() as u64 * 1_000)
    );
    assert_eq!(told(&totals), summed(&db));

    let count = |sql: &str| match rows(&db, &format!("SELECT count(*) FROM {sql}"))[0][0] {
        Value::Integer(count) => count as u64,
        _ => 0,
    };
    let coverage = |totals: &BTreeMap<UsageCoverage, u64>| {
        let named = totals.iter().map(|(known, count)| {
            let word = match known {
                UsageCoverage::Complete => "complete",
                UsageCoverage::Incomplete => "incomplete",
                UsageCoverage::Unmeasured => "unmeasured",
            };
            (word, *count)
        });
        named.collect::<BTreeMap<_, _>>()
    };
    for (column, totals) in [
        ("speech_coverage", coverage(&totals.speech)),
        ("correction_coverage", coverage(&totals.correction)),
        ("correction_state", totals.correction_states.clone()),
    ] {
        let missing = if column == "correction_state" {
            "unknown"
        } else {
            "unmeasured"
        };
        assert_eq!(totals.values().sum::<u64>(), all.len() as u64);
        for (word, entries) in totals {
            let sql = format!(
                "transcripts LEFT JOIN transcript_usage ON transcript_id=id
                 WHERE ifnull({column},'{missing}')='{word}'"
            );
            assert_eq!(count(&sql), entries, "{column} {word}");
        }
    }
    // Every group leads to its entries and changes nothing else.
    let mut dispatches = 0;
    for (group, of) in &totals.groups {
        let read = period(Some(group));
        let words = words(group);
        let own = format!(
            "id IN (SELECT transcript_id FROM transcript_usage_attempts WHERE {WORDS}='{words}')"
        );
        assert_eq!(read.contributors, ids(&db, &own), "{words}");
        assert_eq!(read.next, None);
        assert_eq!(sums(read), sums(totals.clone()));
        dispatches += of.dispatches;
    }
    assert_eq!(count("transcript_usage_attempts"), dispatches);

    // By hand: five drafts, of which two have a known input, and one final request.
    let drafts = |purpose| {
        let mut found = totals.groups.iter();
        found
            .find(|(group, _)| group.model == "later" && group.purpose == purpose)
            .unwrap()
    };
    let known = |attempts, sum| KnownTotal { attempts, sum };
    let (group, of) = drafts("preview");
    assert_eq!(of.dispatches, 5);
    let input = KindTotals {
        known: [("reported", known(2, 20)), ("inferred", known(1, 30))].into(),
        unavailable: 2,
        absent: 0,
    };
    assert_eq!(of.kinds["input_tokens"], input);
    let cached = KindTotals {
        known: [("reported", known(2, 20))].into(),
        unavailable: 0,
        absent: 3,
    };
    assert_eq!(of.kinds["cached_input_tokens"], cached);
    let never = KindTotals {
        absent: 5,
        ..KindTotals::default()
    };
    assert_eq!(of.kinds["output_tokens"], never);
    assert_eq!(
        period(Some(group)).contributors,
        ["drafts and a final", "drafts"]
    );
    let (group, of) = drafts("final");
    assert_eq!(of.dispatches, 1);
    assert_eq!(period(Some(group)).contributors, ["drafts and a final"]);
    let mut nobody = group.clone();
    nobody.outcome = "failed";
    let read = period(Some(&nobody));
    assert_eq!(
        (read.contributors, read.entries),
        (vec![], all.len() as u64)
    );
}

// Keep: a period starts with its first instant and ends before its last one, whatever offset they are
// written with. Entries of the same instant follow the order of History. A bound or a cursor that
// nobody can place is an error.
#[test]
fn a_period_has_exact_edges_in_the_order_of_history() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    keep_everything(&storage);
    for (id, created_at) in [
        ("before", "2026-10-31T23:59:59.999Z"),
        ("a", "2026-11-01T00:00:00Z"),
        ("c", "2026-11-01T02:00:00.000+02:00"),
        ("b", "2026-10-31T19:00:00-05:00"),
        ("last", "2026-11-01T23:59:59.999Z"),
        ("end", "2026-11-02T00:00:00Z"),
    ] {
        storage
            .append_transcript(transcript(id, created_at))
            .unwrap();
    }
    let read = |start: &str, end: &str, after: Option<(&str, &str)>| {
        let after = after.map(|(created_at, id)| HistoryCursor {
            created_at: created_at.into(),
            id: id.into(),
        });
        storage.usage_for_period_at(start, end, None, after.as_ref(), at(NOW))
    };
    let (start, end) = ("2026-11-01T01:00:00+01:00", "2026-11-02T00:00:00.000Z");
    let whole = read(start, end, None).unwrap();
    assert_eq!(whole.contributors, ["last", "c", "b", "a"]);
    assert_eq!((whole.entries, whole.recorded_ms), (4, 4_000));
    let history = storage.list_history(10, None).unwrap().records;
    let history: Vec<_> = history.into_iter().map(|stored| stored.record.id).collect();
    assert_eq!(history, ["end", "last", "c", "b", "a", "before"]);
    // A cursor is an instant and an ID, whichever offset it has and whether its entry exists.
    for (after, rest) in [
        (("2026-11-01T00:00:00Z", "c"), &["b", "a"][..]),
        (("2026-11-01T05:30:00+05:30", "bb"), &["b", "a"]),
        (("2026-11-01T00:00:00Z", "a"), &[]),
        (("2027-01-01T00:00:00Z", "a"), &["last", "c", "b", "a"]),
    ] {
        let page = read(start, end, Some(after)).unwrap();
        assert_eq!(page.contributors, rest, "{after:?}");
        assert_eq!(sums(page), sums(whole.clone()));
    }
    for (start, end) in [
        (start, "2026-11-01T00:00:00Z"),
        ("2026-11-03T00:00:00Z", "2026-11-04T00:00:00Z"),
        ("2026-11-01T00:00:00.001Z", "2026-11-01T23:59:59.999Z"),
    ] {
        assert_eq!(read(start, end, None), Ok(UsageTotals::default()));
    }

    let time = || Some(StorageError::Validation("transcript.createdAt"));
    let id = || Some(StorageError::Validation("transcript.id"));
    // SQLite has no offset beyond 14 hours, and nothing after the year 9999.
    for bad in [
        "",
        "now",
        "2026-11-01",
        "2026-11-01 00:00:00Z",
        "2026-02-29T00:00:00Z",
        "2026-11-01T00:00:00",
        "2026-11-01T00:00:00+15:00",
        "9999-12-31T23:59:59-01:00",
    ] {
        assert_eq!(read(bad, end, None).err(), time(), "{bad}");
        assert_eq!(read(start, bad, None).err(), time(), "{bad}");
        assert_eq!(read(start, end, Some((bad, "a"))).err(), time(), "{bad}");
    }
    let reversed = read(
        "2026-11-01T00:00:00.001Z",
        "2026-11-01T01:00:00+01:00",
        None,
    );
    let period = StorageError::Validation("usage.period");
    assert_eq!(reversed.err(), Some(period));
    let long = "x".repeat(129);
    for bad in ["", &long] {
        assert_eq!(read(start, end, Some((end, bad))).err(), id());
        assert_eq!(storage.usage_for_entry(bad).err(), id());
    }
    assert_eq!(storage.usage_for_entry("missing"), Ok(None));
    assert_eq!(storage.usage_for_entry(&long[1..]), Ok(None));
}

// Keep: a period with more entries than fit on a page names each of them once over its pages, alone
// or for one group, and every page has the totals of the whole period.
#[test]
fn every_page_has_the_whole_period_and_its_own_entries() {
    const PAGE: usize = MAX_HISTORY_PAGE as usize;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let mut expected = vec![];
    for n in 0..2 * PAGE + 1 {
        // Seven entries share each instant.
        let created_at = format!("9998-01-01T00:{:02}:00Z", n / 7);
        let id = format!("{n:03}");
        storage
            .append_transcript(transcript(&id, &created_at))
            .unwrap();
        // All but the first have two attempts in one group.
        if n > 0 {
            insert_usage(&db, &id);
            db.execute_batch(&format!(
                "UPDATE transcript_usage_attempts SET outcome='failed',charge_state='possible'
                 WHERE transcript_id='{id}' AND stage='speech' AND provider<>'local'"
            ))
            .unwrap();
        }
        expected.insert(0, id);
    }
    let pages = |group: Option<&UsageGroup>| {
        let (mut pages, mut after) = (vec![], None);
        loop {
            let read = storage.usage_for_period(YEAR.0, YEAR.1, group, after.as_ref());
            let read = read.unwrap();
            after = read.next.clone();
            pages.push(read);
            if after.is_none() {
                return pages;
            }
        }
    };
    let whole = pages(None);
    let sizes = |pages: &[UsageTotals]| -> Vec<_> {
        pages.iter().map(|page| page.contributors.len()).collect()
    };
    assert_eq!(sizes(&whole), [PAGE, PAGE, 1]);
    let (group, of) = (whole[0].groups.iter())
        .find(|(group, _)| group.outcome == "failed")
        .unwrap();
    assert_eq!(of.dispatches, 4 * PAGE as u64);
    let own = pages(Some(group));
    // The second page is full, and nothing comes after it.
    assert_eq!(sizes(&own), [PAGE, PAGE]);
    let named = |pages: &[UsageTotals]| -> Vec<_> {
        pages
            .iter()
            .flat_map(|page| page.contributors.clone())
            .collect()
    };
    assert_eq!(named(&whole), expected);
    assert_eq!(named(&own), expected[..2 * PAGE]);
    let total = sums(whole[0].clone());
    assert_eq!(total.entries, 2 * PAGE as u64 + 1);
    for page in whole.into_iter().chain(own) {
        assert_eq!(sums(page), total);
    }
}

// Keep: a read sees History as it was when it started, whoever writes meanwhile, and holds up none
// of them. The next read sees all of it, also what changed no revision.
#[test]
fn a_read_sees_one_moment_and_the_next_one_the_present() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = Connection::open(&path).unwrap();
    let usage = RecordingUsage::default();
    let request = ask_openai(&usage);
    let late = save(&storage, &openai("late"), &usage).unwrap();
    for id in ["gone", "replaced"] {
        append_measured(&storage, measured(id, LOCAL_MODEL, None)).unwrap();
    }
    let read = |clock: &dyn Fn()| {
        storage.usage_for_period_at(YEAR.0, YEAR.1, None, None, |reader| {
            clock();
            database::current_timestamp(reader)
        })
    };
    let before = read(&|| {}).unwrap();
    let entry = storage.usage_for_entry("late").unwrap();

    let revision = || storage.list_history(1, None).unwrap().revision;
    let saved = revision();
    request.settle("succeeded", TOKENS);
    let late = std::cell::Cell::new(Some(late));
    let settle = || on_runtime(false, late.take().unwrap().run());
    assert_eq!(read(&settle), Ok(before.clone()));
    assert_eq!((pending(&db, "late"), revision()), (0, saved));
    let settled = read(&|| {}).unwrap();
    assert_ne!(settled, before);
    assert_eq!(settled.contributors, before.contributors);
    let sent = |totals: &UsageTotals| -> u64 {
        totals.groups.values().map(|group| group.dispatches).sum()
    };
    assert_eq!(sent(&settled), sent(&before));
    let tokens = |totals: &UsageTotals| -> u64 {
        let kinds = totals.groups.values().map(|group| &group.kinds);
        let known = kinds.filter_map(|kinds| kinds["input_tokens"].known.get("reported"));
        known.map(|known| known.sum).sum()
    };
    assert_eq!((tokens(&before), tokens(&settled)), (0, 14));
    assert_ne!(storage.usage_for_entry("late").unwrap(), entry);
    assert_eq!(read(&|| {}), Ok(settled.clone()));

    // Removing old pages has to wait for the reader, so it is left for later, as with any reader.
    let writer = storage.lock().unwrap();
    writer
        .busy_timeout(std::time::Duration::from_millis(1))
        .unwrap();
    drop(writer);
    let change = || {
        storage.delete_transcript("gone", 1).unwrap();
        let deleted = storage.delete_transcript("replaced", 1).unwrap();
        assert_eq!(deleted.cleanup_status, Some(CleanupStatus::Pending));
        for id in ["new", "replaced"] {
            storage
                .append_transcript(transcript(id, "9998-01-01T00:00:00Z"))
                .unwrap();
        }
        assert_eq!(storage.usage_for_entry("gone"), Ok(None));
    };
    assert_eq!(read(&change), Ok(settled));
    let after = read(&|| {}).unwrap();
    assert_eq!(after.contributors, ["replaced", "new", "late"]);
    assert_eq!((after.entries, sent(&after)), (3, 1));
    assert_eq!(after.speech[&UsageCoverage::Unmeasured], 2);
    let cleared = storage.clear_history(revision()).unwrap();
    assert_eq!(cleared.cleanup_status, Some(CleanupStatus::Complete));
    assert_eq!(read(&|| {}), Ok(UsageTotals::default()));
}

// Keep: a sum that does not fit is an error for the whole period, and so is one damaged entry after
// good ones. A period without them is not affected.
#[test]
fn a_period_that_cannot_be_added_up_has_no_totals() {
    const MOST: i64 = i64::MAX;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = unchecked(&path);
    for day in 1..=3 {
        let id = day.to_string();
        let created_at = format!("9998-01-0{day}T00:00:00Z");
        storage
            .append_transcript(transcript(&id, &created_at))
            .unwrap();
        insert_usage(&db, &id);
    }
    let from = |day: u32| {
        let start = format!("9998-01-0{day}T00:00:00Z");
        storage.usage_for_period(&start, YEAR.1, None, None)
    };
    let sum = || Err(StorageError::Validation("usage.sum"));
    let set = |sql: &str| assert!(db.execute(sql, []).unwrap() > 0);

    set(&format!("UPDATE transcripts SET duration_ms={MOST}"));
    assert_eq!(from(2).unwrap().recorded_ms, u64::MAX - 1);
    assert_eq!(from(1), sum());
    set("UPDATE transcripts SET duration_ms=1");
    assert_eq!(from(1).unwrap().recorded_ms, 3);

    let input = "WHERE kind='input_tokens'";
    set(&format!(
        "UPDATE transcript_usage_units SET value={MOST} {input}"
    ));
    let two = from(2).unwrap();
    let group = two.groups.values();
    let sums: Vec<_> = group
        .filter_map(|group| group.kinds["input_tokens"].known.get("reported"))
        .collect();
    let known = KnownTotal {
        attempts: 2,
        sum: u64::MAX - 1,
    };
    assert_eq!(sums, [&known]);
    assert_eq!(from(1), sum());
    set("UPDATE transcript_usage_units SET source='measured' WHERE transcript_id='1' AND kind='input_tokens'");
    assert!(from(1).is_ok(), "each source has its own sum");

    // The oldest entry is read last.
    set("UPDATE transcript_usage_units SET value=-1 WHERE transcript_id='1' AND kind='input_tokens'");
    assert_eq!(from(1), Err(StorageError::Validation("usage.units")));
    assert_eq!(from(2), Ok(two));
}
