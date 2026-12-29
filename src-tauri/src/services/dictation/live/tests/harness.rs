//! Real loopback sockets, or a `wire` in memory, on a clock the test moves. The peer is written
//! against the two invented protocols of `providers::live::fixtures` and the documented ones of
//! Scribe v3 Live and Deepgram Nova-3, and does only what a test tells it to.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::future::{select, Either};
use futures_util::{FutureExt, SinkExt, StreamExt};
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::time::{self, Instant};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Message, Role};
use tokio_tungstenite::WebSocketStream;

use super::super::{
    queue, LiveControl, LiveFailure, LiveIngress, LivePreview, LiveQueue, LiveSession,
    LiveTranscript,
};
use super::wire::{wire, Wire};
use crate::providers::deepgram::Nova3Options;
use crate::providers::live::deepgram::Nova3Live;
use crate::providers::live::fixtures::{BinaryFixture, JsonFixture};
use crate::providers::live::scribe::{ScribeLive, ScribeOptions};
use crate::providers::live::transport::{Connection, Socket};
use crate::providers::live::{
    Frame, KeepAlive, LiveAdapter, LiveEvent, LiveProvider, LiveReport, Malformed, PeriodicCommit,
    StopActions, Tail,
};
use crate::providers::{ProviderError, ProviderId};
use crate::services::credentials::polish::{KeyRef, ResolvedKey};
use crate::services::credentials::{tests::CountingStore, CredentialService};
use crate::services::dictation::hosted_drafts::DraftLink;
use crate::services::dictation::hosted_wait::fixture::Told;
use crate::services::dictation::usage::RecordingUsage;
use crate::storage::{test_support, EchoStorage, HostedUsage, UsageAttempt, UsagePurpose};
use crate::test_support::clear_child_environment;

pub(crate) const KEY: &str = "invented-key-41c7";
pub(crate) const CHUNK: usize = 1_600;
/// What a provider's peer writes wherever a message has room for words that Echo must not repeat.
pub(crate) const PROVIDER_WORDS: &str = "palabras-del-proveedor-8f2d";
const STEP: Duration = Duration::from_millis(100);
/// What a wire holds in each direction when a test wants a write to stall: the upgrade, and then
/// less than two binary audio messages or 32 answers to the longest ping.
pub(crate) const STALLS_SOON: usize = 4_096;
const LONG_PING: usize = 125;
/// What the client's answer to a long ping takes: two bytes of header, the mask and the payload.
pub(crate) const LONG_ANSWER: usize = 2 + 4 + LONG_PING;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Json,
    Binary,
    /// The provider's own protocol. `scribe` has its tests.
    Scribe,
    /// The provider's own protocol. `deepgram` has its tests.
    Deepgram,
}

/// The invented ones.
pub(crate) const PROTOCOLS: [Protocol; 2] = [Protocol::Json, Protocol::Binary];

/// Runs a test on a paused clock that only `tick` moves. Tokio would otherwise jump to the next
/// timer whenever every task waits, even for a socket. It does not while a blocking task runs,
/// so one is held for the whole test. It also ends a test that hangs.
pub(crate) fn run<F: Future<Output = ()>>(test: F) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_running, ended) = std::sync::mpsc::channel::<()>();
        let watchdog = tokio::task::spawn_blocking(move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            ended.recv_timeout(Duration::from_secs(20)) == Err(Timeout)
        });
        if let Either::Right((hung, _)) = select(pin!(test), watchdog).await {
            assert!(
                !hung.unwrap(),
                "the test waits for something that never comes"
            );
        }
    });
}

/// Runs `test`, a path below this module, once more in a process of its own, for tests that
/// install the one logger a process can have. Answers whether this already is that process.
pub(crate) fn is_alone(test: &str) -> bool {
    const CHILD: &str = "ECHO_TEST_LIVE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    let name = format!("services::dictation::live::tests::{test}");
    let status = clear_child_environment(&mut command)
        .env(CHILD, "1")
        .args(["--exact", &name, "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success());
    false
}

/// Lets every task that can go on do so, without moving the clock.
pub(crate) async fn settle() {
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

pub(crate) async fn tick(duration: Duration) {
    let until = Instant::now() + duration;
    while Instant::now() < until {
        time::advance(STEP.min(until - Instant::now())).await;
        settle().await;
    }
}

/// Speech-like PCM in which every sample tells its place and none is zero, so lost, repeated,
/// reordered and padded audio all show.
pub(crate) fn speech(from: usize, samples: usize) -> Vec<i16> {
    (from..from + samples)
        .map(|index| i16::try_from(index % 32_000).unwrap() - 16_000)
        .map(|sample| if sample >= 0 { sample + 1 } else { sample })
        .collect()
}

/// What the peer received, whichever protocol it speaks.
#[derive(PartialEq, Eq)]
pub(crate) enum Sent {
    Audio(Vec<i16>),
    Commit,
    KeepAlive,
    Finalize,
    CloseStream,
    Ping,
    Close,
}

/// A failing test must not print audio.
impl fmt::Debug for Sent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Audio(_) => "Audio(<redacted>)",
            Self::Commit => "Commit",
            Self::KeepAlive => "KeepAlive",
            Self::Finalize => "Finalize",
            Self::CloseStream => "CloseStream",
            Self::Ping => "Ping",
            Self::Close => "Close",
        })
    }
}

