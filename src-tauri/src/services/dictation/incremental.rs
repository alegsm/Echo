//! One capture owns its source, inference future and outcomes. Only original
//! STT pieces enter stitching. Model output is used solely for display/commit.
use super::{
    corrections::{Corrections, Window, Winner},
    replacements::window_start,
    stitching, *,
};
use crate::services::polish::{
    words, Evaluation, Language, Local, Measured, Report, Skip, MAX_BYTES, MIN_WORDS,
};
use crate::storage::MAX_TRANSCRIPT_BYTES;
use std::{collections::VecDeque, ops::Range, sync::Weak, task::Poll, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time,
};
use unicode_segmentation::GraphemeCursor;

struct Source {
    raw: String,
    spans: Vec<Span>,
    text: String,
    winners: VecDeque<Winner>,
    gaps: Vec<Range<usize>>,
    protected: bool,
}

#[derive(PartialEq, Eq)]
struct Anchor {
    parts: Vec<(Origin, Range<usize>)>,
    raw: String,
    input: String,
    winners: Vec<Winner>,
}

const LIVE_WORDS: usize = 12;
const GROUP_WORDS: usize = 60;

struct Unit {
    range: Range<usize>,
    // Cumulative letter-bearing words through the end of this unit.
    total: usize,
}

impl Source {
    fn new(
        raw: String,
        spans: Vec<Span>,
        gaps: Vec<Range<usize>>,
        matcher: Option<&Matcher>,
    ) -> Self {
        let bounded = raw.len() <= MAX_TRANSCRIPT_BYTES;
        let mapped = matcher
            .filter(|_| bounded)
            .and_then(|m| m.mapped(&raw, &gaps));
        let protected = bounded && (matcher.is_none() || mapped.is_some());
        let (text, winners, gaps) = mapped.unwrap_or_else(|| (raw.clone(), VecDeque::new(), gaps));
        Self {
            raw,
            spans,
            text,
            winners,
            gaps,
            protected,
        }
    }

    // At a write boundary, use the edge outside the write. No request can
    // start or end inside a winning write, even an identity replacement.
    fn raw_at(&self, at: usize) -> Option<usize> {
        let n = self.winners.partition_point(|w| w.output.end <= at);
        if let Some(next) = self.winners.get(n) {
            return next
                .raw
                .start
                .checked_sub(next.output.start.checked_sub(at)?);
        }
        self.raw.len().checked_sub(self.text.len().checked_sub(at)?)
    }

    fn rendered_at(&self, at: usize) -> Option<usize> {
        let n = self.winners.partition_point(|w| w.raw.end <= at);
        if let Some(next) = self.winners.get(n) {
            return next
                .output
                .start
                .checked_sub(next.raw.start.checked_sub(at)?);
        }
        self.text.len().checked_sub(self.raw.len().checked_sub(at)?)
    }

    fn anchor(&self, range: Range<usize>) -> Option<Anchor> {
        let start = self.raw_at(range.start)?;
        let end = self.raw_at(range.end)?;
        let first = self.spans.partition_point(|s| s.raw.end <= start);
        let parts = self.spans[first..]
            .iter()
            .take_while(|s| s.raw.start < end)
            .map(|s| {
                (
                    s.origin,
                    s.offset + start.saturating_sub(s.raw.start)
                        ..s.offset + (end.min(s.raw.end) - s.raw.start),
                )
            })
            .collect();
        let i = self
            .winners
            .partition_point(|w| w.output.end <= range.start);
        let winners = self
            .winners
            .range(i..)
            .take_while(|w| w.output.start < range.end)
            .map(|w| Winner {
                raw: w.raw.start - start..w.raw.end - start,
                output: w.output.start - range.start..w.output.end - range.start,
            })
            .collect();
        Some(Anchor {
            parts,
            raw: self.raw.get(start..end)?.to_owned(),
            input: self.text.get(range)?.to_owned(),
            winners,
        })
    }

    fn locate(&self, anchor: &Anchor) -> Option<Range<usize>> {
        let (origin, local) = anchor.parts.first()?;
        // Repairs consume two ordinals. Whole recovery has a single span.
        let ordinal = |origin| match origin {
            Origin::Original(i) | Origin::Repair(i) => i,
            Origin::Whole => 0,
        };
        let first = self
            .spans
            .partition_point(|s| ordinal(s.origin) < ordinal(*origin));
        let span = self.spans[first..]
            .iter()
            .take_while(|s| s.origin == *origin)
            .find(|s| (s.offset..s.offset + s.raw.len()).contains(&local.start))?;
        let raw = span.raw.start + local.start.checked_sub(span.offset)?;
        if raw >= span.raw.end {
            return None;
        }
        let at = self.rendered_at(raw)?;
        let range = at..at + anchor.input.len();
        if self.text.get(range.clone())? != anchor.input {
            return None;
        }
        (self.anchor(range.clone())? == *anchor).then_some(range)
    }

    fn safe(&self, at: usize) -> bool {
        self.raw_at(at).is_some()
            && GraphemeCursor::new(at, self.text.len(), true).is_boundary(&self.text, 0) == Ok(true)
    }

    fn boundary(&self, end: usize) -> bool {
        self.text[..end].ends_with(['.', '!', '?', '。', '！', '？'])
            || self.raw_at(end).is_some_and(|raw| {
                let i = self.spans.partition_point(|s| s.raw.end < raw);
                self.spans
                    .get(i)
                    .is_some_and(|s| s.raw.end == raw && s.quiet)
            })
    }

    fn plan(
        &self,
        local: &Local,
        language: Language,
        book: &[Attempt],
        final_pass: bool,
    ) -> VecDeque<Range<usize>> {
        let mut requests = VecDeque::new();
        let mut cursor = 0;
        for attempt in book {
            self.plan_gap(
                cursor..attempt.range.start,
                local,
                language,
                final_pass,
                &mut requests,
            );
            cursor = attempt.range.end;
        }
        self.plan_gap(
            cursor..self.text.len(),
            local,
            language,
            final_pass,
            &mut requests,
        );
        requests
    }

