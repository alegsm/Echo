//! How long Echo waits for the last words of Scribe v3 Live and Nova-3 Live, and when it says that
//! they take long. Everything here answers its pings, unless that is what fails.

use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{queue, LiveFailure, LIVE_DRAIN_TIMEOUT};
use super::harness::*;
use super::wire::Wire;
use crate::providers::keys::KeyProvider;
use crate::providers::live::transport::UPGRADE_TIMEOUT;
use crate::providers::live::LiveAdapter;
use crate::services::dictation::hosted_wait::{fixture::Told, Waiting, HOSTED_WARNING};
use crate::services::dictation::usage::RecordingUsage;

const HOSTED: [Protocol; 2] = [Protocol::Scribe, Protocol::Deepgram];
const QUIET: Duration = Duration::from_millis(500);
const MOMENT: Duration = Duration::from_millis(1);
/// How many chunks Scribe hears between two commits.
const PERIOD: usize = 250;
const ANSWER_BOUND: Duration = Duration::from_secs(5);
const ROOMY: usize = 1024 * 1024;

fn slow(protocol: Protocol) -> Vec<Waiting> {
    vec![Waiting::Speech(match protocol {
        Protocol::Scribe => KeyProvider::ElevenLabs,
        _ => KeyProvider::Deepgram,
    })]
}

async fn connected(protocol: Protocol) -> (Dictation, Peer, Wire, Told) {
    let told = Told::default();
    let (live, peer, wire) = watched(protocol, ROOMY, &told).await;
    (live, peer, wire, told)
}

fn stop(live: &mut Dictation) {
    live.session.stop(Instant::now());
    live.ingress.finish();
}

/// Stops now and waits until the provider was asked for the last words. Returns the time of the stop.
async fn ask(live: &mut Dictation, peer: &mut Peer, protocol: Protocol) -> Instant {
    let stopped = Instant::now();
    stop(live);
    settle().await;
    if protocol == Protocol::Scribe {
        tick(QUIET).await;
    }
    peer.expect(peer.last_request()).await;
    stopped
}

/// Goes on to `after` the start, while the peer answers its pings and hears nothing else.
async fn until(peer: &mut Peer, start: Instant, after: Duration) {
    let rest = (start + after) - Instant::now();
    assert_eq!(peer.attend(rest).await, []);
}

/// 25 s of speech at once, and the commit after it.
async fn speak_until_the_commit(live: &mut Dictation, peer: &mut Peer) {
    for chunks in [100, 100, PERIOD - 200] {
        live.ingress.push(&speech(0, chunks * CHUNK)).unwrap();
        for _ in 0..chunks {
            assert!(matches!(peer.next().await, Some(Sent::Audio(_))));
        }
    }
    peer.expect(Sent::Commit).await;
}

// Keep: both providers may take thirty seconds for the last words, and those count until the very end.
// The time runs from the stop, so the pause before Scribe's last commit adds nothing.
#[test]
fn the_last_words_count_for_thirty_seconds_and_are_late_after_ten() {
    for protocol in HOSTED {
        for answers in [true, false] {
            run(async {
                let (mut live, mut peer, _wire, told) = connected(protocol).await;
                live.ingress.push(&speech(0, CHUNK)).unwrap();
                peer.audio(1).await;
                let stopped = ask(&mut live, &mut peer, protocol).await;
                until(&mut peer, stopped, HOSTED_WARNING - MOMENT).await;
                assert!(told.all().is_empty(), "{protocol:?}");
                until(&mut peer, stopped, HOSTED_WARNING).await;
                assert_eq!(told.all(), [slow(protocol)]);
                until(&mut peer, stopped, LIVE_DRAIN_TIMEOUT - MOMENT).await;
                assert_eq!(told.all().len(), 1, "{protocol:?}");
                assert!(live.session.finished().now_or_never().is_none());
                let outcome = if answers {
                    peer.finalized(0, "a última hora").await;
                    if protocol == Protocol::Deepgram {
                        peer.say(deepgram_summary()).await;
                    }
                    settle().await;
                    // It is over before the goodbye is.
                    assert_eq!(told.all().last(), Some(&vec![]), "{protocol:?}");
                    assert_text(live.session.finished().await, "a última hora");
                    assert_eq!(peer.rest().await, [Sent::Close]);
                    "succeeded"
                } else {
                    tick(MOMENT).await;
                    let finished = live.session.finished().now_or_never().unwrap();
                    assert_eq!(finished, Err(LiveFailure::DrainTimeout));
                    assert_eq!(stopped.elapsed(), LIVE_DRAIN_TIMEOUT);
                    // Too late for this session, and it asks for nothing else.
                    peer.feed(Message::text("{}")).await;
                    assert_eq!(peer.rest().await, []);
                    "timeout"
                };
                assert_eq!(told.all(), [slow(protocol), vec![]], "{protocol:?}");
                assert_eq!(live.noted().unwrap().0, outcome);
                assert!(!live.listener.has_connection(), "a second connection");
            });
        }
    }
}

