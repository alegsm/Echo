//! The conversation over an open socket, driven by one task that can wait for the provider,
//! for audio, for a write and for the clock at the same time.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Sink, Stream};
use tokio::task::coop;
use tokio::time::{sleep_until, Instant, Sleep};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::diagnostics::Ending;
use super::preview::Snapshot;
use super::{audio_duration, LiveFailure, Task, KEY_CHECK_EVERY, LIVE_DRAIN_TIMEOUT};
use crate::providers::live::transport::{Socket, TransportError, WRITE_TIMEOUT};
use crate::providers::live::{
    Frame, KeepAlive, LiveAdapter, LiveEvent, PeriodicCommit, StopActions,
};
use crate::services::dictation::hosted_wait::{SlowRequest, Waiting, HOSTED_WARNING};

const PING_EVERY: Duration = Duration::from_secs(10);
/// How long the provider may take to answer a ping, or a commit while the user speaks.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// More messages than a provider leaves unread unless it never stops sending.
const BACKLOG: usize = 1_000;

/// Why a message leaves, which decides what the session does once it has.
enum Purpose {
    Audio {
        samples: usize,
    },
    Ping(Bytes),
    /// Asks for committed text: the periodic commit, or the final request.
    Request,
    /// Keeps the connection alive or ends the protocol.
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Speaking,
    /// The final result is asked for.
    Finishing,
    /// The final result is here and decided. Only a goodbye is left, and it may fail.
    Leaving,
}

/// An outstanding request for committed text.
struct Request {
    /// When its answer must be here, unless the drain has begun by then.
    by: Instant,
    /// Set while the overlay says that the answer is slow. It ends with the request.
    warning: Option<SlowRequest>,
}

pub(super) struct Exchange<'a, A> {
    task: &'a mut Task<A>,
    socket: Socket,
    keep_alive: Option<KeepAlive>,
    periodic: Option<PeriodicCommit>,
    audio_gap: Option<Duration>,
    stop: StopActions,
    phase: Phase,
    timer: Pin<Box<Sleep>>,
    /// Messages that leave before any more audio does.
    outbox: VecDeque<(Purpose, Message)>,
    /// The one message on its way, and when the output must have been empty.
    writing: Option<(Purpose, Instant)>,
    /// Set while the answer to a provider's ping is unsent: when the output must have been empty.
    /// The socket library writes the answer itself, so it takes the place of no message.
    ///
    /// `WRITE_TIMEOUT` limits how long the socket's output may stay backed up. It runs from the
    /// first unsent byte: from the `start_send` of a message, or from the moment a ping is read.
    /// Bytes that leave and later messages give no more time. Only output that was empty once does.
    pong: Option<Instant>,
    next_ping: Instant,
    /// The outstanding ping, and when its answer must be here.
    ping: Option<(Bytes, Instant)>,
    request: Option<Request>,
    /// How many messages were read since the last request for committed text was queued.
    heard: usize,
    audio_ended: bool,
    last_audio: Instant,
    /// When Echo saw the last chunk gone. `last_audio` is the check before that flush, and time
    /// can pass between the two.
    last_audio_left: Option<Instant>,
    last_message: Instant,
    uncommitted_samples: usize,
}

impl<'a, A: LiveAdapter> Exchange<'a, A> {
    pub(super) fn new(task: &'a mut Task<A>, socket: Socket) -> Self {
        let now = Instant::now();
        Self {
            keep_alive: task.adapter.keep_alive(),
            periodic: task.adapter.periodic_commit(),
            audio_gap: task.adapter.audio_gap(),
            stop: task.adapter.stop(),
            task,
            socket,
            phase: Phase::Speaking,
            timer: Box::pin(sleep_until(now)),
            outbox: VecDeque::new(),
            writing: None,
            pong: None,
            next_ping: now + PING_EVERY,
            ping: None,
            request: None,
            heard: 0,
            audio_ended: false,
            last_audio: now,
            last_audio_left: None,
            last_message: now,
            uncommitted_samples: 0,
        }
    }

