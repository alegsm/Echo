//! What a provider that stops taking messages does to a session, before and after it has
//! answered the last request.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{queue, LiveFailure, LIVE_DRAIN_TIMEOUT};
use super::harness::*;
use super::wire::wire;
use crate::providers::live::fixtures::BinaryFixture;
use crate::providers::live::transport::WRITE_TIMEOUT;
use crate::providers::live::LiveAdapter;
use crate::services::dictation::usage::RecordingUsage;

/// How long the drain may still take when it ends before a stalled write does.
const REST_OF_DRAIN: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    ProviderCloses,
    Disconnect,
    StalledWrite,
    DrainDeadline,
    Cancel,
    KeyReplaced,
}

/// Stops a session, blocks everything it still wants to say, and then lets `cause` end it. When
/// `answer` is given, the provider sends it as the final result first, so that the end frame of
/// the protocol is what waits. Otherwise the answer to a ping does, unless the session must hear
/// the provider: it reads nothing while such an answer waits. The connection must be noted with
/// `outcome`.
async fn end_by(cause: Cause, answer: Option<&str>, outcome: &'static str) -> (Finished, Duration) {
    let keys = Keys::new();
    let (mut live, mut peer, wire) = wired(Protocol::Binary, keys.current(), STALLS_SOON).await;
    let opened = Instant::now();
    live.ingress.push(&speech(0, CHUNK)).unwrap();
    peer.audio(1).await;
    live.session.stop(Instant::now());
    live.ingress.finish();
    peer.expect(Sent::Finalize).await;
    if cause == Cause::DrainDeadline {
        assert_eq!(peer.attend(LIVE_DRAIN_TIMEOUT - REST_OF_DRAIN).await, []);
    }
    peer.fill_the_wire().await;
    let waits = answer.is_some() || cause != Cause::ProviderCloses;
    if let Some(answer) = answer {
        peer.finalized(0, answer).await;
        live.shows(answer, "").await;
    } else if waits {
        peer.long_ping().await;
    }
    settle().await;
    assert_eq!(wire.is_stalled(), waits, "{cause:?}");
    let blocked = Instant::now();
    // The clock moves only for what a clock ends, so that no bound can pass for another cause.
    let finished = match cause {
        Cause::ProviderCloses => {
            let (code, reason) = (CloseCode::Away, "bye".into());
            peer.send(Message::Close(Some(CloseFrame { code, reason })))
                .await;
            live.session.finished().await
        }
        Cause::Disconnect => {
            drop(peer);
            let finished = live.session.finished().await;
            assert!(wire.is_closed(), "the session kept the connection");
            let sent = left(outcome, CHUNK, Some(opened.elapsed()));
            assert_eq!(live.noted(), sent, "{cause:?}");
            return (finished, blocked.elapsed());
        }
        Cause::Cancel => {
            live.session.cancel();
            live.session.finished().await
        }
        Cause::KeyReplaced => {
            keys.save("invented-key-next");
            ends(&mut live.session, LIVE_DRAIN_TIMEOUT).await.0
        }
        Cause::StalledWrite | Cause::DrainDeadline => {
            ends(&mut live.session, LIVE_DRAIN_TIMEOUT).await.0
        }
    };
    let sent = left(outcome, CHUNK, Some(opened.elapsed()));
    assert_eq!(live.noted(), sent, "{cause:?}");
    let elapsed = blocked.elapsed();
    assert!(wire.is_closed(), "the session kept the connection");
    assert_eq!(peer.rest().await, [], "{cause:?} came too late");
    (finished, elapsed)
}

// Keep: the user must not lose a complete transcript to a provider that leaves without a word.
#[test]
fn nothing_the_provider_does_after_the_final_result_takes_it_back() {
    for (cause, bound) in [
        (Cause::ProviderCloses, Duration::ZERO),
        (Cause::Disconnect, Duration::ZERO),
        (Cause::StalledWrite, WRITE_TIMEOUT),
        (Cause::DrainDeadline, REST_OF_DRAIN),
    ] {
        run(async {
            let (finished, elapsed) = end_by(cause, Some("todo listo"), "succeeded").await;
            assert_text(finished, "todo listo");
            assert_eq!(elapsed, bound, "{cause:?}");
        });
    }
    run(async {
        let (finished, _) = end_by(Cause::StalledWrite, Some(""), "succeeded").await;
        assert_eq!(finished, Err(LiveFailure::Silence));
    });
}

#[test]
fn a_cancel_or_another_key_after_the_final_result_still_ends_without_it() {
    for (cause, reason) in [
        (Cause::Cancel, LiveFailure::Canceled),
        (Cause::KeyReplaced, LiveFailure::KeyChanged),
    ] {
        run(async {
            // The provider did its work all the same.
            let (finished, elapsed) = end_by(cause, Some("todo listo"), "succeeded").await;
            assert_eq!(finished, Err(reason));
            assert!(elapsed <= Duration::from_millis(100), "{cause:?}");
        });
    }
}

