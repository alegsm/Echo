//! Real loopback sockets on a clock the test moves. The peer is written against the two
//! invented protocols of `providers::live::fixtures` and does only what a test tells it to.

use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::future::{select, Either};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;
use tokio::time::{self, Instant};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Message, Role};
use tokio_tungstenite::WebSocketStream;

use super::super::{session, LiveFailure, LiveIngress, LivePreview, LiveSession, LiveTranscript};
use crate::providers::live::fixtures::{BinaryFixture, JsonFixture};
use crate::providers::ProviderId;
use crate::services::credentials::polish::{KeyRef, ResolvedKey};
use crate::services::credentials::{tests::CountingStore, CredentialService};
use crate::storage::{test_support, EchoStorage};

pub(super) const KEY: &str = "invented-key-41c7";
pub(super) const CHUNK: usize = 1_600;
const STEP: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Protocol {
    Json,
    Binary,
}

pub(super) const PROTOCOLS: [Protocol; 2] = [Protocol::Json, Protocol::Binary];

/// Runs a test on a paused clock that only `tick` moves. Tokio would otherwise jump to the next
/// timer whenever every task waits, even for a socket. It does not while a blocking task runs,
/// so one is held for the whole test. It also ends a test that hangs.
pub(super) fn run<F: Future<Output = ()>>(test: F) {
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

/// Lets every task that can go on do so, without moving the clock.
pub(super) async fn settle() {
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

pub(super) async fn tick(duration: Duration) {
    let until = Instant::now() + duration;
    while Instant::now() < until {
        time::advance(STEP.min(until - Instant::now())).await;
        settle().await;
    }
}

/// Speech-like PCM in which every sample tells its place and none is zero, so lost, repeated,
/// reordered and padded audio all show.
pub(super) fn speech(from: usize, samples: usize) -> Vec<i16> {
    (from..from + samples)
        .map(|index| i16::try_from(index % 32_000).unwrap() - 16_000)
        .map(|sample| if sample >= 0 { sample + 1 } else { sample })
        .collect()
}

/// What the peer received, whichever protocol it speaks.
#[derive(PartialEq, Eq)]
pub(super) enum Sent {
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
    fn read(message: Message) -> Option<Self> {
        let samples = |bytes: &[u8]| {
            let pairs = bytes.chunks_exact(2);
            assert!(pairs.remainder().is_empty());
            pairs
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>()
        };
        Some(match message {
            Message::Binary(bytes) => Self::Audio(samples(&bytes)),
            Message::Ping(_) => Self::Ping,
            Message::Close(_) => Self::Close,
            Message::Pong(_) | Message::Frame(_) => return None,
            Message::Text(text) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                match message["type"].as_str() {
                    Some("KeepAlive") => Self::KeepAlive,
                    Some("Finalize") => Self::Finalize,
                    Some("CloseStream") => Self::CloseStream,
                    Some(_) => panic!("unknown control message"),
                    None => {
                        assert_eq!(message["message_type"], "input_audio_chunk");
                        let audio = message["fixture_audio"].as_str().unwrap();
                        let audio = samples(&STANDARD.decode(audio).unwrap());
                        if message["commit"] == true {
                            assert!(audio.is_empty(), "a commit carries no audio");
                            Self::Commit
                        } else {
                            Self::Audio(audio)
                        }
                    }
                }
            }
        })
    }
}

pub(super) struct Listener {
    inner: TcpListener,
    pub origin: &'static str,
}

impl Listener {
    pub(super) fn bind() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        // A small window makes a peer that does not read stall the client soon.
        socket.set_recv_buffer_size(16 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let inner = socket.listen(8).unwrap();
        let origin = format!("ws://{}", inner.local_addr().unwrap());
        Self {
            inner,
            // A production origin is a constant, so the session takes nothing shorter lived.
            origin: Box::leak(origin.into_boxed_str()),
        }
    }

    /// The next connection, with its complete upgrade request and no answer yet.
    pub(super) async fn accept(&self) -> Upgrade {
        let (stream, _) = self.inner.accept().await.unwrap();
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            let mut part = [0; 1024];
            stream.readable().await.unwrap();
            match stream.try_read(&mut part) {
                Ok(0) => panic!("the client closed before its request ended"),
                Ok(read) => head.push_str(std::str::from_utf8(&part[..read]).unwrap()),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("{error}"),
            }
        }
        Upgrade { stream, head }
    }

    pub(super) fn has_connection(&self) -> bool {
        self.inner.accept().now_or_never().is_some()
    }
}

