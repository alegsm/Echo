//! What the overlay shows of a recording whose drafts a hosted model corrects: all speech so far, and
//! then the edit of exactly that speech. One short job at a time tells the overlay, on a thread for
//! blocking work and without any lock, so whoever is told never holds up the speech or the release.
//! Newer speech replaces what still waits here, so a slow overlay misses versions and never words.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use serde::Serialize;
use tokio::runtime::Handle;
use unicode_segmentation::GraphemeCursor;

use super::{takes_drafts, DraftLink, DraftRevision};
use crate::services::dictation::replacements::{to_utf16, window_start, PREVIEW_RANGES};
use crate::services::dictation::{
    ActiveJob, PartialTranscriptEvent, SegmentPublisher, SegmentState, SegmentedDictation,
};
use crate::services::transcription_jobs::Newest;

/// Each speech takes one ordinal and leaves two free: the next one for its edit, and one for the
/// overlay, which shows the speech again by itself when the permission of that edit ends.
const ORDINALS: u32 = 3;

/// Says that a preview is the whole text of a recording with drafts, and of which text. Only an edit
/// names the activation of the model that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DraftTag {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activation: Option<u64>,
}

/// The latest speech, whether or not the overlay has it yet.
#[derive(Clone)]
struct Base {
    ordinal: u32,
    revision: u64,
    text: String,
    /// Whether it is all of the text of `revision`, cut to the newest words. Only then may an edit of
    /// that text take its place.
    is_whole: bool,
}

#[derive(Default)]
struct Slots {
    /// How many ordinals were given away.
    ordinals: u32,
    /// Of the text now, which may not be staged yet.
    revision: u64,
    /// Whether the text has changed since `base`.
    is_stale: bool,
    base: Option<Base>,
    /// At most two for each piece.
    statuses: VecDeque<PartialTranscriptEvent>,
    speech: Option<PartialTranscriptEvent>,
    edit: Option<PartialTranscriptEvent>,
    /// The last text that the overlay has taken.
    told: Option<u32>,
    is_telling: bool,
}

impl Slots {
    fn next_ordinal(&mut self) -> u32 {
        let ordinal = self.ordinals + 1;
        self.ordinals += ORDINALS;
        ordinal
    }

    /// Speech goes before its edit. An edit goes only while the overlay shows exactly its speech.
    fn next(&mut self) -> Option<PartialTranscriptEvent> {
        if let Some(status) = self.statuses.pop_front() {
            return Some(status);
        }
        if let Some(speech) = self.speech.take() {
            return Some(speech);
        }
        let edit = self.edit.take()?;
        (self.told == Some(edit.ordinal - 1)).then_some(edit)
    }
}

pub(in crate::services::dictation) struct Preview {
    /// The dictation owns this, never the other way round.
    run: Weak<SegmentedDictation>,
    job: ActiveJob,
    source: DraftLink,
    newest: Newest,
    /// Whether the user still records. The end of the drafts alone does not end the speech.
    hears: Box<dyn Fn() -> bool + Send + Sync>,
    publish: SegmentPublisher,
    runtime: Handle,
    slots: Mutex<Slots>,
}

