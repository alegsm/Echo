//! One live dictation: a single task owns the socket from the upgrade to the last frame.
//!
//! The task goes from connecting to streaming to draining, or straight from connecting to
//! draining after an early stop, and closes once. It connects once and sends each sample once.
//! Whatever goes wrong ends it with one `LiveFailure`, no text and no second request.

mod assembler;
mod diagnostics;
mod exchange;
mod input;
mod preview;
mod run;
mod shown;
mod start;

use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use futures_util::future::{select, Either};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep_until, Instant};

pub(crate) use assembler::LivePreview;
use assembler::{Assembler, SpanError};
use diagnostics::{CloseCode, Ending, Evidence, LiveRecord, Stage};
use exchange::Exchange;
pub(crate) use input::LiveInput;
use preview::{Previews, Publisher, Snapshot};
pub(crate) use run::{LivePreviewEvent, LivePublisher, LiveRun, Stream};
pub(crate) use start::Confirmation;
#[cfg(test)]
pub(crate) use start::{LiveFactory, LiveStart};

use super::hosted_drafts::DraftLink;
#[cfg(test)]
use super::hosted_drafts::DraftRevision;
use super::hosted_wait::HOSTED_TIMEOUT;
use super::usage::{LiveStream, RecordingUsage};
use super::SttJobErrorCode;
use crate::audio::AudioCapturePolicy;
use crate::providers::live::transport::{
    self, Endpoint, StatusClass, TransportError, UPGRADE_TIMEOUT,
};
use crate::providers::live::{LiveAdapter, Tail, SAMPLE_RATE};
use crate::services::credentials::polish::{KeyRef, ResolvedKey};

/// From the moment the user stopped to the final text. It covers whatever is still open then:
/// the upgrade, queued audio and outstanding answers. Once the final text is here, it only bounds
/// the last messages of the provider's protocol.
pub(crate) const LIVE_DRAIN_TIMEOUT: Duration = HOSTED_TIMEOUT;
/// 100 ms of audio.
const CHUNK_SAMPLES: usize = SAMPLE_RATE as usize / 10;
/// Twelve seconds, which outlast the longest upgrade.
const QUEUE_CHUNKS: usize = 120;
/// Nothing tells the holder of a key that it changed, so a waiting session looks this often.
const KEY_CHECK_EVERY: Duration = Duration::from_millis(100);

/// Why a session ended without text. It never carries what the provider or the user said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveFailure {
    Canceled,
    MissingKey,
    /// The key was replaced, removed or refused elsewhere while the session held it.
    KeyChanged,
    /// The provider refused the key in this session.
    KeyRefused,
    InvalidEndpoint,
    ConnectFailed,
    UpgradeFailed,
    UpgradeTimeout,
    Disconnected,
    ClosedByProvider,
    PongTimeout,
    CommitTimeout,
    WriteTimeout,
    DrainTimeout,
    /// The provider fell so far behind that audio would have been lost.
    Overflow,
    /// The audio stopped without its explicit end, so its last words may be missing.
    CaptureLost,
    Oversized,
    Malformed,
    /// Final text arrived out of order, changed, or without a request it could answer.
    SpanOrder,
    /// Final text arrived for audio whose words were final already.
    Overlap,
    ProviderFailed,
    /// The provider said it was done while words on show were not final.
    Unfinished,
    /// The provider answered, and there were no words.
    Silence,
}

impl LiveFailure {
    /// The error a dictation job reports for it.
    pub(crate) const fn code(self) -> SttJobErrorCode {
        match self {
            Self::Canceled => SttJobErrorCode::JobCanceled,
            Self::MissingKey | Self::KeyChanged => SttJobErrorCode::MissingProviderKey,
            Self::KeyRefused => SttJobErrorCode::ProviderCredentialRejected,
            Self::UpgradeTimeout
            | Self::PongTimeout
            | Self::CommitTimeout
            | Self::WriteTimeout
            | Self::DrainTimeout => SttJobErrorCode::ProviderTimeout,
            Self::InvalidEndpoint
            | Self::ConnectFailed
            | Self::UpgradeFailed
            | Self::Disconnected
            | Self::ClosedByProvider
            | Self::Overflow
            | Self::ProviderFailed
            | Self::Unfinished => SttJobErrorCode::ProviderFailed,
            Self::Oversized | Self::Malformed | Self::SpanOrder | Self::Overlap => {
                SttJobErrorCode::ProviderInvalidResponse
            }
            Self::CaptureLost => SttJobErrorCode::InvalidAudio,
            Self::Silence => SttJobErrorCode::ProviderSilence,
        }
    }