impl Sent {
    /// Reads `message` as `protocol` defines it. Each protocol has its own way to send audio and
    /// its own control messages, and the other's are an error.
    fn read(protocol: Protocol, message: Message) -> Option<Self> {
        let samples = |bytes: &[u8]| {
            let pairs = bytes.chunks_exact(2);
            assert!(pairs.remainder().is_empty(), "half a sample was sent");
            pairs
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>()
        };
        Some(match (protocol, message) {
            (_, Message::Ping(_)) => Self::Ping,
            (_, Message::Close(_)) => Self::Close,
            (_, Message::Pong(_) | Message::Frame(_)) => return None,
            (Protocol::Binary, Message::Binary(bytes)) => Self::Audio(samples(&bytes)),
            (Protocol::Deepgram, Message::Binary(bytes)) => {
                // Deepgram documents that an empty one closes the connection.
                assert!(!bytes.is_empty(), "an empty audio message was sent");
                Self::Audio(samples(&bytes))
            }
            (Protocol::Deepgram, Message::Text(text)) => match text.as_str() {
                r#"{"type":"KeepAlive"}"# => Self::KeepAlive,
                r#"{"type":"CloseStream"}"# => Self::CloseStream,
                _ => panic!("Echo sends Deepgram no such text message"),
            },
            (Protocol::Json | Protocol::Scribe, Message::Binary(_)) => {
                panic!("this protocol has no binary message")
            }
            (Protocol::Binary, Message::Text(text)) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                match message["type"].as_str() {
                    Some("KeepAlive") => Self::KeepAlive,
                    Some("Finalize") => Self::Finalize,
                    Some("CloseStream") => Self::CloseStream,
                    _ => panic!("the binary protocol has no such text message"),
                }
            }
            (Protocol::Json, Message::Text(text)) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                let known = message["message_type"] == "input_audio_chunk";
                assert!(known, "the JSON protocol has no such message");
                let audio = message["fixture_audio"].as_str().unwrap();
                let audio = samples(&STANDARD.decode(audio).unwrap());
                if message["commit"] == true {
                    assert!(audio.is_empty(), "a commit carries no audio");
                    Self::Commit
                } else {
                    Self::Audio(audio)
                }
            }
            (Protocol::Scribe, Message::Text(text)) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                let audio = message["audio_base_64"].as_str().unwrap();
                let audio = samples(&STANDARD.decode(audio).unwrap());
                let commit = audio.is_empty();
                let documented = json!({
                    "message_type": "input_audio_chunk",
                    "audio_base_64": message["audio_base_64"],
                    "commit": commit,
                    "sample_rate": 16_000,
                });
                assert!(message == documented, "Scribe has no such message");
                if commit {
                    Self::Commit
                } else {
                    Self::Audio(audio)
                }
            }
        })
    }
}

pub(crate) struct Listener {
    inner: TcpListener,
    pub origin: &'static str,
}

impl Listener {
    pub(crate) fn bind() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let inner = socket.listen(8).unwrap();
        let origin = format!("ws://{}", inner.local_addr().unwrap());
        Self {
            inner,
            // A production origin is a constant, so the session takes nothing shorter lived.
            origin: Box::leak(origin.into_boxed_str()),
        }
    }

    async fn connection(&self) -> TcpStream {
        self.inner.accept().await.unwrap().0
    }

    /// Both ends of a connection to this listener, which no name lookup is needed for.
    pub(crate) async fn opened(&self) -> (TcpStream, TcpStream) {
        let client = TcpStream::connect(self.inner.local_addr().unwrap()).await;
        (client.unwrap(), self.connection().await)
    }

    /// The next connection, with its complete upgrade request and no answer yet.
    pub(crate) async fn accept(&self) -> Upgrade {
        Upgrade::read(Box::new(self.connection().await)).await
    }

    pub(crate) fn has_connection(&self) -> bool {
        self.inner.accept().now_or_never().is_some()
    }
}

pub(crate) struct Upgrade {
    stream: Box<dyn Connection>,
    pub head: String,
}

