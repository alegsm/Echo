use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::{self, Instant};
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, Frame};
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{IngressClosed, LiveFailure, LIVE_DRAIN_TIMEOUT, QUEUE_CHUNKS};
use super::harness::*;
use super::wire::Wire;
use crate::providers::live::transport::{UPGRADE_TIMEOUT, WRITE_TIMEOUT};
use crate::services::credentials::polish::ResolvedKey;
use crate::services::dictation::SttJobErrorCode;
use crate::test_support::clear_child_environment;

const NOW: Duration = Duration::from_millis(100);

/// Every place where a session can wait for something.
#[derive(Clone, Copy, Debug)]
enum Wait {
    Upgrade,
    UpgradeAfterStop,
    Speech,
    StalledWrite,
    PeriodicAcknowledgment,
    EndOfAudio,
    Quiet,
    FinalResult,
}

const WAITS: [Wait; 8] = [
    Wait::Upgrade,
    Wait::UpgradeAfterStop,
    Wait::Speech,
    Wait::StalledWrite,
    Wait::PeriodicAcknowledgment,
    Wait::EndOfAudio,
    Wait::Quiet,
    Wait::FinalResult,
];

enum Far {
    Waiting(Upgrade),
    Open(Box<Peer>),
    /// The first audio message has left. The second one waits for room.
    Stalled(Box<Peer>, Wire),
}

impl Far {
    /// The client left without saying anything that was not already on its way.
    async fn left_without_a_word(&mut self, wait: Wait) {
        match self {
            Self::Waiting(upgrade) => upgrade.closed().await,
            Self::Open(peer) => {
                let rest = peer.rest().await;
                assert_eq!(rest, [], "{wait:?} was followed by another message");
            }
            Self::Stalled(peer, wire) => {
                settle().await;
                assert!(wire.is_closed(), "the session kept the connection");
                assert_eq!(peer.rest().await, [Sent::Audio(speech(0, CHUNK))]);
            }
        }
    }
}

fn protocol_of(wait: Wait) -> Protocol {
    match wait {
        Wait::PeriodicAcknowledgment | Wait::Quiet => Protocol::Json,
        _ => Protocol::Binary,
    }
}

/// The samples that have left when a session waits there, and whether its connection is open.
fn sent_by(wait: Wait) -> (usize, bool) {
    match wait {
        Wait::Upgrade | Wait::UpgradeAfterStop => (0, false),
        Wait::Speech | Wait::EndOfAudio | Wait::Quiet | Wait::FinalResult => (0, true),
        // Part of the second message has left too.
        Wait::StalledWrite => (CHUNK, true),
        Wait::PeriodicAcknowledgment => (250 * CHUNK, true),
    }
}

/// Starts a session of `protocol_of(wait)` and brings it to that wait.
async fn reach(wait: Wait, key: Arc<ResolvedKey>) -> (Dictation, Far) {
    let protocol = protocol_of(wait);
    if let Wait::StalledWrite = wait {
        let (mut live, peer, wire) = wired(protocol, key, STALLS_SOON).await;
        live.stall(&wire).await;
        return (live, Far::Stalled(Box::new(peer), wire));
    }
    let mut live = start_with(protocol, key);
    let upgrade = live.listener.accept().await;
    if let Wait::Upgrade | Wait::UpgradeAfterStop = wait {
        live.ingress.push(&speech(0, 3 * CHUNK)).unwrap();
        if let Wait::UpgradeAfterStop = wait {
            live.session.stop(Instant::now());
        }
        return (live, Far::Waiting(upgrade));
    }
    let mut peer = upgrade.open(protocol).await;
    peer.interim(0, "antes").await;
    live.shows("", "antes").await;
    match wait {
        Wait::Upgrade | Wait::UpgradeAfterStop | Wait::StalledWrite => unreachable!(),
        Wait::Speech => {}
        Wait::PeriodicAcknowledgment => {
            for chunks in [100, 100, 50] {
                live.ingress.push(&speech(0, chunks * CHUNK)).unwrap();
                peer.audio(chunks).await;
            }
            peer.expect(Sent::Commit).await;
        }
        Wait::EndOfAudio | Wait::Quiet | Wait::FinalResult => {
            live.session.stop(Instant::now());
            settle().await;
            if !matches!(wait, Wait::EndOfAudio) {
                live.ingress.finish();
                settle().await;
            }
            if matches!(wait, Wait::FinalResult) {
                peer.expect(Sent::Finalize).await;
            }
        }
    }
    (live, Far::Open(Box::new(peer)))
}