    /// The word usage keeps for a connection that ended with it before the final answer.
    const fn outcome(self) -> &'static str {
        match self.code() {
            SttJobErrorCode::JobCanceled => "canceled",
            SttJobErrorCode::ProviderTimeout => "timeout",
            _ => "failed",
        }
    }

    const fn reason(self) -> &'static str {
        match self {
            Self::Canceled => "canceled",
            Self::MissingKey => "missing_key",
            Self::KeyChanged => "key_changed",
            Self::KeyRefused => "key_refused",
            Self::InvalidEndpoint => "invalid_endpoint",
            Self::ConnectFailed => "connect_failed",
            Self::UpgradeFailed => "upgrade_failed",
            Self::UpgradeTimeout => "upgrade_timeout",
            Self::Disconnected => "disconnected",
            Self::ClosedByProvider => "closed_by_provider",
            Self::PongTimeout => "pong_timeout",
            Self::CommitTimeout => "commit_timeout",
            Self::WriteTimeout => "write_timeout",
            Self::DrainTimeout => "drain_timeout",
            Self::Overflow => "overflow",
            Self::CaptureLost => "capture_lost",
            Self::Oversized => "oversized",
            Self::Malformed => "malformed",
            Self::SpanOrder => "span_order",
            Self::Overlap => "overlap",
            Self::ProviderFailed => "provider_failed",
            Self::Unfinished => "unfinished",
            Self::Silence => "silence",
        }
    }
}

impl fmt::Display for LiveFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for LiveFailure {}

impl From<TransportError> for LiveFailure {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::Endpoint => Self::InvalidEndpoint,
            TransportError::Connect => Self::ConnectFailed,
            TransportError::KeyRefused => Self::KeyRefused,
            TransportError::Upgrade => Self::UpgradeFailed,
            TransportError::Disconnected => Self::Disconnected,
            TransportError::Oversized => Self::Oversized,
            TransportError::Malformed => Self::Malformed,
        }
    }
}

impl From<SpanError> for LiveFailure {
    fn from(error: SpanError) -> Self {
        match error {
            SpanError::Order => Self::SpanOrder,
            SpanError::Limit => Self::Oversized,
        }
    }
}

/// The committed text of one complete dictation.
#[derive(PartialEq, Eq)]
pub(crate) struct LiveTranscript {
    pub text: String,
    /// The key the provider accepted. The key itself is gone by now.
    pub key: KeyRef,
}

impl fmt::Debug for LiveTranscript {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LiveTranscript(<redacted>)")
    }
}

/// What the outside tells the task. It does not go through the audio queue, so a full queue
/// delays neither a stop nor a cancellation.
///
/// The session holds this lock while it hands over a message, a preview or the result, so a
/// cancellation that has returned is never followed by one. Lock order: these signals first, then
/// the state of the key authority, which is never held across an OS call and knows no session.
/// Nothing waits or blocks while it holds this lock.
#[derive(Default)]
struct Control(Mutex<Signals>);

#[derive(Default)]
struct Signals {
    canceled: bool,
    /// The capture itself lost audio.
    lost: bool,
    overflowed: bool,
    /// The dictation is over, and nothing else needs the recording.
    capture_over: bool,
    /// All audio is in the queue.
    audio_ended: bool,
    /// When the capture ends the recording by itself. Known once the microphone starts.
    capture_limit: Option<Instant>,
    stop_requested: Option<Instant>,
    queue_peak: usize,
    task: Option<Waker>,
    /// Waits beside `task` for the end of the recording. Neither replaces the other.
    ending: Option<Waker>,
    #[cfg(test)]
    key_checks: std::cell::Cell<usize>,
}

impl Signals {
    /// Whether anything but the clock and the key ends the dictation. Cancellation comes first.
    fn check(&self) -> Result<(), LiveFailure> {
        if self.canceled {
            return Err(LiveFailure::Canceled);
        }
        if self.lost {
            return Err(LiveFailure::CaptureLost);
        }
        if self.overflowed {
            return Err(LiveFailure::Overflow);
        }
        Ok(())
    }

    /// Whether the user is still recording and nothing has ended the dictation.
    fn records(&self) -> bool {
        self.stop_requested.is_none() && self.check().is_ok()
    }