impl Upgrade {
    pub(crate) async fn read(mut stream: Box<dyn Connection>) -> Self {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            let mut part = [0; 1024];
            let read = stream.read(&mut part).await.unwrap();
            assert!(read > 0, "the client closed before its request ended");
            head.push_str(std::str::from_utf8(&part[..read]).unwrap());
        }
        Self { stream, head }
    }

    pub(crate) async fn answer(&mut self, response: &str) {
        self.stream.write_all(response.as_bytes()).await.unwrap();
    }

    pub(crate) async fn complete(mut self, protocol: Protocol) -> Peer {
        let key = self
            .head
            .lines()
            .find_map(|line| line.strip_prefix("Sec-WebSocket-Key: "))
            .unwrap();
        let accept = derive_accept_key(key.as_bytes());
        self.answer(&format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        ))
        .await;
        Peer {
            socket: WebSocketStream::from_raw_socket(self.stream, Role::Server, None).await,
            protocol,
        }
    }

    /// Completes the upgrade and waits until the client answers a ping. From then on it reads,
    /// and its timers run from this moment.
    pub(crate) async fn open(self, protocol: Protocol) -> Peer {
        let mut peer = self.complete(protocol).await;
        peer.send(Message::Ping("open".into())).await;
        let answer = peer.socket.next().await.unwrap().unwrap();
        let answered = answer == Message::Pong("open".into());
        assert!(answered, "the client did not answer the ping first");
        peer
    }

    /// Waits for the client to close, and fails if it sends anything more.
    pub(crate) async fn closed(&mut self) {
        let read = self.stream.read(&mut [0; 64]).await;
        assert!(matches!(read, Ok(0) | Err(_)), "the client sent more");
    }
}

pub(crate) struct Peer {
    pub socket: Socket,
    protocol: Protocol,
}

impl Peer {
    /// The next message, or `None` when the client is gone. Reading a ping queues its answer,
    /// which leaves only with the next read or `flush`.
    pub(crate) async fn next(&mut self) -> Option<Sent> {
        loop {
            let message = self.socket.next().await?.ok()?;
            if let Some(sent) = Sent::read(self.protocol, message) {
                return Some(sent);
            }
        }
    }

    pub(crate) async fn expect(&mut self, expected: Sent) {
        assert_eq!(self.next().await, Some(expected));
    }

    /// Sends the answers that reading pings queued.
    pub(crate) async fn flush(&mut self) {
        self.socket.flush().await.unwrap();
    }

    pub(crate) async fn expect_nothing_for(&mut self, duration: Duration) {
        tick(duration).await;
        assert_eq!(self.next().now_or_never(), None);
    }

    /// The samples of exactly `chunks` audio messages, with nothing else between them.
    pub(crate) async fn audio(&mut self, chunks: usize) -> Vec<i16> {
        let mut heard = Vec::new();
        for _ in 0..chunks {
            match self.next().await {
                Some(Sent::Audio(samples)) => {
                    assert_eq!(samples.len(), CHUNK);
                    heard.extend(samples);
                }
                other => panic!("expected audio, received {other:?}"),
            }
        }
        heard
    }

    /// Everything until the client is gone.
    pub(crate) async fn rest(&mut self) -> Vec<Sent> {
        let mut rest = Vec::new();
        while let Some(sent) = self.next().await {
            rest.push(sent);
        }
        rest
    }

    pub(crate) async fn send(&mut self, message: Message) {
        self.socket.send(message).await.unwrap();
    }

    /// Sends to a client that may already have left.
    pub(crate) async fn feed(&mut self, message: Message) {
        let _ = self.socket.send(message).await;
    }

    /// Lets `duration` pass and answers every ping meanwhile. Returns what else arrived.
    pub(crate) async fn attend(&mut self, duration: Duration) -> Vec<Sent> {
        let until = Instant::now() + duration;
        let mut heard = Vec::new();
        while Instant::now() < until {
            tick(STEP.min(until - Instant::now())).await;
            heard.extend(self.arrived());
            settle().await;
        }
        heard.retain(|sent| *sent != Sent::Ping);
        heard
    }

    /// What has arrived by now, without waiting for more.
    pub(crate) fn arrived(&mut self) -> Vec<Sent> {
        std::iter::from_fn(|| self.next().now_or_never().flatten()).collect()
    }

    /// Reads nothing more and pings until an answer of the client no longer fits `wire`. The
    /// client hears this peer again once that answer has left. Returns the number of answers.
    pub(crate) async fn block_the_client(&mut self, wire: &Wire) -> usize {
        let pings = STALLS_SOON / LONG_PING;
        for _ in 0..pings {
            self.long_ping().await;
            settle().await;
        }
        assert!(wire.is_stalled(), "the answers still leave");
        pings
    }

