use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{LiveFailure, LIVE_DRAIN_TIMEOUT};
use super::harness::*;
use super::wire::Chatter;

const QUIET: Duration = Duration::from_millis(500);

/// JSON waits half a second after the last audio before it asks for the final result.
async fn let_quiet_pass(protocol: Protocol) {
    settle().await;
    if protocol == Protocol::Json {
        tick(QUIET).await;
    }
}

#[test]
fn a_late_upgrade_loses_no_audio_and_the_tail_is_padded_once() {
    for protocol in PROTOCOLS {
        run(async {
            let mut live = start(protocol);
            let upgrade = live.listener.accept().await;
            let tail = 37;
            let captured = speech(0, 95 * CHUNK + tail);
            let (early, late) = captured.split_at(90 * CHUNK + 250);
            // Nine seconds of speech wait for the upgrade, in pieces that fit no chunk.
            for piece in early.chunks(441) {
                live.ingress.push(piece).unwrap();
            }
            tick(Duration::from_secs(9)).await;
            let mut peer = upgrade.complete(protocol).await;
            let mut heard = peer.audio(90).await;
            live.ingress.push(late).unwrap();
            live.session.stop(Instant::now());
            live.ingress.finish();
            heard.extend(peer.audio(6).await);

            let mut expected = captured.clone();
            expected.resize(96 * CHUNK, 0);
            assert!(heard == expected, "{protocol:?} changed the audio");
            let last = captured[95 * CHUNK + tail - 1];
            let ends_intact = heard[0] == captured[0] && heard[95 * CHUNK + tail - 1] == last;
            assert!(
                ends_intact,
                "{protocol:?} changed the first or the last word"
            );
            assert!(captured[0] != 0 && last != 0, "silence would prove nothing");

            let_quiet_pass(protocol).await;
            peer.finish(0, "toma la primera nota").await;
            assert_text(live.session.finished().await, "toma la primera nota");
            // The padding was sent like the rest. The wait for the upgrade is no open time.
            let open = match protocol {
                Protocol::Json => QUIET,
                _ => Duration::ZERO,
            };
            assert_eq!(live.noted(), left("succeeded", 96 * CHUNK, Some(open)));
        });
    }
}

#[test]
fn interim_text_is_replaced_in_place_and_committed_text_stays() {
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            peer.audio(1).await;
            peer.interim(0, "manda el").await;
            live.shows("", "manda el").await;
            peer.interim(0, "mándale el report").await;
            live.shows("", "mándale el report").await;
            if protocol == Protocol::Binary {
                peer.committed(0, "mándale el reporte").await;
                live.shows("mándale el reporte", "").await;
                peer.interim(1, "before").await;
                live.shows("mándale el reporte", " before").await;
                peer.interim(1, "by Friday").await;
                live.shows("mándale el reporte", " by Friday").await;
            }
            live.session.stop(Instant::now());
            live.ingress.finish();
            let_quiet_pass(protocol).await;
            let (span, last, expected) = match protocol {
                Protocol::Json => (0, "mándale el reporte", "mándale el reporte"),
                Protocol::Binary => (
                    1,
                    "by Friday, please",
                    "mándale el reporte by Friday, please",
                ),
                Protocol::Scribe | Protocol::Deepgram => {
                    unreachable!("this test runs over `PROTOCOLS`")
                }
            };
            peer.finish(span, last).await;
            let finished = live.session.finished().await;
            assert_text(finished, expected);
        });
    }
}

#[test]
fn long_speech_is_committed_every_25_seconds_with_one_commit_outstanding() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Json).await;
        let mut heard = Vec::new();
        let mut pushed = 0;
        for (chunks, before_commit) in [(100, 100), (100, 100), (60, 50)] {
            let audio = speech(pushed, chunks * CHUNK);
            live.ingress.push(&audio).unwrap();
            pushed += audio.len();
            heard.extend(peer.audio(before_commit).await);
        }
        // One second more is in the queue already. The commit does not wait for it.
        peer.expect(Sent::Commit).await;
        heard.extend(peer.audio(10).await);
        // The next 25 s pass before the first commit is acknowledged. The second one waits.
        for chunks in [100, 100, 60] {
            let audio = speech(pushed, chunks * CHUNK);
            live.ingress.push(&audio).unwrap();
            pushed += audio.len();
            heard.extend(peer.audio(chunks).await);
        }
        peer.committed(0, "primero revisa the budget").await;
        live.shows("primero revisa the budget", "").await;
        peer.expect(Sent::Commit).await;
        peer.interim(1, "luego").await;
        live.shows("primero revisa the budget", " luego").await;
        peer.committed(1, "luego llama a Priya").await;
        live.shows("primero revisa the budget luego llama a Priya", "")
            .await;
        assert!(heard == speech(0, pushed), "the audio changed");

        live.session.stop(Instant::now());
        live.ingress.finish();
        let_quiet_pass(Protocol::Json).await;
        peer.finish(2, "and close the ticket").await;
        assert_text(
            live.session.finished().await,
            "primero revisa the budget luego llama a Priya and close the ticket",
        );
    });
}

