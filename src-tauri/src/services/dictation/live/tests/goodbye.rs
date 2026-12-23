//! What a provider that stops taking messages does to a session, before and after it has
//! answered the last request.

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{LiveFailure, LIVE_DRAIN_TIMEOUT};
use super::harness::*;
use crate::providers::live::transport::WRITE_TIMEOUT;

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
/// the protocol is what waits.
async fn end_by(cause: Cause, answer: Option<&str>) -> (Finished, Duration) {
    let keys = Keys::new();
    let (mut live, mut peer, wire) = wired(Protocol::Binary, keys.current(), STALLS_SOON).await;
    live.session.stop(Instant::now());
    live.ingress.finish();
    peer.expect(Sent::Finalize).await;
    if cause == Cause::DrainDeadline {
        tick(LIVE_DRAIN_TIMEOUT - REST_OF_DRAIN).await;
    }
    peer.block_the_client(&wire).await;
    if let Some(answer) = answer {
        peer.finalized(0, answer).await;
        live.shows(answer, "").await;
    }
    settle().await;
    assert!(wire.is_stalled(), "something still leaves");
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
            let (finished, elapsed) = end_by(cause, Some("todo listo")).await;
            assert_text(finished, "todo listo");
            assert_eq!(elapsed, bound, "{cause:?}");
        });
    }
    run(async {
        let (finished, _) = end_by(Cause::StalledWrite, Some("")).await;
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
            let (finished, elapsed) = end_by(cause, Some("todo listo")).await;
            assert_eq!(finished, Err(reason));
            assert!(elapsed <= Duration::from_millis(100), "{cause:?}");
        });
    }
}

#[test]
fn before_the_final_result_each_of_them_is_an_error() {
    for (cause, reason) in [
        (Cause::ProviderCloses, LiveFailure::ClosedByProvider),
        (Cause::Disconnect, LiveFailure::Disconnected),
        (Cause::StalledWrite, LiveFailure::WriteTimeout),
        (Cause::DrainDeadline, LiveFailure::DrainTimeout),
        (Cause::Cancel, LiveFailure::Canceled),
        (Cause::KeyReplaced, LiveFailure::KeyChanged),
    ] {
        run(async {
            let (finished, _) = end_by(cause, None).await;
            assert_eq!(finished, Err(reason), "{cause:?}");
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
            peer.block_the_client(&wire).await;
            let blocked = Instant::now();
            let step = Duration::from_millis(100);
            while blocked.elapsed() < WRITE_TIMEOUT - step {
                tick(step).await;
                // One more answer waits before a part of the older ones leaves.
                peer.long_ping().await;
                settle().await;
                peer.make_room(LONG_ANSWER - 1).await;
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

/// What the socket library keeps of its answers to pings. It holds the next one back, and says
/// that everything has left while it still has that one.
const KEEPS: usize = 256 * 1024;

#[test]
fn an_answer_the_full_buffer_held_back_has_no_more_time_than_the_others() {
    run(async {
        let key = Arc::new(KEY.into());
        // As much room as the library keeps, so that all of it can leave at once.
        let (mut live, mut peer, wire) = wired(Protocol::Json, key, KEEPS).await;
        let kept = 2 * KEEPS / LONG_ANSWER;
        for _ in 0..=kept {
            peer.long_ping().await;
            settle().await;
        }
        tick(WRITE_TIMEOUT / 2).await;
        // All that was kept leaves and fills the connection again. The last answer finds no room.
        peer.make_room(kept * LONG_ANSWER - KEEPS).await;
        settle().await;
        assert!(wire.is_stalled(), "the last answer found room");
        let ended = ends(&mut live.session, WRITE_TIMEOUT).await;
        assert_eq!(ended, (Err(LiveFailure::WriteTimeout), WRITE_TIMEOUT / 2));
        assert!(wire.is_closed(), "the session kept the connection");
    });
}