    /// Reads nothing more and pings until the client's answers fill a wire of `STALLS_SOON` to the
    /// last byte. They have all left, so the client still hears this peer but can say no more.
    pub(crate) async fn fill_the_wire(&mut self) {
        for _ in 0..STALLS_SOON / LONG_ANSWER {
            self.long_ping().await;
            settle().await;
        }
        let rest = STALLS_SOON % LONG_ANSWER - (LONG_ANSWER - LONG_PING);
        self.send(Message::Ping("p".repeat(rest).into())).await;
        settle().await;
    }

    pub(crate) async fn long_ping(&mut self) {
        self.send(Message::Ping("p".repeat(LONG_PING).into())).await;
    }

    /// Takes `bytes` from what the client sent, unread. The peer understands the client again
    /// once whole messages are gone.
    pub(crate) async fn make_room(&mut self, bytes: usize) {
        let connection = self.socket.get_mut();
        connection.read_exact(&mut vec![0; bytes]).await.unwrap();
    }

    pub(crate) async fn failure(&mut self, name: &str) {
        self.say(match self.protocol {
            Protocol::Json => json!({ "message_type": name }),
            Protocol::Binary => json!({ "type": name }),
            Protocol::Scribe => json!({ "message_type": name, "error": PROVIDER_WORDS }),
            Protocol::Deepgram => json!({
                "type": "Error", "variant": name, "description": PROVIDER_WORDS,
                "message": PROVIDER_WORDS,
            }),
        })
        .await;
    }

    pub(crate) async fn say(&mut self, message: Value) {
        self.send(Message::text(message.to_string())).await;
    }

    async fn result(&mut self, span: usize, text: &str, is_final: bool, finalized: bool) {
        self.say(match self.protocol {
            Protocol::Json => json!({
                "message_type": if is_final { "committed_transcript" } else { "fixture_partial" },
                "fixture_span": span,
                "fixture_text": text,
            }),
            Protocol::Binary => json!({
                "type": "fixture_results",
                "is_final": is_final,
                "speech_final": !is_final,
                "from_finalize": finalized,
                "fixture_span": span,
                "fixture_text": text,
            }),
            // Scribe numbers nothing. The order of its messages is all there is.
            Protocol::Scribe => json!({
                "message_type": if is_final { "committed_transcript" } else { "partial_transcript" },
                "text": text,
            }),
            // Deepgram gives a time range and no number. Here each span takes one second.
            Protocol::Deepgram => deepgram_results(span as f64, 1.0, text, is_final),
        })
        .await;
    }

    /// In the binary protocol this also says `speech_final`, which must make nothing final.
    pub(crate) async fn interim(&mut self, span: usize, text: &str) {
        self.result(span, text, false, false).await;
    }

    pub(crate) async fn committed(&mut self, span: usize, text: &str) {
        self.result(span, text, true, false).await;
    }

    /// The answer to the last request of the client.
    pub(crate) async fn finalized(&mut self, span: usize, text: &str) {
        self.result(span, text, true, true).await;
    }

    /// Plays the end of the protocol after the last audio: receives the request for the final
    /// result, sends it, and receives what the client says before it leaves.
    pub(crate) async fn finish(&mut self, span: usize, text: &str) {
        self.expect(self.last_request()).await;
        self.finalized(span, text).await;
        if self.protocol == Protocol::Deepgram {
            self.say(deepgram_summary()).await;
        }
        let end = match self.protocol {
            Protocol::Json | Protocol::Scribe | Protocol::Deepgram => vec![Sent::Close],
            Protocol::Binary => vec![Sent::CloseStream, Sent::Close],
        };
        assert_eq!(self.rest().await, end);
    }

    pub(crate) fn last_request(&self) -> Sent {
        match self.protocol {
            Protocol::Json | Protocol::Scribe => Sent::Commit,
            Protocol::Binary => Sent::Finalize,
            Protocol::Deepgram => Sent::CloseStream,
        }
    }
}

/// A `Results` message with every field Deepgram's reference requires, and the two that say what
/// is final. `speech_final` is the opposite of `is_final`, because it must decide nothing.
pub(crate) fn deepgram_results(start: f64, duration: f64, text: &str, is_final: bool) -> Value {
    json!({
        "type": "Results",
        "channel_index": [0, 1],
        "duration": duration,
        "start": start,
        "is_final": is_final,
        "speech_final": !is_final,
        "channel": { "alternatives": [{
            "transcript": text,
            "confidence": 0.98,
            "languages": ["es", "en"],
            "languages_hinted": [],
            "words": [{
                "word": PROVIDER_WORDS, "start": start, "end": start, "confidence": 0.98,
                "language": "es", "punctuated_word": PROVIDER_WORDS,
            }],
        }] },
        "metadata": {
            "request_id": PROVIDER_WORDS,
            "model_info": { "name": PROVIDER_WORDS, "version": "1", "arch": "nova-3" },
            "model_uuid": PROVIDER_WORDS,
        },
        "from_finalize": false,
    })
}

