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

#[test]
fn an_answer_to_a_ping_that_cannot_leave_ends_the_session_like_any_other_write() {
    for protocol in PROTOCOLS {
        run(async {
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, wire) = wired(protocol, key, STALLS_SOON).await;
            peer.block_the_client(&wire).await;
            // A message that waits behind the answer does not give it more time.
            tick(WRITE_TIMEOUT / 2).await;
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            let ended = ends(&mut live.session, WRITE_TIMEOUT).await;
            assert_eq!(ended, (Err(LiveFailure::WriteTimeout), WRITE_TIMEOUT / 2));
            assert!(wire.is_closed(), "the session kept the connection");
            assert_eq!(peer.rest().await, []);
        });
    }
}
