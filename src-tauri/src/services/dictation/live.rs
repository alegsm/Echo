//! One live dictation: a single task owns the socket from the upgrade to the last frame.
//!
//! The task goes from connecting to streaming to draining, or straight from connecting to
//! draining after an early stop, and closes once. It connects once and sends each sample once.
//! Whatever goes wrong ends it with one `LiveFailure`, no text and no second request.

mod assembler;
mod diagnostics;
mod exchange;

use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{ready, Context, Poll, Waker};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{sleep_until, Instant};

pub(crate) use assembler::LivePreview;
use assembler::{Assembler, SpanError};
use diagnostics::{LiveRecord, Stage};
use exchange::Exchange;

use super::SttJobErrorCode;
use crate::audio::AudioCapturePolicy;
use crate::providers::live::transport::{self, Endpoint, TransportError, UPGRADE_TIMEOUT};
use crate::providers::live::{LiveAdapter, SAMPLE_RATE};
use crate::services::credentials::polish::{KeyRef, ResolvedKey};

/// From the moment the user stopped to the final text. It covers whatever is still open then:
/// the upgrade, queued audio, outstanding answers and the end of the provider's protocol.
pub(crate) const LIVE_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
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
    ProviderFailed,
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
            | Self::ProviderFailed => SttJobErrorCode::ProviderFailed,
            Self::Oversized | Self::Malformed | Self::SpanOrder => {
                SttJobErrorCode::ProviderInvalidResponse
            }
            Self::CaptureLost => SttJobErrorCode::InvalidAudio,
            Self::Silence => SttJobErrorCode::ProviderSilence,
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
            Self::ProviderFailed => "provider_failed",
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
#[derive(Default)]
struct Control(Mutex<Signals>);

#[derive(Default)]
struct Signals {
    canceled: bool,
    overflowed: bool,
    /// All audio is in the queue.
    audio_ended: bool,
    stop_requested: Option<Instant>,
    queue_peak: usize,
    task: Option<Waker>,
}

impl Control {
    fn signals(&self) -> MutexGuard<'_, Signals> {
        self.0.lock().expect("live session signals")
    }

    fn signal(&self, change: impl FnOnce(&mut Signals)) {
        let mut signals = self.signals();
        change(&mut signals);
        let task = signals.task.take();
        drop(signals);
        if let Some(task) = task {
            task.wake();
        }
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

    /// Runs `publish` unless the session was canceled. A cancellation that has returned is
    /// therefore never followed by another preview or by a successful result.
    fn unless_canceled<T>(&self, publish: impl FnOnce() -> T) -> Result<T, LiveFailure> {
        let signals = self.signals();
        if signals.canceled {
            return Err(LiveFailure::Canceled);
        }
        Ok(publish())
    }
}

/// The controls of one live dictation. Dropping it cancels the dictation.
pub(crate) struct LiveSession {
    control: Arc<Control>,
    preview: watch::Receiver<LivePreview>,
    completion: oneshot::Receiver<Result<LiveTranscript, LiveFailure>>,
}

impl LiveSession {
    /// The user stopped at `requested`. The drain time runs from the earliest stop.
    pub(crate) fn stop(&self, requested: Instant) {
        self.control.stop(requested);
    }

    pub(crate) fn cancel(&self) {
        self.control.signal(|signals| signals.canceled = true);
    }

    /// Waits for the one result. Call it until it answers, and not again.
    pub(crate) async fn finished(&mut self) -> Result<LiveTranscript, LiveFailure> {
        (&mut self.completion)
            .await
            .unwrap_or(Err(LiveFailure::Canceled))
    }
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

