//! Sends the drafts of one recording to a hosted model that the user also allowed to have them, one
//! at a time. It knows nothing of how the speech is transcribed: whoever makes the drafts gives a
//! `DraftFeed`, and whoever records gives a `Recording`. The app has no such feed yet.

use std::future::{poll_fn, Future};
use std::ops::Range;
use std::pin::{pin, Pin};
use std::sync::{Arc, OnceLock};
use std::task::Poll;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::{timeout_at, Instant};

use super::usage::MAX_HOSTED_PREVIEWS;
use super::{ActiveJob, SegmentState, SegmentedDictation};
use crate::services::polish::{words, Correction, Dispatch, Edit, Evaluation, Language};
use crate::services::transcription_jobs::Newest;

/// From the confirmation to the first request, and from one request to the next.
const DRAFT_EVERY: Duration = Duration::from_secs(5);
const MIN_DRAFT_WORDS: usize = 12;
/// More Replacements than this are left to the final text.
const MAX_DRAFT_WRITES: usize = 256;

/// All text of the recording so far, as speech recognition wrote it and after Replacements. Never
/// what the overlay shows or what a model answered.
#[derive(PartialEq, Eq)]
pub(crate) struct Draft {
    pub text: String,
    /// The UTF-8 ranges that Replacements wrote, in order.
    pub writes: Vec<Range<usize>>,
}

/// What the recording says now. A later one has a higher revision.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DraftRevision {
    pub revision: u64,
    /// `None` takes back what came before: the text is incomplete, or its Replacements are unknown.
    pub draft: Option<Arc<Draft>>,
}

/// Gets the edit of the draft that is still the latest, or `None` when the model gave the same text
/// back. It is called without any lock, and may end the recording.
pub(crate) type AcceptDraft = Arc<dyn Fn(&DraftRevision, Option<Edit>) + Send + Sync>;

pub(crate) struct DraftFeed {
    /// Holds only the latest one, so a slow answer never holds up the speech. Closing it ends the
    /// drafts.
    pub latest: watch::Receiver<DraftRevision>,
    pub accept: AcceptDraft,
}

/// The recording that the drafts belong to.
pub(crate) struct Recording {
    /// When it was known that the key press dictates.
    pub confirmed: Instant,
    pub newest: Newest,
    /// Whether the user is still recording. It is asked while the dictation is locked.
    pub is_open: Box<dyn Fn() -> bool + Send + Sync>,
    /// Resolves once `is_open` answers false.
    pub ended: Pin<Box<dyn Future<Output = ()> + Send>>,
}

/// What must still hold when a draft goes out and when its answer is used.
struct Fence<'a> {
    run: &'a SegmentedDictation,
    job: &'a ActiveJob,
    newest: Newest,
    is_open: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Fence<'_> {
    /// The order of the locks is that of the final correction: the dictation, the jobs, and then
    /// whatever `check` takes. The signals of the recording and the feed are let go at once.
    fn admits(&self, source: impl Fn() -> bool, check: &dyn Fn() -> bool) -> bool {
        let Ok(state) = self.run.state.lock() else {
            return false;
        };
        takes_drafts(&state)
            && (self.is_open)()
            && (self.newest)()
            && source()
            && self.run.jobs.polish_if_live(self.job, check)
    }
}

fn takes_drafts(state: &SegmentState) -> bool {
    SegmentedDictation::accepts_dispatch(state) && !state.interrupted
}

/// The latest draft and the digest of its text, if it is one to send.
fn worth_sending<'a>(
    latest: &'a DraftRevision,
    limit: usize,
    sent: &[[u8; 32]],
) -> Option<(&'a Draft, [u8; 32])> {
    let draft = latest.draft.as_deref()?;
    if draft.text.len() > limit
        || draft.writes.len() > MAX_DRAFT_WRITES
        || words(&draft.text) < MIN_DRAFT_WORDS
    {
        return None;
    }
    let digest = Sha256::digest(&draft.text).into();
    (!sent.contains(&digest)).then_some((draft, digest))
}

