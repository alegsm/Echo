//! Owner-only SQLite persistence for Echo settings, replacement rules and transcript history.
//!
//! The facade serializes revision-checked transactions across windows. Native
//! setup publishes storage only after initialization and settings reads succeed.
//! Deleted transcripts are overwritten from this version on. No compaction of
//! pre-upgrade free pages is performed. A pending cleanup means deletion committed
//! but another reader or an I/O error prevented WAL truncation; the next purge or
//! launch retries it. This does not erase backups.

mod credentials;
mod database;
mod history;
mod models;
mod polish_preferences;
mod record_validation;
mod replacements;
mod retention;
mod settings;
mod usage;
mod validation;

use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, MutexGuard,
};

use rusqlite::Connection;

use crate::services::dictation::replacements::Matcher;
pub(crate) use credentials::{KeyRecord, KeyStatus};
pub(crate) use history::{RepeatCandidate, RepeatRevision};
pub use models::*;
pub(crate) use polish_preferences::{PolishPreferences, Strength, MAX_REVISION};
pub use replacements::ReplacementSnapshot;
use usage::Receipts;
#[allow(unused_imports, reason = "for the first feature that shows usage")]
pub(crate) use usage::{
    AttemptUsage, EntryUsage, GroupTotals, KindTotals, KnownTotal, UsageCoverage, UsageGroup,
    UsageQuantity, UsageTotals,
};
pub(crate) use usage::{
    CorrectionAttempt, CorrectionPurpose, CorrectionReport, CorrectionRequest, HostedUsage,
    Reconciliation, SpeechBasis, UsageAttempt, UsageBasis, UsageCorrection, UsageMembers,
    UsagePurpose, UsageReport, UsageSnapshot,
};
pub(crate) use validation::MAX_TRANSCRIPT_BYTES;

/// The one connection that writes. Evidence that comes after its entry uses it too, and only as
/// long as the storage is there.
struct Writer {
    /// Everyone but late usage holds this too, from before they wait for the connection until after
    /// they gave it back. Whoever gets it knows that every change of History and of its policy is
    /// published. Late usage has nothing to publish. Take it before the connection.
    history: Mutex<()>,
    connection: Mutex<Connection>,
    receipts: Receipts,
}

/// The connection of someone who may change History or its policy. The fields are dropped in this order.
pub(super) struct HistoryAccess<'a> {
    connection: MutexGuard<'a, Connection>,
    _history: MutexGuard<'a, ()>,
}

impl Deref for HistoryAccess<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl DerefMut for HistoryAccess<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }
}

pub struct EchoStorage {
    writer: Arc<Writer>,
    repeat_enabled: AtomicBool,
    repeat_policy: AtomicU64,
    history_revision: AtomicU64,
    path: std::path::PathBuf,
    cleanup_pending: AtomicBool,
    matcher: Mutex<Arc<Matcher>>,
}

impl EchoStorage {
    /// Lets a test read the tables beside the app.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub fn open(path: impl AsRef<Path>) -> StorageResult<Self> {
        let connection = database::open(path.as_ref())?;
        Ok(Self {
            matcher: Mutex::default(),
            // SQLite NOFOLLOW also rejects system aliases such as macOS /var.
            // Use the path SQLite resolved for the already hardened writer.
            path: connection
                .path()
                .map_or_else(|| path.as_ref().to_owned(), Into::into),
            writer: Arc::new(Writer {
                history: Mutex::default(),
                connection: Mutex::new(connection),
                receipts: Receipts::default(),
            }),
            repeat_enabled: AtomicBool::new(false),
            history_revision: AtomicU64::new(0),
            repeat_policy: AtomicU64::new(0),
            cleanup_pending: AtomicBool::new(false),
        })
    }

    pub fn initialize(&self) -> StorageResult<CleanupStatus> {
        let mut connection = self.lock()?;
        database::initialize(&connection)?;
        let transaction = connection.transaction()?;
        settings::ensure_default(&transaction)?;
        let settings = credentials::project(&transaction, settings::read(&transaction)?)?.settings;
        retention::purge_with_current_time(&transaction, settings.history_retention_days)?;
        let revision = history::history_revision(&transaction)?;
        transaction.commit()?;
        self.history_revision.store(revision, Ordering::Release);
        self.repeat_enabled
            .store(settings.recopy_on_double_tap, Ordering::Release);
        self.initialize_replacements(&connection);
        Ok(self.cleanup_deleted_pages(&connection))
    }

    // Call only with the connection mutex held, so cleanup and pending state
    // advance together across deletion, retention, settings and startup.
    pub(super) fn cleanup_deleted_pages(&self, connection: &Connection) -> CleanupStatus {
        let status = database::cleanup_deleted_pages(connection);
        self.cleanup_pending
            .store(status == CleanupStatus::Pending, Ordering::Relaxed);
        status
    }

    pub fn current_timestamp(&self) -> StorageResult<String> {
        let connection = self.lock()?;
        database::current_timestamp(&connection)
    }

    /// Echo quits. No entry gets more evidence from here on.
    pub(crate) fn close_usage(&self) {
        self.writer.receipts.close();
    }

    pub(super) fn lock(&self) -> StorageResult<HistoryAccess<'_>> {
        let unavailable = StorageError::LockUnavailable;
        let Ok(history) = self.writer.history.lock() else {
            return Err(unavailable);
        };
        let Ok(connection) = self.writer.connection.lock() else {
            return Err(unavailable);
        };
        Ok(HistoryAccess {
            connection,
            _history: history,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "timestamp_tests.rs"]
mod timestamp_tests;

#[cfg(test)]
mod replacements_tests;

#[cfg(test)]
mod usage_tests;
