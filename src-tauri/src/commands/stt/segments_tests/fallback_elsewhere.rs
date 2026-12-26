//! What the live tests use of `fallback` on a system where no local model can run: the saved choice
//! and an opener that is counted and finds no model.
use super::*;
use crate::services::dictation::fallback::Open;
use crate::storage::{HostedFallback, LocalModel};

#[derive(Default)]
pub(super) struct Helper {
    opens: AtomicUsize,
    /// Stays empty, because nothing here transcribes.
    pub heard: Mutex<Vec<Arc<[u8]>>>,
}

impl Helper {
    pub fn open(self: &Arc<Self>) -> Open {
        let helper = self.clone();
        Arc::new(move |choice: HostedFallback, _| {
            assert_eq!(choice, chosen());
            helper.opens.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { None })
        })
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let heard = self.heard.lock().unwrap().len();
        (self.opens.load(Ordering::SeqCst), heard, 0)
    }
}

/// No failed recording can finish here. Only a case that needs the text of a local model may ask
/// this. One in which the saved choice must stay unused runs here too.
pub(super) const RUNS_LOCALLY: bool = false;

pub(super) fn chosen() -> HostedFallback {
    HostedFallback {
        model: LocalModel::ParakeetQ8,
        locale: None,
    }
}
