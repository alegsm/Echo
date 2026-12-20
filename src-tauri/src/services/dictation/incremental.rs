//! One capture owns its source, inference future and outcomes. Only original
//! STT pieces enter stitching. Model output is used solely for display/commit.
use super::{
    corrections::{Corrections, Window, Winner},
    replacements::window_start,
    stitching, *,
};
use crate::services::polish::{Evaluation, Language, Local, Report, Skip, MAX_BYTES};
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
        let parts = self
            .spans
            .iter()
            .filter(|s| s.raw.end > start && s.raw.start < end)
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
        let span = self.spans.iter().find(|s| s.origin == *origin)?;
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
        let safe = |at| {
            self.raw_at(at).is_some()
                && GraphemeCursor::new(at, self.text.len(), true).is_boundary(&self.text, 0)
                    == Ok(true)
        };
        let mut units: Vec<Range<usize>> = Vec::new();
        for word in self.text[gap.clone()].split_whitespace() {
            let start = word.as_ptr() as usize - self.text.as_ptr() as usize;
            let end = start + word.len();
            if let Some(previous) = units.last_mut() {
                if !safe(start) || !safe(previous.end) {
                    previous.end = end;
                    continue;
                }
            }
            units.push(start..end);
        }
        let mut first = 0;
        while first < units.len() && (final_pass || requests.len() < MAX_SEGMENTS) {
            let start = units[first].start;
            if !safe(start) {
                first += 1;
                continue;
            }
            let mut letters = 0;
            let mut stop = first;
            while let Some(unit) = units.get(stop) {
                if unit.end - start > MAX_BYTES {
                    break;
                }
                let token = &self.text[unit.clone()];
                letters += token
                    .split_whitespace()
                    .filter(|s| s.chars().any(char::is_alphabetic))
                    .count();
                stop += 1;
                if !final_pass
                    && letters >= 4
                    && (token.ends_with(['.', '!', '?', '。', '！', '？'])
                        || (self.raw_at(unit.end).is_some_and(|at| {
                            self.spans.iter().any(|s| s.quiet && s.raw.end == at)
                        })))
                {
                    break;
                }
            }
            if stop == first {
                first += 1; // an indivisible over-budget word or write
                continue;
            }
            let end = units[stop - 1].end;
            if !final_pass
                && stop == units.len()
                && gap.end == self.text.len()
                && !self.text[..end].ends_with(['.', '!', '?', '。', '！', '？'])
                && !self.spans.last().is_some_and(|s| s.quiet)
            {
                // Leave the last Valley word available to the next seam.
                stop -= 1;
            }
            if stop == first {
                break;
            }
            let fits = |n: usize| local.fits(&self.text[start..units[n - 1].end], language);
            if !fits(stop) {
                let mut lo = first;
                let mut hi = stop;
                while hi > lo + 1 {
                    let mid = (lo + hi) / 2;
                    if fits(mid) {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                stop = lo;
            }
            if stop == first {
                first += 1;
                continue;
            }
            // Avoid stranding one to three words at an arbitrary budget
            // split when two eligible requests can cover the same run.
            if stop < units.len() && units.len() - stop < 4 && stop - first >= 8 {
                let split = units.len() - 4;
                if local.fits(
                    &self.text[units[split].start..units.last().unwrap().end],
                    language,
                ) && (final_pass || self.spans.last().is_some_and(|s| s.quiet))
                    && !self.text[..units[stop - 1].end]
                        .ends_with(['.', '!', '?', '。', '！', '？'])
                {
                    stop = split;
                }
            }
            let range = start..units[stop - 1].end;
            if safe(range.end)
                && self.text[range.clone()]
                    .split_whitespace()
                    .filter(|s| s.chars().any(char::is_alphabetic))
                    .nth(3)
                    .is_some()
            {
                // At release reserve the bounded queue for the newest speech.
                if requests.len() == MAX_SEGMENTS {
                    requests.pop_front();
                }
                requests.push_back(range);
            }
            first = stop;
        }
    }
}

struct Attempt {
    anchor: Arc<Anchor>,
    range: Range<usize>,
    output: Option<String>,
    report: Report,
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
        generation: Option<usize>,
    ) -> Self {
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
                let live = owner.jobs.polish_if_live(&job, check);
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
            tauri::async_runtime::spawn(async move {
                if let Some(session) = preview(owner, job, local, changes, handoff).await {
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
    mut changes: mpsc::Receiver<()>,
    mut handoff: oneshot::Receiver<()>,
) -> Option<Session> {
    let mut canceled = owner.upgrade()?.jobs.watch_polish(&job).ok()?;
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
                Some(generation),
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
            self.polish.get().map(Arc::as_ref),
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
        if session
            .pending
            .as_ref()
            .is_some_and(|p| source.locate(&p.anchor).is_none())
        {
            session.pending = None;
        }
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
                        None,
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