#[test]
fn cancel_and_disposal_end_every_wait_without_another_send_or_preview() {
    for wait in WAITS {
        for (dispose, late_result) in [(false, true), (true, false), (true, true)] {
            run(async {
                let (mut live, mut far) = reach(wait, Arc::new(KEY.into())).await;
                live.note_previews();
                let mut previews = live.session.previews.observer();
                // This audio is in the queue before the user cancels. It must stay there.
                let _ = live.ingress.push(&speech(0, CHUNK));
                // Only a session that is kept can be canceled. Otherwise it is gone here.
                let mut kept = (!dispose).then_some(live.session);
                if let Some(session) = &kept {
                    session.cancel();
                }
                if let (true, Far::Open(peer) | Far::Stalled(peer, _)) = (late_result, &mut far) {
                    peer.finalized(0, "demasiado tarde").await;
                }
                if let Some(session) = &mut kept {
                    let (finished, elapsed) = ends(session, NOW).await;
                    assert_eq!(finished, Err(LiveFailure::Canceled), "{wait:?}");
                    assert_eq!(elapsed, Duration::ZERO, "{wait:?}");
                    let later = session.next_preview().await;
                    assert!(later.is_none(), "{wait:?} was followed by a preview");
                }
                far.left_without_a_word(wait).await;
                let (samples, open) = sent_by(wait);
                let open = open.then_some(Duration::ZERO);
                let noted = noted(&live.usage);
                assert_eq!(noted, left("canceled", samples, open), "{wait:?}");
                assert_eq!(live.ingress.push(&speech(0, CHUNK)), Err(IngressClosed));
                tick(Duration::from_secs(1)).await;
                assert!(!live.listener.has_connection(), "{wait:?} reconnected");
                assert!(
                    previews.unseen().is_none(),
                    "{wait:?} was followed by a preview, disposed: {dispose}"
                );
            });
        }
    }
}

#[test]
fn a_new_session_in_the_same_place_ends_the_one_before() {
    run(async {
        let (mut first, mut first_peer) = connected(Protocol::Binary).await;
        let (mut second, mut peer) = connected(Protocol::Json).await;
        let mut place = first.session;
        drop(std::mem::replace(&mut place, second.session));
        assert_eq!(first_peer.rest().await, []);
        assert_eq!(first.ingress.push(&speech(0, CHUNK)), Err(IngressClosed));
        place.stop(Instant::now());
        second.ingress.finish();
        settle().await;
        tick(Duration::from_millis(500)).await;
        peer.finish(0, "la segunda").await;
        assert_text(place.finished().await, "la segunda");
    });
}

#[test]
fn a_missing_or_replaced_key_opens_no_connection() {
    for case in ["blank", "replaced", "removed", "refused"] {
        run(async {
            let keys = Keys::new();
            let mut key = keys.current();
            match case {
                "blank" => key = Arc::new("  ".into()),
                "replaced" => keys.save("invented-key-next"),
                "removed" => keys.remove(),
                _ => assert!(key.refuse(|_| {})),
            }
            let mut live = start_with(Protocol::Json, key);
            let (finished, elapsed) = ends(&mut live.session, NOW).await;
            assert_eq!(finished, Err(LiveFailure::MissingKey), "{case}");
            assert_eq!(elapsed, Duration::ZERO);
            assert!(!live.listener.has_connection(), "{case}");
            assert_eq!(live.noted(), None, "{case}");
        });
    }
}

// Keep: only a request that may have left can cost the user something.
#[test]
fn what_ends_a_session_while_it_connects_leaves_no_usage() {
    for reason in [
        LiveFailure::Canceled,
        LiveFailure::KeyChanged,
        LiveFailure::UpgradeTimeout,
    ] {
        run(async {
            let keys = Keys::new();
            let mut live = start_with(Protocol::Json, keys.current());
            // The session waits for the connection, which nothing has answered yet.
            tokio::task::yield_now().await;
            match reason {
                LiveFailure::Canceled => live.session.cancel(),
                LiveFailure::KeyChanged => keys.save("invented-key-next"),
                _ => time::advance(UPGRADE_TIMEOUT).await,
            }
            assert_eq!(live.session.finished().await, Err(reason));
            assert_eq!(live.noted(), None, "{reason}");
        });
    }
}

