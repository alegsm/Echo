use super::test_support::{cleanup, initialized, test_database, transcript};
use super::{EchoStorage, StorageError};
use serde_json::{json, Value};

fn rule(heard_as: &str, write: &str, enabled: bool) -> Value {
    json!({"heardAs":heard_as, "write":write, "enabled":enabled})
}

fn snapshot(storage: &EchoStorage) -> Value {
    serde_json::to_value(storage.read_replacement_rules().unwrap()).unwrap()
}

#[test]
fn replacement_rules_upgrade_and_reopen_in_order_without_changing_settings_or_history() {
    let path = test_database("replacement-reopen");
    let storage = initialized(&path);
    storage
        .append_transcript(transcript("retained", "9998-01-01T00:00:00Z"))
        .unwrap();
    let settings = storage.read_settings().unwrap();
    let history = storage.list_history(10, None).unwrap();
    // Simulate an existing version 1 database with no rules table.
    storage
        .lock()
        .unwrap()
        .execute_batch("DROP TABLE replacement_rules")
        .unwrap();
    drop(storage);
    let storage = initialized(&path);
    assert_eq!(snapshot(&storage), json!({"revision":0,"rules":[]}));
    let mut rules: Vec<_> = (0..200)
        .rev()
        .map(|i| rule(&format!("Item {i}"), "  <Echo>\n$1 ", true))
        .collect();
    let first = storage.save_replacement_rules(0, &json!(rules)).unwrap();
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        json!({"revision":1,"rules":rules})
    );
    drop(storage);
    let storage = initialized(&path);
    assert_eq!(snapshot(&storage), json!({"revision":1,"rules":rules}));
    rules[0] = rule("\u{2003}Écho  One ", " Exact\t", false);
    rules.remove(1);
    storage.save_replacement_rules(1, &json!(rules)).unwrap();
    rules[0]["heardAs"] = json!("Écho  One");
    drop(storage);
    let storage = initialized(&path);
    assert_eq!(snapshot(&storage), json!({"revision":2,"rules":rules}));
    storage.save_replacement_rules(2, &json!([])).unwrap();
    drop(storage);
    let storage = initialized(&path);
    assert_eq!(snapshot(&storage), json!({"revision":3,"rules":[]}));
    assert_eq!(storage.read_settings().unwrap(), settings);
    assert_eq!(storage.list_history(10, None).unwrap(), history);
    drop(storage);
    cleanup(&path);
}

#[test]
fn replacement_rule_limits_and_conflicts_preserve_the_committed_snapshot() {
    let path = test_database("replacement-limits");
    let storage = initialized(&path);
    let mut rules: Vec<_> = (0..252)
        .map(|i| rule(&i.to_string(), "text", true))
        .collect();
    let full = "é".repeat(64);
    rules.extend([
        rule(&full, &full, true),
        rule("Écho", "A", false),
        rule("E\u{301}cho", "B", true),
        rule("É  cho", "C", true),
    ]);
    storage.save_replacement_rules(0, &json!(rules)).unwrap();
    let original = snapshot(&storage);
    assert_eq!(original["rules"], json!(rules));
    let frozen = storage.replacement_matcher();
    let other = initialized(&path);
    assert!(matches!(
        other.save_replacement_rules(0, &json!([])),
        Err(StorageError::RevisionConflict { .. })
    ));
    rules.push(rule("extra", "text", false));
    for (input, code) in [
        (json!(rules), "too_many_rules"),
        (
            json!([rule(&format!(" {full}"), "x", true)]),
            "heard_as_too_long",
        ),
        (
            json!([rule("x", &format!("{full}!"), true)]),
            "write_too_long",
        ),
        (json!([rule("\u{2003}\t", "x", true)]), "heard_as_empty"),
        (json!([rule("x", " \n\t", false)]), "write_empty"),
        (
            json!([rule("Écho", "x", false), rule(" éCHO ", "y", true)]),
            "duplicate_heard_as",
        ),
    ] {
        assert_eq!(
            storage.save_replacement_rules(1, &input).err(),
            Some(StorageError::Validation(code))
        );
        assert_eq!(snapshot(&other), original);
    }
    assert!(std::sync::Arc::ptr_eq(
        &frozen,
        &storage.replacement_matcher()
    ));
    assert!(std::sync::Arc::ptr_eq(&frozen, &{
        let _connection = storage.lock().unwrap();
        storage.replacement_matcher()
    }));
    let mut input = "Écho Écho É  CHO".to_string();
    other.replacement_matcher().apply_final(&mut input, &[]);
    assert_eq!(input, "Écho B C");
    storage
        .save_replacement_rules(1, &json!([rule("Écho", "new", true)]))
        .unwrap();
    storage.replacement_matcher().apply_final(&mut input, &[]);
    assert_eq!(input, "new B C");
    let mut previous = "Écho É  CHO".to_owned();
    frozen.apply_final(&mut previous, &[]);
    assert_eq!(previous, "Écho C");
    drop(other);
    drop(storage);
    cleanup(&path);
}

#[test]
fn replacement_unreadable_snapshot_refuses_overwrite_and_hides_literals() {
    let path = test_database("replacement-unreadable");
    let storage = initialized(&path);
    for bad in [
        "private",
        r#"[{"heardAs":"private","write":"","enabled":true}]"#,
    ] {
        storage
            .lock()
            .unwrap()
            .execute("UPDATE replacement_rules SET value_json=?1", [bad])
            .unwrap();
        assert_eq!(
            storage.read_replacement_rules().err(),
            Some(StorageError::Database)
        );
        assert_eq!(
            storage.save_replacement_rules(0, &json!([])).err(),
            Some(StorageError::Database)
        );
        let raw: (u64, String) = storage
            .lock()
            .unwrap()
            .query_row(
                "SELECT revision, value_json FROM replacement_rules",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(raw, (0, bad.to_string()));
        let reopened = initialized(&path);
        let mut text = "private".to_string();
        reopened.replacement_matcher().apply_final(&mut text, &[]);
        assert_eq!(text, "private");
        assert!(reopened.read_replacement_rules().is_err());
    }
    drop(storage);
    cleanup(&path);
}
