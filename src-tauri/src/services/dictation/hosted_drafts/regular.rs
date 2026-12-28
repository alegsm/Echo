//! The drafts of a recording that is sent in finished pieces. One task waits for the gesture, joins
//! what speech recognition wrote so far, and sends it until the recording ends.

use std::pin::pin;
use std::sync::Arc;

use futures_util::future::select;
use tokio::sync::{watch, Semaphore};

use super::{send_drafts, Draft, DraftFeed, DraftLink, DraftRevision, DraftSource, Fence, Preview};
use crate::audio::RegularDrafts;
use crate::services::dictation::stitching::{self, strip_edge_ellipses, Origin, Piece};
use crate::services::dictation::{
    ActiveJob, PartialTranscriptEvent, SegmentState, SegmentedDictation,
};

/// What a dictation keeps of its drafts. The default has none.
#[derive(Default)]
pub(in crate::services::dictation) struct Regular {
    /// The recording, until its job is admitted.
    recording: Option<Arc<RegularDrafts>>,
    link: DraftLink,
    /// What the overlay shows if any drafts were started. The pieces that come after the last of them
    /// show there as well.
    pub(in crate::services::dictation) preview: Option<Arc<Preview>>,
    /// The place that each request of the drafts takes, if any were started.
    turn: Option<Arc<Semaphore>>,
    /// Whether the overlay was never shown some piece, because that was too long.
    pub(in crate::services::dictation) lacks_piece: bool,
}

impl Regular {
    /// What the final correction takes and closes, if any drafts were started.
    pub(in crate::services::dictation) fn leave(&mut self) -> Option<Arc<Semaphore>> {
        self.turn.take()
    }
}

impl SegmentState {
    /// Takes back the draft, because the piece `ordinal` was answered or is silent. One without words
    /// right after all others changes no text, so the draft before it stays.
    pub(in crate::services::dictation) fn withdraw_draft(&self, ordinal: u32) {
        let Some(preview) = &self.drafts.preview else {
            return;
        };
        let has_words = (self.results.get(&ordinal))
            .is_some_and(|result| !strip_edge_ellipses(&result.transcript).is_empty());
        if has_words || self.last_of_all() != Some(ordinal) {
            preview.withdraw(self.drafts.link.withdraw());
        }
    }

    /// Tells the overlay `speech`, which is what the pieces have changed. Without any it may have to
    /// show the text before them again.
    pub(in crate::services::dictation) fn speak(&self, speech: Option<PartialTranscriptEvent>) {
        if let Some(preview) = &self.drafts.preview {
            // While a piece is missing the text ends before it. After one that was left out it begins
            // anew.
            let is_whole = self.last_of_all().is_some() && !self.drafts.lacks_piece;
            preview.speak(speech, is_whole);
        }
    }

    /// The last piece that is known, if all before it are known as well. `None` while one is missing,
    /// and for good once one has failed.
    fn last_of_all(&self) -> Option<u32> {
        let answered = self.results.last_key_value().map(|(ordinal, _)| ordinal);
        let last = *answered.max(self.silent_ordinals.last())?;
        // No piece is both, so without a gap these are all numbers up to the last one.
        let known = self.results.len() + self.silent_ordinals.len();
        (self.failures.is_empty() && known == last as usize + 1).then_some(last)
    }

    /// All pieces so far, as they were first answered, if none before the last of them is missing.
    fn original_pieces(&self) -> Option<Vec<Option<Piece>>> {
        self.last_of_all()?;
        let pieces = self.results.iter().map(|(ordinal, result)| {
            Some(Piece {
                origin: Origin::Original(*ordinal),
                result: result.clone(),
                quiet: true,
            })
        });
        Some(pieces.collect())
    }
}

impl SegmentedDictation {
    /// Says that `recording` makes these pieces. Call it before the first of them is submitted.
    pub(crate) fn expect_drafts(&self, recording: Arc<RegularDrafts>) {
        let mut state = self.state.lock().expect("dictation state lock");
        state.drafts.recording = Some(recording);
    }

    /// Notes the `job` that the first piece was admitted with, and starts its drafts if it may have
    /// any. The final correction replaces the watch of the job, so it is registered here and not
    /// when the task first runs.
    pub(in crate::services::dictation) fn start_drafts(
        self: &Arc<Self>,
        state: &mut SegmentState,
        job: ActiveJob,
    ) {
        state.job = Some(job.clone());
        let recording = state.drafts.recording.take();
        let Some(recording) = recording.filter(|recording| recording.is_open()) else {
            return;
        };
        if !super::takes_drafts(state) {
            return;
        }
        let Some(canceled) = self.watch_drafts(&job) else {
            return;
        };
        let (source, latest) = DraftSource::new();
        state.drafts.link = source.link();
        let turn = Arc::new(Semaphore::new(1));
        state.drafts.turn = Some(turn.clone());
        let runtime = recording.runtime().clone();
        let preview = {
            let (newest, publish) = (recording.newest(), self.publish_segment.clone());
            Preview::new(
                self,
                &job,
                source.link(),
                newest,
                recording.hears(),
                publish,
                runtime.clone(),
            )
        };
        state.drafts.preview = Some(preview.clone());
        let run = Arc::clone(self);
        runtime.spawn(async move {
            let Some(correction) = job.settings.correction.clone() else {
                return;
            };
            let (open, ending) = (recording.clone(), recording.clone());
            let fence = Arc::new(Fence {
                run: run.clone(),
                job: job.clone(),
                correction,
                newest: recording.newest(),
                is_open: Box::new(move || open.is_open()),
                feed: DraftFeed {
                    latest: latest.clone(),
                    accept: recording.accept(),
                },
                #[cfg(test)]
                consumer: Default::default(),
                preview,
                turn,
            });
            let work = async {
                // No draft is made before the gesture, but whatever ends the drafts ends this too.
                let Some(confirmed) = recording.confirmed().await else {
                    return;
                };
                let sending = pin!(send_drafts(&fence, confirmed));
                select(sending, pin!(run.join_pieces(&job, &source, latest))).await;
            };
            let ended = Box::pin(async move { ending.ended().await });
            fence.guard(canceled, ended, work).await;
        });
    }

    /// Makes a draft each time the pieces change, and only of the latest ones.
    async fn join_pieces(
        &self,
        job: &ActiveJob,
        source: &DraftSource,
        mut latest: watch::Receiver<DraftRevision>,
    ) {
        let link = source.link();
        loop {
            let revision = latest.borrow_and_update().revision;
            link.offer(revision, || self.draft_so_far(job));
            if latest.changed().await.is_err() {
                return;
            }
        }
    }

    /// The text that a release would correct if no more were said and nothing were repaired.
    fn draft_so_far(&self, job: &ActiveJob) -> Option<Draft> {
        let pieces = self.state.lock().ok()?.original_pieces()?;
        let (text, _) = stitching::assemble_within_limit(pieces)?;
        let limit = job.settings.correction.as_ref()?.ready.text_limit();
        Draft::of(&text.text, self.replacements.get()?, limit)
    }
}
