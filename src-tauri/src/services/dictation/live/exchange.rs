//! The conversation over an open socket, driven by one task that can wait for the provider,
//! for audio, for a write and for the clock at the same time.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Sink, Stream};
use tokio::time::{sleep_until, Instant, Sleep};
use tokio_tungstenite::tungstenite::protocol::Message;

use super::{audio_duration, LiveFailure, Task, KEY_CHECK_EVERY};
use crate::providers::live::transport::{Socket, TransportError, WRITE_TIMEOUT};
use crate::providers::live::{
    Frame, KeepAlive, LiveAdapter, LiveEvent, PeriodicCommit, StopActions,
};

const PING_EVERY: Duration = Duration::from_secs(10);
/// How long the provider may take to answer a ping or a commit.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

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

pub(super) struct Exchange<'a, A> {
    task: &'a mut Task<A>,
    socket: Socket,
    keep_alive: Option<KeepAlive>,
    periodic: Option<PeriodicCommit>,
    stop: StopActions,
    phase: Phase,
    timer: Pin<Box<Sleep>>,
    /// Messages that leave before any more audio does.
    outbox: VecDeque<(Purpose, Message)>,
    /// The one message on its way, and when the output must have been empty.
    writing: Option<(Purpose, Instant)>,
    /// When the output must have been empty since the provider's ping was read. The socket library
    /// writes the answer itself, so it takes the place of no message.
    ///
    /// `WRITE_TIMEOUT` limits how long the socket's output may stay backed up. It runs from the
    /// first unsent byte: from the `start_send` of a message, or from the moment a ping is read.
    /// Bytes that leave, later messages and later pings give no more time. Only output that was
    /// empty once does.
    pong: Option<Instant>,
    next_ping: Instant,
    /// The outstanding ping, and when its answer must be here.
    ping: Option<(Bytes, Instant)>,
    /// When the outstanding request for committed text must be answered.
    request: Option<Instant>,
    audio_ended: bool,
    last_audio: Instant,
    last_message: Instant,
    uncommitted_samples: usize,
}

