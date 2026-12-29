//! The interim text on its way to the overlay and to the drafts.
//!
//! The session publishes while it holds its signals lock, and `watch` makes a publisher wait for
//! everyone who still borrows the last value. A caller who kept such a borrow and then stopped or
//! canceled would wait for the signals lock in turn, for ever. So nothing here gives out a borrow
//! or the receiver: a reader gets a copy, made before the call returns and without any other lock.

use tokio::sync::watch;

use super::LivePreview;
use crate::services::dictation::hosted_drafts::DraftLink;

/// The whole text at one moment.
#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub preview: LivePreview,
    /// What the drafts call this text. `None` while the recording has none.
    pub revision: Option<u64>,
}

pub(super) struct Publisher {
    latest: watch::Sender<Snapshot>,
    drafts: DraftLink,
}

pub(super) struct Previews {
    latest: watch::Receiver<Snapshot>,
    /// Takes the draft that is made of a snapshot.
    pub drafts: DraftLink,
}

pub(super) fn channel(drafts: DraftLink) -> (Publisher, Previews) {
    let (publisher, previews) = watch::channel(Snapshot::default());
    (
        Publisher {
            latest: publisher,
            drafts: drafts.clone(),
        },
        Previews {
            latest: previews,
            drafts,
        },
    )
}

impl Publisher {
    /// The text has changed or ends here, so the draft of the one before it must not go out. This
    /// comes before the session asks for its signals, because the new text may not be admitted.
    pub(super) fn withdraw(&self) -> Option<u64> {
        self.drafts.withdraw()
    }

    pub(super) fn publish(&self, snapshot: Snapshot) {
        self.latest.send_replace(snapshot);
    }
}

impl Previews {
    #[cfg(test)]
    pub(super) fn latest(&self) -> LivePreview {
        self.latest.borrow().preview.clone()
    }

    pub(super) async fn next(&mut self) -> Option<Snapshot> {
        self.latest.changed().await.ok()?;
        Some(self.latest.borrow_and_update().clone())
    }

    #[cfg(test)]
    pub(super) fn observer(&self) -> Observer {
        let mut later = self.latest.clone();
        later.mark_unchanged();
        Observer(later)
    }
}

/// Outlives the session, so that a test can see a preview that comes after it. It keeps to the
/// rule above: copies only.
#[cfg(test)]
pub(super) struct Observer(watch::Receiver<Snapshot>);

#[cfg(test)]
impl Observer {
    /// The latest preview, if it came since the last call.
    pub(super) fn unseen(&mut self) -> Option<LivePreview> {
        let latest = self.0.borrow_and_update();
        latest.has_changed().then(|| latest.preview.clone())
    }
}