    /// The recording is complete. Pads the last chunk with silence and queues it. A session
    /// that nobody has stopped yet stops now.
    pub(crate) fn finish(&mut self) {
        if self.queue.is_some() && !self.pending.is_empty() {
            self.pending.resize(CHUNK_SAMPLES, 0);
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

/// Prepares one live dictation. It starts when the returned task is spawned. `refused` runs at
/// most once, with the reference that admits the "invalid" status, and only when the provider
/// refused `key` while it was still the saved one.
pub(crate) fn session<A: LiveAdapter + 'static>(
    adapter: A,
    key: Arc<ResolvedKey>,
    refused: impl FnOnce(KeyRef) + Send + 'static,
) -> (LiveSession, LiveIngress, impl Future<Output = ()> + Send) {
    let control = Arc::<Control>::default();
    let (queue, audio) = mpsc::channel(QUEUE_CHUNKS);
    let (preview, previews) = watch::channel(LivePreview::default());
    let (complete, completion) = oneshot::channel();
    let task = Task {
        adapter,
        guard: Guard {
            control: Arc::clone(&control),
            key,
            started: Instant::now(),
        },
        audio,
        preview,
        text: Assembler::default(),
        connected: false,
        samples_sent: 0,
    };
    (
        LiveSession {
            control: Arc::clone(&control),
            preview: previews,
            completion,
        },
        LiveIngress {
            control,
            queue: Some(queue),
            pending: Vec::with_capacity(CHUNK_SAMPLES),
        },
        task.run(refused, complete),
    )
}

/// What must hold for the session to go on at all.
struct Guard {
    control: Arc<Control>,
    key: Arc<ResolvedKey>,
    started: Instant,
}

impl Guard {
    /// The start of the drain: the stop, or the capture limit if nobody stops.
    fn drains_from(&self) -> Instant {
        let limit = self.started + AudioCapturePolicy::default().maximum_capture_duration;
        let stop = self.control.signals().stop_requested;
        stop.map_or(limit, |stop| stop.min(limit))
    }

    fn drained_by(&self) -> Instant {
        self.drains_from() + LIVE_DRAIN_TIMEOUT
    }

    /// Runs before every send and at every turn of a wait. Cancellation comes first.
    fn check(&self, now: Instant) -> Result<(), LiveFailure> {
        let signals = self.control.signals();
        if signals.canceled {
            return Err(LiveFailure::Canceled);
        }
        if signals.overflowed {
            return Err(LiveFailure::Overflow);
        }
        drop(signals);
        if !self.key.is_current() {
            return Err(LiveFailure::KeyChanged);
        }
        if self.drained_by() <= now {
            return Err(LiveFailure::DrainTimeout);
        }
        Ok(())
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
                self.check(now)?;
                if upgraded_by <= now {
                    return Poll::Ready(Err(LiveFailure::UpgradeTimeout));
                }
                if let Poll::Ready(done) = step.as_mut().poll(context) {
                    return Poll::Ready(done.map_err(LiveFailure::from));
                }
                let next = upgraded_by.min(self.drained_by());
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
    preview: watch::Sender<LivePreview>,
    text: Assembler,
    connected: bool,
    samples_sent: usize,
}

impl<A: LiveAdapter> Task<A> {
    async fn run(
        mut self,
        refused: impl FnOnce(KeyRef),
        complete: oneshot::Sender<Result<LiveTranscript, LiveFailure>>,
    ) {
        // The socket is closed when this returns.
        let mut result = self.converse().await;
        let Guard { control, key, .. } = &self.guard;
        if result == Err(LiveFailure::KeyRefused) {
            key.refuse(refused);
        }
        let accepted = control.unless_canceled(|| {
            if result.is_ok() && !key.is_current() {
                result = Err(LiveFailure::KeyChanged);
            }
            result
        });
        let result = accepted.and_then(|result| result);
        log::info!("{}", self.record(result.err()));
        let key = key.reference();
        drop((self.audio, self.guard));
        let _ = complete.send(result.map(|()| LiveTranscript {
            text: self.text.into_committed(),
            key,
        }));
    }

    fn record(&self, failure: Option<LiveFailure>) -> LiveRecord {
        let now = Instant::now();
        let stage = if self.guard.drains_from() <= now {
            Stage::Draining
        } else if self.connected {
            Stage::Streaming
        } else {
            Stage::Connecting
        };
        LiveRecord {
            provider: self.adapter.provider(),
            stage,
            failure,
            elapsed_ms: (now - self.guard.started).as_millis(),
            audio_ms: audio_duration(self.samples_sent).as_millis(),
            queue_peak: self.guard.control.signals().queue_peak,
        }
    }

    async fn converse(&mut self) -> Result<(), LiveFailure> {
        let key = &self.guard.key;
        if key.as_str().trim().is_empty() || !key.is_current() {
            return Err(LiveFailure::MissingKey);
        }
        let endpoint = Endpoint::new(self.adapter.origin(), &self.adapter.path_and_query())?;
        let upgraded_by = self.guard.started + UPGRADE_TIMEOUT;
        let connection = transport::connect(&endpoint);
        let connection = self.guard.wait(upgraded_by, connection).await?;
        let credential = self
            .adapter
            .credential(self.guard.key.as_str())
            .map_err(|_| LiveFailure::UpgradeFailed)?;
        // `wait` checks the key once more before the request that carries it leaves.
        let socket = transport::upgrade(&endpoint, connection, credential);
        let socket = self.guard.wait(upgraded_by, socket).await?;
        self.connected = true;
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
mod tests;