pub(super) struct Upgrade {
    pub stream: TcpStream,
    pub head: String,
}

impl Upgrade {
    pub(super) async fn answer(&self, response: &str) {
        self.stream.writable().await.unwrap();
        let sent = self.stream.try_write(response.as_bytes()).unwrap();
        assert_eq!(sent, response.len());
    }

    pub(super) async fn complete(self, protocol: Protocol) -> Peer {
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
    pub(super) async fn open(self, protocol: Protocol) -> Peer {
        let mut peer = self.complete(protocol).await;
        peer.send(Message::Ping("open".into())).await;
        let answer = peer.socket.next().await.unwrap().unwrap();
        assert_eq!(answer, Message::Pong("open".into()));
        peer
    }

    /// Waits for the client to close, and fails if it sends anything more.
    pub(super) async fn closed(&self) {
        loop {
            self.stream.readable().await.unwrap();
            match self.stream.try_read(&mut [0; 64]) {
                Ok(0) => return,
                Ok(_) => panic!("the client sent more"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return,
            }
        }
    }
}

pub(super) struct Peer {
    pub socket: WebSocketStream<TcpStream>,
    protocol: Protocol,
}

impl Peer {
    /// The next message, or `None` when the client is gone. Reading a ping queues its answer,
    /// which leaves only with the next read or `flush`.
    pub(super) async fn next(&mut self) -> Option<Sent> {
        loop {
            let message = self.socket.next().await?.ok()?;
            if let Some(sent) = Sent::read(message) {
                return Some(sent);
            }
        }
    }

    pub(super) async fn expect(&mut self, expected: Sent) {
        assert_eq!(self.next().await, Some(expected));
    }

    /// Sends the answers that reading pings queued.
    pub(super) async fn flush(&mut self) {
        self.socket.flush().await.unwrap();
    }

    pub(super) async fn expect_nothing_for(&mut self, duration: Duration) {
        tick(duration).await;
        assert_eq!(self.next().now_or_never(), None);
    }

    /// The samples of exactly `chunks` audio messages, with nothing else between them.
    pub(super) async fn audio(&mut self, chunks: usize) -> Vec<i16> {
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
    pub(super) async fn rest(&mut self) -> Vec<Sent> {
        let mut rest = Vec::new();
        while let Some(sent) = self.next().await {
            rest.push(sent);
        }
        rest
    }

    pub(super) async fn send(&mut self, message: Message) {
        self.socket.send(message).await.unwrap();
    }

    /// Sends to a client that may already have left.
    pub(super) async fn feed(&mut self, message: Message) {
        let _ = self.socket.send(message).await;
    }

    pub(super) async fn failure(&mut self, name: &str) {
        self.say(match self.protocol {
            Protocol::Json => json!({ "message_type": name }),
            Protocol::Binary => json!({ "type": name }),
        })
        .await;
    }

    pub(super) async fn say(&mut self, message: Value) {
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
        })
        .await;
    }

    /// In the binary protocol this also says `speech_final`, which must make nothing final.
    pub(super) async fn interim(&mut self, span: usize, text: &str) {
        self.result(span, text, false, false).await;
    }

    pub(super) async fn committed(&mut self, span: usize, text: &str) {
        self.result(span, text, true, false).await;
    }

    /// The answer to the last request of the client.
    pub(super) async fn finalized(&mut self, span: usize, text: &str) {
        self.result(span, text, true, true).await;
    }

    /// Plays the end of the protocol after the last audio: receives the request for the final
    /// result, sends it, and receives what the client says before it leaves.
    pub(super) async fn finish(&mut self, span: usize, text: &str) {
        self.expect(self.last_request()).await;
        self.finalized(span, text).await;
        let end = match self.protocol {
            Protocol::Json => vec![Sent::Close],
            Protocol::Binary => vec![Sent::CloseStream, Sent::Close],
        };
        assert_eq!(self.rest().await, end);
    }

    pub(super) fn last_request(&self) -> Sent {
        match self.protocol {
            Protocol::Json => Sent::Commit,
            Protocol::Binary => Sent::Finalize,
        }
    }
}

type Refusals = Arc<Mutex<Vec<KeyRef>>>;

pub(super) struct Dictation {
    pub session: LiveSession,
    pub ingress: LiveIngress,
    pub listener: Listener,
    /// Every key the session reported as refused.
    pub refusals: Refusals,
}

pub(super) fn start_at(
    protocol: Protocol,
    origin: &'static str,
    key: Arc<ResolvedKey>,
) -> (LiveSession, LiveIngress, Refusals) {
    let refusals = Refusals::default();
    let record = {
        let refusals = Arc::clone(&refusals);
        move |key| refusals.lock().unwrap().push(key)
    };
    let (session, ingress) = match protocol {
        Protocol::Json => {
            let (session, ingress, task) = session(JsonFixture { origin }, key, record);
            tokio::spawn(task);
            (session, ingress)
        }
        Protocol::Binary => {
            let (session, ingress, task) = session(BinaryFixture { origin }, key, record);
            tokio::spawn(task);
            (session, ingress)
        }
    };
    (session, ingress, refusals)
}

pub(super) fn start_with(protocol: Protocol, key: Arc<ResolvedKey>) -> Dictation {
    let listener = Listener::bind();
    let (session, ingress, refusals) = start_at(protocol, listener.origin, key);
    Dictation {
        session,
        ingress,
        listener,
        refusals,
    }
}

pub(super) fn start(protocol: Protocol) -> Dictation {
    start_with(protocol, Arc::new(KEY.into()))
}

pub(super) async fn connected(protocol: Protocol) -> (Dictation, Peer) {
    let dictation = start(protocol);
    let peer = dictation.listener.accept().await.open(protocol).await;
    (dictation, peer)
}

impl Dictation {
    /// Waits until the preview shows `text`, of which the first `committed` bytes are final.
    /// A peer that speaks and then waits here knows that everything it sent before was read.
    pub(super) async fn shows(&mut self, committed: &str, interim: &str) {
        let shown = |preview: &LivePreview| {
            preview.committed() == committed && preview.interim() == interim
        };
        self.session.preview.wait_for(shown).await.unwrap();
    }