    pub(super) fn poll(&mut self, context: &mut Context<'_>) -> Poll<Result<(), LiveFailure>> {
        let ended = match ready!(self.converse(context)) {
            Err(failure @ (LiveFailure::Canceled | LiveFailure::KeyChanged)) => Err(failure),
            // Whatever else ends the goodbye does not take back the text.
            Err(_) if self.phase == Phase::Leaving => Ok(()),
            ended => ended,
        };
        Poll::Ready(ended)
    }

    /// Reads, takes audio and writes until none of them can go on, then waits for all of them
    /// together. A message that stalls therefore never holds up a read, and a provider that never
    /// stops talking or pinging never holds up a message.
    ///
    /// A request for committed text is the exception. What arrived before it started must not pass
    /// for its answer, so it starts right after a read that found nothing, and one that stalls is
    /// tried again only after such a read. A provider that never stops talking holds it up for
    /// `BACKLOG` messages at most, and the drain deadline is checked with each of them.
    ///
    /// Only an eligible message answers the request. None is before the flush Echo observed, which
    /// covers the whole output. That is not the moment the request was delivered: it can reach the
    /// provider while the answer to a ping behind it still waits for room.
    ///
    /// The flush of a stalled request can also come without such a read before it, because the
    /// answer to a ping held up reads or the messages were too many. Then what can be read at once
    /// may be older than the request and is not eligible. That holds for `BACKLOG` messages at most
    /// and only within this call. A genuine answer to a request already delivered can be among
    /// them. It is kept as text, and without another segment the request times out. Nothing tells
    /// it from an old message, and to take an old one for the answer could cut the text short
    /// without notice. After a wait whatever comes is eligible, or a late answer would be lost too.
    ///
    /// Only the unsent answer to a ping holds up reads. The socket library would write it during
    /// the read and not tell that the output was empty. Without such an answer a read never writes,
    /// so `poll_flush` sees every time the output empties. What the provider says waits for
    /// `WRITE_TIMEOUT` at most.
    ///
    /// Every turn goes through `admit` before it waits: it flushes the answer, or else it reads.
    fn converse(&mut self, context: &mut Context<'_>) -> Poll<Result<(), LiveFailure>> {
        self.task.guard.control.wake_on_signal(context);
        // How many of the next messages are not eligible, counted from the flush Echo observed.
        let mut unheard = 0;
        loop {
            // For what is due. A bound is checked and set by the clock of its own `admit`.
            let now = Instant::now();
            let reads = self.pong.is_none();
            let too_early = unheard > 0 && reads && coop::has_budget_remaining();
            let read = reads && self.poll_read(too_early, context)?;
            unheard = if read && too_early { unheard - 1 } else { 0 };
            let requesting = self.is_requesting();
            if read && requesting && self.pong.is_none() && self.heard < BACKLOG {
                continue;
            }
            // A turn that has done enough reads nothing either, whatever is there. Tokio then
            // wakes the task again at once.
            let silent = !read && reads && coop::has_budget_remaining();
            let queued = self.poll_queue(now, context)?;
            let wrote = self.poll_write(silent, context)?;
            if requesting && !self.is_requesting() && !silent {
                unheard = BACKLOG;
            }
            if self.phase == Phase::Leaving && self.is_idle() {
                return Poll::Ready(Ok(()));
            }
            if read || wrote || queued {
                continue;
            }
            self.warn(now);
            let wake = self.next_wake(now);
            self.timer.as_mut().reset(wake);
            ready!(self.timer.as_mut().poll(context));
        }
    }

    /// Whether no message waits or is on its way.
    fn is_idle(&self) -> bool {
        self.outbox.is_empty() && self.writing.is_none()
    }

    /// Whether a request for committed text has started and Echo has not observed its flush.
    fn is_requesting(&self) -> bool {
        matches!(self.writing, Some((Purpose::Request, _)))
    }

    /// The bounds of everything the session waits for, and how it fails once one has passed. A
    /// request that is outstanding when the drain begins has the time of the drain and no less.
    fn bounds(&self) -> impl Fn(Instant) -> [(Option<Instant>, LiveFailure); 4] {
        let written = self.writing.as_ref().map(|(_, by)| *by);
        let ponged = self.ping.as_ref().map(|(_, by)| *by);
        let answered = self.request.as_ref().map(|request| request.by);
        let pong = self.pong;
        move |drains_from| {
            let answered = answered.filter(|by| *by <= drains_from);
            [
                (written, LiveFailure::WriteTimeout),
                (pong, LiveFailure::WriteTimeout),
                (ponged, LiveFailure::PongTimeout),
                (answered, LiveFailure::CommitTimeout),
            ]
        }
    }