    fn plan_gap(
        &self,
        gap: Range<usize>,
        local: &Local,
        language: Language,
        final_pass: bool,
        requests: &mut VecDeque<Range<usize>>,
    ) {
        if gap.is_empty() {
            return;
        }
        let mut units: Vec<Unit> = Vec::new();
        let mut total = 0;
        for word in self.text[gap.clone()].split_whitespace() {
            let start = word.as_ptr() as usize - self.text.as_ptr() as usize;
            let end = start + word.len();
            total += words(word);
            if let Some(previous) = units.last_mut() {
                if !self.safe(start) || !self.safe(previous.range.end) {
                    previous.range.end = end;
                    previous.total = total;
                    continue;
                }
            }
            units.push(Unit {
                range: start..end,
                total,
            });
        }
        if !final_pass
            && gap.end == self.text.len()
            && units.last().is_some_and(|u| !self.boundary(u.range.end))
        {
            // Keep the incomplete Valley unit for the next seam.
            units.pop();
        }
        let min = if final_pass { MIN_WORDS } else { LIVE_WORDS };
        let mut first = 0;
        while first < units.len() && (final_pass || requests.len() < MAX_SEGMENTS) {
            let start = units[first].range.start;
            let before = if first == 0 {
                0
            } else {
                units[first - 1].total
            };
            let rest = &units[first..];
            if !self.safe(start) || rest[0].range.len() > MAX_BYTES {
                first += 1;
                continue;
            }
            let remaining = rest.last().unwrap().total - before;
            let limit = if final_pass && remaining < GROUP_WORDS + MIN_WORDS {
                remaining
            } else {
                GROUP_WORDS
            };
            let available = rest
                .partition_point(|u| u.range.end - start <= MAX_BYTES && u.total - before <= limit)
                .max(1);
            let fits = |u: &Unit| local.fits(&self.text[start..u.range.end], language);
            let n = if fits(&rest[available - 1]) {
                available
            } else {
                rest[..available].partition_point(fits)
            };
            if n == 0 {
                first += 1;
                continue;
            }
            let mut stop = n;
            let end = rest.last().unwrap();
            let tail = end.total - rest[n - 1].total;
            if final_pass && tail < MIN_WORDS && n < rest.len() {
                // Move whole units from the left until both sides qualify.
                let split = rest[..n].partition_point(|u| end.total - u.total >= MIN_WORDS);
                if split > 0
                    && rest[split - 1].total - before >= MIN_WORDS
                    && local.fits(&self.text[rest[split].range.start..end.range.end], language)
                {
                    stop = split;
                }
            }
            // Ignore short false stops. Prefer a late sentence or quiet end
            // unless that would strand an otherwise attachable short tail.
            if let Some(i) = rest[..stop].iter().rposition(|u| {
                u.total - before >= 30
                    && (end.total - u.total >= LIVE_WORDS || u.total == end.total)
                    && self.boundary(u.range.end)
            }) {
                stop = i + 1;
            }
            let last = &rest[stop - 1];
            if last.total - before >= min && self.safe(last.range.end) {
                if requests.len() == MAX_SEGMENTS {
                    requests.pop_front();
                }
                requests.push_back(start..last.range.end);
            }
            first += stop;
        }
    }
}

struct Attempt {
    anchor: Arc<Anchor>,
    range: Range<usize>,
    output: Option<String>,
    report: Report,
}

/// What a planned correction is for.
#[derive(Clone, Copy)]
enum Turn {
    /// The draft of this generation. It starts only while that is still the newest one.
    Preview(usize),
    /// The final text, which waits until this moment.
    Release(time::Instant),
}

struct Pending {
    anchor: Arc<Anchor>,
    work: Pin<Box<dyn Future<Output = (Option<String>, Report)> + Send>>,
}

impl Pending {
    fn new(
        owner: &Arc<SegmentedDictation>,
        job: &ActiveJob,
        local: Local,
        anchor: Anchor,
        turn: Turn,
    ) -> Self {
        let (generation, release) = match turn {
            Turn::Preview(generation) => (Some(generation), None),
            Turn::Release(deadline) => (None, Some(deadline)),
        };
        let owner = Arc::downgrade(owner);
        let job = job.clone();
        let anchor = Arc::new(anchor);
        let input = anchor.clone();
        let work = Box::pin(async move {
            let started = std::sync::atomic::AtomicBool::new(false);
            let fence = |check: &dyn Fn() -> bool| {
                let Some(owner) = owner.upgrade() else {
                    return false;
                };
                let Ok(state) = owner.state.lock() else {
                    return false;
                };
                if !SegmentedDictation::accepts_chunk(&state) || local.revoked() {
                    return false;
                }
                if !started.load(std::sync::atomic::Ordering::Relaxed)
                    && generation.is_some_and(|g| state.live.sealed || state.live.generation != g)
                {
                    return false;
                }
                // The first check notes the request, which needs no job registry. A preview that is
                // abandoned takes this same state, so it is noted before that or never.
                let live = owner.jobs.polish_if_live(&job, &|| true) && check();
                started.store(live, std::sync::atomic::Ordering::Relaxed);
                live
            };
            let writes = input.winners.iter().map(|w| w.output.clone()).collect();
            local
                .evaluate(
                    &input.input,
                    writes,
                    Language::for_job(&job.settings),
                    &fence,
                    Measured {
                        usage: &job.settings.usage,
                        release,
                    },
                )
                .await
        });
        Self { anchor, work }
    }
}

#[derive(Default)]
struct Session {
    book: Vec<Attempt>,
    pending: Option<Pending>,
    displayed: Option<Display>,
    canceled: Option<oneshot::Receiver<()>>,
    last: Option<Report>,
}

impl Session {
    fn rebase(&mut self, source: &Source) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| source.locate(&p.anchor).is_none())
        {
            self.pending = None;
        }
        let mut size = source.text.len();
        self.book.retain_mut(|attempt| {
            let Some(at) = source.locate(&attempt.anchor) else {
                return false;
            };
            if let Some(output) = &attempt.output {
                let updated = size + output.len() - at.len();
                if updated > MAX_TRANSCRIPT_BYTES {
                    attempt.output = None;
                } else {
                    size = updated;
                }
            }
            attempt.range = at;
            true
        });
        self.book.sort_by_key(|a| a.range.start);
    }

    fn record(&mut self, source: &Source, (mut output, report): (Option<String>, Report)) -> bool {
        let pending = self.pending.take().expect("one active pass");
        let Some(range) = source.locate(&pending.anchor) else {
            return false;
        };
        if report.aborted() {
            return false;
        }
        self.last = Some(report);
        if report.busy() {
            return true;
        }
        let size = self.book.iter().fold(source.text.len(), |n, a| {
            a.output
                .as_ref()
                .map_or(n, |edit| n + edit.len() - a.range.len())
        });
        if output
            .as_ref()
            .is_some_and(|edit| size + edit.len() - range.len() > MAX_TRANSCRIPT_BYTES)
        {
            output = None;
        }
        let index = self.book.partition_point(|a| a.range.start < range.start);
        self.book.insert(
            index,
            Attempt {
                range,
                anchor: pending.anchor,
                output,
                report,
            },
        );
        false
    }
}

struct Applied {
    input: Range<usize>,
    output: Range<usize>,
}

struct Display {
    source: Arc<Source>,
    text: String,
    cut: usize,
    applied: Vec<Applied>,
    ordinal: u32,
}