// Keep: the owner's rule is that a word said once appears once.
#[test]
fn a_committed_span_the_provider_sends_twice_appears_once() {
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            if protocol == Protocol::Json {
                for from in [0, 100, 200] {
                    let chunks = if from == 200 { 50 } else { 100 };
                    live.ingress
                        .push(&speech(from * CHUNK, chunks * CHUNK))
                        .unwrap();
                    peer.audio(chunks).await;
                }
                peer.expect(Sent::Commit).await;
            }
            peer.committed(0, "abre la ventana").await;
            peer.committed(0, "abre la ventana").await;
            peer.interim(1, "y").await;
            live.shows("abre la ventana", " y").await;
            live.session.stop(Instant::now());
            live.ingress.finish();
            let_quiet_pass(protocol).await;
            peer.finish(1, "y la puerta").await;
            assert_text(live.session.finished().await, "abre la ventana y la puerta");
        });
    }
}

// Keep: the owner's rule is that a phrase said twice appears twice.
#[test]
fn a_phrase_the_speaker_repeats_is_kept_every_time() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Binary).await;
        for span in 0..3 {
            peer.committed(span, "no, espera").await;
        }
        live.shows("no, espera no, espera no, espera", "").await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        peer.finish(3, "no, espera").await;
        assert_text(
            live.session.finished().await,
            "no, espera no, espera no, espera no, espera",
        );
    });
}

#[test]
fn every_segment_up_to_the_finalized_one_is_part_of_the_result() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Binary).await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        peer.expect(Sent::Finalize).await;
        // Final, but not yet the answer to `Finalize`.
        peer.committed(0, "el vuelo sale").await;
        live.shows("el vuelo sale", "").await;
        peer.expect_nothing_for(Duration::from_secs(1)).await;
        peer.finalized(1, "at 10:45").await;
        assert_eq!(peer.rest().await, [Sent::CloseStream, Sent::Close]);
        assert_text(live.session.finished().await, "el vuelo sale at 10:45");
    });
}

#[test]
fn a_quick_stop_an_ordinary_stop_and_a_second_stop_each_give_one_result() {
    for protocol in PROTOCOLS {
        for (interim, stops) in [(false, 1), (true, 1), (true, 2)] {
            run(async {
                let mut live = start(protocol);
                let mut peer = None;
                if interim {
                    let upgrade = live.listener.accept().await;
                    let connected = peer.insert(upgrade.open(protocol).await);
                    connected.interim(0, "guarda").await;
                    live.shows("", "guarda").await;
                }
                live.ingress.push(&speech(0, 700)).unwrap();
                let stopped = Instant::now();
                for _ in 0..stops {
                    live.session.stop(Instant::now());
                    settle().await;
                }
                live.ingress.finish();
                let mut peer = match peer {
                    Some(peer) => peer,
                    None => {
                        // The key was released before the socket was even open.
                        let upgrade = live.listener.accept().await;
                        tick(Duration::from_millis(200)).await;
                        upgrade.complete(protocol).await
                    }
                };
                let heard = peer.audio(1).await;
                assert!(heard[..700] == speech(0, 700), "the audio changed");
                let_quiet_pass(protocol).await;
                // `finish` also proves that no second request and no more audio follow.
                peer.finish(0, "guarda el archivo").await;
                assert_text(live.session.finished().await, "guarda el archivo");
                assert!(stopped.elapsed() < LIVE_DRAIN_TIMEOUT);
                live.session.stop(Instant::now());
                live.session.cancel();
                settle().await;
                assert!(!live.listener.has_connection(), "a second connection");
            });
        }
    }
}

#[test]
fn the_final_commit_waits_half_a_second_after_the_last_audio() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Json).await;
        live.session.stop(Instant::now());
        tick(Duration::from_secs(1)).await;
        // The converter flushed its last samples only now, so the wait starts here.
        live.ingress.push(&speech(0, 10)).unwrap();
        live.ingress.finish();
        peer.audio(1).await;
        let last_audio = Instant::now();
        peer.expect_nothing_for(Duration::from_millis(400)).await;
        tick(Duration::from_millis(100)).await;
        assert_eq!(last_audio.elapsed(), QUIET);
        peer.finish(0, "listo").await;
        assert_text(live.session.finished().await, "listo");
    });
}