// Keep: a commit that is outstanding when the user stops has the time of the stop, also when it is
// answered later than the five seconds it had before. The last request after it gets no more time.
#[test]
fn a_periodic_commit_that_spans_the_stop_waits_as_long_as_the_stop_allows() {
    for (before, answered) in [
        (Duration::ZERO, 4),
        (Duration::from_secs(3), 6),
        (ANSWER_BOUND - MOMENT, 12),
    ] {
        run(async {
            let (mut live, mut peer, _wire, told) = connected(Protocol::Scribe).await;
            speak_until_the_commit(&mut live, &mut peer).await;
            assert_eq!(peer.attend(before).await, []);
            let stopped = Instant::now();
            stop(&mut live);
            until(&mut peer, stopped, Duration::from_secs(answered)).await;
            let is_late = answered >= 10;
            assert_eq!(told.all().len(), usize::from(is_late));
            peer.committed(0, "el principio").await;
            settle().await;
            // The quiet is long over, so the last request follows at once.
            peer.expect(Sent::Commit).await;
            until(&mut peer, stopped, HOSTED_WARNING.max(stopped.elapsed())).await;
            assert_eq!(told.all().last(), Some(&slow(Protocol::Scribe)));
            until(&mut peer, stopped, LIVE_DRAIN_TIMEOUT - MOMENT).await;
            if is_late {
                tick(MOMENT).await;
                let finished = live.session.finished().now_or_never().unwrap();
                assert_eq!(finished, Err(LiveFailure::DrainTimeout));
            } else {
                peer.committed(1, "y el final").await;
                assert_text(live.session.finished().await, "el principio y el final");
            }
            assert_eq!(told.all().last(), Some(&vec![]));
        });
    }
}

// Keep: while the user speaks an unanswered commit still ends the session after five seconds. A stop
// that comes in the same moment does not save it.
#[test]
fn a_commit_before_the_stop_keeps_its_five_seconds() {
    for stops in [false, true] {
        run(async {
            let (mut live, mut peer, _wire, told) = connected(Protocol::Scribe).await;
            speak_until_the_commit(&mut live, &mut peer).await;
            assert_eq!(peer.attend(ANSWER_BOUND - MOMENT).await, []);
            assert!(live.session.finished().now_or_never().is_none());
            if stops {
                live.session.stop(Instant::now() + MOMENT);
            }
            tick(MOMENT).await;
            let finished = live.session.finished().now_or_never().unwrap();
            assert_eq!(finished, Err(LiveFailure::CommitTimeout), "{stops}");
            assert!(told.all().is_empty());
        });
    }
}

