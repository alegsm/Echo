//! Tells whoever takes the results of one recording. It has one thread of its own, which starts with
//! the first result. However long somebody takes there, the threads for blocking work stay free to read
//! the key of the final text and to tell the overlay.

use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;

use tokio::sync::oneshot;

use super::{DraftRevision, Fence};
use crate::services::polish::Edit;

/// One result on its way.
struct Handover {
    now: DraftRevision,
    edit: Option<Edit>,
    /// Says whether somebody was told, once that has returned.
    done: oneshot::Sender<bool>,
}

/// The way to that thread. It goes with the scheduler, and that ends the thread as soon as whoever is
/// told has returned. Nobody waits for that.
#[derive(Default)]
pub(super) struct Consumer(OnceLock<SyncSender<Handover>>);

impl Consumer {
    /// Answers whether somebody was told, once that is over. The scheduler waits here, so there is one
    /// result on its way at most. If the thread did not start, or whoever takes the results has
    /// panicked, nobody is told of this one or of a later one.
    pub(super) async fn tell(
        &self,
        fence: &Arc<Fence>,
        now: &DraftRevision,
        edit: Option<Edit>,
    ) -> bool {
        let results = self.0.get_or_init(|| start(Arc::downgrade(fence)));
        let (done, told) = oneshot::channel();
        let now = now.clone();
        let is_sent = results.try_send(Handover { now, edit, done }).is_ok();
        is_sent && told.await.unwrap_or(false)
    }
}

/// The thread keeps nothing of the recording alive while it waits, so it never outlives the scheduler
/// by more than what it does right then.
fn start(fence: Weak<Fence>) -> SyncSender<Handover> {
    let (results, waiting) = sync_channel::<Handover>(1);
    // If it does not start, this drops `waiting`, and no result can be sent.
    let _ = thread::Builder::new()
        .name("echo-draft-results".into())
        .spawn(move || {
            for Handover { now, edit, done } in waiting {
                // Asked anew, because everything may have changed on the way. All locks and the fence
                // are let go before anybody is told.
                let accept = fence.upgrade().and_then(|fence| fence.receiver(&now));
                let is_told = accept.is_some();
                if let Some(accept) = accept {
                    accept(&now, edit);
                }
                let _ = done.send(is_told);
            }
        });
    results
}