/// The `Metadata` that Deepgram sends once it has answered `CloseStream`.
pub(crate) fn deepgram_summary() -> Value {
    json!({
        "type": "Metadata",
        "transaction_key": "deprecated",
        "request_id": PROVIDER_WORDS,
        "sha256": PROVIDER_WORDS,
        "created": "2026-12-25T00:00:00.000Z",
        "duration": 1.5,
        "channels": 1,
    })
}

type Refusals = Arc<Mutex<Vec<KeyRef>>>;

pub(crate) struct Dictation {
    pub session: LiveSession,
    pub ingress: LiveIngress,
    pub listener: Listener,
    /// Every key the session reported as refused.
    pub refusals: Refusals,
    pub usage: RecordingUsage,
}

/// `wired` with Scribe or Deepgram, and a session that tells `told` when its provider is slow.
pub(crate) async fn watched(
    protocol: Protocol,
    room: usize,
    told: &Told,
) -> (Dictation, Peer, Wire) {
    let listener = Listener::bind();
    let (origin, key) = (listener.origin, Arc::new(KEY.into()));
    let (wire, client, server) = wire(room);
    let opened: Option<Box<dyn Connection>> = Some(Box::new(client));
    let mut usage = RecordingUsage::default();
    usage.waits = told.waits.clone();
    let (session, ingress, refusals, usage) = match protocol {
        Protocol::Scribe => begin_with(scribe_at(&PLAIN, origin, opened), key, false, usage),
        Protocol::Deepgram => begin_with(
            deepgram_at(&MULTILINGUAL, origin, opened),
            key,
            false,
            usage,
        ),
        _ => panic!("no company runs an invented protocol"),
    };
    let dictation = Dictation {
        session,
        ingress,
        listener,
        refusals,
        usage,
    };
    let upgrade = Upgrade::read(Box::new(server)).await;
    (dictation, upgrade.open(protocol).await, wire)
}

/// Starts `adapter` with the Debug log on or off.
pub(crate) fn begin<A: LiveAdapter + 'static>(
    adapter: A,
    key: Arc<ResolvedKey>,
    debug_log: bool,
) -> (LiveSession, LiveIngress, Refusals, RecordingUsage) {
    begin_with(adapter, key, debug_log, RecordingUsage::default())
}

fn begin_with<A: LiveAdapter + 'static>(
    adapter: A,
    key: Arc<ResolvedKey>,
    debug_log: bool,
    usage: RecordingUsage,
) -> (LiveSession, LiveIngress, Refusals, RecordingUsage) {
    let refusals = Refusals::default();
    let record = {
        let refusals = Arc::clone(&refusals);
        move |key| refusals.lock().unwrap().push(key)
    };
    let (queue, ingress) = queue(adapter.tail());
    let (session, task) = queue.start(adapter, key, debug_log, usage.clone(), record);
    tokio::spawn(task);
    (session, ingress, refusals, usage)
}

/// Starts `adapter` with a text that also goes to `drafts`.
pub(in crate::services::dictation) fn start_drafting<A: LiveAdapter + 'static>(
    adapter: A,
    drafts: DraftLink,
) -> (LiveSession, LiveIngress, LiveControl) {
    let (mut queue, ingress) = queue(adapter.tail());
    queue.drafts = drafts;
    let control = queue.control();
    let key = Arc::new(KEY.into());
    let (session, task) = queue.start(adapter, key, false, RecordingUsage::default(), |_| {});
    tokio::spawn(task);
    (session, ingress, control)
}

/// The one connection that `usage` knows of.
fn connection(usage: &RecordingUsage) -> Option<UsageAttempt> {
    let entry = test_support::transcript("id", "2026-01-01T00:00:00Z");
    let mut attempts = usage.snapshot(&entry, true, None).attempts;
    let attempt = attempts.pop()?;
    assert!(attempts.is_empty(), "a second connection");
    assert_eq!(attempt.purpose, UsagePurpose::Stream);
    Some(attempt)
}