impl<'a, A: LiveAdapter> Exchange<'a, A> {
    pub(super) fn new(task: &'a mut Task<A>, socket: Socket) -> Self {
        let now = Instant::now();
        Self {
            keep_alive: task.adapter.keep_alive(),
            periodic: task.adapter.periodic_commit(),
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
            audio_ended: false,
            last_audio: now,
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

    /// Writes, reads and takes audio until none of them can go on, then waits for all of them
    /// together. A write that stalls therefore never holds up a read, and a provider that never
    /// stops talking or pinging never holds up a message.
    ///
    /// Every turn first ends the session if a deadline has passed. It writes before it reads,
    /// because a read also writes and does not tell: output that emptied there would go unnoticed,
    /// and the answer to the ping it returns would inherit the time of the one before.
    fn converse(&mut self, context: &mut Context<'_>) -> Poll<Result<(), LiveFailure>> {
        self.task.guard.control.wake_on_signal(context);
        loop {
            let now = Instant::now();
            let answers = self.check_answers(now);
            self.task.guard.admit(|| answers)??;
            let wrote = self.poll_write(now, context)?;
            if self.phase == Phase::Leaving && self.is_idle() {
                return Poll::Ready(Ok(()));
            }
            let read = self.poll_read(context)?;
            let queued = self.poll_queue(now, context)?;
            if read || wrote || queued {
                continue;
            }
            let wake = self.next_wake(now);
            self.timer.as_mut().reset(wake);
            ready!(self.timer.as_mut().poll(context));
        }
    }

    /// Whether no message waits or is on its way.
    fn is_idle(&self) -> bool {
        self.outbox.is_empty() && self.writing.is_none()
    }

    fn check_answers(&self, now: Instant) -> Result<(), LiveFailure> {
        let late = |by: Option<Instant>| by.is_some_and(|by| by <= now);
        if late(self.writing.as_ref().map(|(_, by)| *by)) || late(self.pong) {
            return Err(LiveFailure::WriteTimeout);
        }
        if late(self.ping.as_ref().map(|(_, by)| *by)) {
            return Err(LiveFailure::PongTimeout);
        }
        if late(self.request) {
            return Err(LiveFailure::CommitTimeout);
        }
        Ok(())
    }

    /// Queues the next message once everything before it has left: what is due now, or else one
    /// chunk of audio.
    fn poll_queue(&mut self, now: Instant, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if !self.is_idle() {
            return Ok(false);
        }
        self.queue_due(now);
        Ok(!self.outbox.is_empty() || self.poll_audio(context)?)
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
                let commit = message(commit.frame.clone());
                self.uncommitted_samples = 0;
                self.outbox.push_back((Purpose::Request, commit));
                return;
            }
            if self.audio_ended && self.last_audio + self.stop.quiet <= now {
                let finish = message(self.stop.finish.clone());
                self.phase = Phase::Finishing;
                self.outbox.push_back((Purpose::Request, finish));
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

    /// The next moment at which something can be due or late.
    fn next_wake(&self, now: Instant) -> Instant {
        let mut moments = vec![
            Some(self.task.guard.drained_by()),
            self.writing.as_ref().map(|(_, by)| *by),
            self.pong,
            self.ping.as_ref().map(|(_, by)| *by),
            self.request,
        ];
        if self.is_idle() {
            let keep_alive = self.keep_alive.as_ref();
            moments.extend([
                Some(self.next_ping),
                Some(self.last_audio + self.stop.quiet),
                keep_alive.map(|keep_alive| self.last_message + keep_alive.idle),
            ]);
        }
        moments
            .into_iter()
            .flatten()
            // One that has passed was handled above or waits for something else.
            .filter(|moment| *moment > now)
            .fold(now + KEY_CHECK_EVERY, Instant::min)
    }

    /// Reading is admitted like a write, because it can send the answer to an earlier ping.
    fn poll_read(&mut self, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        let socket = Pin::new(&mut self.socket);
        let message = match self.task.guard.admit(|| socket.poll_next(context))? {
            Poll::Pending => return Ok(false),
            Poll::Ready(None) => return Err(LiveFailure::Disconnected),
            Poll::Ready(Some(message)) => message.map_err(TransportError::from)?,
        };
        let adapter = &mut self.task.adapter;
        let event = match &message {
            // Too late to change the result.
            Message::Text(_) if self.phase == Phase::Leaving => return Ok(true),
            Message::Text(text) => adapter.decode(text.as_str()),
            Message::Pong(nonce) => {
                self.ping.take_if(|(sent, _)| sent == nonce);
                return Ok(true);
            }
            Message::Ping(_) => {
                // `poll_write` sees the answer out.
                self.pong.get_or_insert(Instant::now() + WRITE_TIMEOUT);
                return Ok(true);
            }
            Message::Close(_) => return Err(LiveFailure::ClosedByProvider),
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
            LiveEvent::Refused => return Err(LiveFailure::KeyRefused),
            LiveEvent::Failed => return Err(LiveFailure::ProviderFailed),
        };
        if changed {
            let preview = self.task.text.preview().clone();
            let publish = || self.task.preview.publish(preview);
            self.task.guard.admit(publish)?;
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.phase = Phase::Leaving;
        let end = self.stop.end.take().map(message);
        for message in end.into_iter().chain([Message::Close(None)]) {
            self.outbox.push_back((Purpose::Other, message));
        }
    }

    /// Sees out what the socket already holds and then starts the next message, so a provider
    /// that pings without a pause gets its answers and no message loses its turn to them. The
    /// socket takes a message only inside `admit`.
    fn poll_write(&mut self, now: Instant, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        let flushed = self.poll_flush(now, context)?;
        if self.writing.is_some() || self.pong.is_some() || self.outbox.is_empty() {
            return Ok(flushed);
        }
        let socket = Pin::new(&mut self.socket);
        let ready = self.task.guard.admit(|| socket.poll_ready(context))?;
        if ready.map_err(TransportError::from)?.is_pending() {
            return Ok(flushed);
        }
        let Some((purpose, message)) = self.outbox.pop_front() else {
            return Ok(flushed);
        };
        let socket = Pin::new(&mut self.socket);
        let started = self.task.guard.admit(|| socket.start_send(message))?;
        started.map_err(TransportError::from)?;
        match &purpose {
            Purpose::Ping(nonce) => self.ping = Some((nonce.clone(), now + ANSWER_TIMEOUT)),
            Purpose::Request => self.request = Some(now + ANSWER_TIMEOUT),
            Purpose::Audio { .. } | Purpose::Other => {}
        }
        self.writing = Some((purpose, now + WRITE_TIMEOUT));
        Ok(self.poll_flush(now, context)? || flushed)
    }

    /// Answers whether something was on its way and the output is empty now.
    fn poll_flush(&mut self, now: Instant, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if self.writing.is_none() && self.pong.is_none() {
            return Ok(false);
        }
        // A full buffer holds one answer back, and the flush that empties the buffer does not
        // mention it. The second flush sends it.
        for _ in 0..2 {
            let socket = Pin::new(&mut self.socket);
            let flushed = self.task.guard.admit(|| socket.poll_flush(context))?;
            if flushed.map_err(TransportError::from)?.is_pending() {
                return Ok(false);
            }
        }
        self.pong = None;
        let Some((purpose, _)) = self.writing.take() else {
            return Ok(true);
        };
        if let Purpose::Audio { samples } = purpose {
            self.last_audio = now;
            self.uncommitted_samples += samples;
            self.task.samples_sent += samples;
        }
        // A provider may not count a ping as a message.
        if !matches!(purpose, Purpose::Ping(_)) {
            self.last_message = now;
        }
        Ok(true)
    }

    /// Takes one chunk from the queue, or notes that there are no more.
    fn poll_audio(&mut self, context: &mut Context<'_>) -> Result<bool, LiveFailure> {
        if self.audio_ended {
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