impl Display {
    fn new(source: Arc<Source>, book: &[Attempt], ordinal: u32) -> Self {
        let mut text = String::new();
        let mut applied = Vec::new();
        let mut cursor = 0;
        for a in book {
            let Some(output) = &a.output else {
                continue;
            };
            text.push_str(&source.text[cursor..a.range.start]);
            let start = text.len();
            text.push_str(output);
            applied.push(Applied {
                input: a.range.clone(),
                output: start..text.len(),
            });
            cursor = a.range.end;
        }
        text.push_str(&source.text[cursor..]);
        let cut = window_start(&text, &source.gaps, 0);
        Self {
            source,
            text,
            cut,
            applied,
            ordinal,
        }
    }

    fn tail(&self) -> &str {
        &self.text[self.cut..]
    }

    // A prior correction can shift either window, but no word inside its
    // output can stand in for a source word.
    fn visible_offset(&self, input: Range<usize>) -> Option<usize> {
        let i = self.applied.partition_point(|a| a.input.end <= input.start);
        if self
            .applied
            .get(i)
            .is_some_and(|a| a.input.start < input.end)
        {
            return None;
        }
        let start = self.applied[..i]
            .last()
            .map_or(input.start, |a| a.output.end + (input.start - a.input.end));
        (start >= self.cut).then_some(start)
    }

    fn window(&self, cut: usize) -> Window<'_> {
        Window {
            raw: &self.source.raw,
            text: &self.source.text[cut..],
            winners: &self.source.winners,
            cut,
            base: 0,
        }
    }

    // With an unchanged raw prefix and frozen greedy matcher, only a write
    // extending past the old end can supersede a previously displayed winner.
    // Snapshot its exact old suffix, accounting for both cuts independently.
    fn appended(
        &self,
        old: &Self,
        input: Range<usize>,
        accepted: Option<&str>,
    ) -> Option<(Corrections, usize)> {
        let raw = self.source.raw_at(input.start)?;
        let mut base = Published::default();
        let mut from = 0;
        if raw < old.source.raw.len() {
            let start = old.source.rendered_at(raw)?;
            let offset = old.visible_offset(start..old.source.text.len())?;
            if offset > old.cut && !old.text[..offset].ends_with(char::is_whitespace) {
                return None;
            }
            base.snapshot(old.ordinal, &old.window(start));
            from = old.text[old.cut..offset].encode_utf16().count();
        }
        let all = &self.source.winners;
        let first = all
            .partition_point(|w| w.raw.end <= old.source.raw.len() || w.output.end <= input.start);
        let winners = all
            .range(first..)
            .take_while(|w| w.output.end <= input.end)
            .cloned()
            .collect();
        let window = Window {
            raw: &self.source.raw,
            text: &self.source.text[input.clone()],
            winners: &winners,
            cut: input.start,
            base: 0,
        };
        let offsets = base.replacements(&window, 0);
        let edits = match accepted {
            Some(text) => base.compose(window.text, text, offsets.as_ref())?,
            None => offsets?,
        };
        Some((edits, from))
    }

    fn corrections(&self, previous: Option<&Self>, final_pass: bool) -> Corrections {
        let tail_start = if final_pass {
            self.text[..self.cut].encode_utf16().count()
        } else {
            0
        };
        let mut result = Corrections::silent(previous.map(|p| p.ordinal), tail_start);
        let Some(old) = previous else {
            if self.applied.is_empty() && !final_pass {
                return Published::default()
                    .replacements(&self.window(self.cut), 0)
                    .unwrap_or(result);
            }
            return result;
        };
        if self.tail() == old.tail() {
            return result;
        }
        // Existing replacement offsets also cover a final write spanning the
        // release boundary. Only a proven unchanged raw prefix may supply them.
        let prefix = self.source.raw.starts_with(&old.source.raw)
            && old
                .source
                .spans
                .iter()
                .zip(&self.source.spans)
                .all(|(a, b)| a.origin == b.origin && a.raw == b.raw && a.offset == b.offset)
            && old.source.spans.len() <= self.source.spans.len();
        let all = &self.source.winners;
        let first = if prefix {
            all.partition_point(|w| w.raw.end <= old.source.raw.len())
        } else {
            all.len()
        };
        let mut winners = all.range(first..).peekable();
        // Walk in destination order. Writes inside a model pass are composed
        // with its returned words, never highlighted a second time.
        for applied in self.applied.iter().map(Some).chain([None]) {
            let end = applied.map_or(self.source.text.len(), |a| a.input.start);
            while let Some(winner) = winners.next_if(|w| w.output.end <= end) {
                let Some(start) = self.visible_offset(winner.output.clone()) else {
                    continue;
                };
                if let Some((edits, from)) = self.appended(old, winner.output.clone(), None) {
                    result.extend(
                        edits,
                        from,
                        self.text[self.cut..start].encode_utf16().count(),
                    );
                }
            }
            let Some(applied) = applied else { break };
            if applied.output.start < self.cut {
                continue;
            }
            let accepted = &self.text[applied.output.clone()];
            let to = self.text[self.cut..applied.output.start]
                .encode_utf16()
                .count();
            if prefix
                && self
                    .source
                    .raw_at(applied.input.end)
                    .is_some_and(|end| end > old.source.raw.len())
            {
                if let Some((edits, from)) =
                    self.appended(old, applied.input.clone(), Some(accepted))
                {
                    result.extend(edits, from, to);
                }
                continue;
            }
            let Some(anchor) = self.source.anchor(applied.input.clone()) else {
                continue;
            };
            let Some(range) = old.source.locate(&anchor) else {
                continue;
            };
            let Some(offset) = old.visible_offset(range) else {
                continue;
            };
            let mut base = Published::default();
            base.append(old.ordinal, &anchor.input);
            if let Some(changes) = base.compose(&anchor.input, accepted, None) {
                result.extend(
                    changes,
                    old.text[old.cut..offset].encode_utf16().count(),
                    to,
                );
            }
        }
        result
    }
}

#[derive(Default)]
pub(super) struct Live {
    sealed: bool,
    generation: usize,
    worker: Option<Worker>,
}

struct Worker {
    changed: mpsc::Sender<()>,
    take: oneshot::Sender<()>,
    session: oneshot::Receiver<Session>,
}

impl Live {
    pub(super) fn wake(&self) {
        if let Some(worker) = &self.worker {
            let _ = worker.changed.try_send(());
        }
    }

    /// Drops the worker with its text and corrections. The new generation keeps it from
    /// publishing or sending anything it had already prepared.
    pub(super) fn abandon(&mut self) {
        self.worker = None;
        self.generation += 1;
    }

    pub(super) fn seal(&mut self) {
        self.sealed = true;
        self.wake();
    }
}

enum Event {
    Changed,
    Done((Option<String>, Report)),
    Revoke,
    Transfer,
    Cancel,
}

struct Snapshot {
    pieces: Vec<Option<Piece>>,
    generation: usize,
    gaps: bool,
    sealed: bool,
}