// Keep: only an answer that the provider owes after the stop can be late. A long recording, a pause and
// a commit that takes its time are none, and neither is audio that Echo itself has not got yet.
#[test]
fn nothing_but_an_owed_answer_is_ever_late() {
    run(async {
        let (mut live, mut peer, _wire, told) = connected(Protocol::Scribe).await;
        for commit in 0..4 {
            speak_until_the_commit(&mut live, &mut peer).await;
            assert_eq!(peer.attend(ANSWER_BOUND - MOMENT).await, []);
            peer.committed(commit, "seguimos").await;
            settle().await;
            assert_eq!(peer.attend(Duration::from_secs(20)).await, []);
        }
        // The stop is known, and the recording still has audio to give.
        let stopped = Instant::now();
        live.session.stop(stopped);
        until(&mut peer, stopped, HOSTED_WARNING * 2).await;
        assert!(told.all().is_empty());
        live.ingress.finish();
        settle().await;
        peer.expect(Sent::Commit).await;
        // Now an answer is owed, and the ten seconds from the stop are over.
        settle().await;
        assert_eq!(told.all(), [slow(Protocol::Scribe)]);
        peer.committed(4, "fin").await;
        let finished = live.session.finished().await;
        assert_text(finished, "seguimos seguimos seguimos seguimos fin");
        assert_eq!(told.all().last(), Some(&vec![]));
    });
    run(async {
        let (mut live, mut peer, _wire, told) = connected(Protocol::Deepgram).await;
        let heard = peer.attend(Duration::from_secs(120)).await;
        assert!(heard.iter().all(|sent| *sent == Sent::KeepAlive));
        assert!(live.session.finished().now_or_never().is_none());
        assert!(told.all().is_empty());
    });
}

// Keep: nobody may stop the recording at all. Then its limit counts like a stop, and a commit that is
// outstanding there has the same time.
#[test]
fn the_capture_limit_starts_the_same_clocks_as_a_stop() {
    run(async {
        let (mut live, mut peer, _wire, told) = connected(Protocol::Scribe).await;
        let limit = live.session.control.signals().drains_from(Instant::now()) - Instant::now();
        assert_eq!(peer.attend(limit - Duration::from_secs(2)).await, []);
        speak_until_the_commit(&mut live, &mut peer).await;
        let limit = Instant::now() + Duration::from_secs(2);
        until(&mut peer, limit, HOSTED_WARNING - MOMENT).await;
        assert!(told.all().is_empty());
        until(&mut peer, limit, HOSTED_WARNING).await;
        assert_eq!(told.all(), [slow(Protocol::Scribe)]);
        until(&mut peer, limit, LIVE_DRAIN_TIMEOUT - MOMENT).await;
        assert!(live.session.finished().now_or_never().is_none());
        tick(MOMENT).await;
        let finished = live.session.finished().now_or_never().unwrap();
        assert_eq!(finished, Err(LiveFailure::DrainTimeout));
        assert_eq!(told.all().last(), Some(&vec![]));
    });
}

// Keep: more time for the words is no more time for the connection. A ping that nobody answers ends the
// session after its own five seconds, and an answer that just makes it changes nothing.
#[test]
fn a_ping_after_the_stop_keeps_its_own_five_seconds() {
    for protocol in HOSTED {
        for answers in [true, false] {
            run(async {
                let (mut live, mut peer, _wire, told) = connected(protocol).await;
                let opened = Instant::now();
                let stopped = ask(&mut live, &mut peer, protocol).await;
                // The first ping leaves ten seconds after the connection opened.
                tick(opened + Duration::from_secs(15) - MOMENT - Instant::now()).await;
                assert_eq!(told.all(), [slow(protocol)]);
                assert!(live.session.finished().now_or_never().is_none());
                if answers {
                    assert_eq!(peer.arrived(), [Sent::Ping]);
                    settle().await;
                    until(&mut peer, stopped, Duration::from_secs(19)).await;
                    assert!(live.session.finished().now_or_never().is_none());
                    return;
                }
                tick(MOMENT).await;
                let finished = live.session.finished().now_or_never().unwrap();
                assert_eq!(finished, Err(LiveFailure::PongTimeout), "{protocol:?}");
                assert_eq!(told.all(), [slow(protocol), vec![]]);
            });
        }
    }
}