impl SegmentedDictation {
    /// Corrects the drafts of this recording until it ends. Without a permission for drafts this
    /// answers `None`: nothing waits, runs or reads a key. Call it once, right after the job was
    /// admitted, because the final correction replaces the watch that is registered here.
    pub(super) fn correct_drafts<'a>(
        &'a self,
        job: &'a ActiveJob,
        recording: Recording,
        feed: DraftFeed,
    ) -> Option<impl Future<Output = ()> + Send + 'a> {
        let correction = job.settings.correction.as_ref()?;
        if !correction.ready.gets_drafts() {
            return None;
        }
        let mut canceled = self.jobs.watch_polish(job).ok()?;
        let Recording {
            confirmed,
            newest,
            is_open,
            mut ended,
        } = recording;
        let fence = Fence {
            run: self,
            job,
            newest,
            is_open,
        };
        let mut open = feed.latest.clone();
        Some(async move {
            let mut closed = pin!(async move { while open.changed().await.is_ok() {} });
            let mut revoked = pin!(correction.ready.ended());
            let mut work = pin!(send_drafts(&fence, correction, confirmed, feed));
            poll_fn(|context| {
                let is_over = Pin::new(&mut canceled).poll(context).is_ready()
                    || ended.as_mut().poll(context).is_ready()
                    || closed.as_mut().poll(context).is_ready()
                    || revoked.as_mut().poll(context).is_ready()
                    || {
                        let mut state = self.state.lock().expect("dictation state lock");
                        Self::register_dispatcher(&mut state, context.waker());
                        !takes_drafts(&state)
                    };
                if is_over {
                    // Dropping `work` drops its request as well.
                    return Poll::Ready(());
                }
                work.as_mut().poll(context)
            })
            .await;
        })
    }
}

/// Goes on until nothing more may be sent. Whoever polls it ends it before that.
async fn send_drafts(
    fence: &Fence<'_>,
    Correction {
        ready,
        instructions,
    }: &Correction,
    confirmed: Instant,
    feed: DraftFeed,
) {
    let DraftFeed { mut latest, accept } = feed;
    let settings = &fence.job.settings;
    let language = Language::for_job(settings);
    let mut due = confirmed + DRAFT_EVERY;
    // The highest revision so far, and the last one that needs no other try.
    let (mut highest, mut done) = (None, None);
    // Says which texts were sent without keeping any.
    let mut sent = Vec::new();
    while sent.len() < usize::from(MAX_HOSTED_PREVIEWS) {
        let now = latest.borrow_and_update().clone();
        let revision = Some(now.revision);
        highest = highest.max(revision);
        let next = (revision == highest && revision > done)
            .then(|| worth_sending(&now, ready.text_limit(), &sent))
            .flatten();
        let Some((draft, digest)) = next else {
            if latest.changed().await.is_err() {
                return;
            }
            continue;
        };
        if Instant::now() < due {
            if let Ok(Err(_)) = timeout_at(due, latest.changed()).await {
                return;
            }
            continue;
        }
        let is_latest = || latest.has_changed().is_ok() && *latest.borrow() == now;
        let invoked = OnceLock::new();
        let mut evaluation = Evaluation::new(Some(ready), None);
        evaluation.preview();
        evaluation.measure(&settings.usage);
        evaluation.time(&invoked);
        // A request that has left may finish while newer text waits. Until then only the latest
        // draft may go on.
        let may_go_on = |check: &dyn Fn() -> bool| {
            fence.admits(|| invoked.get().is_some() || is_latest(), check)
        };
        let edit = ready
            .evaluate_for(
                &draft.text,
                draft.writes.clone(),
                language,
                instructions,
                Dispatch {
                    markers: fence.run.polish_markers.get().cloned(),
                    fence: &may_go_on,
                },
                &mut evaluation,
            )
            .await;
        if let Some(mut vacancy) = evaluation.vacancy() {
            if vacancy.changed().await.is_err() {
                return;
            }
            continue;
        }
        done = revision;
        if let Some(invoked) = invoked.get() {
            due = *invoked + DRAFT_EVERY;
            sent.push(digest);
        }
        let is_valid = edit.is_some() || evaluation.unchanged();
        if is_valid && fence.admits(is_latest, &|| !ready.revoked()) {
            accept(&now, edit);
        }
    }
}

#[cfg(test)]
mod tests;