#[test]
fn before_the_final_result_each_of_them_is_an_error() {
    for (cause, reason, outcome) in [
        (
            Cause::ProviderCloses,
            LiveFailure::ClosedByProvider,
            "failed",
        ),
        (Cause::Disconnect, LiveFailure::Disconnected, "failed"),
        (Cause::StalledWrite, LiveFailure::WriteTimeout, "timeout"),
        (Cause::DrainDeadline, LiveFailure::DrainTimeout, "timeout"),
        (Cause::Cancel, LiveFailure::Canceled, "canceled"),
        (Cause::KeyReplaced, LiveFailure::KeyChanged, "failed"),
    ] {
        run(async {
            let (finished, _) = end_by(cause, None, outcome).await;
            assert_eq!(finished, Err(reason), "{cause:?}");
        });
    }
}

/// Reads the usage at the very moment at which the holder of a session hears that it is over.
struct Hears {
    usage: RecordingUsage,
    noted: Mutex<Vec<Noted>>,
}

impl Wake for Hears {
    fn wake(self: Arc<Self>) {
        self.noted.lock().unwrap().push(noted(&self.usage));
    }
}

// Keep: whoever hears that a session is over saves its usage next, also when the task was dropped.
#[test]
fn the_connection_is_settled_before_anyone_hears_that_the_session_is_over() {
    for (reached, expected) in [
        ("upgrade", left("canceled", 0, None)),
        ("speech", left("canceled", CHUNK, Some(WRITE_TIMEOUT))),
        ("goodbye", left("succeeded", CHUNK, Some(WRITE_TIMEOUT))),
        ("end", left("succeeded", CHUNK, Some(WRITE_TIMEOUT))),
    ] {
        run(async {
            let (wire, client, server) = wire(STALLS_SOON);
            let adapter = BinaryFixture {
                origin: "ws://127.0.0.1:9",
                opened: Some(Box::new(client)),
            };
            let usage = RecordingUsage::default();
            let (queue, mut ingress) = queue(adapter.tail());
            let key = Arc::new(KEY.into());
            let (mut session, task) = queue.start(adapter, key, false, usage.clone(), |_| {});
            let task = tokio::spawn(task);
            let upgrade = Upgrade::read(Box::new(server)).await;
            let hears = Arc::new(Hears {
                usage,
                noted: Mutex::default(),
            });
            {
                let waker = Waker::from(Arc::clone(&hears));
                let finished = pin!(session.finished());
                let waits = finished.poll(&mut Context::from_waker(&waker)).is_pending();
                assert!(waits, "{reached}");
            }
            // What is still on its way is no usage yet.
            assert_eq!(noted(&hears.usage), Some(("pending", None, None, None)));
            if reached == "upgrade" {
                task.abort();
                settle().await;
                assert_eq!(*hears.noted.lock().unwrap(), [expected], "{reached}");
                return;
            }
            let mut peer = upgrade.open(Protocol::Binary).await;
            ingress.push(&speech(0, CHUNK)).unwrap();
            peer.audio(1).await;
            tick(WRITE_TIMEOUT).await;
            if reached != "speech" {
                ingress.finish();
                peer.expect(Sent::Finalize).await;
                if reached == "goodbye" {
                    peer.fill_the_wire().await;
                }
                peer.finalized(0, "todo listo").await;
                settle().await;
            }
            if reached != "end" {
                assert_eq!(noted(&hears.usage), Some(("pending", None, None, None)));
                task.abort();
                settle().await;
                assert_eq!(session.finished().await, Err(LiveFailure::Canceled));
            }
            assert!(wire.is_closed(), "{reached} kept the connection");
            assert_eq!(*hears.noted.lock().unwrap(), [expected], "{reached}");
        });
    }
}

/// The part of the session's output that waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsent {
    Answer,
    AnswerThenMessage,
    MessageThenAnswer,
}

#[test]
fn whatever_waits_longest_has_two_seconds_to_leave() {
    for protocol in PROTOCOLS {
        for unsent in [
            Unsent::Answer,
            Unsent::AnswerThenMessage,
            Unsent::MessageThenAnswer,
        ] {
            run(async {
                let key = Arc::new(KEY.into());
                let (mut live, mut peer, wire) = wired(protocol, key, STALLS_SOON).await;
                if unsent == Unsent::MessageThenAnswer {
                    live.stall(&wire).await;
                } else {
                    peer.block_the_client(&wire).await;
                }
                tick(WRITE_TIMEOUT / 2).await;
                // What comes behind it gives it no more time.
                match unsent {
                    Unsent::Answer => {}
                    Unsent::AnswerThenMessage => live.ingress.push(&speech(0, CHUNK)).unwrap(),
                    Unsent::MessageThenAnswer => peer.long_ping().await,
                }
                let (finished, rest) = ends(&mut live.session, WRITE_TIMEOUT).await;
                assert_eq!(finished, Err(LiveFailure::WriteTimeout), "{unsent:?}");
                assert_eq!(rest, WRITE_TIMEOUT / 2, "{unsent:?}");
                assert!(wire.is_closed(), "the session kept the connection");
                if unsent != Unsent::MessageThenAnswer {
                    assert_eq!(peer.rest().await, [], "{unsent:?}");
                }
            });
        }
    }
}