    /// The start of the drain: the stop, or the capture limit if nobody stops. Until the microphone
    /// starts, the longest recording counts from `opened`, so that no session waits without an end.
    fn drains_from(&self, opened: Instant) -> Instant {
        let longest = AudioCapturePolicy::default().maximum_capture_duration;
        let limit = self.capture_limit.unwrap_or(opened + longest);
        self.stop_requested.map_or(limit, |stop| stop.min(limit))
    }
}

impl Control {
    fn signals(&self) -> MutexGuard<'_, Signals> {
        self.0.lock().expect("live session signals")
    }

    fn signal(&self, change: impl FnOnce(&mut Signals)) {
        let mut signals = self.signals();
        change(&mut signals);
        let wakers = [signals.task.take(), signals.ending.take()];
        drop(signals);
        wakers.into_iter().flatten().for_each(Waker::wake);
    }

    fn stop(&self, requested: Instant) {
        self.signal(|signals| {
            let first = signals.stop_requested.unwrap_or(requested);
            signals.stop_requested = Some(first.min(requested));
        });
    }

    fn wake_on_signal(&self, context: &Context<'_>) {
        self.signals().task = Some(context.waker().clone());
    }
}

/// Reaches a dictation from outside its task, before its session starts as well.
#[derive(Clone)]
pub(crate) struct LiveControl(Arc<Control>);

impl LiveControl {
    pub(crate) fn cancel(&self) {
        self.0.signal(|signals| signals.canceled = true);
    }

    /// Tells the capture that nobody waits for more of this recording.
    pub(crate) fn end_capture(&self) {
        self.0.signals().capture_over = true;
    }

    /// Whether the capture itself lost audio.
    fn lost_audio(&self) -> bool {
        self.0.signals().lost
    }

    /// Whether the user is still recording and nothing has ended the dictation.
    fn records(&self) -> bool {
        self.0.signals().records()
    }

    /// Resolves once `records` answers false. It has a waker of its own, for one waiter at a time.
    async fn ended(&self) {
        poll_fn(|context| {
            let mut signals = self.0.signals();
            if !signals.records() {
                return Poll::Ready(());
            }
            signals.ending = Some(context.waker().clone());
            Poll::Pending
        })
        .await;
    }

    /// When the user stopped.
    pub(crate) fn stopped(&self) -> Option<Instant> {
        self.0.signals().stop_requested
    }
}

/// The controls of one live dictation. Dropping it cancels the dictation.
pub(crate) struct LiveSession {
    control: Arc<Control>,
    previews: Previews,
    completion: oneshot::Receiver<Result<LiveTranscript, LiveFailure>>,
}

impl LiveSession {
    /// The user stopped at `requested`. The drain time runs from the earliest stop.
    #[cfg(test)]
    pub(crate) fn stop(&self, requested: Instant) {
        self.control.stop(requested);
    }

    pub(crate) fn cancel(&self) {
        self.control.signal(|signals| signals.canceled = true);
    }

    /// The text so far, as a copy.
    #[cfg(test)]
    pub(crate) fn preview(&self) -> LivePreview {
        self.previews.latest()
    }

    /// Waits for text that came after the last copy this returned. `None` means that the session
    /// is over and nothing did.
    #[cfg(test)]
    pub(crate) async fn next_preview(&mut self) -> Option<LivePreview> {
        Some(self.previews.next().await?.preview)
    }

    /// Waits for whichever comes first: the result, or text that came after the last copy this
    /// returned. After the result, call it no more.
    pub(crate) async fn next(&mut self) -> LiveStep {
        let previews = &mut self.previews;
        let completion = &mut self.completion;
        let preview = pin!(async move {
            match previews.next().await {
                Some(snapshot) => snapshot,
                // The session is over, so the result decides.
                None => std::future::pending().await,
            }
        });
        match select(completion, preview).await {
            Either::Left((result, _)) => {
                LiveStep::Finished(result.unwrap_or(Err(LiveFailure::Canceled)))
            }
            Either::Right((snapshot, _)) => LiveStep::Preview(snapshot),
        }
    }

    /// Waits for the one result. Call it until it answers, and not again.
    pub(crate) async fn finished(&mut self) -> Result<LiveTranscript, LiveFailure> {
        (&mut self.completion)
            .await
            .unwrap_or(Err(LiveFailure::Canceled))
    }
}