#[test]
fn a_key_that_changes_during_any_wait_ends_the_session() {
    for wait in WAITS {
        for removed in [false, true] {
            run(async {
                let keys = Keys::new();
                let (mut live, mut far) = reach(wait, keys.current()).await;
                live.note_previews();
                if removed {
                    keys.remove();
                } else {
                    keys.save("invented-key-next");
                }
                let (finished, elapsed) = ends(&mut live.session, 2 * NOW).await;
                assert_eq!(finished, Err(LiveFailure::KeyChanged), "{wait:?}");
                assert!(elapsed <= NOW, "{wait:?} noticed after {elapsed:?}");
                let (samples, open) = sent_by(wait);
                let open = open.then_some(elapsed);
                assert_eq!(live.noted(), left("failed", samples, open), "{wait:?}");
                far.left_without_a_word(wait).await;
                live.assert_no_new_preview();
                assert!(live.refusals.lock().unwrap().is_empty());
                if !removed {
                    assert!(keys.current().is_current());
                }
            });
        }
    }
}

#[test]
fn an_idle_session_looks_at_its_key_ten_times_a_second() {
    for protocol in PROTOCOLS {
        run(async {
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, _wire) = wired(protocol, key, STALLS_SOON).await;
            // What the provider says moves the wake-ups off the moments at which something of
            // the session's own could be due. A wake-up for nothing then shows as one more look.
            let step = Duration::from_millis(25);
            tick(2 * step).await;
            peer.interim(0, "hola").await;
            live.shows("", "hola").await;
            tick(3 * step).await;
            let looked = || live.session.control.signals().key_checks.get();
            let before = looked();
            for _ in 0..40 {
                tick(step).await;
            }
            assert_eq!(looked() - before, 10, "{protocol:?}");
        });
    }
}

// Keep: audio spoken after the user replaced the key must not leave with the old one.
#[test]
fn nothing_is_sent_after_the_key_stopped_being_current() {
    run(async {
        let keys = Keys::new();
        let mut live = start_with(Protocol::Binary, keys.current());
        let mut peer = live.listener.accept().await.open(Protocol::Binary).await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        peer.audio(1).await;
        keys.save("invented-key-next");
        // The clock stands still, so no periodic check runs before this audio could leave.
        live.ingress.push(&speech(CHUNK, CHUNK)).unwrap();
        assert_eq!(peer.next().await, None);
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::KeyChanged));
    });
}

#[test]
fn a_key_replaced_while_a_message_is_read_shows_no_preview() {
    run(async {
        let keys = Arc::new(Keys::new());
        let key = keys.current();
        let replace = {
            let keys = Arc::clone(&keys);
            move || keys.save("invented-key-next")
        };
        let mut live = start_while_reading(key, replace);
        let mut peer = live.listener.accept().await.open(Protocol::Json).await;
        live.note_previews();
        peer.interim(0, "ya no se muestra").await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::KeyChanged));
        assert_eq!(live.noted(), left("failed", 0, Some(Duration::ZERO)));
        live.assert_no_new_preview();
    });
}

#[test]
fn the_key_is_checked_again_before_a_result_is_accepted() {
    run(async {
        let keys = Keys::new();
        let mut live = start_with(Protocol::Json, keys.current());
        let mut peer = live.listener.accept().await.open(Protocol::Json).await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        settle().await;
        tick(Duration::from_millis(500)).await;
        peer.expect(Sent::Commit).await;
        keys.save("invented-key-next");
        peer.finalized(0, "ya no vale").await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::KeyChanged));
        let open = Some(Duration::from_millis(500));
        assert_eq!(live.noted(), left("failed", 0, open));
    });
}

#[test]
fn a_refused_key_is_reported_once_and_only_while_it_is_the_saved_one() {
    for protocol in PROTOCOLS {
        for (status, replaced) in [(401, false), (403, false), (401, true)] {
            run(async {
                let keys = Keys::new();
                let key = keys.current();
                let mut live = start_with(protocol, Arc::clone(&key));
                let mut upgrade = live.listener.accept().await;
                assert_eq!(upgrade.head.matches(KEY).count(), 1);
                assert!(!upgrade.head.lines().next().unwrap().contains(KEY));
                if replaced {
                    keys.save("invented-key-next");
                }
                let answer = format!("HTTP/1.1 {status} No\r\nContent-Length: 0\r\n\r\n");
                upgrade.answer(&answer).await;
                let finished = live.session.finished().await;
                assert_eq!(live.noted(), left("failed", 0, None));
                let refusals = live.refusals.lock().unwrap().len();
                if replaced {
                    // A late refusal is about the old key, so the new one keeps its status.
                    assert_eq!(finished, Err(LiveFailure::KeyChanged));
                    assert_eq!(refusals, 0);
                    let kept = *keys.current() == "invented-key-next";
                    assert!(kept, "the refusal changed the new key");
                } else {
                    assert_eq!(finished, Err(LiveFailure::KeyRefused));
                    assert_eq!(refusals, 1);
                    assert!(!key.is_current());
                }
                tick(Duration::from_secs(1)).await;
                assert!(!live.listener.has_connection());
            });
        }
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            peer.failure("fixture_refused").await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::KeyRefused));
            assert_eq!(live.refusals.lock().unwrap().len(), 1);
        });
    }
}