// Keep: whatever else ends the dictation takes the warning back at once.
#[test]
fn a_cancel_a_disposal_and_a_failure_take_the_warning_back() {
    for protocol in HOSTED {
        for end in ["cancel", "dispose", "disconnect", "failure"] {
            run(async {
                let (mut live, mut peer, _wire, told) = connected(protocol).await;
                let stopped = ask(&mut live, &mut peer, protocol).await;
                until(&mut peer, stopped, Duration::from_secs(11)).await;
                assert_eq!(told.all(), [slow(protocol)]);
                let mut peer = Some(peer);
                match end {
                    "cancel" => live.session.cancel(),
                    "dispose" => drop(live.session),
                    "disconnect" => drop(peer.take()),
                    _ => {
                        let (code, reason) = (CloseCode::Error, "".into());
                        let close = Message::Close(Some(CloseFrame { code, reason }));
                        peer.as_mut().unwrap().send(close).await;
                    }
                }
                settle().await;
                assert_eq!(told.all(), [slow(protocol), vec![]], "{protocol:?} {end}");
            });
        }
    }
}

// Keep: the text is decided once the answer is here. A goodbye that finds no room is no wait for the
// provider's words, and it ends after its own two seconds.
#[test]
fn a_stalled_goodbye_is_not_a_late_answer() {
    run(async {
        let told = Told::default();
        let (mut live, mut peer, _wire) = watched(Protocol::Scribe, STALLS_SOON, &told).await;
        let stopped = ask(&mut live, &mut peer, Protocol::Scribe).await;
        until(&mut peer, stopped, Duration::from_secs(12)).await;
        assert_eq!(told.all().len(), 1);
        peer.fill_the_wire().await;
        peer.finalized(0, "justo").await;
        settle().await;
        assert!(live.session.finished().now_or_never().is_none());
        assert_eq!(told.all().last(), Some(&vec![]));
        let (finished, took) = ends(&mut live.session, Duration::from_secs(3)).await;
        assert_text(finished, "justo");
        assert_eq!(took, Duration::from_secs(2));
        assert_eq!(told.all().len(), 2);
    });
}

// Keep: the warning costs one wake-up. Nothing of it runs for each message or while nobody waits.
#[test]
fn a_late_answer_wakes_the_session_no_more_often_than_its_key_does() {
    for protocol in HOSTED {
        run(async {
            let (mut live, mut peer, _wire, told) = connected(protocol).await;
            let stopped = ask(&mut live, &mut peer, protocol).await;
            let step = Duration::from_millis(25);
            tick(stopped + Duration::from_secs(8) + step - Instant::now()).await;
            peer.interim(0, "hola").await;
            live.shows("", "hola").await;
            let looked = || live.session.control.signals().key_checks.get();
            let before = looked();
            for _ in 0..60 {
                tick(step).await;
            }
            assert_eq!(looked() - before, 15, "{protocol:?}");
            until(&mut peer, stopped, Duration::from_secs(11)).await;
            assert_eq!(told.all().len(), 1);
            let before = looked();
            for _ in 0..60 {
                tick(step).await;
            }
            assert!(looked() - before <= 15, "{protocol:?}");
        });
    }
}

// Keep: there is one time after the stop. What a recording waited for before it could connect has
// already used its part of it.
#[test]
fn a_wait_before_the_connection_takes_its_part_of_the_drain() {
    run(async {
        let listener = Listener::bind();
        let adapter = scribe_at(&PLAIN, listener.origin, None);
        let (queue, mut ingress) = queue(adapter.tail());
        let stopped = Instant::now();
        ingress.push(&speech(0, CHUNK)).unwrap();
        ingress.finish();
        {
            let mut early = std::pin::pin!(queue.until(std::future::pending::<()>()));
            tick(Duration::from_secs(25)).await;
            assert!(early.as_mut().now_or_never().is_none());
        }
        let usage = RecordingUsage::default();
        let (mut session, task) = queue.start(adapter, Arc::new(KEY.into()), false, usage, |_| {});
        tokio::spawn(task);
        let _upgrade = listener.accept().await;
        let (finished, _) = ends(&mut session, UPGRADE_TIMEOUT).await;
        assert_eq!(finished, Err(LiveFailure::DrainTimeout));
        assert_eq!(stopped.elapsed(), LIVE_DRAIN_TIMEOUT);
    });
}