impl SegmentedDictation {
    pub(crate) fn seal_preview(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.live.seal();
        }
    }

    pub(super) fn notify_local(
        self: &Arc<Self>,
        job: &ActiveJob,
        state: &mut SegmentState,
        local: Local,
    ) {
        if state.live.sealed || state.sealed {
            return;
        }
        let before = state.next_published_ordinal;
        while state.results.contains_key(&state.next_published_ordinal)
            || state.failures.contains(&state.next_published_ordinal)
            || state
                .silent_ordinals
                .contains(&state.next_published_ordinal)
        {
            state.next_published_ordinal += 1;
        }
        if state.next_published_ordinal == before && state.failures.is_empty() {
            return;
        }
        state.live.generation += 1;
        if state.live.worker.is_none() {
            let (changed, changes) = mpsc::channel(1);
            let (take, handoff) = oneshot::channel();
            let (send, session) = oneshot::channel();
            state.live.worker = Some(Worker {
                changed,
                take,
                session,
            });
            let owner = Arc::downgrade(self);
            let job = job.clone();
            // Watch now, not when the task first runs. By then the final correction may be
            // watching, and a later watch would end it.
            let watch = self.jobs.watch_polish(&job);
            #[cfg(test)]
            let held = self.preview_hold.lock().unwrap().take();
            tauri::async_runtime::spawn(async move {
                #[cfg(test)]
                let _ended = match held {
                    Some(held) => held.await.ok(),
                    None => None,
                };
                let Ok(canceled) = watch else { return };
                if let Some(session) = preview(owner, job, local, canceled, changes, handoff).await
                {
                    let _ = send.send(session);
                }
            });
        }
        state.live.wake();
    }

    fn snapshot(&self) -> Option<Snapshot> {
        let state = self.state.lock().ok()?;
        if !Self::accepts_chunk(&state) {
            return None;
        }
        let mut pieces = Vec::new();
        if !state.live.sealed {
            let audio = state.audio.as_ref()?;
            for ordinal in 0..state.next_published_ordinal {
                if let Some(result) = state.results.get(&ordinal) {
                    pieces.push(Some(Piece {
                        origin: Origin::Original(ordinal),
                        result: result.clone(),
                        quiet: audio.segments[ordinal as usize].cut_kind
                            == SegmentCutKind::QuietWindow,
                    }));
                } else if state.failures.contains(&ordinal) {
                    pieces.push(None);
                }
            }
        }
        Some(Snapshot {
            pieces,
            generation: state.live.generation,
            gaps: !state.failures.is_empty(),
            sealed: state.live.sealed,
        })
    }

    fn publish_local(
        &self,
        job: &ActiveJob,
        local: &Local,
        generation: usize,
        source: Arc<Source>,
        session: &mut Session,
        enabled: bool,
    ) {
        let previous = session.displayed.as_ref();
        let Some(ordinal) = previous.map_or(Some(0), |p| p.ordinal.checked_add(1)) else {
            return;
        };
        let next = Display::new(source, if enabled { &session.book } else { &[] }, ordinal);
        if next.tail().is_empty()
            || next.tail().contains('\0')
            || previous.is_some_and(|old| old.tail() == next.tail())
        {
            return;
        }
        let corrections = next.corrections(previous, false);
        let event = PartialTranscriptEvent {
            session_id: self.request.session_id.clone(),
            job_sequence: job.job_sequence,
            dictation_id: self.request.intent_id.clone(),
            ordinal,
            text: next.tail().into(),
            can_correct: Some(true),
            changed_words: Some(corrections.targets()),
            corrections: Some(corrections),
            status: None,
        };
        let Ok(state) = self.state.lock() else {
            return;
        };
        if state.live.sealed
            || state.live.generation != generation
            || !Self::accepts_chunk(&state)
            || (enabled && local.revoked())
        {
            return;
        }
        self.jobs.publish_if_live(job, || {
            (self.publish_segment)(event);
            session.displayed = Some(next);
        });
    }
}

async fn preview(
    owner: Weak<SegmentedDictation>,
    job: ActiveJob,
    local: Local,
    mut canceled: oneshot::Receiver<()>,
    mut changes: mpsc::Receiver<()>,
    mut handoff: oneshot::Receiver<()>,
) -> Option<Session> {
    let mut revoked = local.subscription();
    let mut session = Session::default();
    let mut source: Option<Arc<Source>> = None;
    let mut queue = None;
    let mut generation = 0;
    let mut sealed = false;
    let mut enabled = false;
    let mut stopped = local.revoked();
    let mut revocation = Box::pin(async move {
        let _ = revoked.wait_for(|r| *r).await;
    });
    loop {
        let event = std::future::poll_fn(|cx| {
            if Pin::new(&mut canceled).poll(cx).is_ready() {
                return Poll::Ready(Event::Cancel);
            }
            if Pin::new(&mut handoff).poll(cx).is_ready() {
                return Poll::Ready(Event::Transfer);
            }
            if !stopped && revocation.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Event::Revoke);
            }
            if let Poll::Ready(change) = changes.poll_recv(cx) {
                return Poll::Ready(if change.is_some() {
                    Event::Changed
                } else {
                    Event::Cancel
                });
            }
            if let Some(active) = &mut session.pending {
                return active.work.as_mut().poll(cx).map(Event::Done);
            }
            Poll::Pending
        })
        .await;
        let run = owner.upgrade()?;
        match event {
            Event::Cancel => return None,
            Event::Transfer => {
                session.canceled = Some(canceled);
                return Some(session);
            }
            Event::Revoke => {
                stopped = true;
                enabled = false;
                session.pending = None;
                session.book.clear();
                queue = None;
            }
            Event::Changed => {
                let snapshot = run.snapshot()?;
                sealed = snapshot.sealed;
                if sealed || snapshot.generation == generation {
                    continue;
                }
                generation = snapshot.generation;
                if snapshot
                    .pieces
                    .iter()
                    .flatten()
                    .map(|piece| piece.result.transcript.len())
                    .sum::<usize>()
                    > MAX_TRANSCRIPT_BYTES
                {
                    session.pending = None;
                    source = None;
                    queue = None;
                    continue;
                }
                let (text, spans) = stitching::assemble(snapshot.pieces);
                if text.text.len() > MAX_TRANSCRIPT_BYTES {
                    session.pending = None;
                    source = None;
                    queue = None;
                    continue;
                }
                let current = Arc::new(Source::new(
                    text.text,
                    spans,
                    text.gaps,
                    run.active_matcher(),
                ));
                enabled = !stopped && !snapshot.gaps && current.protected;
                if !enabled {
                    session.pending = None;
                }
                queue = None;
                session.rebase(&current);
                source = Some(current);
            }
            Event::Done(outcome) => {
                let busy = session.record(source.as_ref()?, outcome);
                if busy {
                    queue = None;
                    continue;
                }
            }
        }
        if sealed {
            continue;
        }
        let Some(current) = &source else {
            continue;
        };
        run.publish_local(
            &job,
            &local,
            generation,
            current.clone(),
            &mut session,
            enabled,
        );
        if !enabled || session.pending.is_some() || session.book.len() >= MAX_SEGMENTS {
            continue;
        }
        let queue = queue.get_or_insert_with(|| {
            current.plan(
                &local,
                Language::for_job(&job.settings),
                &session.book,
                false,
            )
        });
        if let Some(anchor) = queue.pop_front().and_then(|r| current.anchor(r)) {
            session.pending = Some(Pending::new(
                &run,
                &job,
                local.clone(),
                anchor,
                Turn::Preview(generation),
            ));
        }
    }
}

