//! The interim text on its way to the overlay.
//!
//! The session publishes while it holds its signals lock, and `watch` makes a publisher wait for
//! everyone who still borrows the last value. A caller who kept such a borrow and then stopped or
//! canceled would wait for the signals lock in turn, for ever. So nothing here gives out a borrow
//! or the receiver: a reader gets a copy, made before the call returns and without any other lock.

use tokio::sync::watch;

use super::LivePreview;

pub(super) struct Publisher(watch::Sender<LivePreview>);

pub(super) struct Previews(watch::Receiver<LivePreview>);

pub(super) fn channel() -> (Publisher, Previews) {
    let (publisher, previews) = watch::channel(LivePreview::default());
    (Publisher(publisher), Previews(previews))
}

impl Publisher {
    pub(super) fn publish(&self, preview: LivePreview) {
        self.0.send_replace(preview);
    }
}

impl Previews {
    #[cfg(test)]
    pub(super) fn latest(&self) -> LivePreview {
        self.0.borrow().clone()
    }

    pub(super) async fn next(&mut self) -> Option<LivePreview> {
        self.0.changed().await.ok()?;
        Some(self.0.borrow_and_update().clone())
    }

    #[cfg(test)]
    pub(super) fn observer(&self) -> Observer {
        let mut later = self.0.clone();
        later.mark_unchanged();
        Observer(later)
    }
}

/// Outlives the session, so that a test can see a preview that comes after it. It keeps to the
/// rule above: copies only.
#[cfg(test)]
pub(super) struct Observer(watch::Receiver<LivePreview>);

#[cfg(test)]
impl Observer {
    /// The latest preview, if it came since the last call.
    pub(super) fn unseen(&mut self) -> Option<LivePreview> {
        let latest = self.0.borrow_and_update();
        latest.has_changed().then(|| latest.clone())
    }
}