/// How a connection ended, the samples that left, and the milliseconds that it was open and that
/// the provider reported.
pub(crate) type Noted = Option<(&'static str, Option<u64>, Option<u64>, Option<u64>)>;

pub(crate) fn noted(usage: &RecordingUsage) -> Noted {
    let attempt = connection(usage)?;
    let HostedUsage {
        stream_elapsed_ms,
        reported,
        ..
    } = attempt.hosted.unwrap();
    let Some(ms) = stream_elapsed_ms else {
        assert_eq!(reported.ms, None);
        return Some((attempt.outcome, attempt.samples, None, None));
    };
    Some((attempt.outcome, attempt.samples, Some(ms), reported.ms))
}

/// A connection that ended with `outcome` after `samples` had left. `open` is how long it was
/// open, if it ever was. The provider reported nothing.
pub(crate) fn left(outcome: &'static str, samples: usize, open: Option<Duration>) -> Noted {
    let open = open.map(|open| open.as_millis() as u64);
    Some((outcome, Some(samples as u64), open, None))
}

pub(crate) fn start_at(
    protocol: Protocol,
    origin: &'static str,
    key: Arc<ResolvedKey>,
    opened: Option<Box<dyn Connection>>,
) -> (LiveSession, LiveIngress, Refusals, RecordingUsage) {
    match protocol {
        Protocol::Json => begin(JsonFixture { origin, opened }, key, true),
        Protocol::Binary => begin(BinaryFixture { origin, opened }, key, true),
        Protocol::Scribe => begin(scribe_at(&PLAIN, origin, opened), key, true),
        Protocol::Deepgram => {
            // The app knows its adapter only behind this type, so what the box loses shows here.
            let adapter = deepgram_at(&MULTILINGUAL, origin, opened);
            begin(Box::new(adapter) as Box<dyn LiveAdapter>, key, true)
        }
    }
}

/// Automatic recognition, no Phrasebook, and filler words kept.
pub(crate) const PLAIN: ScribeOptions<'static> = ScribeOptions {
    language: None,
    favorites: &[],
    phrasebook: &[],
    remove_fillers: false,
};

pub(crate) fn scribe_at(
    options: &ScribeOptions,
    origin: &'static str,
    opened: Option<Box<dyn Connection>>,
) -> ScribeLive {
    let mut adapter = ScribeLive::new(options);
    adapter.origin = origin;
    adapter.opened = opened;
    adapter
}

/// Automatic recognition, no Phrasebook, and no audio for training.
pub(crate) const MULTILINGUAL: Nova3Options<'static> = Nova3Options {
    language: None,
    favorites: &[],
    phrasebook: &[],
    training_opt_out: true,
};

pub(crate) fn deepgram_at(
    options: &Nova3Options,
    origin: &'static str,
    opened: Option<Box<dyn Connection>>,
) -> Nova3Live {
    let mut adapter = Nova3Live::new(options);
    adapter.origin = origin;
    adapter.opened = opened;
    adapter
}

pub(crate) fn start_deepgram(
    options: &Nova3Options,
    key: Arc<ResolvedKey>,
    debug_log: bool,
) -> Dictation {
    let listener = Listener::bind();
    let adapter = deepgram_at(options, listener.origin, None);
    let (session, ingress, refusals, usage) = begin(adapter, key, debug_log);
    Dictation {
        session,
        ingress,
        listener,
        refusals,
        usage,
    }
}

pub(crate) fn start_scribe(
    options: &ScribeOptions,
    key: Arc<ResolvedKey>,
    debug_log: bool,
) -> Dictation {
    let listener = Listener::bind();
    let adapter = scribe_at(options, listener.origin, None);
    let (session, ingress, refusals, usage) = begin(adapter, key, debug_log);
    Dictation {
        session,
        ingress,
        listener,
        refusals,
        usage,
    }
}

pub(crate) fn start_with(protocol: Protocol, key: Arc<ResolvedKey>) -> Dictation {
    start_over(protocol, key, None)
}

/// The listener belongs to the origin even when the session is given its connection, so that a
/// second one would show there.
fn start_over(
    protocol: Protocol,
    key: Arc<ResolvedKey>,
    opened: Option<Box<dyn Connection>>,
) -> Dictation {
    let listener = Listener::bind();
    let (session, ingress, refusals, usage) = start_at(protocol, listener.origin, key, opened);
    Dictation {
        session,
        ingress,
        listener,
        refusals,
        usage,
    }
}

pub(crate) fn start(protocol: Protocol) -> Dictation {
    start_with(protocol, Arc::new(KEY.into()))
}

pub(crate) async fn connected(protocol: Protocol) -> (Dictation, Peer) {
    let dictation = start(protocol);
    let peer = dictation.listener.accept().await.open(protocol).await;
    (dictation, peer)
}

/// A connected session over a wire that holds `room` bytes in each direction.
pub(crate) async fn wired(
    protocol: Protocol,
    key: Arc<ResolvedKey>,
    room: usize,
) -> (Dictation, Peer, Wire) {
    let (dictation, upgrade, wire) = wired_upgrade(protocol, key, room).await;
    (dictation, upgrade.open(protocol).await, wire)
}