#[test]
fn output_that_stays_backed_up_ends_the_session_however_much_of_it_leaves() {
    for protocol in PROTOCOLS {
        run(async {
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, wire) = wired(protocol, key, STALLS_SOON).await;
            let answers = peer.block_the_client(&wire).await;
            let (step, steps) = (Duration::from_millis(100), 19);
            // All of what waits leaves before the bound, except for the last byte.
            let part = (answers * LONG_ANSWER - STALLS_SOON - 1) / steps;
            for _ in 0..steps {
                tick(step).await;
                peer.long_ping().await;
                settle().await;
                peer.make_room(part).await;
                settle().await;
                assert!(wire.is_stalled(), "everything has left");
            }
            let ended = ends(&mut live.session, WRITE_TIMEOUT).await;
            assert_eq!(ended, (Err(LiveFailure::WriteTimeout), step));
            assert!(wire.is_closed(), "the session kept the connection");
        });
    }
}

// Keep: a slow connection that catches up again and again must not cost the user the dictation.
#[test]
fn output_that_empties_again_and_again_never_ends_the_session() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Json, key, STALLS_SOON).await;
        let answers = peer.block_the_client(&wire).await;
        // Each round leaves room for exactly what waits, and the next ping is there already.
        let mut waits = answers * LONG_ANSWER - STALLS_SOON;
        for _ in 0..60 {
            tick(Duration::from_millis(100)).await;
            peer.long_ping().await;
            peer.make_room(waits).await;
            settle().await;
            assert!(wire.is_stalled(), "the last answer found room");
            waits = LONG_ANSWER;
        }
        peer.make_room(STALLS_SOON + waits).await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        let heard = peer.audio(1).await;
        assert!(heard == speech(0, CHUNK), "the audio changed");
        live.session.stop(Instant::now());
        live.ingress.finish();
        settle().await;
        tick(Duration::from_millis(500)).await;
        peer.finish(0, "despacio").await;
        assert_text(live.session.finished().await, "despacio");
    });
}

// Keep: this is the price of the rule that no answer waits longer than its own two seconds.
#[test]
fn a_provider_whose_answer_waits_is_heard_as_soon_as_the_answer_has_left() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Json, key, STALLS_SOON).await;
        let answers = peer.block_the_client(&wire).await;
        live.note_previews();
        peer.interim(0, "espera").await;
        tick(WRITE_TIMEOUT - Duration::from_millis(100)).await;
        live.assert_no_new_preview();
        peer.make_room(answers * LONG_ANSWER - STALLS_SOON).await;
        live.shows("", "espera").await;
        peer.make_room(STALLS_SOON).await;
        tick(WRITE_TIMEOUT).await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        settle().await;
        peer.finish(0, "espera un poco").await;
        assert_text(live.session.finished().await, "espera un poco");
    });
}

/// What the socket library keeps of its output. When that is full it holds one answer back, and
/// it would send that one during a read.
const KEEPS: usize = 256 * 1024;

#[test]
fn an_answer_has_its_own_two_seconds_when_the_output_empties_just_before_a_read() {
    run(async {
        let key = Arc::new(KEY.into());
        // As much room as the library keeps, so that all of it can leave at once.
        let (mut live, mut peer, wire) = wired(Protocol::Json, key, KEEPS).await;
        let kept = 2 * KEEPS / LONG_ANSWER;
        for _ in 0..=kept {
            peer.long_ping().await;
            settle().await;
        }
        // A session that reads while an answer waits has read all of these pings by now. This is
        // room for the answer it holds back to join the others.
        peer.make_room(LONG_ANSWER).await;
        settle().await;
        assert!(wire.is_stalled(), "everything has left");
        tick(WRITE_TIMEOUT - Duration::from_millis(100)).await;
        // The session finds no room to write. Right after that there is room for all that waits,
        // and none for the answer to the ping that is there to read.
        wire.refuse_one_write();
        peer.long_ping().await;
        peer.make_room(kept * LONG_ANSWER - KEEPS).await;
        settle().await;
        // The clock stands still until the last answer waits, however many leave before it.
        while !wire.is_stalled() {
            settle().await;
        }
        let ended = ends(&mut live.session, 2 * WRITE_TIMEOUT).await;
        assert_eq!(ended, (Err(LiveFailure::WriteTimeout), WRITE_TIMEOUT));
        assert!(wire.is_closed(), "the session kept the connection");
    });
}