    /// Does `step`, one operation on the socket, only while the session may go on and no bound has
    /// passed. Also returns the moment of that check, from which a bound that `step` begins runs.
    /// Nothing else uses the socket.
    fn admit<T>(
        &mut self,
        step: impl FnOnce(Pin<&mut Socket>) -> T,
    ) -> Result<(T, Instant), LiveFailure> {
        let bounds = self.bounds();
        let socket = Pin::new(&mut self.socket);
        self.task.guard.admit(|drains_from| {
            let now = Instant::now();
            let late = |by: Option<Instant>| by.is_some_and(|by| by <= now);
            match bounds(drains_from).into_iter().find(|(by, _)| late(*by)) {
                Some((_, failure)) => Err(failure),
                None => Ok((step(socket), now)),
            }
        })?
    }

    /// Queues the next message once everything before it has left: what is due now, or else one
    /// chunk of audio.
    fn poll_queue(&mut self, now: Instant, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if !self.is_idle() {
            return Ok(false);
        }
        self.queue_due(now);
        Ok(!self.outbox.is_empty() || self.poll_audio(now, context)?)
    }

    /// Called only while idle and before the final result.
    fn queue_due(&mut self, now: Instant) {
        if self.next_ping <= now && self.ping.is_none() {
            let nonce = Bytes::copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            self.next_ping = now + PING_EVERY;
            self.outbox
                .push_back((Purpose::Ping(nonce.clone()), Message::Ping(nonce)));
        }
        if self.phase != Phase::Speaking {
            return;
        }
        if self.request.is_none() {
            let spoken = audio_duration(self.uncommitted_samples);
            let periodic = self.periodic.as_ref();
            if let Some(commit) = periodic.filter(|commit| commit.audio <= spoken) {
                let commit = commit.frame.clone();
                self.uncommitted_samples = 0;
                self.queue_request(commit);
                return;
            }
            if self.audio_ended && self.last_audio + self.stop.quiet <= now {
                self.phase = Phase::Finishing;
                self.queue_request(self.stop.finish.clone());
                return;
            }
        }
        if let Some(keep_alive) = &self.keep_alive {
            if self.last_message + keep_alive.idle <= now {
                let frame = message(keep_alive.frame.clone());
                self.outbox.push_back((Purpose::Other, frame));
            }
        }
    }

    fn queue_request(&mut self, frame: Frame) {
        self.heard = 0;
        self.outbox.push_back((Purpose::Request, message(frame)));
    }

    /// Says that the provider is slow once an answer it owes is that late. The time runs from the
    /// start of the drain for all requests together, as the drain itself does.
    fn warn(&mut self, now: Instant) {
        let Some(request) = &mut self.request else {
            return;
        };
        if request.warning.is_none() && self.task.guard.drains_from() + HOSTED_WARNING <= now {
            let company = self.task.adapter.provider().company();
            let waits = self.task.stream.waits();
            request.warning = Some(waits.slow(Waiting::Speech(company)));
        }
    }

    /// The next moment at which something can be due or late.
    fn next_wake(&self, now: Instant) -> Instant {
        let drains_from = self.task.guard.drains_from();
        let mut moments = vec![Some(drains_from + LIVE_DRAIN_TIMEOUT)];
        moments.extend(self.bounds()(drains_from).map(|(by, _)| by));
        moments.push((self.request.as_ref()).map(|_| drains_from + HOSTED_WARNING));
        if self.is_idle() {
            let keep_alive = self.keep_alive.as_ref();
            // The quiet matters only where `queue_due` asks for the final result after it.
            let finishes =
                self.phase == Phase::Speaking && self.audio_ended && self.request.is_none();
            moments.extend([
                Some(self.next_ping),
                finishes.then(|| self.last_audio + self.stop.quiet),
                keep_alive.map(|keep_alive| self.last_message + keep_alive.idle),
                self.paced_until(now),
            ]);
        }
        moments
            .into_iter()
            .flatten()
            // One that has passed was handled above or waits for something else.
            .filter(|moment| *moment > now)
            .fold(now + KEY_CHECK_EVERY, Instant::min)
    }