/// What a live dictation did next.
pub(crate) enum LiveStep {
    Preview(Snapshot),
    Finished(Result<LiveTranscript, LiveFailure>),
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The session takes no more audio. `LiveSession::finished` says why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IngressClosed;

/// Takes 16 kHz mono samples from the capture thread. It never blocks.
pub(crate) struct LiveIngress {
    control: Arc<Control>,
    queue: Option<mpsc::Sender<Vec<i16>>>,
    pending: Vec<i16>,
    tail: Tail,
}

impl LiveIngress {
    /// Queues whole chunks and keeps the rest. When the queue is full the session fails,
    /// because dropping a chunk would silently lose words.
    pub(crate) fn push(&mut self, mut samples: &[i16]) -> Result<(), IngressClosed> {
        while !samples.is_empty() {
            let room = CHUNK_SAMPLES - self.pending.len();
            let (fits, rest) = samples.split_at(room.min(samples.len()));
            self.pending.extend_from_slice(fits);
            samples = rest;
            if self.pending.len() == CHUNK_SAMPLES {
                self.queue_pending()?;
            }
        }
        Ok(())
    }

    /// The recording is complete. Queues the last chunk as the provider takes it. A session that
    /// nobody has stopped yet stops now.
    pub(crate) fn finish(&mut self) {
        if self.queue.is_some() && !self.pending.is_empty() {
            match self.tail {
                #[cfg(test)]
                Tail::Padded => self.pending.resize(CHUNK_SAMPLES, 0),
                Tail::Exact => {}
            }
            // A failure here has already reached the session.
            let _ = self.queue_pending();
        }
        self.control.signal(|signals| {
            signals.audio_ended = true;
            signals.stop_requested.get_or_insert_with(Instant::now);
        });
        self.queue = None;
    }

    fn queue_pending(&mut self) -> Result<(), IngressClosed> {
        let queue = self.queue.as_ref().ok_or(IngressClosed)?;
        let chunk = std::mem::replace(&mut self.pending, Vec::with_capacity(CHUNK_SAMPLES));
        match queue.try_send(chunk) {
            Ok(()) => {
                let waiting = queue.max_capacity() - queue.capacity();
                let mut signals = self.control.signals();
                signals.queue_peak = signals.queue_peak.max(waiting);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.control.signal(|signals| signals.overflowed = true);
                Err(IngressClosed)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(IngressClosed),
        }
    }
}

/// Audio that is already recorded while nothing may be sent yet. It holds the queue the session
/// will read, so waiting costs no memory beyond it.
pub(crate) struct LiveQueue {
    control: Arc<Control>,
    audio: mpsc::Receiver<Vec<i16>>,
    opened: Instant,
    /// Where the session's text goes besides the overlay. Set once the drafts are permitted.
    drafts: DraftLink,
    /// Drafts that a test makes itself, in place of those of the speech.
    #[cfg(test)]
    pub fed: Option<tokio::sync::watch::Receiver<DraftRevision>>,
}

/// Opens the queue of one live dictation. `tail` is that of the adapter the session will use.
pub(crate) fn queue(tail: Tail) -> (LiveQueue, LiveIngress) {
    let control = Arc::<Control>::default();
    let (queue, audio) = mpsc::channel(QUEUE_CHUNKS);
    (
        LiveQueue {
            control: Arc::clone(&control),
            audio,
            opened: Instant::now(),
            drafts: DraftLink::default(),
            #[cfg(test)]
            fed: None,
        },
        LiveIngress {
            control,
            queue: Some(queue),
            pending: Vec::with_capacity(CHUNK_SAMPLES),
            tail,
        },
    )
}

impl LiveQueue {
    pub(crate) fn control(&self) -> LiveControl {
        LiveControl(Arc::clone(&self.control))
    }

    /// Waits for `step`, which must come before the session starts. What ends a session ends this
    /// wait too: a cancellation, lost audio, a full queue, and the drain time after a stop.
    pub(crate) async fn until<T>(&self, step: impl Future<Output = T>) -> Result<T, LiveFailure> {
        let mut step = pin!(step);
        let mut timer = pin!(sleep_until(self.opened));
        poll_fn(|context| {
            self.control.wake_on_signal(context);
            loop {
                let drained_by = {
                    let signals = self.control.signals();
                    signals.check()?;
                    signals.drains_from(self.opened) + LIVE_DRAIN_TIMEOUT
                };
                if drained_by <= Instant::now() {
                    return Poll::Ready(Err(LiveFailure::DrainTimeout));
                }
                if let Poll::Ready(done) = step.as_mut().poll(context) {
                    return Poll::Ready(Ok(done));
                }
                timer.as_mut().reset(drained_by);
                ready!(timer.as_mut().poll(context));
            }
        })
        .await
    }

