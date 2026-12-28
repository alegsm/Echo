//! Sends the drafts of one recording to a hosted model that the user also allowed to have them, one
//! at a time. It knows nothing of how the speech is transcribed: whoever makes the drafts gives a
//! `DraftFeed`, and whoever records gives a `Recording`. Speech makes them through a `DraftSource`,
//! in a live recording and in `regular` alike. `preview` shows the edits, and the dictation keeps the
//! last valid answer for its release.

#[cfg(test)]
mod consumer;
mod preview;
mod regular;

use std::future::{poll_fn, Future};
use std::ops::Range;
use std::pin::{pin, Pin};
use std::sync::{Arc, OnceLock, Weak};
use std::task::Poll;
use std::time::Duration;

use futures_util::future::select;
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, watch, Semaphore};
use tokio::time::{timeout_at, Instant};

use super::corrections::Published;
use super::replacements::Matcher;
use super::usage::MAX_HOSTED_PREVIEWS;
use super::{ActiveJob, SegmentState, SegmentedDictation};
use crate::services::polish::{words, Correction, Dispatch, Edit, Evaluation, Language};
use crate::services::transcription_jobs::Newest;
use crate::storage::MAX_TRANSCRIPT_BYTES;
#[cfg(test)]
use consumer::Consumer;
pub(crate) use preview::DraftTag;
pub(super) use preview::Preview;
pub(super) use regular::Regular;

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

impl Draft {
    /// `raw` as a release would correct it if the user stopped now. `None` if no model may get it:
    /// it is empty or too long, it holds a NUL, or its Replacements failed or are too many.
    pub(super) fn of(raw: &str, matcher: &Matcher, limit: usize) -> Option<Self> {
        if raw.len() > MAX_TRANSCRIPT_BYTES || raw.contains('\0') {
            return None;
        }
        let mut text = raw.trim().to_owned();
        let shown = Published::default();
        let writes = matcher.final_with_offsets(&mut text, &[], &shown, &mut None)?;
        let draft = Self { text, writes };
        (draft.fits(limit) && !draft.text.trim().is_empty()).then_some(draft)
    }

    /// Whether a model that takes `limit` bytes may get it.
    fn fits(&self, limit: usize) -> bool {
        self.text.len() <= limit && self.writes.len() <= MAX_DRAFT_WRITES
    }
}

/// What the recording says now. A later one has a higher revision.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DraftRevision {
    pub revision: u64,
    /// `None` takes back what came before: the text is incomplete, or its Replacements are unknown.
    pub draft: Option<Arc<Draft>>,
}

/// The drafts that the speech of one recording makes. It lives exactly as long as they are sent.
pub(super) struct DraftSource(Arc<watch::Sender<DraftRevision>>);

impl DraftSource {
    pub(super) fn new() -> (Self, watch::Receiver<DraftRevision>) {
        let (latest, drafts) = watch::channel(DraftRevision {
            revision: 0,
            draft: None,
        });
        (Self(Arc::new(latest)), drafts)
    }

    pub(super) fn link(&self) -> DraftLink {
        DraftLink(Arc::downgrade(&self.0))
    }
}

/// How the speech reaches its `DraftSource` while there is one. It never keeps the source alive
/// longer than one short step. A draft is made without any lock. It may be taken back while the
/// dictation is locked, so that no answer can be used after the text has changed. The default has no
/// source.
#[derive(Clone, Default)]
pub(super) struct DraftLink(Weak<watch::Sender<DraftRevision>>);

impl DraftLink {
    /// Whether this is still the revision of the text. A revision has one draft at most.
    fn is_at(&self, revision: u64) -> bool {
        self.0
            .upgrade()
            .is_some_and(|latest| latest.borrow().revision == revision)
    }

    /// Takes back the draft, because the text is another one now. Answers the revision of that text.
    pub(super) fn withdraw(&self) -> Option<u64> {
        let latest = self.0.upgrade()?;
        let mut revision = 0;
        latest.send_modify(|now| {
            now.revision += 1;
            now.draft = None;
            revision = now.revision;
        });
        Some(revision)
    }

    /// Makes the draft of `revision`, unless there is newer text by now. There can also be some once
    /// `make` is done, and then its draft is dropped.
    pub(super) fn offer(&self, revision: u64, make: impl FnOnce() -> Option<Draft>) {
        let waits = |now: &DraftRevision| now.revision == revision && now.draft.is_none();
        let is_wanted = |latest: Arc<watch::Sender<DraftRevision>>| {
            let is_wanted = waits(&latest.borrow());
            is_wanted
        };
        if !self.0.upgrade().is_some_and(is_wanted) {
            return;
        }
        let Some(draft) = make().map(Arc::new) else {
            return;
        };
        if let Some(latest) = self.0.upgrade() {
            latest.send_if_modified(|now| {
                let is_wanted = waits(now);
                if is_wanted {
                    now.draft = Some(draft);
                }
                is_wanted
            });
        }
    }
}