#[test]
fn an_upgrade_that_is_not_accepted_is_never_followed_or_tried_again() {
    let elsewhere = |listener: &Listener| listener.origin.replace("ws://", "http://");
    for case in [
        "301",
        "302",
        "307",
        "308",
        "429",
        "500",
        "200",
        "accept key",
        "not http",
    ] {
        run(async {
            let trap = Listener::bind();
            let keys = Keys::new();
            let key = keys.current();
            let mut live = start_with(Protocol::Json, Arc::clone(&key));
            let mut upgrade = live.listener.accept().await;
            let answer = match case {
                "accept key" => "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\
                     Upgrade: websocket\r\nSec-WebSocket-Accept: d3Jvbmc=\r\n\r\n"
                    .to_owned(),
                "not http" => "not a response\r\n\r\n".to_owned(),
                status => format!(
                    "HTTP/1.1 {status} Status\r\nLocation: {}\r\nContent-Length: 0\r\n\r\n",
                    elsewhere(&trap)
                ),
            };
            upgrade.answer(&answer).await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::UpgradeFailed), "{case}");
            assert_eq!(live.noted(), left("failed", 0, None), "{case}");
            assert!(key.is_current(), "{case} says nothing about the key");
            assert!(live.refusals.lock().unwrap().is_empty());
            tick(Duration::from_secs(1)).await;
            assert!(!trap.has_connection(), "{case} was followed");
            assert!(!live.listener.has_connection(), "{case} was retried");
        });
    }
}

// Keep: child isolation is the only way to give the session proxy variables.
#[test]
fn the_live_socket_ignores_system_proxies() {
    const CHILD: &str = "ECHO_TEST_LIVE_PROXY_CHILD";
    if std::env::var_os(CHILD).is_some() {
        run(async {
            let (live, mut peer) = connected(Protocol::Json).await;
            live.session.cancel();
            assert_eq!(peer.rest().await, []);
        });
        return;
    }
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    clear_child_environment(&mut command).env(CHILD, "1");
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        command.env(name, &url).env(name.to_lowercase(), &url);
    }
    let test = "services::dictation::live::tests::refusal::the_live_socket_ignores_system_proxies";
    let status = command
        .args(["--exact", test, "--nocapture"])
        .status()
        .unwrap();
    assert!(status.success());
    let error = proxy.accept().expect_err("the live socket used the proxy");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn an_origin_outside_the_policy_is_refused_before_any_connection() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut session, _ingress, _, usage) =
            start_at(Protocol::Json, "ws://192.0.2.7:9", key, None);
        let finished = session.finished().await;
        assert_eq!(finished, Err(LiveFailure::InvalidEndpoint));
        assert_eq!(noted(&usage), None);
    });
}

#[test]
fn a_tls_handshake_that_fails_after_tcp_accepted_ends_the_session_without_the_key() {
    run(async {
        let listener = Listener::bind();
        // The session takes the server name from its origin. Nothing asks a resolver for it.
        let (client, mut server) = listener.opened().await;
        let (mut session, _ingress, _, usage) = start_at(
            Protocol::Binary,
            "wss://live.invalid",
            Arc::new(KEY.into()),
            Some(Box::new(client)),
        );
        let mut record = [0; 5];
        server.read_exact(&mut record).await.unwrap();
        assert_eq!(record[0], 22, "this is not a TLS handshake");
        let length = u16::from_be_bytes([record[3], record[4]]);
        let mut heard = vec![0; length.into()];
        server.read_exact(&mut heard).await.unwrap();
        let server_name = b"live.invalid";
        let named = heard.windows(server_name.len());
        assert!(named.into_iter().any(|name| name == server_name));

        server.write_all(b"HTTP/1.1 400 No\r\n\r\n").await.unwrap();
        let finished = session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ConnectFailed));
        assert_eq!(noted(&usage), None);
        // A reset is a way to close too. What came before it is in `heard`.
        let _ = server.read_to_end(&mut heard).await;
        let mut sent = heard.windows(KEY.len());
        assert!(!sent.any(|part| part == KEY.as_bytes()), "the key left");
        assert!(!listener.has_connection(), "the session tried again");
    });
}

