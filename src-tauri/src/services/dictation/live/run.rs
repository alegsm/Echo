//! One recording that is sent while the user speaks, as part of its dictation. It is one unit of
//! provider work: release waits for it like for any piece, and shares everything after it.

use std::future::Future;
use std::ops::Range;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{select, Either};
use serde::Serialize;
use tokio::runtime::Handle;
use tokio::time::{timeout_at, Instant};

use super::preview::Snapshot;
use super::shown::Shown;
use super::{Confirmation, LiveControl, LiveFailure, LiveQueue, LiveSession, LiveStep};
use crate::providers::live::LiveAdapter;
use crate::services::credentials::polish::KeyRef;
use crate::services::dictation::hosted_drafts::{
    AcceptDraft, Draft, DraftFeed, DraftSource, DraftTag, Preview, Recording,
};
use crate::services::dictation::replacements::Matcher;
use crate::services::dictation::{
    ActiveJob, FrozenJobSettings, SegmentPublisher, SegmentedDictation, SttJobError,
    SttJobErrorCode,
};
use crate::services::transcription_jobs::{job_canceled, Newest};

/// The overlay redraws no more often than this.
const PREVIEW_EVERY: Duration = Duration::from_millis(100);

/// A whole new preview for the overlay. It replaces the one before it.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LivePreviewEvent {
    /// Tells this payload from a finished piece, which has no such field.
    pub live: bool,
    pub session_id: String,
    pub job_sequence: u64,
    pub dictation_id: String,
    pub ordinal: u32,
    pub text: String,
    /// Half-open UTF-16 ranges of the words Replacements changed, or a hosted model.
    pub changed_words: Vec<Range<usize>>,
    /// Present while a hosted model may correct the drafts of this recording.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<DraftTag>,
}

pub(crate) type LivePublisher = Arc<dyn Fn(LivePreviewEvent) + Send + Sync>;

pub(crate) struct LiveRun {
    pub adapter: Box<dyn LiveAdapter>,
    pub confirmation: Confirmation,
    pub queue: LiveQueue,
    /// Frozen when the recording started.
    pub route: Arc<FrozenJobSettings>,
    /// The address and the epoch in memory of the key that was marked as saved when the recording
    /// started, if one was. Only a key that still has both may be sent. This does not say which
    /// key it is: Echo cannot see that another program replaced one it had not read yet.
    pub saved_key: Option<KeyRef>,
    pub replacements: Arc<Matcher>,
    /// Runs once the key press is known to dictate, before the job is admitted.
    pub confirmed: Box<dyn FnOnce() + Send>,
    pub newest: Newest,
    pub publish: LivePublisher,
    /// Takes the answers of a hosted model that may get the drafts of this recording. Without it
    /// there are none. The app gives none yet.
    pub drafts: Option<AcceptDraft>,
    pub runtime: Handle,
}

/// What a dictation keeps of its live run.
pub(crate) struct Stream {
    control: LiveControl,
    result: Option<Heard>,
}

struct Heard {
    text: String,
    key: Option<KeyRef>,
}

impl Stream {
    pub(crate) fn cancel(&self) {
        self.control.cancel();
    }

    /// Tells the capture that nobody waits for more of this recording.
    pub(crate) fn end_capture(&self) {
        self.control.end_capture();
    }

    /// Whether the recording lacks a part of what the user said.
    pub(crate) fn lost_audio(&self) -> bool {
        self.control.lost_audio()
    }

    /// The whole text of the dictation and the key that was accepted for it.
    pub(crate) fn text(&self) -> Option<(String, Option<KeyRef>)> {
        let heard = self.result.as_ref()?;
        Some((heard.text.clone(), heard.key))
    }
}

/// How the words reach the overlay. With drafts they go through `preview`.
struct Overlay {
    publish: LivePublisher,
    preview: Option<Arc<Preview>>,
}

/// Tells the overlay of a recording with drafts what it reads of any other live one.
fn in_drafts(publish: LivePublisher) -> SegmentPublisher {
    Arc::new(move |event| {
        publish(LivePreviewEvent {
            live: true,
            session_id: event.session_id,
            job_sequence: event.job_sequence,
            dictation_id: event.dictation_id,
            ordinal: event.ordinal,
            text: event.text,
            changed_words: event.changed_words.unwrap_or_default(),
            draft: event.draft,
        });
    })
}

/// Lets `drafts` run while `speech` does and drops them with it. Their end changes nothing for it.
async fn beside<T>(speech: impl Future<Output = T>, drafts: impl Future<Output = ()>) -> T {
    match select(pin!(speech), pin!(drafts)).await {
        Either::Left((heard, _)) => heard,
        Either::Right(((), speech)) => speech.await,
    }
}

