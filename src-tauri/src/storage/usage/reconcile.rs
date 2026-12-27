//! Adds to a saved entry how the attempts ended that were still pending when it was saved. Only the
//! save that wrote the entry gives the right to do that, for a minute and until Echo quits. What is
//! not known by then stays pending, and its entry stays incomplete.
use std::{
    collections::BTreeMap,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak},
    time::Duration,
};

use futures_util::{future::select, StreamExt};
use rusqlite::{params, Connection};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

use super::{expect_one, UsageBasis, UsageCoverage, UsageMembers};
use crate::services::dictation::usage::{Outcomes, Settled, Unsettled};
use crate::storage::{retention, settings, StorageError, StorageResult, Writer};

/// From the save on. Every request and every exchange with a local engine is over sooner.
const LIMIT: Duration = Duration::from_secs(60);
/// The most entries that can wait at once. A further one is saved as it is and stays incomplete.
const MOST: usize = 6;
/// How long a busy connection is left alone, from the first time to the longest.
const PAUSE: (Duration, Duration) = (Duration::from_millis(5), Duration::from_millis(160));

/// The right to complete the usage of one saved entry. Every holder counts against `MOST`, so a
/// write that is under way keeps its place after its task was aborted.
struct Receipt {
    id: String,
    basis: UsageBasis,
    members: UsageMembers,
    deadline: Instant,
    ended: watch::Sender<bool>,
}

impl Receipt {
    fn holds(&self) -> bool {
        !*self.ended.borrow() && Instant::now() < self.deadline
    }

    fn end(&self) {
        self.ended.send_replace(true);
    }
}

#[derive(Default)]
struct Issued {
    closed: bool,
    receipts: Vec<Weak<Receipt>>,
}

/// The receipts that are still held. Take this lock last and never keep it.
#[derive(Default)]
pub(in crate::storage) struct Receipts(Mutex<Issued>);

impl Receipts {
    fn lock(&self) -> MutexGuard<'_, Issued> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn issue(&self, id: &str, basis: UsageBasis, members: UsageMembers) -> Option<Arc<Receipt>> {
        let mut issued = self.lock();
        issued.receipts.retain(|held| held.strong_count() > 0);
        (!issued.closed && issued.receipts.len() < MOST).then(|| {
            let receipt = Arc::new(Receipt {
                id: id.to_owned(),
                basis,
                members,
                deadline: Instant::now() + LIMIT,
                ended: watch::Sender::new(false),
            });
            issued.receipts.push(Arc::downgrade(&receipt));
            receipt
        })
    }

    /// A new entry with this ID owes nothing to an earlier one. Call it with the connection held.
    pub(in crate::storage) fn replace(&self, id: &str) {
        let held = self.lock().receipts.clone();
        for receipt in held.iter().filter_map(Weak::upgrade) {
            if receipt.id == id {
                receipt.end();
            }
        }
    }

    pub(in crate::storage) fn close(&self) {
        let held = {
            let mut issued = self.lock();
            issued.closed = true;
            issued.receipts.clone()
        };
        for receipt in held.iter().filter_map(Weak::upgrade) {
            receipt.end();
        }
    }
}

/// What a saved entry still waits for, with the right to add it. It keeps no database open.
pub(crate) struct Reconciliation {
    receipt: Arc<Receipt>,
    writer: Weak<Writer>,
    outcomes: Outcomes,
}

enum Written {
    /// It is there, or it did not fit the entry and changed nothing.
    Done,
    Busy,
    /// Nothing can be added to this entry any more.
    Ended,
}

impl Reconciliation {
    /// Call it with the connection that has just committed the entry `id`.
    pub(in crate::storage) fn new(
        writer: &Arc<Writer>,
        id: &str,
        unsettled: Unsettled,
    ) -> Option<Self> {
        Some(Self {
            receipt: (writer.receipts).issue(id, unsettled.basis, unsettled.members)?,
            writer: Arc::downgrade(writer),
            outcomes: unsettled.outcomes,
        })
    }

    /// Writes one outcome after the other, in the order in which they come.
    pub(crate) async fn run(self) {
        let Self {
            receipt,
            writer,
            outcomes,
        } = self;
        let mut ended = receipt.ended.subscribe();
        let ended = pin!(ended.wait_for(|ended| *ended));
        let work = pin!(async {
            let mut settled = pin!(outcomes.settled());
            while let Some(attempt) = settled.next().await {
                add(&receipt, &writer, attempt).await;
            }
        });
        let _ = tokio::time::timeout_at(receipt.deadline, select(ended, work)).await;
    }
}

async fn add(receipt: &Arc<Receipt>, writer: &Weak<Writer>, attempt: Settled) {
    let attempt = Arc::new(attempt);
    let (mut pause, longest) = PAUSE;
    loop {
        let (receipt, writer, attempt) = (receipt.clone(), writer.clone(), attempt.clone());
        let written = tokio::task::spawn_blocking(move || {
            let written = writer
                .upgrade()
                .map(|writer| writer.add(&receipt, &attempt));
            if matches!(written, Some(Written::Ended)) {
                receipt.end();
            }
            written
        });
        let Ok(Some(Written::Busy)) = written.await else {
            return;
        };
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(longest);
    }
}