impl SegmentedDictation {
    pub(super) async fn finish_local(
        self: &Arc<Self>,
        job: &ActiveJob,
        local: Local,
        spans: Vec<Span>,
        completion: &mut DictationCompletion,
    ) -> Result<(), SttJobError> {
        let deadline = time::Instant::now() + Duration::from_secs(1);
        let mut evaluation = Evaluation::new(
            job.settings
                .correction
                .as_ref()
                .map(|correction| correction.ready.as_ref()),
            self.polish_diagnostics
                .get()
                .filter(|_| job.settings.diagnostics),
        );
        let worker = self
            .state
            .lock()
            .map_err(|_| SttJobError::invalid())?
            .live
            .worker
            .take();
        let mut session = if let Some(worker) = worker {
            let _ = worker.take.send(());
            worker.session.await.map_err(|_| job_canceled())?
        } else {
            Session::default()
        };
        if completion.provider.transcript.len() > MAX_TRANSCRIPT_BYTES {
            evaluation.skip(Skip::TooLong);
            return Ok(());
        }
        let source = Arc::new(Source::new(
            std::mem::take(&mut completion.provider.transcript),
            spans,
            completion.gap_ranges.clone(),
            self.active_matcher(),
        ));
        completion.provider.transcript = source.text.clone();
        let original = Display::new(source.clone(), &[], 0);
        completion.corrections.original =
            Some(original.corrections(session.displayed.as_ref(), true));
        let skip = if !completion.has_speech {
            Some(Skip::MissingSpeech)
        } else if completion.partial {
            Some(Skip::Partial)
        } else if !source.gaps.is_empty() {
            Some(Skip::Gaps)
        } else if !source.protected {
            Some(Skip::ProtectionUnavailable)
        } else {
            None
        };
        if let Some(reason) = skip {
            evaluation.skip(reason);
            return Ok(());
        }
        if local.revoked() {
            evaluation.revoked();
            return Ok(());
        }
        let mut canceled = match session.canceled.take() {
            Some(canceled) => canceled,
            None => self.jobs.watch_polish(job).inspect_err(|err| {
                if err.code != SttJobErrorCode::JobCanceled {
                    evaluation.watch_failed();
                }
            })?,
        };
        session.rebase(&source);
        let result = {
            let work = async {
                if let Some(active) = &mut session.pending {
                    let outcome = active.work.as_mut().await;
                    session.record(&source, outcome);
                }
                let language = Language::for_job(&job.settings);
                let requests = source.plan(&local, language, &session.book, true);
                for range in requests.into_iter().rev() {
                    if local.revoked()
                        || session.book.len() >= MAX_SEGMENTS
                        || time::Instant::now() >= deadline
                    {
                        break;
                    }
                    let Some(anchor) = source.anchor(range) else {
                        continue;
                    };
                    let active = session.pending.insert(Pending::new(
                        self,
                        job,
                        local.clone(),
                        anchor,
                        Turn::Release(deadline),
                    ));
                    let outcome = active.work.as_mut().await;
                    if session.record(&source, outcome) {
                        break;
                    }
                }
            };
            let mut pass = std::pin::pin!(time::timeout_at(deadline, work));
            self.until_canceled(std::future::poll_fn(|cx| {
                if Pin::new(&mut canceled).poll(cx).is_ready() {
                    return Poll::Ready(Err(job_canceled()));
                }
                pass.as_mut().poll(cx).map(Ok)
            }))
            .await??
        };
        evaluation.skip(if source.text.len() > MAX_BYTES {
            Skip::TooLong
        } else {
            Skip::TooShort
        });
        if let Some(report) = session.last.filter(|r| r.busy()) {
            evaluation.include(report);
        }
        for attempt in &session.book {
            evaluation.include(attempt.report);
        }
        if result.is_err() {
            session.pending = None;
            evaluation.timed_out();
        }
        if local.revoked() {
            evaluation.revoked();
        } else if session.book.iter().any(|a| a.output.is_some()) {
            let display = Display::new(source, &session.book, 0);
            completion.corrections.polished =
                Some(display.corrections(session.displayed.as_ref(), true));
            completion.edit = Some(local.edit(display.text));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::dictation::usage::RecordingUsage;
    use crate::services::polish::{Correction, Ready};
    use crate::storage::{CorrectionPurpose, CorrectionRequest, UsageCorrection};

    fn source(text: &str, quiet: bool) -> Source {
        let mut span = Span::whole(text.len());
        span.quiet = quiet;
        Source::new(text.into(), vec![span], vec![], None)
    }

    fn groups(source: &Source, final_pass: bool) -> Vec<&str> {
        let ready = Ready::new(|_| panic!("planner dispatched"));
        let local = Correction::fixture(ready).local().unwrap();
        source
            .plan(&local, Language::English, &[], final_pass)
            .into_iter()
            .map(|r| &source.text[r])
            .collect()
    }

    #[test]
    fn live_waits_for_twelve_complete_words_across_short_stops() {
        let eleven = "one two three four. five six? 42 🎧 seven eight nine ten eleven!";
        let twelve = format!("{eleven} twelve");
        assert!(groups(&source(eleven, true), false).is_empty());
        assert!(groups(&source(&twelve, false), false).is_empty());
        assert_eq!(groups(&source(&twelve, true), false), [twelve.as_str()]);
        assert_eq!(
            groups(&source(&format!("{twelve} next"), false), false),
            [twelve.as_str()]
        );
        assert_eq!(
            groups(&source("one two three four", false), true),
            ["one two three four"]
        );
    }

    #[test]
    fn group_at_latest_cohesive_stop_and_cover_short_final_tails() {
        let prefix = "one two three four. ".repeat(11);
        let text = format!("{prefix}{}", "five ".repeat(28));
        assert_eq!(
            groups(&source(text.trim_end(), true), false),
            [prefix.trim(), "five ".repeat(28).trim()]
        );
        for words in 1..=3 {
            let text = format!("{}{}", "one ".repeat(60), "sí ".repeat(words));
            assert_eq!(groups(&source(&text, true), true), [text.trim()]);
        }
    }
    #[test]
    fn local_capacity_benchmark() {
        for (route, ready, language) in [
            (
                "onivo",
                Ready::new(|_| panic!("dispatch")),
                Language::Bilingual,
            ),
            (
                "s1",
                Ready::s1_fixture(|_| panic!("dispatch")),
                Language::English,
            ),
        ] {
            let local = Correction::fixture(ready).local().unwrap();
            for (kind, sample) in [
                ("bilingual", "mañana salimos before the rain starts "),
                ("escaped", r#"ella dijo "yes" en la ruta C:\work\test "#),
            ] {
                for size in [384, 512, 640, 768] {
                    let mut text = sample.repeat(size / sample.len());
                    text.push_str(&"x".repeat(size - text.len()));
                    let source = source(&text, true);
                    let groups = source.plan(&local, language, &[], true);
                    let covered: usize = groups.iter().map(|r| words(&text[r.clone()])).sum();
                    assert_eq!(covered, words(&text));
                    for range in &groups {
                        assert!(local.fits(&text[range.clone()], language));
                    }
                    let bytes = local.serialized_bytes(&text, language);
                    let room = 2048 - 512 - 144 - bytes as isize;
                    let fits = local.fits(&text, language);
                    assert_eq!(fits, size <= MAX_BYTES && room >= 0);
                    println!("{route} {kind} target={size} bytes={bytes} headroom={room} wire_fit={} fit={fits} production_groups={} covered={covered}/{}", room >= 0, groups.len(), words(&text));
                }
            }
        }
    }

    #[test]
    fn final_budget_split_counts_letters_and_keeps_indivisible_writes() {
        let text = format!("{} a 42 --- b c d e f g", "x".repeat(366));
        let s = source(&text, true);
        let planned = groups(&s, true);
        assert_eq!(planned.len(), 2);
        assert!(planned.iter().all(|part| words(part) == 4));
        assert_eq!(planned.join(" "), text);
        let text = "go ".repeat((MAX_SEGMENTS + 2) * GROUP_WORDS);
        let s = source(&text, true);
        let ready = Ready::new(|_| panic!("dispatch"));
        let local = Correction::fixture(ready).local().unwrap();
        for final_pass in [false, true] {
            let queue = s.plan(&local, Language::English, &[], final_pass);
            assert_eq!(queue.len(), MAX_SEGMENTS);
            assert_eq!(
                queue.front().unwrap().start,
                if final_pass { 2 * 3 * GROUP_WORDS } else { 0 }
            );
        }
    }

    #[test]
    fn rebase_depends_only_on_the_target_identity() {
        let target = "the same four words";
        let left = "we said that before";
        let make = |prior: &str, origin, separator: &str, matcher: Option<&Matcher>| {
            let text = format!("{prior}{separator}{target}");
            let spans = vec![
                Span {
                    origin,
                    raw: 0..prior.len(),
                    offset: 0,
                    quiet: true,
                },
                Span {
                    origin: Origin::Original(2),
                    raw: text.len() - target.len()..text.len(),
                    offset: 0,
                    quiet: true,
                },
            ];
            Source::new(text, spans, vec![], matcher)
        };
        let ready = Ready::s1_fixture(|_| Box::pin(async { Err(()) }));
        let local = Correction::fixture(ready).local().unwrap();
        let original = make(left, Origin::Original(1), " ", None);
        let range = left.len() + 1..original.text.len();
        let request = Arc::new(original.anchor(range).unwrap());
        let pending = || Pending {
            anchor: request.clone(),
            work: Box::pin(std::future::pending()),
        };
        let result = tauri::async_runtime::block_on(local.evaluate(
            target,
            vec![],
            Language::English,
            &|check| check(),
            Measured {
                usage: &Default::default(),
                release: None,
            },
        ));
        let identity = Matcher::compile([("said", "said")]);
        for changed in [
            make("we said this before", Origin::Original(1), " ", None),
            make(left, Origin::Repair(0), " ", None),
            make(left, Origin::Original(1), " ", Some(&identity)),
            make(left, Origin::Original(1), " inserted ", None),
        ] {
            assert!(changed.locate(&request).is_some());
            let mut session = Session {
                pending: Some(pending()),
                ..Session::default()
            };
            session.record(&changed, result.clone());
            assert_eq!(session.book.len(), 1);
            session.pending = Some(pending());
            session.rebase(&changed);
            assert!(session.pending.is_some() && session.book.len() == 1);
            let mut different = make(left, Origin::Original(1), " ", None);
            different.spans[1].origin = Origin::Repair(2);
            session.rebase(&different);
            assert!(session.pending.is_none() && session.book.is_empty());
        }
    }

    /// A dictation whose speech is already there.
    struct Transcribed;

    impl SegmentProvider for Transcribed {
        fn transcribe(
            &self,
            _: FrozenJobSettings,
            _: Arc<[u8]>,
            _: DispatchGate,
        ) -> ProviderFuture<'_> {
            unreachable!()
        }

        fn transcribe_pair(
            &self,
            _: FrozenJobSettings,
            _: Arc<[u8]>,
            _: DispatchGate,
        ) -> ProviderFuture<'_> {
            unreachable!()
        }

        fn transcribe_whole(
            &self,
            _: FrozenJobSettings,
            _: NativeAudioArtifact,
            _: DispatchGate,
        ) -> ProviderFuture<'_> {
            unreachable!()
        }
    }