impl SegmentedDictation {
    /// Sends this dictation live. Call it once, before anything is submitted.
    pub(crate) fn stream(self: &Arc<Self>, live: LiveRun) {
        let runtime = live.runtime.clone();
        let mut state = self.state.lock().expect("dictation state lock");
        state.stream = Some(Stream {
            control: live.queue.control(),
            result: None,
        });
        state.pending += 1;
        drop(state);
        let run = Arc::clone(self);
        runtime.spawn(async move {
            let outcome = run.converse(live).await;
            run.end_stream(outcome);
        });
    }

    /// Whether the provider still has this dictation, so that a newer recording ends it.
    pub(crate) fn is_streaming(&self) -> bool {
        let state = self.state.lock().expect("dictation state lock");
        state.stream.is_some() && state.fallback.is_none()
    }

    /// Whether it was sent while the user spoke. That stays so when the local model finishes it.
    pub(crate) fn began_live(&self) -> bool {
        let state = self.state.lock().expect("dictation state lock");
        state.stream.is_some()
    }

    /// The order is fixed: the gesture, the job, capacity, the key, the socket.
    async fn converse(self: &Arc<Self>, live: LiveRun) -> Result<Heard, SttJobError> {
        let LiveRun {
            adapter,
            confirmation,
            mut queue,
            saved_key,
            replacements,
            confirmed,
            newest,
            publish,
            drafts,
            ..
        } = live;
        let failed = |failure: LiveFailure| self.provider.live_error(failure.code());
        if !queue.until(confirmation).await.map_err(failed)? {
            return Err(job_canceled());
        }
        let confirmed_at = Instant::now();
        confirmed();
        let job = self.admit_live(newest.clone())?;
        let mut preview = None;
        let drafts = drafts.and_then(|accept| {
            // Without the rules of this recording nobody knows what its release would write. Rules
            // that change nothing are known.
            if !Arc::ptr_eq(self.replacements.get()?, &replacements) {
                return None;
            }
            let (control, ending, hearing) = (queue.control(), queue.control(), queue.control());
            let (source, latest) = DraftSource::new();
            let shown = Preview::new(
                self,
                &job,
                source.link(),
                newest.clone(),
                move || hearing.records(),
                in_drafts(publish.clone()),
                Handle::current(),
            );
            let recording = Recording {
                confirmed: confirmed_at,
                newest,
                is_open: Box::new(move || control.records()),
                ended: Box::pin(async move { ending.ended().await }),
            };
            #[cfg(test)]
            let latest = queue.fed.take().unwrap_or(latest);
            let feed = DraftFeed { latest, accept };
            let drafts = self.correct_drafts(&job, recording, feed, shown.clone())?;
            queue.drafts = source.link();
            preview = Some(shown);
            Some(async move {
                drafts.await;
                drop(source);
            })
        });
        let overlay = Overlay { publish, preview };
        let speech = self.hear(&job, adapter, queue, saved_key, overlay);
        match drafts {
            Some(drafts) => beside(speech, drafts).await,
            None => speech.await,
        }
    }

    /// The rest of that order, and then the text.
    async fn hear(
        self: &Arc<Self>,
        job: &ActiveJob,
        adapter: Box<dyn LiveAdapter>,
        queue: LiveQueue,
        saved_key: Option<KeyRef>,
        overlay: Overlay,
    ) -> Result<Heard, SttJobError> {
        let failed = |failure: LiveFailure| self.provider.live_error(failure.code());
        let capacity = self.wait_for_capacity(|| self.jobs.provider_permit());
        let Some(_permit) = queue.until(capacity).await.map_err(failed)? else {
            return Err(job_canceled());
        };
        let settings = job.settings.for_recognition();
        let key = self.provider.live_key(settings, saved_key);
        let key = queue.until(key).await.map_err(failed)??;
        let provider = Arc::clone(&self.provider);
        let control = queue.control();
        let usage = job.settings.usage.clone();
        let debug_log = job.settings.diagnostics;
        let (session, task) = queue.start(adapter, key, debug_log, usage, move |key| {
            provider.refuse_key(key);
        });
        Handle::current().spawn(task);
        self.preview_until_finished(job, session, &control, overlay)
            .await
            .or_else(|failure| match failure {
                // A recording without words ends like one sent in pieces.
                LiveFailure::Silence => Ok(Heard {
                    text: String::new(),
                    key: None,
                }),
                failure => Err(failed(failure)),
            })
    }