/// The same before the peer has answered the upgrade.
pub(crate) async fn wired_upgrade(
    protocol: Protocol,
    key: Arc<ResolvedKey>,
    room: usize,
) -> (Dictation, Upgrade, Wire) {
    let (wire, client, server) = wire(room);
    let dictation = start_over(protocol, key, Some(Box::new(client)));
    let upgrade = Upgrade::read(Box::new(server)).await;
    (dictation, upgrade, wire)
}

/// How long the client's next flush takes. Only that one, and only once it succeeds.
#[derive(Clone, Default)]
pub(crate) struct SlowFlush(Arc<Mutex<Duration>>);

impl SlowFlush {
    pub(crate) fn takes(&self, duration: Duration) {
        *self.0.lock().unwrap() = duration;
    }
}

/// Lets the clock of the test go on inside a poll, as it does when the system suspends a thread.
struct SlowlyFlushed<C> {
    connection: C,
    slow: SlowFlush,
}

impl<C: AsyncRead + Unpin> AsyncRead for SlowlyFlushed<C> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.connection).poll_read(context, buffer)
    }
}

impl<C: AsyncWrite + Unpin> AsyncWrite for SlowlyFlushed<C> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.connection).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.connection).poll_flush(context);
        if matches!(flushed, Poll::Ready(Ok(()))) {
            let duration = std::mem::take(&mut *self.slow.0.lock().unwrap());
            if !duration.is_zero() {
                // Its first poll moves the clock. The rest of it only lets other tasks run.
                let _ = time::advance(duration).now_or_never();
            }
        }
        flushed
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.connection).poll_shutdown(context)
    }
}

/// `wired`, with a client whose next flush can be made to take time.
pub(crate) async fn slowly_flushed(
    protocol: Protocol,
    room: usize,
) -> (Dictation, Peer, Wire, SlowFlush) {
    let (wire, connection, server) = wire(room);
    let slow = SlowFlush::default();
    let client = SlowlyFlushed {
        connection,
        slow: slow.clone(),
    };
    let dictation = start_over(protocol, Arc::new(KEY.into()), Some(Box::new(client)));
    let upgrade = Upgrade::read(Box::new(server)).await;
    (dictation, upgrade.open(protocol).await, wire, slow)
}

impl Dictation {
    pub(crate) fn noted(&self) -> Noted {
        noted(&self.usage)
    }

    /// The model of the connection, whether it is multilingual, keeps the audio out of training
    /// and removes fillers, and how many terms it carries.
    pub(crate) fn asked_for(&self) -> (&'static str, [Option<bool>; 3], Option<usize>) {
        let attempt = connection(&self.usage).unwrap();
        let hosted = attempt.hosted.unwrap();
        let choices = [
            hosted.multilingual,
            hosted.training_opt_out,
            hosted.remove_fillers,
        ];
        (attempt.model, choices, hosted.terms)
    }

    /// Waits until the preview shows `text`, of which the first `committed` bytes are final.
    /// A peer that speaks and then waits here knows that everything it sent before was read.
    pub(crate) async fn shows(&mut self, committed: &str, interim: &str) {
        let shown =
            |preview: LivePreview| preview.committed() == committed && preview.interim() == interim;
        while !shown(self.session.preview()) {
            let next = self.session.next_preview().await;
            assert!(next.is_some(), "the session ended before it showed this");
        }
    }

    /// Takes note of every preview so far, so that `assert_no_new_preview` sees only later ones.
    pub(crate) fn note_previews(&mut self) {
        while self.new_preview() {}
    }

    pub(crate) fn assert_no_new_preview(&mut self) {
        assert!(!self.new_preview(), "a preview came later");
    }

    fn new_preview(&mut self) -> bool {
        matches!(self.session.next_preview().now_or_never(), Some(Some(_)))
    }

    /// Speaks to a peer that has stopped reading until a message no longer finds room.
    pub(crate) async fn stall(&mut self, wire: &Wire) {
        for chunk in 0..STALLS_SOON.div_ceil(2 * CHUNK) {
            self.ingress.push(&speech(chunk * CHUNK, CHUNK)).unwrap();
            settle().await;
        }
        assert!(wire.is_stalled(), "the audio still leaves");
    }
}

pub(crate) type Finished = Result<LiveTranscript, LiveFailure>;

/// A failing test must not print the transcript.
pub(crate) fn assert_text(finished: Finished, expected: &str) {
    let text = finished.expect("the dictation should succeed").text;
    assert!(text == expected, "the transcript is not the expected one");
}