/// Lets `seconds` pass without audio while the peer answers every ping and checks that exactly
/// the protocol's keep-alives arrive.
async fn stay_silent(live: &mut Dictation, peer: &mut Peer, protocol: Protocol, seconds: u64) {
    for second in 1..=seconds {
        tick(Duration::from_secs(1)).await;
        let ping = second % 10 == 0;
        let keep_alive = protocol == Protocol::Binary && second % 4 == 0;
        let mut due = Vec::new();
        for _ in 0..usize::from(ping) + usize::from(keep_alive) {
            due.push(peer.next().await.unwrap());
        }
        assert_eq!(due.contains(&Sent::Ping), ping, "{second}");
        assert_eq!(due.contains(&Sent::KeepAlive), keep_alive, "{second}");
        if ping {
            peer.flush().await;
            let pause = format!("pausa {second}");
            peer.interim(0, &pause).await;
            live.shows("", &pause).await;
        }
    }
}

#[test]
fn a_pause_longer_than_30_seconds_survives() {
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            stay_silent(&mut live, &mut peer, protocol, 35).await;
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            peer.audio(1).await;
            live.session.stop(Instant::now());
            live.ingress.finish();
            let_quiet_pass(protocol).await;
            peer.finish(0, "después de la pausa").await;
            assert_text(live.session.finished().await, "después de la pausa");
        });
    }
}

#[test]
fn a_session_nobody_stops_starts_draining_at_the_capture_limit() {
    let protocol = Protocol::Binary;
    for ends_audio in [true, false] {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            stay_silent(&mut live, &mut peer, protocol, 600).await;
            if ends_audio {
                live.ingress.finish();
                peer.finish(0, "diez minutos").await;
                assert_text(live.session.finished().await, "diez minutos");
            } else {
                let limit = LIVE_DRAIN_TIMEOUT;
                let ended = ends_attended(&mut live.session, &mut peer, limit).await;
                assert_eq!(ended, (Err(LiveFailure::DrainTimeout), limit));
            }
        });
    }
}

// Keep: a provider that revises its text or pings without a pause must not cost the user words.
#[test]
fn a_provider_that_never_stops_talking_holds_up_nothing_the_session_says() {
    for chatter in [Chatter::Text, Chatter::Ping] {
        run(async {
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, wire) = wired(Protocol::Json, key, 64 * 1024).await;
            wire.never_stop(chatter);
            // Speech at the speed of speech, far more than the queue holds. It passes one commit
            // and two pings, each of which ends the session if it is not answered.
            let (chunks, before_commit) = (290, 250);
            let (mut heard, mut commits, mut pings) = (Vec::new(), 0, 0);
            let (mut spoken, mut goodbye) = (0, false);
            let opened = Instant::now();
            // The peer listens and answers until the session ends, which its own bounds see to.
            let finished = loop {
                let finished = live.session.finished().now_or_never();
                for sent in peer.arrived() {
                    assert!(!goodbye, "{chatter:?}: {sent:?} came after the end");
                    match sent {
                        Sent::Audio(samples) => {
                            assert_eq!(samples.len(), CHUNK);
                            heard.extend(samples);
                        }
                        Sent::Commit if commits == 0 => {
                            assert_eq!(heard.len(), before_commit * CHUNK);
                            commits += 1;
                            peer.committed(0, "habla sin").await;
                        }
                        Sent::Commit => {
                            assert_eq!(heard.len(), chunks * CHUNK, "{chatter:?}");
                            commits += 1;
                            peer.finalized(1, "parar").await;
                        }
                        Sent::Ping => pings += 1,
                        Sent::Close => goodbye = true,
                        other => panic!("{chatter:?}: received {other:?}"),
                    }
                }
                if let Some(finished) = finished {
                    break finished;
                }
                if spoken < chunks {
                    let taken = live.ingress.push(&speech(spoken * CHUNK, CHUNK));
                    assert_eq!(taken, Ok(()), "{chatter:?} held up the audio");
                    spoken += 1;
                } else {
                    // Only the first time counts.
                    live.session.stop(Instant::now());
                    live.ingress.finish();
                }
                tick(Duration::from_millis(100)).await;
            };
            assert_text(finished, "habla sin parar");
            assert!(heard == speech(0, chunks * CHUNK), "the audio changed");
            assert!(goodbye, "{chatter:?}: no close");
            assert_eq!(commits, 2, "{chatter:?}");
            let due = opened.elapsed().as_secs() / 10;
            assert!((2..=due).contains(&pings), "{chatter:?}: {pings} pings");
        });
    }
}

#[test]
fn a_result_split_over_several_frames_is_read_whole() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Json).await;
        let message =
            r#"{"message_type":"fixture_partial","fixture_span":0,"fixture_text":"niño"}"#;
        // The cut falls inside the two bytes of "ñ".
        let cut = message.find('ñ').unwrap() + 1;
        for (part, code, last) in [
            (&message.as_bytes()[..cut], Data::Text, false),
            (&message.as_bytes()[cut..], Data::Continue, true),
        ] {
            let frame = Frame::message(part.to_vec(), OpCode::Data(code), last);
            peer.send(Message::Frame(frame)).await;
        }
        live.shows("", "niño").await;
    });
}