    /// Called only while no answer to a ping is unsent. `too_early` says that a message read now
    /// may be older than the outstanding request and is not eligible as its answer.
    fn poll_read(
        &mut self,
        too_early: bool,
        context: &mut Context<'_>,
    ) -> Result<bool, LiveFailure> {
        let (next, now) = self.admit(|socket| socket.poll_next(context))?;
        let message = match next {
            Poll::Pending => return Ok(false),
            Poll::Ready(None) => return Err(LiveFailure::Disconnected),
            Poll::Ready(Some(message)) => message.map_err(TransportError::from)?,
        };
        self.heard += 1;
        // Before the flush Echo observed, nothing shows that the request was delivered.
        let requested = self.request.is_some() && !self.is_requesting() && !too_early;
        let adapter = &mut self.task.adapter;
        let event = match &message {
            // Too late to change the result.
            Message::Text(_) if self.phase == Phase::Leaving => return Ok(true),
            Message::Text(text) => adapter.decode(text.as_str(), requested),
            Message::Pong(nonce) => {
                self.ping.take_if(|(sent, _)| sent == nonce);
                return Ok(true);
            }
            Message::Ping(_) => {
                // This takes no earlier answer's place, or nothing would have been read.
                // `poll_write` sees it out.
                self.pong = Some(now + WRITE_TIMEOUT);
                return Ok(true);
            }
            Message::Close(frame) => {
                let code = frame.as_ref().map(|frame| frame.code);
                let normal = matches!(code, None | Some(CloseCode::Normal));
                if self.stop.clean_close_ends && requested && normal {
                    self.complete(Ending::Close)?;
                    return Ok(true);
                }
                self.task.closed_with = Some(code.into());
                return Err(LiveFailure::ClosedByProvider);
            }
            Message::Binary(_) | Message::Frame(_) => return Err(LiveFailure::Malformed),
        };
        if let Some(event) = event.map_err(|_| LiveFailure::Malformed)? {
            self.receive(event)?;
        }
        Ok(true)
    }

    fn receive(&mut self, event: LiveEvent) -> Result<(), LiveFailure> {
        let changed = match event {
            LiveEvent::Interim(span) => self.task.text.interim(&span)?,
            LiveEvent::Committed { span, acknowledges } => {
                let added = self.task.text.commit(&span)?;
                // A span that is only sent again answers nothing.
                if added && acknowledges {
                    self.request.take().ok_or(LiveFailure::SpanOrder)?;
                    if self.phase == Phase::Finishing {
                        self.leave();
                    }
                }
                added
            }
            LiveEvent::Finished { duration_ms } => {
                self.task.stream.reported(duration_ms);
                self.complete(Ending::Summary)?;
                false
            }
            LiveEvent::Overlap => return Err(LiveFailure::Overlap),
            LiveEvent::Refused => return Err(LiveFailure::KeyRefused),
            LiveEvent::Failed => return Err(LiveFailure::ProviderFailed),
        };
        if changed {
            let revision = self.task.preview.withdraw();
            let preview = self.task.text.preview().clone();
            let publish = || self.task.preview.publish(Snapshot { preview, revision });
            self.task.guard.admit(|_| publish())?;
        }
        Ok(())
    }

    /// The provider is done, so what it has not made final by now never will be.
    fn complete(&mut self, by: Ending) -> Result<(), LiveFailure> {
        self.task.ended_by = Some(by);
        if !self.task.text.preview().interim().is_empty() {
            return Err(LiveFailure::Unfinished);
        }
        self.request = None;
        self.leave();
        Ok(())
    }

    /// The final answer is here, so the provider did its work whatever the goodbye brings.
    fn leave(&mut self) {
        self.task.stream.answered();
        self.phase = Phase::Leaving;
        let end = self.stop.end.take().map(message);
        for message in end.into_iter().chain([Message::Close(None)]) {
            self.outbox.push_back((Purpose::Other, message));
        }
    }