impl Preview {
    pub(in crate::services::dictation) fn new(
        run: &Arc<SegmentedDictation>,
        job: &ActiveJob,
        source: DraftLink,
        newest: Newest,
        hears: impl Fn() -> bool + Send + Sync + 'static,
        publish: SegmentPublisher,
        runtime: Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            run: Arc::downgrade(run),
            job: job.clone(),
            source,
            newest,
            hears: Box::new(hears),
            publish,
            runtime,
            slots: Mutex::default(),
        })
    }

    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().expect("preview slots lock")
    }

    pub(in crate::services::dictation) fn next_ordinal(&self) -> u32 {
        self.slots().next_ordinal()
    }

    /// A whole text of this recording, without its tag.
    pub(in crate::services::dictation) fn event(
        &self,
        ordinal: u32,
        text: String,
        changed_words: Vec<Range<usize>>,
    ) -> PartialTranscriptEvent {
        PartialTranscriptEvent {
            session_id: self.job.request.session_id.clone(),
            job_sequence: self.job.job_sequence,
            dictation_id: self.job.request.intent_id.clone(),
            ordinal,
            text,
            can_correct: Some(true),
            corrections: None,
            changed_words: Some(changed_words),
            status: None,
            draft: None,
        }
    }

    /// The text is another one now, so no edit of the one before it may show any more. Without a
    /// `revision` the drafts are over, and this goes on counting where they ended.
    pub(in crate::services::dictation) fn withdraw(&self, revision: Option<u64>) {
        let mut slots = self.slots();
        slots.revision = revision.unwrap_or(slots.revision + 1);
        slots.is_stale = true;
        slots.edit = None;
    }

    /// Shows `speech` as the text now. Without any, a text that has changed shows the speech before
    /// it once more, because an edit may have taken its place. `is_whole` says whether what then shows
    /// is all of the text now.
    pub(in crate::services::dictation) fn speak(
        self: &Arc<Self>,
        speech: Option<PartialTranscriptEvent>,
        is_whole: bool,
    ) {
        let mut slots = self.slots();
        let speech = speech.or_else(|| {
            let base = slots.base.as_ref().filter(|_| slots.is_stale)?;
            let text = base.text.clone();
            Some(self.event(slots.next_ordinal(), text, Vec::new()))
        });
        let Some(mut speech) = speech else {
            return;
        };
        let revision = slots.revision;
        speech.draft = Some(DraftTag {
            revision,
            activation: None,
        });
        slots.is_stale = false;
        slots.base = Some(Base {
            ordinal: speech.ordinal,
            revision,
            text: speech.text.clone(),
            is_whole,
        });
        slots.edit = None;
        slots.speech = Some(speech);
        self.tell(slots);
    }

    /// Passes on what happened to one piece, in order and beside the text.
    pub(in crate::services::dictation) fn note(self: &Arc<Self>, status: PartialTranscriptEvent) {
        let mut slots = self.slots();
        slots.statuses.push_back(status);
        self.tell(slots);
    }

    /// What the overlay would show of `text`, which a model made of the draft `now`. `None` if it
    /// would look the same, or if the overlay shows another text than that draft or only a part of it.
    pub(super) fn edited(&self, now: &DraftRevision, text: &str) -> Option<PartialTranscriptEvent> {
        let activation = self.job.settings.correction.as_ref()?.ready.activation();
        let base = self.slots().base.clone();
        let base = base.filter(|base| base.is_whole && base.revision == now.revision)?;
        let draft = &now.draft.as_ref()?.text;
        let text = text.trim();
        let cut = window_start(text, &[], 0);
        let tail = &text[cut..];
        if tail.is_empty() || tail.split_whitespace().eq(base.text.split_whitespace()) {
            return None;
        }
        let count = |text: &str| text.split_whitespace().count();
        let is_cut = cut > 0 || count(&base.text) < count(draft);
        let mut changed = changed_words(&base.text, tail, is_cut);
        to_utf16(tail, &mut changed);
        let mut edit = self.event(base.ordinal + 1, tail.to_owned(), changed);
        edit.draft = Some(DraftTag {
            revision: base.revision,
            activation: Some(activation?),
        });
        Some(edit)
    }

    /// Shows `edit` once the overlay has its speech, unless there is newer speech by then.
    pub(super) fn correct(self: &Arc<Self>, edit: PartialTranscriptEvent) {
        if !self.admits(&edit) {
            return;
        }
        let mut slots = self.slots();
        let is_base = |base: &Base| base.ordinal + 1 == edit.ordinal;
        if !slots.is_stale && slots.base.as_ref().is_some_and(is_base) {
            slots.edit = Some(edit);
            self.tell(slots);
        }
    }

    /// Starts the one job that tells the overlay, unless it is under way.
    fn tell(self: &Arc<Self>, mut slots: MutexGuard<'_, Slots>) {
        let is_telling = std::mem::replace(&mut slots.is_telling, true);
        drop(slots);
        if !is_telling {
            let preview = Arc::clone(self);
            self.runtime.spawn_blocking(move || preview.tell_all());
        }
    }

    fn tell_all(&self) {
        loop {
            let event = {
                let mut slots = self.slots();
                let Some(event) = slots.next() else {
                    slots.is_telling = false;
                    return;
                };
                event
            };
            if !self.admits(&event) {
                continue;
            }
            let text = event.status.is_none().then_some(event.ordinal);
            (self.publish)(event);
            if text.is_some() {
                self.slots().told = text;
            }
        }
    }

    /// Whether `event` may still show. The order of the locks is that of `Fence::admits`, and all of
    /// them are let go before anybody is told.
    fn admits(&self, event: &PartialTranscriptEvent) -> bool {
        let Some(run) = self.run.upgrade() else {
            return false;
        };
        let Ok(state) = run.state.lock() else {
            return false;
        };
        let Some(DraftTag {
            revision,
            activation,
        }) = event.draft
        else {
            // A status, which counts beyond the stop.
            return SegmentedDictation::accepts_dispatch(&state)
                && matches!(run.jobs.is_cancelled(&self.job), Ok(false));
        };
        let is_permitted = || {
            let correction = self.job.settings.correction.as_ref();
            activation.is_none() || correction.is_some_and(|now| !now.ready.revoked())
        };
        self.is_open(&state)
            && (activation.is_none() || self.source.is_at(revision))
            && run.jobs.polish_if_live(&self.job, &is_permitted)
            && self.is_latest(event.ordinal - u32::from(activation.is_some()), revision)
    }

    /// Whether the text now is still this speech. It may have changed since whoever asks took the
    /// speech or its edit from its place, and the drafts may be over by then.
    fn is_latest(&self, ordinal: u32, revision: u64) -> bool {
        let slots = self.slots();
        let is_speech = |base: &Base| (base.ordinal, base.revision) == (ordinal, revision);
        !slots.is_stale && slots.base.as_ref().is_some_and(is_speech)
    }

    fn is_open(&self, state: &SegmentState) -> bool {
        takes_drafts(state) && !state.sealed && (self.hears)() && (self.newest)()
    }
}