/// The last valid answer of a hosted model to a draft of this recording. It stays when the text changes,
/// because the text can come back.
pub(super) struct Accepted {
    draft: Arc<Draft>,
    job_sequence: u64,
    language: Language,
    /// `None` when the model gave the same text back.
    pub(super) edit: Option<Edit>,
}

impl Accepted {
    /// Whether it answers exactly the final `text` of `job`, with the same ranges from Replacements,
    /// under a permission that still holds.
    pub(super) fn answers(&self, job: &ActiveJob, text: &str, writes: &[Range<usize>]) -> bool {
        let ready = job.settings.correction.as_ref().map(|now| &now.ready);
        self.job_sequence == job.job_sequence
            && self.language == Language::for_job(&job.settings)
            && self.draft.text == text
            && self.draft.writes == writes
            && ready.is_some_and(|ready| ready.gets_drafts() && !ready.revoked())
    }
}

/// Who gets the answers beside the release.
#[derive(Clone)]
pub(crate) enum AcceptDraft {
    /// The overlay shows each edit of the draft that is still the latest.
    Preview,
    /// The same, once a test was told of the edit, or of `None` when the model gave the same text back.
    /// The test is told without any lock, on a thread that is there for this alone, and may end the
    /// recording.
    #[cfg(test)]
    Observer(Arc<Observe>),
}

#[cfg(test)]
pub(crate) type Observe = dyn Fn(&DraftRevision, Option<Edit>) + Send + Sync;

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
struct Fence {
    run: Arc<SegmentedDictation>,
    job: ActiveJob,
    correction: Correction,
    newest: Newest,
    is_open: Box<dyn Fn() -> bool + Send + Sync>,
    feed: DraftFeed,
    #[cfg(test)]
    consumer: Consumer,
    preview: Arc<Preview>,
    /// The one place for a request. It is taken only from before a request until that has let go of
    /// the model, so never while somebody takes the result. Closing it ends the drafts.
    turn: Arc<Semaphore>,
}

impl Fence {
    /// Does `work` until it is done, or until the job, the recording, the dictation or the permission
    /// is over.
    async fn guard(
        &self,
        mut canceled: oneshot::Receiver<()>,
        mut ended: Pin<Box<dyn Future<Output = ()> + Send>>,
        work: impl Future,
    ) {
        let mut revoked = pin!(self.correction.ready.ended());
        let mut work = pin!(work);
        poll_fn(|context| {
            let is_over = Pin::new(&mut canceled).poll(context).is_ready()
                || ended.as_mut().poll(context).is_ready()
                || revoked.as_mut().poll(context).is_ready()
                || {
                    let mut state = self.run.state.lock().expect("dictation state lock");
                    SegmentedDictation::register_dispatcher(&mut state, context.waker());
                    !takes_drafts(&state)
                }
                // A newer recording wakes nobody, so whatever comes next finds it here.
                || !(self.newest)();
            if is_over {
                // Dropping `work` drops its request as well.
                return Poll::Ready(());
            }
            work.as_mut().poll(context).map(drop)
        })
        .await;
    }

    /// The order of the locks is that of the final correction: the dictation, the jobs, and then
    /// whatever `check` takes. The signals of the recording and the feed are let go at once.
    fn admits(&self, source: impl Fn() -> bool, check: &dyn Fn() -> bool) -> bool {
        let state = self.run.state.lock();
        state.is_ok_and(|state| self.admits_now(&state, source, check))
    }

    fn admits_now(
        &self,
        state: &SegmentState,
        source: impl Fn() -> bool,
        check: &dyn Fn() -> bool,
    ) -> bool {
        takes_drafts(state)
            && (self.is_open)()
            && (self.newest)()
            && source()
            && self.run.jobs.polish_if_live(&self.job, check)
    }

    /// Whether `now` is still the text of the recording, and nobody has closed the drafts.
    fn is_latest(&self, now: &DraftRevision) -> bool {
        let latest = &self.feed.latest;
        latest.has_changed().is_ok() && *latest.borrow() == *now
    }

    /// Whether an answer to `now` may still be used.
    fn takes_answer(&self, state: &SegmentState, now: &DraftRevision) -> bool {
        let is_permitted = || !self.correction.ready.revoked();
        self.admits_now(state, || self.is_latest(now), &is_permitted)
    }