    fn admit_live(&self, newest: Newest) -> Result<ActiveJob, SttJobError> {
        let mut state = self.state.lock().expect("dictation state lock");
        if !Self::accepts_dispatch(&state) {
            return Err(job_canceled());
        }
        let job = (self.start_job)(&self.request)?;
        self.jobs.only_while_newest(&job, newest);
        state.job = Some(job.clone());
        Ok(job)
    }

    async fn preview_until_finished(
        &self,
        job: &ActiveJob,
        mut session: LiveSession,
        control: &LiveControl,
        overlay: Overlay,
    ) -> Result<Heard, LiveFailure> {
        let mut shown = Shown::default();
        let mut next = 0;
        let mut due = Instant::now();
        let finished = loop {
            // The result never waits for a preview.
            if let Ok(finished) = timeout_at(due, session.finished()).await {
                break finished;
            }
            let snapshot = match session.next().await {
                LiveStep::Finished(finished) => break finished,
                LiveStep::Preview(snapshot) => snapshot,
            };
            if self.show(job, control, &mut shown, &snapshot, next, &overlay) {
                next += 1;
                due = Instant::now() + PREVIEW_EVERY;
            }
            if let Some(revision) = snapshot.revision {
                let draft = || self.draft(job, &snapshot.preview.text);
                session.previews.drafts.offer(revision, draft);
            }
        }?;
        Ok(Heard {
            text: finished.text.trim().to_owned(),
            key: Some(finished.key),
        })
    }

    /// The draft of all text so far, not of what the overlay shows.
    fn draft(&self, job: &ActiveJob, raw: &str) -> Option<Draft> {
        let limit = job.settings.correction.as_ref()?.ready.text_limit();
        Draft::of(raw, self.replacements.get()?, limit)
    }

    /// Answers whether it told the overlay. After the stop the preview stays as it is.
    fn show(
        &self,
        job: &ActiveJob,
        control: &LiveControl,
        shown: &mut Shown,
        snapshot: &Snapshot,
        ordinal: u32,
        overlay: &Overlay,
    ) -> bool {
        let (text, changed_words) = shown.snapshot(self.active_matcher(), &snapshot.preview);
        if ordinal == 0 && text.trim().is_empty() {
            return false;
        }
        let state = self.state.lock().expect("dictation state lock");
        if !Self::accepts_dispatch(&state) || control.stopped().is_some() {
            return false;
        }
        if let Some(preview) = &overlay.preview {
            drop(state);
            preview.withdraw(snapshot.revision);
            let speech = preview.event(preview.next_ordinal(), text, changed_words);
            preview.speak(Some(speech), true);
            return true;
        }
        self.jobs.publish_if_live(job, || {
            (overlay.publish)(LivePreviewEvent {
                live: true,
                session_id: self.request.session_id.clone(),
                job_sequence: job.job_sequence,
                dictation_id: self.request.intent_id.clone(),
                ordinal,
                text,
                changed_words,
                draft: None,
            });
        });
        true
    }

    /// Settles the one unit of provider work, once. A failure moves the recording to the local
    /// model where it has one, and ends it otherwise.
    fn end_stream(&self, outcome: Result<Heard, SttJobError>) {
        let mut state = self.state.lock().expect("dictation state lock");
        state.pending -= 1;
        let job = state.job.clone();
        let revoked = job
            .as_ref()
            .is_some_and(|job| self.jobs.is_cancelled(job).unwrap_or(true));
        let canceled = matches!(&outcome, Err(error) if error.code == SttJobErrorCode::JobCanceled);
        if revoked || canceled {
            state.canceled = true;
            state.accepted = None;
            self.provider.retire();
            Self::wake_dispatchers(&mut state);
        } else if Self::accepts_dispatch(&state) {
            match outcome {
                Ok(heard) => {
                    let stream = state.stream.as_mut().expect("this live run");
                    let stopped = stream.control.stopped();
                    stream.result = Some(heard);
                    state.provider_ms = stopped.map_or(0, |stop| stop.elapsed().as_millis());
                }
                Err(error) => {
                    let failed = Some(Err(error.clone()));
                    let replaced = job
                        .filter(|job| job.settings.has_fallback())
                        .is_some_and(|job| self.replace_provider(&job, &mut state, &failed));
                    if !replaced {
                        state.error = Some(error);
                        state.accepted = None;
                        self.provider.retire();
                        Self::wake_dispatchers(&mut state);
                        if let Some(stream) = &state.stream {
                            stream.end_capture();
                        }
                    }
                }
            }
        }
        self.cleanup_canceled(&state);
        let _ = self.changed.try_send(());
    }
}
