//! Ordered literal rules. No rule text belongs in errors or diagnostics.
use crate::services::dictation::replacements::{source_key, Matcher};
use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{EchoStorage, StorageError, StorageResult};

const MAX_RULES: usize = 256;
const MAX_FIELD_BYTES: usize = 128;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReplacementRule {
    pub heard_as: String,
    pub write: String,
    pub enabled: bool,
}

#[derive(Serialize)]
pub struct ReplacementSnapshot {
    pub revision: u64,
    pub rules: Vec<ReplacementRule>,
}

fn decode_rules(value: &Value) -> StorageResult<Vec<ReplacementRule>> {
    let invalid = StorageError::Validation("invalid_rules");
    let rows = value.as_array().ok_or(invalid)?;
    if rows.len() > MAX_RULES {
        return Err(StorageError::Validation("too_many_rules"));
    }
    let mut sources = HashSet::with_capacity(rows.len());
    rows.iter()
        .map(|row| {
            // Serde also accepts positional arrays for structs. Require named fields.
            if !row.is_object() {
                return Err(StorageError::Validation("invalid_rules"));
            }
            let mut rule = ReplacementRule::deserialize(row)
                .map_err(|_| StorageError::Validation("invalid_rules"))?;
            if rule.heard_as.len() > MAX_FIELD_BYTES {
                return Err(StorageError::Validation("heard_as_too_long"));
            }
            rule.heard_as = rule.heard_as.trim().to_owned();
            if rule.heard_as.is_empty() {
                return Err(StorageError::Validation("heard_as_empty"));
            }
            // The matcher must use this same key, including for disabled rules on re-enable.
            if !sources.insert(source_key(&rule.heard_as)) {
                return Err(StorageError::Validation("duplicate_heard_as"));
            }
            if rule.write.len() > MAX_FIELD_BYTES {
                return Err(StorageError::Validation("write_too_long"));
            }
            if rule.write.trim().is_empty() {
                return Err(StorageError::Validation("write_empty"));
            }
            Ok(rule)
        })
        .collect()
}

fn read(connection: &Connection) -> StorageResult<ReplacementSnapshot> {
    let (revision, json): (u64, String) = connection.query_row(
        "SELECT revision, value_json FROM replacement_rules WHERE id=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let value = serde_json::from_str(&json).map_err(|_| StorageError::Database)?;
    let rules = decode_rules(&value).map_err(|_| StorageError::Database)?;
    Ok(ReplacementSnapshot { revision, rules })
}

fn compile(rules: &[ReplacementRule]) -> Arc<Matcher> {
    Arc::new(Matcher::compile(
        rules
            .iter()
            .filter(|r| r.enabled)
            .map(|r| (r.heard_as.as_str(), r.write.as_str())),
    ))
}

impl EchoStorage {
    pub(super) fn initialize_replacements(&self, connection: &Connection) {
        self.publish_matcher(
            read(connection)
                .map(|snapshot| compile(&snapshot.rules))
                .unwrap_or_default(),
        );
    }

    // The connection guard orders publications. Capture only takes this pointer lock.
    fn publish_matcher(&self, mut next: Arc<Matcher>) {
        std::mem::swap(
            &mut *self.matcher.lock().unwrap_or_else(|e| e.into_inner()),
            &mut next,
        );
    }

    pub(crate) fn replacement_matcher(&self) -> Arc<Matcher> {
        self.matcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn read_replacement_rules(&self) -> StorageResult<ReplacementSnapshot> {
        let connection = self.lock()?;
        read(&connection)
    }

    pub fn save_replacement_rules(
        &self,
        expected_revision: u64,
        submitted: &Value,
    ) -> StorageResult<ReplacementSnapshot> {
        let mut connection = self.lock()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Never overwrite an unreadable snapshot, even with a matching revision.
        let current = read(&transaction)?;
        if current.revision != expected_revision {
            return Err(StorageError::RevisionConflict {
                resource: "replacement_rules",
                expected: expected_revision,
                actual: current.revision,
            });
        }
        let rules = decode_rules(submitted)?;
        let json = serde_json::to_string(&rules).map_err(|_| StorageError::Database)?;
        let revision = current.revision + 1;
        transaction.execute(
            "UPDATE replacement_rules SET revision=?1, value_json=?2 WHERE id=1",
            params![revision, json],
        )?;
        let next = compile(&rules);
        transaction.commit()?;
        self.publish_matcher(next);
        Ok(ReplacementSnapshot { revision, rules })
    }
}