    /// Keeps the valid answer to `now` for the release, if it may still be used. The dictation stays
    /// locked until the answer is in its place, so no release can have taken that yet.
    fn keep(&self, now: &DraftRevision, language: Language, edit: &Option<Edit>) -> bool {
        let (Some(draft), Ok(mut state)) = (&now.draft, self.run.state.lock()) else {
            return false;
        };
        let sequence = self.job.job_sequence;
        let is_own = (state.job.as_ref()).is_some_and(|job| job.job_sequence == sequence);
        if !is_own || !self.takes_answer(&state, now) {
            return false;
        }
        state.accepted = Some(Accepted {
            draft: draft.clone(),
            job_sequence: sequence,
            language,
            edit: edit.clone(),
        });
        true
    }
}

fn takes_drafts(state: &SegmentState) -> bool {
    SegmentedDictation::accepts_dispatch(state) && !state.interrupted && !state.sealed
}

/// The latest draft and the digest of its text, if it is one to send.
fn worth_sending<'a>(
    latest: &'a DraftRevision,
    limit: usize,
    sent: &[[u8; 32]],
) -> Option<(&'a Draft, [u8; 32])> {
    let draft = latest.draft.as_deref()?;
    if !draft.fits(limit) || words(&draft.text) < MIN_DRAFT_WORDS {
        return None;
    }
    let digest = Sha256::digest(&draft.text).into();
    (!sent.contains(&digest)).then_some((draft, digest))
}

impl SegmentedDictation {
    /// Corrects the drafts of this recording until it ends. Without a permission for drafts this
    /// answers `None`: nothing waits, runs or reads a key. Call it once, right after the job was
    /// admitted, because the final correction replaces the watch that is registered here.
    pub(super) fn correct_drafts(
        self: &Arc<Self>,
        job: &ActiveJob,
        recording: Recording,
        feed: DraftFeed,
        preview: Arc<Preview>,
    ) -> Option<impl Future<Output = ()> + Send> {
        let canceled = self.watch_drafts(job)?;
        let Recording {
            confirmed,
            newest,
            is_open,
            ended,
        } = recording;
        let mut open = feed.latest.clone();
        let fence = Arc::new(Fence {
            run: Arc::clone(self),
            job: job.clone(),
            correction: job.settings.correction.clone()?,
            newest,
            is_open,
            feed,
            #[cfg(test)]
            consumer: Consumer::default(),
            preview,
            turn: Arc::new(Semaphore::new(1)),
        });
        Some(async move {
            let closed = pin!(async move { while open.changed().await.is_ok() {} });
            let sending = pin!(send_drafts(&fence, confirmed));
            fence.guard(canceled, ended, select(closed, sending)).await;
        })
    }

    /// Watches for the end of `job` if a hosted model may get its drafts.
    fn watch_drafts(&self, job: &ActiveJob) -> Option<oneshot::Receiver<()>> {
        let correction = job.settings.correction.as_ref()?;
        if !correction.ready.gets_drafts() {
            return None;
        }
        self.jobs.watch_polish(job).ok()
    }
}

/// Goes on until nothing more may be sent. Whoever polls it ends it before that.
async fn send_drafts(fence: &Arc<Fence>, confirmed: Instant) {
    let Correction {
        ready,
        instructions,
    } = &fence.correction;
    let mut latest = fence.feed.latest.clone();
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
        // Whoever closed it needs the model now, and may not even find it taken for a moment.
        let Ok(turn) = fence.turn.try_acquire() else {
            return;
        };
        let invoked = OnceLock::new();
        let mut evaluation = Evaluation::new(Some(ready), None);
        evaluation.preview();
        evaluation.measure(&settings.usage);
        evaluation.time(&invoked);
        let mut newer = fence.feed.latest.clone();
        let sending = &now;
        evaluation.warn_until(async move {
            let _ = newer.wait_for(|latest| latest != sending).await;
        });
        // A request that has left may finish while newer text waits. Until then only the latest
        // draft may go on.
        let may_go_on = |check: &dyn Fn() -> bool| {
            fence.admits(|| invoked.get().is_some() || fence.is_latest(&now), check)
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
        // The request is over. Whoever takes the result below may wait for the release.
        drop(turn);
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
        let shown = edit
            .as_ref()
            .and_then(|edit| fence.preview.edited(&now, edit.text()));
        if !is_valid || !fence.keep(&now, language, &edit) {
            continue;
        }
        let may_show = match &fence.feed.accept {
            AcceptDraft::Preview => true,
            #[cfg(test)]
            AcceptDraft::Observer(_) => fence.consumer.tell(fence, &now, edit).await,
        };
        if let Some(shown) = shown.filter(|_| may_show) {
            fence.preview.correct(shown);
        }
    }
}

#[cfg(test)]
mod tests;