    /// The first group of the text below, which is what the draft holds.
    const DRAFT: &str =
        "these twelve words can already start a preview before the recording ends today.";

    /// A recording that ends while its draft is being corrected.
    struct Stopping {
        jobs: TranscriptionJobs,
        run: Arc<SegmentedDictation>,
        job: ActiveJob,
        local: Local,
        /// When each request started, in milliseconds.
        sent: Arc<Mutex<Vec<u64>>>,
        start: time::Instant,
        text: String,
    }

    impl Stopping {
        /// The model answers a request after `answer`.
        fn new(answer: Duration) -> Self {
            Self::asking(answer, || {})
        }

        /// The same, with `asked` called whenever the model is asked.
        fn asking(answer: Duration, asked: impl Fn() + Send + Sync + 'static) -> Self {
            let start = time::Instant::now();
            let sent = Arc::<Mutex<Vec<u64>>>::default();
            let log = sent.clone();
            let ready = Ready::s1_fixture(move |_| {
                (log.lock().unwrap()).push(start.elapsed().as_millis() as u64);
                asked();
                Box::pin(async move {
                    time::sleep(answer).await;
                    let reply = serde_json::json!({"choices": [{"finish_reason": "stop",
                        "message": {"role": "assistant", "content": "Corrected."}}]});
                    Ok(reply.to_string().into_bytes())
                })
            });
            let correction = Correction::fixture(ready);
            let local = correction.local().unwrap();
            let settings = FrozenJobSettings {
                voice_isolation: false,
                correction: Some(correction),
                activity: Default::default(),
                local: None,
                fallback: None,
                provider_id: Some(ProviderId::GroqWhisperTurbo),
                live: false,
                saved_key: None,
                language_context: LanguageContext::Fixed("en".into()),
                language: Some("en".into()),
                prompt: None,
                keyterms: Vec::new(),
                options: Default::default(),
                paste_after_transcription: true,
                restore_clipboard: true,
                diagnostics: false,
                usage: Default::default(),
            };
            let request = JobRequest {
                owner: "overlay".into(),
                artifact_id: "artifact".into(),
                session_id: "session".into(),
                intent_id: "intent".into(),
                artifact_intent_id: "intent".into(),
                created_at: "2026-11-01T00:00:00Z".into(),
            };
            let jobs = TranscriptionJobs::default();
            let job = jobs.admit_initial(request.clone(), settings).unwrap();
            let admitted = job.clone();
            let run = SegmentedDictation::new(
                request,
                jobs.clone(),
                Arc::new(Transcribed),
                Arc::new(move |_| Ok(admitted.clone())),
            );
            Self {
                jobs,
                run,
                job,
                local,
                sent,
                start,
                text: format!("{DRAFT} {}", "we make plans together ".repeat(9).trim_end()),
            }
        }