/// An adapter that lets a test act while the session reads a message: after it has left the
/// socket and before the session does anything about it.
pub(crate) struct WhileReading<A, F> {
    pub adapter: A,
    pub act: F,
}

impl<A: LiveAdapter, F: FnMut() + Send> LiveAdapter for WhileReading<A, F> {
    fn provider(&self) -> LiveProvider {
        self.adapter.provider()
    }
    fn origin(&self) -> &'static str {
        self.adapter.origin()
    }
    fn path_and_query(&self) -> String {
        self.adapter.path_and_query()
    }
    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        self.adapter.credential(key)
    }
    fn audio(&self, samples: &[i16]) -> Frame {
        self.adapter.audio(samples)
    }
    fn tail(&self) -> Tail {
        self.adapter.tail()
    }
    fn audio_gap(&self) -> Option<Duration> {
        self.adapter.audio_gap()
    }
    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        (self.act)();
        self.adapter.decode(message, requested)
    }
    fn keep_alive(&self) -> Option<KeepAlive> {
        self.adapter.keep_alive()
    }
    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        self.adapter.periodic_commit()
    }
    fn stop(&self) -> StopActions {
        self.adapter.stop()
    }
    fn usage(&self) -> (&'static str, HostedUsage) {
        self.adapter.usage()
    }
    fn report(&self) -> Option<LiveReport> {
        self.adapter.report()
    }
}

/// A JSON dictation in which `act` runs whenever the session reads a message.
pub(crate) fn start_while_reading(
    key: Arc<ResolvedKey>,
    act: impl FnMut() + Send + 'static,
) -> Dictation {
    let listener = Listener::bind();
    let origin = listener.origin;
    let adapter = WhileReading {
        adapter: JsonFixture {
            origin,
            opened: None,
        },
        act,
    };
    let (session, ingress, refusals, usage) = begin(adapter, key, true);
    Dictation {
        session,
        ingress,
        listener,
        refusals,
        usage,
    }
}

/// Moves the clock until the session ends. Returns how it ended and how long that took.
pub(crate) async fn ends(session: &mut LiveSession, within: Duration) -> (Finished, Duration) {
    let started = Instant::now();
    loop {
        settle().await;
        if let Some(finished) = session.finished().now_or_never() {
            return (finished, started.elapsed());
        }
        assert!(started.elapsed() < within, "the session outlived its bound");
        tick(STEP).await;
    }
}

/// `ends` for a peer that answers every ping and says nothing else. Beside those it may only hear
/// that the connection is kept alive.
pub(crate) async fn ends_attended(
    session: &mut LiveSession,
    peer: &mut Peer,
    within: Duration,
) -> (Finished, Duration) {
    let started = Instant::now();
    loop {
        settle().await;
        if let Some(finished) = session.finished().now_or_never() {
            return (finished, started.elapsed());
        }
        assert!(started.elapsed() < within, "the session outlived its bound");
        let mut heard = peer.attend(STEP).await;
        heard.retain(|sent| *sent != Sent::KeepAlive);
        assert_eq!(heard, []);
    }
}

/// The real key authority over an in-memory credential store and a temporary database.
pub(crate) struct Keys {
    service: CredentialService,
    storage: EchoStorage,
    // Dropped after the database above, because Windows keeps the files of an open one.
    _directory: Directory,
}

struct Directory(std::path::PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        test_support::cleanup(&self.0);
    }
}

const SAVED_FOR: ProviderId = ProviderId::DeepgramNova3;

impl Keys {
    pub(crate) fn new() -> Self {
        let path = test_support::test_database("echo-live-session");
        let keys = Self {
            service: CredentialService::new(CountingStore::default()),
            storage: test_support::initialized(&path),
            _directory: Directory(path),
        };
        keys.save(KEY);
        keys
    }

    pub(crate) fn save(&self, key: &str) {
        self.service
            .save(&self.storage, SAVED_FOR, key, |_| {})
            .unwrap();
    }

    pub(crate) fn remove(&self) {
        self.service
            .remove(&self.storage, SAVED_FOR, |_| {})
            .unwrap();
    }

    pub(crate) fn current(&self) -> Arc<ResolvedKey> {
        let key = self.service.resolve(&self.storage, SAVED_FOR, |_| {});
        Arc::new(key.unwrap())
    }
}

/// The chunks that wait for the session, oldest first.
pub(crate) fn waiting(queue: &mut LiveQueue) -> Vec<Vec<i16>> {
    std::iter::from_fn(|| queue.audio.try_recv().ok()).collect()
}

/// What ends the dictation of this queue already, if anything does.
pub(crate) fn ended(queue: &LiveQueue) -> Option<LiveFailure> {
    queue.control.signals().check().err()
}
