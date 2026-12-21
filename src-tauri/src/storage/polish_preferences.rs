use super::{EchoStorage, StorageError, StorageResult};
use crate::services::polish::{custom_capacity, custom_size};
use rusqlite::{params, Connection};
use serde::Serialize;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Strength {
    #[default]
    Low,
    Medium,
    Custom,
}

impl Strength {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Default, Serialize, PartialEq, Eq)]
pub(crate) struct PolishPreferences {
    pub revision: u64,
    pub strength: Strength,
    pub custom: Option<String>,
}

impl std::fmt::Debug for PolishPreferences {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PolishPreferences")
            .field("revision", &self.revision)
            .field("strength", &self.strength)
            .finish_non_exhaustive()
    }
}

pub(crate) const MAX_REVISION: u64 = (1 << 53) - 1;

impl PolishPreferences {
    pub fn validate(&self) -> StorageResult<()> {
        if self.revision > MAX_REVISION
            || (self.strength == Strength::Custom && self.custom.is_none())
            || self.custom.as_ref().is_some_and(|s| {
                s.len() > custom_capacity()
                    || s.trim().is_empty()
                    || s.chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                    || custom_size(s) > custom_capacity()
            })
        {
            return Err(StorageError::Validation("polishPreferences"));
        }
        Ok(())
    }
}

fn read(db: &Connection) -> StorageResult<PolishPreferences> {
    let (revision, strength, custom) = db.query_row(
        "SELECT revision,strength,custom FROM polish_preferences WHERE id=1
         AND length(CAST(strength AS BLOB))<=6
         AND (custom IS NULL OR length(CAST(custom AS BLOB))<=?1)",
        [custom_capacity() as i64],
        |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)),
    )?;
    let preferences = PolishPreferences {
        revision,
        strength: Strength::parse(&strength).ok_or(StorageError::Database)?,
        custom,
    };
    preferences.validate()?;
    Ok(preferences)
}

impl EchoStorage {
    pub(crate) fn polish_preferences(&self) -> StorageResult<PolishPreferences> {
        let db = self.lock()?;
        read(&db)
    }

    #[cfg(test)]
    pub(crate) fn save_polish_preferences(
        &self,
        next: PolishPreferences,
    ) -> StorageResult<PolishPreferences> {
        next.save(&mut *self.lock()?)
    }
}

impl PolishPreferences {
    pub(crate) fn save(self, db: &mut Connection) -> StorageResult<Self> {
        let mut next = self;
        next.validate()?;
        let tx = db.transaction()?;
        let current = read(&tx)?;
        if next.revision != current.revision {
            return Err(StorageError::RevisionConflict {
                resource: "polishPreferences",
                expected: next.revision,
                actual: current.revision,
            });
        }
        next.revision += 1;
        if next.custom.is_none() {
            next.custom = current.custom;
        }
        next.validate()?;
        let strength = match next.strength {
            Strength::Low => "low",
            Strength::Medium => "medium",
            Strength::Custom => "custom",
        };
        if tx.execute(
            "UPDATE polish_preferences SET revision=?1,strength=?2,custom=?3 WHERE id=1 AND revision=?4",
            params![next.revision, strength, next.custom, current.revision],
        )? != 1 {
            return Err(StorageError::Database);
        }
        tx.commit()?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_restart_conflicts_and_corrupt_preferences_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let open = || super::super::test_support::initialized(&path);
        let db = open();
        let settings = db.read_settings().unwrap();
        db.lock()
            .unwrap()
            .execute("DROP TABLE polish_preferences", [])
            .unwrap();
        drop(db);
        let db = open();
        assert_eq!(
            db.polish_preferences().unwrap(),
            PolishPreferences::default()
        );
        let save = |revision, strength, custom: Option<&str>| PolishPreferences {
            revision,
            strength,
            custom: custom.map(str::to_owned),
        };
        let secret = "  private-sentinel\n\\\"sí\"  ";
        let saved = db
            .save_polish_preferences(save(0, Strength::Custom, Some(secret)))
            .unwrap();
        assert!(!format!("{saved:?}").contains("sentinel"));
        drop(db);
        let db = open();
        assert_eq!(db.polish_preferences().unwrap(), saved);
        for wrong in [
            save(0, Strength::Low, None),
            save(1, Strength::Custom, None),
            save(1, Strength::Custom, Some(" \n")),
            save(1, Strength::Medium, Some("a\0b")),
            save(1, Strength::Custom, Some(&"\"".repeat(custom_capacity()))),
        ] {
            assert!(db.save_polish_preferences(wrong).is_err());
            assert_eq!(db.polish_preferences().unwrap(), saved);
        }
        let medium = db
            .save_polish_preferences(save(1, Strength::Medium, None))
            .unwrap();
        assert_eq!(medium, save(2, Strength::Medium, Some(secret)));
        assert_eq!(db.read_settings().unwrap(), settings);
        for sql in [
            "revision=-1",
            "revision=2,strength='other'",
            "strength='custom',custom=NULL",
            "custom='   '",
            "custom=zeroblob(4096)",
        ] {
            db.lock()
                .unwrap()
                .execute(&format!("UPDATE polish_preferences SET {sql}"), [])
                .unwrap();
            assert!(db.polish_preferences().is_err());
            assert!(db
                .save_polish_preferences(save(2, Strength::Low, None))
                .is_err());
            assert_eq!(db.read_settings().unwrap(), settings);
        }
    }
}
