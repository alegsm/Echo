//! Tells whoever saved an entry how the attempts ended that were still pending then. It passes on
//! measurements and random IDs, and holds nothing of the recording.
use std::{future::ready, pin::Pin};

use futures_util::stream::{FuturesUnordered, Stream, StreamExt};
use tokio::sync::watch;

use crate::storage::{CorrectionAttempt, UsageAttempt, UsageBasis, UsageMembers};

/// One attempt of a recording, and who waits for its outcome.
pub(super) struct Noted<T> {
    pub(super) attempt: T,
    settled: bool,
    /// Made when the first entry waits, and gone once the outcome is told.
    outcome: Option<watch::Sender<Option<T>>>,
}

impl<T: Clone> Noted<T> {
    pub(super) fn new(attempt: T) -> Self {
        Self {
            attempt,
            settled: false,
            outcome: None,
        }
    }

    /// Every caller gets the outcome, whether it looks before or after the attempt ends.
    pub(super) fn follow(&mut self) -> Option<watch::Receiver<Option<T>>> {
        (!self.settled).then(|| {
            let outcome = self.outcome.get_or_insert_with(|| watch::channel(None).0);
            outcome.subscribe()
        })
    }

    /// Changes the attempt to how it ended. What it returns is told once the lock is free.
    pub(super) fn settle(&mut self, end: impl FnOnce(&mut T)) -> Told<T> {
        end(&mut self.attempt);
        self.settled = true;
        Told(self.outcome.take().map(|to| (to, self.attempt.clone())))
    }
}

/// An outcome on its way to everyone who waits for it.
#[must_use]
pub(super) struct Told<T>(Option<(watch::Sender<Option<T>>, T)>);

impl<T> Told<T> {
    pub(super) fn tell(self) {
        if let Some((to, attempt)) = self.0 {
            to.send_replace(Some(attempt));
        }
    }
}

/// How an attempt ended that was pending when its entry was saved.
pub(crate) enum Settled {
    Speech(UsageAttempt),
    Correction(CorrectionAttempt),
}

/// What an entry was saved without, and what decides whether its evidence is complete then.
pub(crate) struct Unsettled {
    pub(crate) basis: UsageBasis,
    pub(crate) members: UsageMembers,
    pub(crate) outcomes: Outcomes,
}

/// The outcomes that are still to come.
pub(crate) struct Outcomes {
    pub(super) speech: Vec<watch::Receiver<Option<UsageAttempt>>>,
    pub(super) corrections: Vec<watch::Receiver<Option<CorrectionAttempt>>>,
}

type Outcome = Pin<Box<dyn std::future::Future<Output = Option<Settled>> + Send>>;

impl Outcomes {
    pub(super) fn is_empty(&self) -> bool {
        self.speech.is_empty() && self.corrections.is_empty()
    }

    /// Every outcome as soon as it is there, in any order. An attempt whose outcome was lost ends
    /// without one when the recording is gone.
    pub(crate) fn settled(self) -> impl Stream<Item = Settled> + Send {
        let speech = (self.speech.into_iter()).map(|told| -> Outcome {
            Box::pin(async { outcome(told).await.map(Settled::Speech) })
        });
        let corrections = (self.corrections.into_iter()).map(|told| -> Outcome {
            Box::pin(async { outcome(told).await.map(Settled::Correction) })
        });
        let all: FuturesUnordered<Outcome> = speech.chain(corrections).collect();
        all.filter_map(ready)
    }
}

async fn outcome<T: Clone>(mut told: watch::Receiver<Option<T>>) -> Option<T> {
    let attempt = told.wait_for(Option::is_some).await.ok()?;
    attempt.clone()
}