#[test]
fn a_provider_that_does_not_answer_fails_at_its_bound() {
    let acknowledgment = Duration::from_secs(5);
    for (wait, reason, bound) in [
        (Wait::Upgrade, LiveFailure::UpgradeTimeout, UPGRADE_TIMEOUT),
        (
            Wait::UpgradeAfterStop,
            LiveFailure::UpgradeTimeout,
            UPGRADE_TIMEOUT,
        ),
        (
            Wait::PeriodicAcknowledgment,
            LiveFailure::CommitTimeout,
            acknowledgment,
        ),
        (
            Wait::EndOfAudio,
            LiveFailure::DrainTimeout,
            LIVE_DRAIN_TIMEOUT,
        ),
        (
            Wait::FinalResult,
            LiveFailure::DrainTimeout,
            LIVE_DRAIN_TIMEOUT,
        ),
    ] {
        run(async {
            let (mut live, mut far) = reach(wait, Arc::new(KEY.into())).await;
            let ended = match &mut far {
                Far::Open(peer) => ends_attended(&mut live.session, peer, bound).await,
                _ => ends(&mut live.session, bound).await,
            };
            assert_eq!(ended, (Err(reason), bound), "{wait:?}");
            let (samples, open) = sent_by(wait);
            let open = open.then_some(bound);
            assert_eq!(live.noted(), left("timeout", samples, open), "{wait:?}");
            far.left_without_a_word(wait).await;
            assert!(!live.listener.has_connection(), "{wait:?} was retried");
        });
    }
}

#[test]
fn the_upgrade_bound_also_ends_a_stop_that_came_late() {
    run(async {
        let mut live = start(Protocol::Json);
        let mut upgrade = live.listener.accept().await;
        tick(Duration::from_secs(9)).await;
        live.session.stop(Instant::now());
        let ended = ends(&mut live.session, UPGRADE_TIMEOUT).await;
        assert_eq!(
            ended,
            (Err(LiveFailure::UpgradeTimeout), Duration::from_secs(1))
        );
        upgrade.closed().await;
    });
}

#[test]
fn an_unanswered_ping_ends_the_session_after_five_seconds() {
    for wrong_answer in [false, true] {
        run(async {
            let (mut live, mut peer) = connected(Protocol::Json).await;
            tick(Duration::from_secs(10)).await;
            if wrong_answer {
                peer.send(Message::Pong("other".into())).await;
            }
            let ended = ends(&mut live.session, Duration::from_secs(6)).await;
            let expected = (Err(LiveFailure::PongTimeout), Duration::from_secs(5));
            assert_eq!(ended, expected);
            let open = Some(Duration::from_secs(15));
            assert_eq!(live.noted(), left("timeout", 0, open));
        });
    }
}

#[test]
fn a_write_that_does_not_finish_ends_the_session() {
    run(async {
        let (mut live, mut far) = reach(Wait::StalledWrite, Arc::new(KEY.into())).await;
        let ended = ends(&mut live.session, WRITE_TIMEOUT).await;
        assert_eq!(ended, (Err(LiveFailure::WriteTimeout), WRITE_TIMEOUT));
        let sent = left("timeout", CHUNK, Some(WRITE_TIMEOUT));
        assert_eq!(live.noted(), sent);
        far.left_without_a_word(Wait::StalledWrite).await;
    });
}

#[test]
fn audio_the_queue_cannot_hold_ends_the_session_instead_of_being_dropped() {
    run(async {
        let mut live = start(Protocol::Json);
        let mut upgrade = live.listener.accept().await;
        live.ingress
            .push(&speech(0, QUEUE_CHUNKS * CHUNK + CHUNK - 1))
            .expect("the queue and the producer's own chunk hold this much");
        settle().await;
        assert_eq!(live.ingress.push(&speech(0, 1)), Err(IngressClosed));
        let (finished, _) = ends(&mut live.session, NOW).await;
        assert_eq!(finished, Err(LiveFailure::Overflow));
        assert_eq!(live.noted(), left("failed", 0, None));
        upgrade.closed().await;
    });
}