    /// Pushes audio at a rate the socket keeps up with, unless the peer has stopped reading.
    /// Returns once audio waits in the queue because a write no longer finishes.
    pub(super) async fn stall(&mut self) -> usize {
        for pushed in 0..6_000 {
            if waiting(&self.ingress) >= 20 {
                return pushed;
            }
            self.ingress.push(&speech(pushed * CHUNK, CHUNK)).unwrap();
            settle().await;
        }
        panic!("the peer took ten minutes of audio without reading it");
    }
}

pub(super) fn waiting(ingress: &LiveIngress) -> usize {
    let queue = ingress.queue.as_ref().unwrap();
    queue.max_capacity() - queue.capacity()
}

pub(super) type Finished = Result<LiveTranscript, LiveFailure>;

pub(super) fn text(finished: Finished) -> String {
    finished.expect("the dictation should succeed").text
}

/// Moves the clock until the session ends. Returns how it ended and how long that took.
pub(super) async fn ends(session: &mut LiveSession, within: Duration) -> (Finished, Duration) {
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

/// A preview that nobody may change any more.
pub(super) struct Frozen(watch::Receiver<LivePreview>);

pub(super) fn freeze(session: &LiveSession) -> Frozen {
    let mut preview = session.preview.clone();
    preview.mark_unchanged();
    Frozen(preview)
}

impl Frozen {
    /// `has_changed` is an error once the session is gone, so the last value decides.
    pub(super) fn assert_unchanged(mut self) {
        let update = self.0.changed().now_or_never();
        assert!(!matches!(update, Some(Ok(()))), "a preview came later");
    }
}

/// The real key authority over an in-memory credential store and a temporary database.
pub(super) struct Keys {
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
    pub(super) fn new() -> Self {
        let path = test_support::test_database("echo-live-session");
        let keys = Self {
            service: CredentialService::new(CountingStore::default()),
            storage: test_support::initialized(&path),
            _directory: Directory(path),
        };
        keys.save(KEY);
        keys
    }

    pub(super) fn save(&self, key: &str) {
        self.service
            .save(&self.storage, SAVED_FOR, key, |_| {})
            .unwrap();
    }

    pub(super) fn remove(&self) {
        self.service
            .remove(&self.storage, SAVED_FOR, |_| {})
            .unwrap();
    }

    pub(super) fn current(&self) -> Arc<ResolvedKey> {
        let key = self.service.resolve(&self.storage, SAVED_FOR, |_| {});
        Arc::new(key.unwrap())
    }
}