    /// Sees out what the socket already holds and then starts the next message, so a provider
    /// that pings without a pause gets its answers and no message loses its turn to them. `silent`
    /// says that a read has just found nothing.
    fn poll_write(&mut self, silent: bool, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        let flushed = self.poll_flush(context)?;
        let starts = match self.outbox.front() {
            None => false,
            Some((Purpose::Request, _)) => {
                silent || (self.heard >= BACKLOG && coop::has_budget_remaining())
            }
            Some(_) => true,
        };
        if self.writing.is_some() || self.pong.is_some() || !starts {
            return Ok(flushed);
        }
        let (ready, _) = self.admit(|socket| socket.poll_ready(context))?;
        if ready.map_err(TransportError::from)?.is_pending() {
            return Ok(flushed);
        }
        let Some((purpose, message)) = self.outbox.pop_front() else {
            return Ok(flushed);
        };
        let (started, now) = self.admit(|socket| socket.start_send(message))?;
        started.map_err(TransportError::from)?;
        match &purpose {
            Purpose::Ping(nonce) => self.ping = Some((nonce.clone(), now + ANSWER_TIMEOUT)),
            Purpose::Request => {
                self.request = Some(Request {
                    by: now + ANSWER_TIMEOUT,
                    warning: None,
                });
            }
            Purpose::Audio { .. } | Purpose::Other => {}
        }
        self.writing = Some((purpose, now + WRITE_TIMEOUT));
        Ok(self.poll_flush(context)? || flushed)
    }

    /// Answers whether something was on its way and the output is empty now.
    ///
    /// The library holds an answer back when its buffer is full, and a flush does not mention that.
    /// Here the buffer never fills: it holds at most one message and one answer, and no message
    /// of an adapter comes within an answer's length of the buffer's limit.
    fn poll_flush(&mut self, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if self.writing.is_none() && self.pong.is_none() {
            return Ok(false);
        }
        let (flushed, now) = self.admit(|socket| socket.poll_flush(context))?;
        if flushed.map_err(TransportError::from)?.is_pending() {
            return Ok(false);
        }
        self.pong = None;
        let Some((purpose, _)) = self.writing.take() else {
            return Ok(true);
        };
        if let Purpose::Audio { samples } = purpose {
            self.last_audio = now;
            self.last_audio_left = Some(Instant::now());
            self.uncommitted_samples += samples;
            self.task.stream.flushed(samples);
        }
        // A provider may not count a ping as a message.
        if !matches!(purpose, Purpose::Ping(_)) {
            self.last_message = now;
        }
        Ok(true)
    }

    /// Whether as much audio as may follow an unanswered commit has left. The answer or its bound
    /// ends that, so nothing needs to wake the session for the queue.
    fn holds_audio(&self) -> bool {
        let limit = self.periodic.as_ref().and_then(|commit| commit.unanswered);
        let spoken = audio_duration(self.uncommitted_samples);
        self.request.is_some() && limit.is_some_and(|limit| limit <= spoken)
    }

    /// Until when the gap after the last chunk holds back the next one, if it does. The gap runs
    /// from the flush Echo observed, so a late wake-up is never made up for. The end of the
    /// recording ends it at once: a stop wakes the session itself, and the capture limit is a
    /// moment to wake up at.
    fn paced_until(&self, now: Instant) -> Option<Instant> {
        // The first chunk follows nothing.
        let gap_ends = self.last_audio_left? + self.audio_gap?;
        let until = self.task.guard.records_until()?.min(gap_ends);
        (now < until).then_some(until)
    }

    /// Takes one chunk from the queue, or notes that there are no more.
    fn poll_audio(&mut self, now: Instant, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if self.audio_ended || self.holds_audio() || self.paced_until(now).is_some() {
            return Ok(false);
        }
        match self.task.audio.poll_recv(context) {
            Poll::Pending => return Ok(false),
            Poll::Ready(Some(chunk)) => {
                let audio = message(self.task.adapter.audio(&chunk));
                let samples = chunk.len();
                self.outbox.push_back((Purpose::Audio { samples }, audio));
            }
            Poll::Ready(None) if self.task.guard.control.signals().audio_ended => {
                self.audio_ended = true;
            }
            Poll::Ready(None) => return Err(LiveFailure::CaptureLost),
        }
        Ok(true)
    }
}

fn message(frame: Frame) -> Message {
    match frame {
        Frame::Text(text) => Message::text(text),
        Frame::Binary(bytes) => Message::binary(bytes),
    }
}