#[test]
fn audio_that_stops_without_an_explicit_end_is_not_a_complete_recording() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Binary).await;
        live.session.stop(Instant::now());
        drop(live.ingress);
        let (finished, _) = ends(&mut live.session, NOW).await;
        assert_eq!(finished, Err(LiveFailure::CaptureLost));
        assert_eq!(peer.rest().await, []);
    });
}

#[test]
fn a_peer_that_breaks_off_or_the_protocol_ends_the_session_with_one_error() {
    use LiveFailure::*;
    let oversized = "x".repeat(64 * 1024 + 1);
    let fragment = "x".repeat(60 * 1024);
    let part =
        |code, last| Message::Frame(Frame::message(fragment.clone(), OpCode::Data(code), last));
    let committed = |span: usize, text: &str| {
        Message::text(
            json!({"message_type": "committed_transcript", "fixture_span": span, "fixture_text": text})
                .to_string(),
        )
    };
    let close = Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "idle".into(),
    }));
    let cases = [
        ("idle close", vec![close], ClosedByProvider),
        ("large frame", vec![Message::text(oversized)], Oversized),
        (
            "large message",
            vec![
                part(Data::Text, false),
                part(Data::Continue, false),
                part(Data::Continue, false),
                part(Data::Continue, false),
                part(Data::Continue, true),
            ],
            Oversized,
        ),
        (
            "stray fragment",
            vec![part(Data::Continue, true)],
            Malformed,
        ),
        ("not JSON", vec![Message::text("{")], Malformed),
        ("no type", vec![Message::text("{}")], Malformed),
        ("binary", vec![Message::binary(vec![1, 2, 3])], Malformed),
        ("nobody asked", vec![committed(0, "uno")], SpanOrder),
        (
            "provider error",
            vec![Message::text(r#"{"message_type":"fixture_failed"}"#)],
            ProviderFailed,
        ),
    ];
    for (case, messages, expected) in cases {
        run(async {
            let (mut live, mut peer) = connected(Protocol::Json).await;
            peer.interim(0, "incompleto").await;
            live.shows("", "incompleto").await;
            for message in messages {
                peer.feed(message).await;
            }
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(expected), "{case}");
            let sent = left("failed", 0, Some(Duration::ZERO));
            assert_eq!(live.noted(), sent, "{case}");
            tick(Duration::from_secs(1)).await;
            assert!(!live.listener.has_connection(), "{case} was retried");
        });
    }
    // These need bytes no WebSocket library would send, or none at all.
    for (case, bytes, expected) in [
        ("reserved bits", &[0xf1, 0x00][..], Malformed),
        ("masked frame", &[0x81, 0x80, 1, 2, 3, 4], Malformed),
        ("not UTF-8", &[0x81, 0x01, 0xff], Malformed),
        ("disconnect", &[], Disconnected),
    ] {
        run(async {
            let (mut live, mut peer) = connected(Protocol::Json).await;
            if !bytes.is_empty() {
                peer.socket.get_mut().write_all(bytes).await.unwrap();
            }
            let kept = (!bytes.is_empty()).then_some(peer);
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(expected), "{case}");
            drop(kept);
        });
    }
}

#[test]
fn a_disconnect_after_the_stop_returns_no_partial_text() {
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            if protocol == Protocol::Binary {
                peer.committed(0, "la mitad").await;
                live.shows("la mitad", "").await;
            }
            live.session.stop(Instant::now());
            live.ingress.finish();
            settle().await;
            tick(Duration::from_millis(500)).await;
            assert_eq!(peer.next().await, Some(peer.last_request()));
            drop(peer);
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::Disconnected));
        });
    }
}

#[test]
fn acknowledged_silence_is_not_an_empty_success() {
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            peer.audio(1).await;
            live.session.stop(Instant::now());
            live.ingress.finish();
            settle().await;
            let mut open = Duration::ZERO;
            if protocol == Protocol::Json {
                open = Duration::from_millis(500);
                tick(open).await;
            }
            peer.finish(0, " ").await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::Silence));
            assert_eq!(live.noted(), left("succeeded", CHUNK, Some(open)));
            assert_eq!(
                LiveFailure::Silence.code(),
                SttJobErrorCode::ProviderSilence
            );
            assert_eq!(
                LiveFailure::DrainTimeout.code(),
                SttJobErrorCode::ProviderTimeout
            );
        });
    }
}