impl Writer {
    /// Takes only the connection. It changes nothing that a repeated paste depends on.
    fn add(&self, receipt: &Receipt, attempt: &Settled) -> Written {
        let mut connection = match self.connection.try_lock() {
            Ok(connection) => connection,
            Err(TryLockError::WouldBlock) => return Written::Busy,
            Err(TryLockError::Poisoned(_)) => return Written::Ended,
        };
        match update(&mut connection, receipt, attempt) {
            Ok(false) => Written::Ended,
            Ok(true) | Err(_) => Written::Done,
        }
    }
}

/// Writes the outcome of `attempt`, its quantities and what they prove, or nothing at all. Answers
/// false when the receipt or its entry is gone.
fn update(
    connection: &mut Connection,
    receipt: &Receipt,
    attempt: &Settled,
) -> StorageResult<bool> {
    let transaction = connection.transaction()?;
    if !receipt.holds() {
        return Ok(false);
    }
    let settings = settings::read(&transaction)?.settings;
    let days = settings.history_retention_days;
    if !retention::is_retained(&transaction, &receipt.id, days, "now")? {
        return Ok(false);
    }
    settle(&transaction, receipt, attempt)?;
    if !receipt.holds() {
        return Ok(false);
    }
    transaction.commit()?;
    Ok(true)
}

fn settle(connection: &Connection, receipt: &Receipt, attempt: &Settled) -> StorageResult<()> {
    let Receipt {
        id, basis, members, ..
    } = receipt;
    let (members, attempt_id, start, outcome, units, possible) = match attempt {
        Settled::Speech(attempt) => (
            &members.speech,
            attempt.id,
            attempt.dispatched(),
            attempt.outcome,
            attempt.units(),
            attempt.is_possible(),
        ),
        Settled::Correction(attempt) => (
            &members.corrections,
            attempt.id,
            attempt.dispatched(basis.previewed),
            attempt.outcome,
            attempt.units(),
            attempt.is_possible(),
        ),
    };
    let attempt_id = attempt_id.to_string();
    if !possible || outcome == "pending" {
        return Err(StorageError::Validation("usage.attempt"));
    }
    start.write(
        &mut connection.prepare(
            "UPDATE transcript_usage_attempts SET outcome=?12
             WHERE transcript_id=?1 AND attempt_id=?2 AND stage=?3 AND provider=?4 AND model=?5
               AND mode=?6 AND purpose=?7 AND charge_state=?8 AND multilingual IS ?9
               AND training_opt_out IS ?10 AND remove_fillers IS ?11 AND outcome='pending'",
        )?,
        id,
        &attempt_id,
        outcome,
    )?;

    let mut stored = connection.prepare(
        "SELECT kind,value,source FROM transcript_usage_units
         WHERE transcript_id=?1 AND attempt_id=?2",
    )?;
    let mut stored = stored
        .query_map([id, &attempt_id], |row| {
            Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
        })?
        .collect::<rusqlite::Result<BTreeMap<String, (Option<u64>, String)>>>()?;
    let mut fill = connection.prepare(
        "UPDATE transcript_usage_units SET value=?4,source=?5
         WHERE transcript_id=?1 AND attempt_id=?2 AND kind=?3 AND source='unavailable'",
    )?;
    for (kind, source, value) in units {
        match (stored.remove(kind), value) {
            (Some((None, _)), None) => {}
            (Some((None, _)), Some(_)) => {
                expect_one(fill.execute(params![id, attempt_id, kind, value, source])?)?;
            }
            (Some((known, from)), _) if known == value && from == source => {}
            _ => return Err(StorageError::Validation("usage.units")),
        }
    }
    if !stored.is_empty() {
        return Err(StorageError::Validation("usage.units"));
    }

    let mut attempts = connection.prepare(
        "SELECT provider='local',outcome,attempt_id FROM transcript_usage_attempts
         WHERE transcript_id=?1 AND stage=?2",
    )?;
    let ends = attempts
        .query_map(params![id, start.stage], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<(bool, String, String)>>>()?;
    // What is left of a stage proves nothing about an attempt that is gone.
    let intact = ends.len() == members.len()
        && (ends.iter()).all(|(.., id)| Uuid::try_parse(id).is_ok_and(|id| members.contains(&id)));
    let ends = ends.iter().map(|(local, outcome, _)| (*local, &**outcome));
    let (coverage, column) = match attempt {
        Settled::Speech(_) => (basis.speech_coverage(ends), "speech_coverage"),
        Settled::Correction(_) => (
            basis.correction.coverage(ends.map(|(_, outcome)| outcome)),
            "correction_coverage",
        ),
    };
    let coverage = if intact {
        coverage
    } else {
        UsageCoverage::Incomplete
    };
    // This also refuses an entry whose usage says something else than what was saved with it.
    expect_one(connection.execute(
        &format!(
            "UPDATE transcript_usage SET {column}=?2
             WHERE transcript_id=?1 AND {column}=?3 AND correction_state=?4"
        ),
        params![
            id,
            coverage.as_str(),
            UsageCoverage::Incomplete.as_str(),
            basis.correction.as_str()
        ],
    )?)?;
    Ok(())
}
