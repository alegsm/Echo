//! Adds up the usage of entries. Every number is kept apart by what it is, where it comes from and
//! the attempts it belongs to. None of them is a price, and none is estimated.
use std::collections::{btree_map::Entry, BTreeMap};

use super::super::UsageCoverage;
use super::decode::{EntryUsage, UsageGroup, AMOUNTS};
use crate::storage::{HistoryCursor, StorageError, StorageResult};

/// The most groups that one read tells apart.
const MAX_GROUPS: usize = 16_384;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UsageTotals {
    pub entries: u64,
    /// The length of every recording, once.
    pub recorded_ms: u64,
    /// How many entries have which coverage of their speech.
    pub speech: BTreeMap<UsageCoverage, u64>,
    /// The same for their correction.
    pub correction: BTreeMap<UsageCoverage, u64>,
    /// How many entries have which correction state.
    pub correction_states: BTreeMap<&'static str, u64>,
    pub groups: BTreeMap<UsageGroup, GroupTotals>,
    /// The IDs on this page, each once.
    pub contributors: Vec<String>,
    /// The last of them, if there are more.
    pub next: Option<HistoryCursor>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GroupTotals {
    /// Each attempt of each entry, once.
    pub dispatches: u64,
    /// Every kind that can be added up. Two of them can count the same usage, so no kind may be
    /// added to another.
    pub kinds: BTreeMap<&'static str, KindTotals>,
}

/// What is known of one kind. The counts of attempts in it add up to the dispatches of its group.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct KindTotals {
    /// By source. A source without a value is not here, which is not a sum of zero.
    pub known: BTreeMap<&'static str, KnownTotal>,
    /// The attempts that have this kind without a value.
    pub unavailable: u64,
    /// The attempts that do not have it.
    pub absent: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KnownTotal {
    pub attempts: u64,
    pub sum: u64,
}

impl UsageTotals {
    pub(super) fn add(&mut self, entry: &EntryUsage) -> StorageResult<()> {
        self.entries += 1;
        add(&mut self.recorded_ms, entry.recorded_ms)?;
        *self.speech.entry(entry.speech).or_default() += 1;
        *self.correction.entry(entry.correction).or_default() += 1;
        *(self.correction_states.entry(entry.correction_state)).or_default() += 1;
        for attempt in &entry.attempts {
            let full = self.groups.len() == MAX_GROUPS;
            let group = match self.groups.entry(attempt.group.clone()) {
                Entry::Vacant(_) if full => return Err(StorageError::Validation("usage.groups")),
                group => group.or_default(),
            };
            group.dispatches += 1;
            for kind in AMOUNTS {
                let totals = group.kinds.entry(kind).or_default();
                match attempt
                    .units
                    .get(kind)
                    .map(|unit| (unit.source, unit.value))
                {
                    None => totals.absent += 1,
                    Some((_, None)) => totals.unavailable += 1,
                    Some((source, Some(value))) => {
                        let known = totals.known.entry(source).or_default();
                        known.attempts += 1;
                        add(&mut known.sum, value)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn add(sum: &mut u64, value: u64) -> StorageResult<()> {
    *sum = sum
        .checked_add(value)
        .ok_or(StorageError::Validation("usage.sum"))?;
    Ok(())
}