    /// Prepares the session over this queue. It starts when the returned task is spawned.
    /// `refused` runs at most once, with the reference that admits the "invalid" status, and only
    /// when the provider refused `key` while it was still the saved one. The session writes its
    /// diagnostic record only with `debug_log`, the user's Debug log setting. `usage` gets its
    /// connection either way.
    pub(crate) fn start<A: LiveAdapter + 'static>(
        self,
        adapter: A,
        key: Arc<ResolvedKey>,
        debug_log: bool,
        usage: RecordingUsage,
        refused: impl FnOnce(KeyRef) + Send + 'static,
    ) -> (LiveSession, impl Future<Output = ()> + Send) {
        let (preview, previews) = preview::channel(self.drafts);
        let (complete, completion) = oneshot::channel();
        let task = Task {
            adapter,
            guard: Guard {
                control: Arc::clone(&self.control),
                key,
                opened: self.opened,
                started: Instant::now(),
            },
            audio: self.audio,
            preview,
            text: Assembler::default(),
            stream: LiveStream::new(usage),
            upgrade_answered: None,
            ended_by: None,
            closed_with: None,
        };
        (
            LiveSession {
                control: self.control,
                previews,
                completion,
            },
            task.run(debug_log, refused, complete),
        )
    }
}

/// What must hold for the session to go on at all.
struct Guard {
    control: Arc<Control>,
    key: Arc<ResolvedKey>,
    /// When the queue opened. It bounds the session until the capture has told its limit.
    opened: Instant,
    started: Instant,
}

impl Guard {
    fn drains_from(&self) -> Instant {
        self.control.signals().drains_from(self.opened)
    }

    /// When the recording ends at the latest, or `None` once the user has stopped or it has ended.
    fn records_until(&self) -> Option<Instant> {
        let signals = self.control.signals();
        let stopped = signals.stop_requested.is_some();
        (!stopped).then(|| signals.drains_from(self.opened))
    }

    /// Does `step` only while the session may go on, and lets no cancellation return between
    /// the check and the step. Cancellation comes first. `step` gets the start of the drain as it
    /// is under this check, and must not touch the signals.
    /// Every turn of a wait goes through here once, so a waiting session looks at its key no more
    /// often than `KEY_CHECK_EVERY`.
    fn admit<T>(&self, step: impl FnOnce(Instant) -> T) -> Result<T, LiveFailure> {
        let signals = self.control.signals();
        signals.check()?;
        #[cfg(test)]
        signals.key_checks.set(signals.key_checks.get() + 1);
        if !self.key.is_current() {
            return Err(LiveFailure::KeyChanged);
        }
        let drains_from = signals.drains_from(self.opened);
        if drains_from + LIVE_DRAIN_TIMEOUT <= Instant::now() {
            return Err(LiveFailure::DrainTimeout);
        }
        Ok(step(drains_from))
    }