/// Which words of `after` are in none of the longest common sequences of both. A word that repeats can
/// be matched in more than one way, and it is new only if it is left over in each of them.
fn new_words(before: &[&str], after: &[&str]) -> Vec<bool> {
    let stride = after.len() + 1;
    // The longest one of what follows each pair of places. Both sides are cut to `PREVIEW_WORDS`.
    let mut following = vec![0u16; (before.len() + 1) * stride];
    for i in (0..before.len()).rev() {
        for j in (0..after.len()).rev() {
            let at = i * stride + j;
            following[at] = if before[i] == after[j] {
                1 + following[at + stride + 1]
            } else {
                following[at + stride].max(following[at + 1])
            };
        }
    }
    let longest = following[0];
    let mut is_new = vec![true; after.len()];
    // The longest one of what comes before each word of `after` and before `old`.
    let mut leading = vec![0u16; stride];
    for (i, old) in before.iter().enumerate() {
        let mut diagonal = 0;
        for (j, new) in after.iter().enumerate() {
            let above = leading[j + 1];
            leading[j + 1] = if old == new {
                if diagonal + 1 + following[(i + 1) * stride + j + 1] == longest {
                    is_new[j] = false;
                }
                diagonal + 1
            } else {
                above.max(leading[j])
            };
            diagonal = above;
        }
    }
    is_new
}

/// The words of `after` that are surely not in `before`, as byte ranges in order. Where either text was
/// cut, its first words have lost what they would be compared with.
fn changed_words(before: &str, after: &str, is_cut: bool) -> Vec<Range<usize>> {
    let old: Vec<_> = before.split_whitespace().collect();
    let new: Vec<_> = after.split_whitespace().collect();
    let is_boundary =
        |at| GraphemeCursor::new(at, after.len(), true).is_boundary(after, 0) == Ok(true);
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let (mut extends, mut is_unknown) = (false, is_cut);
    for (word, is_new) in new.iter().zip(new_words(&old, &new)) {
        let start = word.as_ptr() as usize - after.as_ptr() as usize;
        is_unknown &= is_new;
        let is_marked = is_new && !is_unknown && (extends || is_boundary(start));
        let end = start + word.len();
        match ranges.last_mut().filter(|_| extends) {
            Some(range) if is_marked => range.end = end,
            _ if is_marked => ranges.push(start..end),
            _ => {}
        }
        extends = is_marked;
    }
    ranges.drain(..ranges.len().saturating_sub(PREVIEW_RANGES));
    ranges
}