        /// The correction of the draft, planned and not started.
        fn draft(&self) -> Pending {
            let anchor = source(&self.text, true).anchor(0..DRAFT.len()).unwrap();
            let turn = Turn::Preview(0);
            Pending::new(&self.run, &self.job, self.local.clone(), anchor, turn)
        }

        async fn starts(&self, draft: &mut Pending) {
            std::future::poll_fn(|cx| {
                assert!(draft.work.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }

        /// Ends the recording and hands `draft` over to the release, as its worker does.
        async fn stop(&self, draft: Pending) -> Result<DictationCompletion, SttJobError> {
            self.run.seal_preview();
            let (changed, _changes) = mpsc::channel(1);
            let (take, _handoff) = oneshot::channel();
            let (send, session) = oneshot::channel();
            let handed = Session {
                pending: Some(draft),
                ..Session::default()
            };
            assert!(send.send(handed).is_ok());
            self.run.state.lock().unwrap().live.worker = Some(Worker {
                changed,
                take,
                session,
            });
            let mut completion = DictationCompletion {
                edit: None,
                correction_notice: None,
                corrections: Default::default(),
                gap_ranges: vec![],
                provider: TranscriptionResult {
                    transcript: self.text.clone(),
                    provider_id: Some(ProviderId::GroqWhisperTurbo),
                    provider_model: ProviderId::GroqWhisperTurbo.model(),
                    provider_ms: 0,
                    edges: None,
                },
                partial: false,
                credential_rejected: false,
                credential: None,
                has_speech: true,
                stop_to_transcript_ms: 0,
            };
            let mut span = Span::whole(self.text.len());
            span.quiet = true;
            let (job, local) = (&self.job, self.local.clone());
            let finished = self
                .run
                .finish_local(job, local, vec![span], &mut completion);
            finished.await.map(|()| completion)
        }

        fn elapsed(&self) -> u64 {
            self.start.elapsed().as_millis() as u64
        }

        fn usage(&self) -> &RecordingUsage {
            &self.job.settings.usage
        }

        /// The purpose and the outcome of every request that is noted.
        fn noted(&self) -> Vec<(CorrectionPurpose, &'static str)> {
            let record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
            let noted = self.usage().snapshot(&record, false, None);
            assert!(noted.is_valid(&record, false));
            let sent = self.sent.lock().unwrap().len();
            assert_eq!(noted.corrections.len(), sent);
            let known = UsageCorrection::Attempted { lost: false };
            assert_eq!(noted.correction == known, sent > 0);
            let request = |request| match request {
                CorrectionRequest::Local(crate::services::polish::ModelId::S1, purpose) => purpose,
                _ => panic!("another model"),
            };
            (noted.corrections.iter())
                .map(|attempt| (request(attempt.request), attempt.outcome))
                .collect()
        }
    }

    fn paused(work: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(work)
    }

    const fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    const NEVER: Duration = ms(3_600_000);

    // Keep: a draft that is dropped or fenced off before its limit was canceled, and at its limit or
    // later it timed out, also when nobody looked at it for a while. One that was planned and never
    // started leaves no trace, whether the recording ends or is gone.
    #[test]
    fn an_unfinished_draft_times_out_at_its_limit_and_is_canceled_before_it() {
        use CorrectionPurpose::Preview;
        paused(async {
            for (end, after, polled, outcome) in [
                ("drop", 999, false, "canceled"),
                ("drop", 1_000, false, "timeout"),
                ("drop", 5_000, false, "timeout"),
                ("wait", 999, true, "timeout"),
                ("late poll", 5_000, true, "timeout"),
                ("cancel", 999, true, "canceled"),
                ("cancel", 1_000, true, "timeout"),
                ("revoke", 999, true, "canceled"),
                ("revoke", 5_000, true, "timeout"),
            ] {
                let f = Stopping::new(NEVER);
                let mut draft = f.draft();
                assert_eq!(f.noted(), []);
                f.starts(&mut draft).await;
                assert_eq!(f.noted(), [(Preview, "pending")]);
                time::advance(ms(after)).await;
                match end {
                    "cancel" => assert_eq!(f.jobs.cancel_owner("overlay").unwrap(), 1),
                    "revoke" => (f.job.settings.correction.as_ref().unwrap()).ready.revoke(),
                    _ => {}
                }
                if polled {
                    assert_eq!(draft.work.as_mut().await.0, None);
                }
                drop(draft);
                assert_eq!(f.noted(), [(Preview, outcome)], "{end} after {after} ms");
                assert_eq!(*f.sent.lock().unwrap(), [0]);
            }
            for end in ["drop", "stop", "newer text", "abandoned", "gone"] {
                let mut f = Stopping::new(NEVER);
                let mut draft = f.draft();
                match end {
                    "stop" => f.run.seal_preview(),
                    "newer text" => f.run.state.lock().unwrap().live.generation += 1,
                    "abandoned" => f.run.state.lock().unwrap().live.abandon(),
                    "gone" => {
                        let other = Stopping::new(NEVER);
                        f.run = other.run;
                    }
                    _ => {}
                }
                if end != "drop" {
                    let (output, report) = draft.work.as_mut().await;
                    assert!(output.is_none() && report.aborted(), "{end}");
                }
                drop(draft);
                assert_eq!(f.noted(), [], "{end}");
            }
        });
    }

    // Keep: a draft that is under way when the recording ends stays a draft and keeps its own limit.
    // The release waits for it, sends only what is left, and ends all of it one second after the
    // recording did. A draft that never started is not sent for the release either.
    #[test]
    fn a_draft_that_crosses_the_stop_stays_a_draft_with_its_own_limit() {
        use CorrectionPurpose::{Final, Preview};
        paused(async {
            for (case, answer, sent, during, noted, end) in [
                (
                    "no answer",
                    NEVER,
                    vec![0, 1_000],
                    vec![(Preview, "timeout"), (Final, "pending")],
                    vec![(Preview, "timeout"), (Final, "timeout")],
                    1_400,
                ),
                (
                    "answers",
                    ms(600),
                    vec![0, 600],
                    vec![(Preview, "succeeded"), (Final, "succeeded")],
                    vec![(Preview, "succeeded"), (Final, "succeeded")],
                    1_200,
                ),
                (
                    "canceled",
                    NEVER,
                    vec![0, 1_000],
                    vec![(Preview, "timeout"), (Final, "pending")],
                    vec![(Preview, "timeout"), (Final, "canceled")],
                    1_300,
                ),
            ] {
                let f = Stopping::new(answer);
                let mut draft = f.draft();
                f.starts(&mut draft).await;
                time::sleep(ms(400)).await;
                assert_eq!(f.noted(), [(Preview, "pending")]);
                let stop = f.stop(draft);
                let (result, ()) = futures_util::future::join(stop, async {
                    time::sleep(ms(850)).await;
                    assert_eq!(f.noted(), during, "{case}");
                    if case == "canceled" {
                        time::sleep(ms(50)).await;
                        assert_eq!(f.jobs.cancel_owner("overlay").unwrap(), 1);
                    }
                })
                .await;
                assert_eq!(result.is_err(), case == "canceled");
                if let Ok(done) = result {
                    assert_eq!(done.edit.is_some(), case == "answers");
                }
                assert_eq!(*f.sent.lock().unwrap(), sent, "{case}");
                assert_eq!(f.noted(), noted, "{case}");
                assert_eq!(f.elapsed(), end.max(1_250), "{case}");
            }

            let f = Stopping::new(ms(100));
            let done = f.stop(f.draft()).await.unwrap();
            // The whole text fits into one request now.
            assert_eq!(done.edit.unwrap().text(), "Corrected.");
            assert_eq!(f.noted(), [(Final, "succeeded")]);
            assert_eq!(*f.sent.lock().unwrap(), [0]);
        });
    }

    /// The longest a test waits for its other thread, so a failure ends it instead of hanging it.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);

    /// Asks once whether `draft` may start, right after `before`.
    fn poll_draft(f: &Stopping, mut draft: Pending, before: impl FnOnce()) -> Pending {
        paused(async {
            before();
            let polled = futures_util::poll!(draft.work.as_mut());
            assert_eq!(polled.is_pending(), !f.sent.lock().unwrap().is_empty());
        });
        draft
    }

    /// Gives every draft up, as the local model does when it takes over, and answers how many of
    /// them the entry that is saved then knows.
    fn give_up(f: &Stopping, mut state: std::sync::MutexGuard<'_, SegmentState>) -> usize {
        state.live.abandon();
        drop(state);
        let record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
        let (known, unsettled) = f.usage().evidence(&record, false, None);
        assert_eq!(unsettled.is_some(), known.corrections.len() == 1);
        known.corrections.len()
    }

    /// The model was asked for as many drafts as the entry knows, and those end as canceled.
    fn assert_only_known(f: &Stopping, draft: Pending, known: usize) {
        assert_eq!(f.sent.lock().unwrap().len(), known);
        drop(draft);
        let ended: &[_] = &[(CorrectionPurpose::Preview, "canceled")];
        assert_eq!(f.noted(), ended[..known]);
    }

    // Keep: when the local model takes over, a draft was either noted before it was given up, or it is
    // never sent. So the entry that is saved after that knows every draft, also one that ends later.
    #[test]
    fn a_draft_is_noted_before_it_is_given_up_or_never() {
        // The draft is first. It is given up while the model is being asked.
        let (asked, at) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let f = Stopping::asking(NEVER, move || {
            let _ = asked.send(());
            let _ = wait.lock().unwrap().recv_timeout(LIMIT);
        });
        let draft = f.draft();
        let (known, draft) = std::thread::scope(|scope| {
            // It goes with this scope, so a failure here lets the other thread end.
            let go = go;
            let starting = scope.spawn(|| poll_draft(&f, draft, || {}));
            at.recv_timeout(LIMIT).expect("a request");
            let state = f.run.state.try_lock();
            let known = give_up(&f, state.expect("nothing is held while the model is asked"));
            go.send(()).unwrap();
            (known, starting.join().unwrap())
        });
        assert_eq!(known, 1);
        assert_only_known(&f, draft, known);

        // The draft is first by as little as possible. It is given up once it is permitted to start.
        let f = Stopping::new(NEVER);
        let anchor = f.draft().anchor.clone();
        let known = Mutex::new(None);
        let fence = |check: &dyn Fn() -> bool| {
            let live = check();
            let mut known = known.lock().unwrap();
            known.get_or_insert_with(|| give_up(&f, f.run.state.lock().unwrap()));
            live
        };
        paused(async {
            let work = f.local.evaluate(
                &anchor.input,
                vec![],
                Language::for_job(&f.job.settings),
                &fence,
                Measured {
                    usage: f.usage(),
                    release: None,
                },
            );
            assert!(futures_util::poll!(std::pin::pin!(work)).is_pending());
        });
        assert_eq!(*known.lock().unwrap(), Some(1));

        // The draft is second. It asks while it is being given up.
        let f = Stopping::new(NEVER);
        let draft = f.draft();
        let (asking, at) = std::sync::mpsc::channel();
        let (known, draft) = std::thread::scope(|scope| {
            let state = f.run.state.lock().unwrap();
            let starting = scope.spawn(|| poll_draft(&f, draft, move || asking.send(()).unwrap()));
            at.recv_timeout(LIMIT).expect("a draft that asks");
            let known = give_up(&f, state);
            (known, starting.join().unwrap())
        });
        assert_eq!(known, 0);
        assert_only_known(&f, draft, known);
    }

    // Keep: the same holds when nothing decides which of the two is first.
    #[test]
    fn a_draft_that_races_with_being_given_up_is_noted_or_never_sent() {
        for turn in 0..400 {
            let f = Stopping::new(NEVER);
            let draft = f.draft();
            let both = std::sync::Barrier::new(2);
            let (known, draft) = std::thread::scope(|scope| {
                let starting = scope.spawn(|| {
                    poll_draft(&f, draft, || {
                        both.wait();
                        // Lets either side be the first one now and then.
                        (0..turn % 20 * 50).for_each(|_| std::hint::spin_loop());
                    })
                });
                both.wait();
                let known = give_up(&f, f.run.state.lock().unwrap());
                (known, starting.join().unwrap())
            });
            assert_only_known(&f, draft, known);
        }
    }
}