    /// Waits for one step of the connection, at most until `upgraded_by`.
    async fn wait<T>(
        &self,
        upgraded_by: Instant,
        step: impl Future<Output = Result<T, TransportError>>,
    ) -> Result<T, LiveFailure> {
        let mut step = pin!(step);
        let mut timer = pin!(sleep_until(upgraded_by));
        poll_fn(|context| {
            self.control.wake_on_signal(context);
            loop {
                let now = Instant::now();
                let step = self.admit(|_| {
                    let in_time = now < upgraded_by;
                    in_time.then(|| step.as_mut().poll(context))
                })?;
                match step {
                    None => return Poll::Ready(Err(LiveFailure::UpgradeTimeout)),
                    Some(Poll::Ready(done)) => {
                        return Poll::Ready(done.map_err(LiveFailure::from));
                    }
                    Some(Poll::Pending) => {}
                }
                let next = upgraded_by.min(self.drains_from() + LIVE_DRAIN_TIMEOUT);
                timer.as_mut().reset(next.min(now + KEY_CHECK_EVERY));
                ready!(timer.as_mut().poll(context));
            }
        })
        .await
    }
}

struct Task<A> {
    adapter: A,
    guard: Guard,
    audio: mpsc::Receiver<Vec<i16>>,
    preview: Publisher,
    text: Assembler,
    stream: LiveStream,
    /// The class of the answer that refused the upgrade.
    upgrade_answered: Option<StatusClass>,
    /// What said that the provider was done.
    ended_by: Option<Ending>,
    /// The code of a close that was not a normal end.
    closed_with: Option<CloseCode>,
}

impl<A: LiveAdapter> Task<A> {
    async fn run(
        self,
        debug_log: bool,
        refused: impl FnOnce(KeyRef),
        complete: oneshot::Sender<Result<LiveTranscript, LiveFailure>>,
    ) {
        // A task that is dropped lets go of this before `complete`, so nobody hears that the
        // session is over while its usage is still open.
        let mut task = self;
        // The socket is closed when this returns.
        let mut result = task.converse().await;
        // Whoever hears of the end below must not find a draft that could still leave.
        task.preview.withdraw();
        task.stream
            .settle(result.map_or_else(LiveFailure::outcome, |()| "succeeded"));
        let mut record = task.record();
        let Guard { control, key, .. } = task.guard;
        if result == Err(LiveFailure::KeyRefused) {
            key.refuse(refused);
        }
        let reference = key.reference();
        let text = task.text.into_committed();
        drop(task.audio);
        {
            // One step for a cancellation: it comes before the decision, or the receiver has the
            // result already.
            let signals = control.signals();
            if signals.canceled {
                result = Err(LiveFailure::Canceled);
            } else if result.is_ok() && !key.is_current() {
                result = Err(LiveFailure::KeyChanged);
            }
            drop(key);
            let _ = complete.send(result.map(|()| LiveTranscript {
                text,
                key: reference,
            }));
        }
        record.failure = result.err();
        if debug_log {
            log::info!("{record}");
        }
    }

    /// The session as it stands, before anything has decided that it failed.
    fn record(&self) -> LiveRecord {
        let now = Instant::now();
        let signals = self.guard.control.signals();
        let drains_from = signals.drains_from(self.guard.opened);
        let stage = if drains_from <= now {
            Stage::Draining
        } else if self.stream.is_opened() {
            Stage::Streaming
        } else {
            Stage::Connecting
        };
        LiveRecord {
            provider: self.adapter.provider(),
            stage,
            failure: None,
            elapsed_ms: (now - self.guard.started).as_millis(),
            audio_ms: audio_duration(self.stream.samples()).as_millis(),
            queue_peak: signals.queue_peak,
            evidence: self.adapter.report().map(|report| Evidence {
                report,
                audio_left: self.stream.samples() > 0,
                upgrade_answered: self.upgrade_answered,
                ended_by: self.ended_by,
                closed_with: self.closed_with,
                drain_ms: now.saturating_duration_since(drains_from).as_millis(),
            }),
        }
    }

    async fn converse(&mut self) -> Result<(), LiveFailure> {
        let key = &self.guard.key;
        if key.as_str().trim().is_empty() || !key.is_current() {
            return Err(LiveFailure::MissingKey);
        }
        let endpoint = Endpoint::new(self.adapter.origin(), &self.adapter.path_and_query())?;
        let upgraded_by = self.guard.started + UPGRADE_TIMEOUT;
        #[cfg(not(test))]
        let connection = transport::connect(&endpoint);
        #[cfg(test)]
        let connection = transport::connect_over(self.adapter.opened(), &endpoint);
        let connection = self.guard.wait(upgraded_by, connection).await?;
        let credential = self
            .adapter
            .credential(self.guard.key.as_str())
            .map_err(|_| LiveFailure::UpgradeFailed)?;
        // `wait` admits the request that carries the key like any other message.
        let answered = &mut self.upgrade_answered;
        let (model, hosted) = self.adapter.usage();
        let stream = &mut self.stream;
        let dispatched = || stream.dispatched(model, hosted);
        let socket = transport::upgrade(&endpoint, connection, credential, answered, dispatched);
        let socket = self.guard.wait(upgraded_by, socket).await?;
        self.stream.opened();
        let mut exchange = Exchange::new(self, socket);
        poll_fn(|context| exchange.poll(context)).await?;
        if self.text.preview().committed().trim().is_empty() {
            return Err(LiveFailure::Silence);
        }
        Ok(())
    }
}

fn audio_duration(samples: usize) -> Duration {
    Duration::from_secs(samples as u64) / SAMPLE_RATE
}

#[cfg(test)]
pub(crate) mod tests;
