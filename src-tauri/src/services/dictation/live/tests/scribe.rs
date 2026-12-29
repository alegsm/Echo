//! Scribe v3 Live against a peer that speaks its documented messages.

use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::{CloseFrame, Frame};
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{IngressClosed, LiveFailure, LIVE_DRAIN_TIMEOUT, QUEUE_CHUNKS};
use super::harness::*;
use super::wire::{Chatter, Wire};
use crate::providers::live::scribe::{ScribeLive, ScribeOptions};
use crate::providers::live::transport::WRITE_TIMEOUT;
use crate::services::credentials::polish::ResolvedKey;

const QUIET: Duration = Duration::from_millis(500);
const ANSWER_BOUND: Duration = Duration::from_secs(5);
/// How many chunks fill the 25 s between two commits, and the 5 s that may follow one.
const PERIOD: usize = 250;
const UNANSWERED: usize = 50;
/// What the message with one whole chunk takes on the wire. It is longer than `STALLS_SOON`.
const AUDIO_MESSAGE: usize = 8 + 90 + 4_268;
/// More than any test here leaves unread.
const ROOMY: usize = 1024 * 1024;

const ERRORS: [&str; 14] = [
    "error",
    "auth_error",
    "quota_exceeded",
    "commit_throttled",
    "unaccepted_terms",
    "rate_limited",
    "queue_overflow",
    "resource_exhausted",
    "session_time_limit_exceeded",
    "input_error",
    "invalid_request",
    "chunk_size_exceeded",
    "insufficient_audio_activity",
    "transcriber_error",
];

/// A session over memory, where what has left has also arrived.
async fn roomy() -> (Dictation, Peer, Wire) {
    wired(Protocol::Scribe, Arc::new(KEY.into()), ROOMY).await
}

/// The next `samples` samples, in chunks of which only the last may be shorter.
async fn hear(peer: &mut Peer, samples: usize) -> Vec<i16> {
    let mut heard = Vec::new();
    while heard.len() < samples {
        match peer.next().await {
            Some(Sent::Audio(part)) => {
                assert_eq!(part.len(), CHUNK.min(samples - heard.len()));
                heard.extend(part);
            }
            other => panic!("expected audio, received {other:?}"),
        }
    }
    heard
}

/// Speaks `chunks` chunks as fast as the queue takes them, and hears them.
async fn speak(live: &mut Dictation, peer: &mut Peer, chunks: usize) {
    let mut left = chunks;
    while left > 0 {
        let part = left.min(QUEUE_CHUNKS);
        let audio = speech(0, part * CHUNK);
        live.ingress.push(&audio).unwrap();
        assert!(hear(peer, audio.len()).await == audio, "the audio changed");
        left -= part;
    }
}

fn stop(live: &mut Dictation) {
    live.session.stop(Instant::now());
    live.ingress.finish();
}

#[test]
fn the_provider_receives_the_settings_and_every_sample_as_it_was_captured() {
    for key in [KEY, "invented-key-next"] {
        run(async {
            let keys = Keys::new();
            keys.save(key);
            let favorites = ["es", "en", "pt"].map(String::from);
            let phrasebook = ["Nébula Uno", "Priya & Co"].map(String::from);
            let options = ScribeOptions {
                language: None,
                favorites: &favorites,
                phrasebook: &phrasebook,
                remove_fillers: true,
            };
            let mut live = start_scribe(&options, keys.current(), true);
            let upgrade = live.listener.accept().await;
            let asked_for = [Some(true), None, Some(true)];
            assert_eq!(live.asked_for(), ("scribe_v3_live", asked_for, Some(2)));
            // Nothing but the end of the request is taken off, so an altered value shows.
            let head = upgrade.head.strip_suffix("\r\n\r\n").unwrap();
            let mut lines = head.split("\r\n");
            let expected = "GET /v1/speech-to-text/realtime?model_id=scribe_v3_live\
             &audio_format=pcm_16000&commit_strategy=manual&language_code=es\
             &secondary_languages=en&secondary_languages=pt&multilang_mode=true\
             &no_verbatim=true&keyterms=N%C3%A9bula+Uno&keyterms=Priya+%26+Co HTTP/1.1";
            assert!(lines.next() == Some(expected), "the request line is wrong");
            let mut names = Vec::new();
            for line in lines {
                let (name, value) = line.split_once(": ").unwrap();
                names.push(name.to_ascii_lowercase());
                if name == "xi-api-key" {
                    assert!(value == key, "the header does not hold the current key");
                } else {
                    assert!(!value.contains(key), "another header holds the key");
                }
            }
            names.sort();
            let handshake = [
                "connection",
                "host",
                "sec-websocket-key",
                "sec-websocket-version",
                "upgrade",
                "xi-api-key",
            ];
            assert!(names == handshake, "the upgrade has other headers");

            // Silence is audio like any other. The pieces fit no chunk.
            let mut captured = speech(0, 3 * CHUNK + 250);
            captured.extend(vec![0; 40 * CHUNK]);
            captured.extend(speech(9_000, 5 * CHUNK + 37));
            for piece in captured.chunks(441) {
                live.ingress.push(piece).unwrap();
            }
            tick(Duration::from_secs(9)).await;
            stop(&mut live);
            let mut peer = upgrade.complete(Protocol::Scribe).await;
            let heard = hear(&mut peer, captured.len()).await;
            assert!(heard == captured, "the audio changed");
            settle().await;
            tick(QUIET).await;
            peer.finish(0, "toma nota").await;
            assert_text(live.session.finished().await, "toma nota");
            // The silence counts, and so does a last chunk that is not full. Nine seconds passed
            // before the connection was open.
            let sent = left("succeeded", captured.len(), Some(QUIET));
            assert_eq!(live.noted(), sent);
        });
    }
}

#[test]
fn revisions_and_commits_keep_their_order_and_every_repeat() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Scribe).await;
        peer.say(json!({
            "message_type": "session_started", "session_id": PROVIDER_WORDS, "config": {},
        }))
        .await;
        peer.interim(0, "manda el").await;
        live.shows("", "manda el").await;
        // No speech in the segment after all.
        peer.interim(0, "").await;
        live.shows("", "").await;
        peer.interim(0, " manda el reporte ").await;
        live.shows("", "manda el reporte").await;
        // Nobody asked for this one, and its companion brings nothing new.
        peer.committed(0, " manda el reporte ").await;
        peer.say(json!({
            "message_type": "committed_transcript_with_timestamps",
            "text": "manda el reporte", "language_code": "es", "words": [],
        }))
        .await;
        live.shows("manda el reporte", "").await;
        // The speaker says it again, and it is still being revised when Echo commits.
        speak(&mut live, &mut peer, PERIOD).await;
        peer.expect(Sent::Commit).await;
        peer.interim(1, "manda el reporte a").await;
        live.shows("manda el reporte", " manda el reporte a").await;
        peer.committed(1, "manda el reporte").await;
        live.shows("manda el reporte manda el reporte", "").await;
        // Segments without speech add no space.
        peer.committed(2, "").await;
        peer.committed(3, " ").await;
        peer.interim(4, "before Friday").await;
        live.shows("manda el reporte manda el reporte", " before Friday")
            .await;
        stop(&mut live);
        live.session.stop(Instant::now());
        settle().await;
        tick(QUIET).await;
        peer.finish(4, "before Friday").await;
        assert_text(
            live.session.finished().await,
            "manda el reporte manda el reporte before Friday",
        );
        assert!(!live.listener.has_connection(), "a second connection");
    });
}

// Keep: the last words are lost if an earlier segment passes for the answer to the final commit.
#[test]
fn a_segment_nobody_asked_for_never_answers_a_later_commit() {
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        peer.committed(0, "por su cuenta").await;
        live.shows("por su cuenta", "").await;
        speak(&mut live, &mut peer, PERIOD).await;
        peer.expect(Sent::Commit).await;
        let ended = ends(&mut live.session, ANSWER_BOUND).await;
        assert_eq!(ended, (Err(LiveFailure::CommitTimeout), ANSWER_BOUND));
    });
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        stop(&mut live);
        peer.committed(0, "en la pausa").await;
        live.shows("en la pausa", "").await;
        tick(QUIET).await;
        peer.expect(Sent::Commit).await;
        peer.expect_nothing_for(Duration::from_secs(1)).await;
        peer.finalized(1, "y al final").await;
        assert_eq!(peer.rest().await, [Sent::Close]);
        assert_text(live.session.finished().await, "en la pausa y al final");
    });
    // The commit is on its way but has not left, so the provider cannot mean it.
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        stop(&mut live);
        settle().await;
        peer.fill_the_wire().await;
        tick(QUIET).await;
        assert!(wire.is_stalled(), "the commit has left");
        peer.committed(0, "todavía no").await;
        live.shows("todavía no", "").await;
        peer.make_room(STALLS_SOON).await;
        peer.finish(1, "ahora sí").await;
        assert_text(live.session.finished().await, "todavía no ahora sí");
    });
}

// Keep: a segment read too late would end the dictation before its last words.
#[test]
fn a_segment_unread_when_the_quiet_ends_never_answers_the_final_commit() {
    // The answer to a ping holds up the segment.
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        stop(&mut live);
        settle().await;
        peer.fill_the_wire().await;
        peer.long_ping().await;
        settle().await;
        assert!(wire.is_stalled(), "the answer has left");
        peer.committed(0, "en la pausa").await;
        tick(QUIET).await;
        peer.make_room(STALLS_SOON).await;
        peer.expect(Sent::Commit).await;
        settle().await;
        let finished = live.session.finished().now_or_never();
        assert!(finished.is_none(), "the earlier segment ended the session");
        peer.interim(1, "y al").await;
        live.shows("en la pausa", " y al").await;
        peer.finalized(1, "y al final").await;
        assert_eq!(peer.rest().await, [Sent::Close]);
        assert_text(live.session.finished().await, "en la pausa y al final");
    });
}

#[test]
fn a_segment_unread_when_the_last_audio_leaves_never_answers_the_periodic_commit() {
    // The answer to a ping holds up a revision and the segment.
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        speak(&mut live, &mut peer, PERIOD - 1).await;
        peer.fill_the_wire().await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        settle().await;
        peer.long_ping().await;
        settle().await;
        assert!(wire.is_stalled(), "the audio has left");
        peer.interim(0, "por su").await;
        peer.committed(0, "por su cuenta").await;
        peer.make_room(STALLS_SOON).await;
        hear(&mut peer, CHUNK).await;
        peer.expect(Sent::Commit).await;
        live.shows("por su cuenta", "").await;
        // The final commit waits for the answer to this one.
        stop(&mut live);
        peer.expect_nothing_for(2 * QUIET).await;
        peer.committed(1, "a su hora").await;
        live.shows("por su cuenta a su hora", "").await;
        peer.finish(2, "y el final").await;
        let expected = "por su cuenta a su hora y el final";
        assert_text(live.session.finished().await, expected);
    });
}

#[test]
fn a_segment_unread_when_a_stalled_commit_leaves_never_answers_it() {
    // The ping before the segment stops the session from reading.
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        stop(&mut live);
        settle().await;
        peer.fill_the_wire().await;
        tick(QUIET).await;
        assert!(wire.is_stalled(), "the commit has left");
        peer.long_ping().await;
        peer.committed(0, "todavía no").await;
        settle().await;
        peer.make_room(STALLS_SOON).await;
        peer.expect(Sent::Commit).await;
        settle().await;
        let finished = live.session.finished().now_or_never();
        assert!(finished.is_none(), "the earlier segment ended the session");
        peer.finalized(1, "ahora sí").await;
        assert_eq!(peer.rest().await, [Sent::Close]);
        assert_text(live.session.finished().await, "todavía no ahora sí");
    });
}

#[test]
fn a_segment_behind_a_ping_never_answers_the_stalled_commit_that_finds_room() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        stop(&mut live);
        settle().await;
        peer.fill_the_wire().await;
        tick(QUIET).await;
        assert!(wire.is_stalled(), "the commit has left");
        // All this is there when the session goes on, with room for the commit alone.
        peer.committed(0, "todavía").await;
        peer.long_ping().await;
        peer.committed(1, "no").await;
        peer.make_room(LONG_ANSWER).await;
        settle().await;
        assert!(wire.is_stalled(), "the answer to the ping has left");
        peer.make_room(STALLS_SOON - LONG_ANSWER).await;
        peer.expect(Sent::Commit).await;
        settle().await;
        let finished = live.session.finished().now_or_never();
        assert!(finished.is_none(), "an earlier segment ended the session");
        peer.finalized(2, "ahora sí").await;
        assert_eq!(peer.rest().await, [Sent::Close]);
        assert_text(live.session.finished().await, "todavía no ahora sí");
    });
}

/// Waits behind a full wire with a commit that has not left. Two pings then arrive, and there is
/// room for the commit and the first answer only. The peer can answer the commit after this, and
/// the session has not run since the commit reached the peer.
async fn commit_leaves_before_a_blocked_answer(peer: &mut Peer, wire: &Wire) {
    const ROOM: usize = 2 * LONG_ANSWER;
    assert!(wire.is_stalled(), "the commit has left");
    peer.long_ping().await;
    peer.long_ping().await;
    settle().await;
    peer.make_room(ROOM).await;
    settle().await;
    assert!(wire.is_stalled(), "the second answer has left");
    peer.make_room(STALLS_SOON - ROOM).await;
    peer.expect(Sent::Commit).await;
}

// Keep: the session would wait for an answer it has thrown away.
#[test]
fn the_answer_to_a_stalled_final_commit_counts_behind_a_blocked_answer_to_a_ping() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        stop(&mut live);
        settle().await;
        peer.fill_the_wire().await;
        tick(QUIET).await;
        commit_leaves_before_a_blocked_answer(&mut peer, &wire).await;
        peer.finalized(0, "justo").await;
        let (finished, _) = ends(&mut live.session, LIVE_DRAIN_TIMEOUT).await;
        assert_text(finished, "justo");
        assert_eq!(peer.rest().await, [Sent::Close]);
    });
}

#[test]
fn the_answer_to_a_stalled_periodic_commit_counts_behind_a_blocked_answer_to_a_ping() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        speak(&mut live, &mut peer, PERIOD - 1).await;
        peer.fill_the_wire().await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        settle().await;
        // The last audio leaves and fills the wire again.
        peer.make_room(STALLS_SOON).await;
        settle().await;
        peer.make_room(AUDIO_MESSAGE - STALLS_SOON).await;
        settle().await;
        commit_leaves_before_a_blocked_answer(&mut peer, &wire).await;
        peer.committed(0, "a su hora").await;
        live.shows("a su hora", "").await;
        // Only an answered commit lets the final one leave.
        stop(&mut live);
        settle().await;
        tick(QUIET).await;
        assert_eq!(peer.arrived(), [Sent::Commit]);
        peer.finalized(1, "y el final").await;
        assert_eq!(peer.rest().await, [Sent::Close]);
        assert_text(live.session.finished().await, "a su hora y el final");
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Commit {
    Periodic,
    Final,
}

/// A commit that finds no room on a full wire, and behind it the answer to one ping. The final
/// commit starts `QUIET` after the stop. The clock has not moved since either one started.
async fn commit_waits_ahead_of_an_answer(commit: Commit) -> (Dictation, Peer, Wire) {
    let key = Arc::new(KEY.into());
    let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
    match commit {
        Commit::Periodic => {
            speak(&mut live, &mut peer, PERIOD - 1).await;
            peer.fill_the_wire().await;
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            settle().await;
            // The last audio leaves and fills the wire again.
            peer.make_room(STALLS_SOON).await;
            settle().await;
            peer.make_room(AUDIO_MESSAGE - STALLS_SOON).await;
            settle().await;
        }
        Commit::Final => {
            stop(&mut live);
            settle().await;
            peer.fill_the_wire().await;
            tick(QUIET).await;
        }
    }
    assert!(wire.is_stalled(), "the commit has left");
    peer.long_ping().await;
    settle().await;
    (live, peer, wire)
}

/// Makes room for the commit and a part of the answer behind it. The commit has then reached the
/// peer, but the session has not run since and still waits for the rest of its output to leave.
async fn commit_arrives_ahead_of_the_answer(peer: &mut Peer, wire: &Wire) {
    peer.make_room(LONG_ANSWER).await;
    settle().await;
    assert!(wire.is_stalled(), "the answer to the ping has left");
    peer.make_room(STALLS_SOON - LONG_ANSWER).await;
    // This does not wait, so all of the commit was there.
    assert_eq!(peer.arrived(), [Sent::Commit]);
}

/// Requires that `commit` has no answer yet. An answer to the periodic commit would let the final
/// one leave, and an answer to the final commit would end the session.
async fn expect_unanswered(live: &mut Dictation, peer: &mut Peer, commit: Commit) {
    if commit == Commit::Periodic {
        stop(live);
    }
    peer.expect_nothing_for(QUIET).await;
}

/// Requires that `commit` is answered now and that the dictation then ends with `expected`.
async fn expect_answered(live: &mut Dictation, peer: &mut Peer, commit: Commit, expected: &str) {
    if commit == Commit::Periodic {
        settle().await;
        assert_eq!(peer.arrived(), [Sent::Commit]);
        peer.finalized(9, "").await;
    }
    let (finished, _) = ends(&mut live.session, LIVE_DRAIN_TIMEOUT).await;
    assert_text(finished, expected);
    assert_eq!(peer.rest().await, [Sent::Close]);
}

// Keep: these two pin an accepted limit, not a defect. Echo cannot tell this answer from an older
// segment behind the same ping, and a visible timeout is better than text that ends early without
// notice. docs/architecture.md explains it where it describes the Scribe v3 Live adapter.
#[test]
fn accepted_limit_an_answer_that_waits_behind_a_blocked_pong_leaves_the_final_commit_to_time_out() {
    run(async {
        let commit = Commit::Final;
        let (mut live, mut peer, wire) = commit_waits_ahead_of_an_answer(commit).await;
        commit_arrives_ahead_of_the_answer(&mut peer, &wire).await;
        peer.finalized(0, "justo").await;
        live.shows("justo", "").await;
        let ended = ends_attended(&mut live.session, &mut peer, LIVE_DRAIN_TIMEOUT).await;
        let rest = LIVE_DRAIN_TIMEOUT - QUIET;
        assert_eq!(ended, (Err(LiveFailure::DrainTimeout), rest));
        live.shows("justo", "").await;
        assert_eq!(peer.rest().await, []);
    });
}

#[test]
fn accepted_limit_an_answer_that_waits_behind_a_blocked_pong_leaves_a_periodic_commit_to_time_out()
{
    for stops in [false, true] {
        run(async {
            let commit = Commit::Periodic;
            let (mut live, mut peer, wire) = commit_waits_ahead_of_an_answer(commit).await;
            let started = Instant::now();
            commit_arrives_ahead_of_the_answer(&mut peer, &wire).await;
            peer.committed(0, "a su hora").await;
            live.shows("a su hora", "").await;
            assert_eq!(peer.attend(ANSWER_BOUND / 2).await, []);
            let (failure, bound) = if stops {
                // An answered commit would let the final one leave now. This one has the rest of
                // the drain instead.
                stop(&mut live);
                let drained = ANSWER_BOUND / 2 + LIVE_DRAIN_TIMEOUT;
                (LiveFailure::DrainTimeout, drained)
            } else {
                (LiveFailure::CommitTimeout, ANSWER_BOUND)
            };
            let (finished, _) = ends_attended(&mut live.session, &mut peer, bound).await;
            assert_eq!(finished, Err(failure));
            assert_eq!(started.elapsed(), bound);
            live.shows("a su hora", "").await;
            assert_eq!(peer.rest().await, []);
        });
    }
}

#[test]
fn an_older_segment_behind_a_blocked_pong_never_answers_the_commit_that_arrived_before_it() {
    for commit in [Commit::Periodic, Commit::Final] {
        run(async {
            let (mut live, mut peer, wire) = commit_waits_ahead_of_an_answer(commit).await;
            peer.committed(0, "todavía no").await;
            commit_arrives_ahead_of_the_answer(&mut peer, &wire).await;
            live.shows("todavía no", "").await;
            expect_unanswered(&mut live, &mut peer, commit).await;
            peer.finalized(1, "ahora sí").await;
            expect_answered(&mut live, &mut peer, commit, "todavía no ahora sí").await;
        });
    }
}

#[test]
fn an_answer_sent_after_the_blocked_pong_has_left_and_a_read_found_nothing_counts() {
    for commit in [Commit::Periodic, Commit::Final] {
        run(async {
            let (mut live, mut peer, wire) = commit_waits_ahead_of_an_answer(commit).await;
            commit_arrives_ahead_of_the_answer(&mut peer, &wire).await;
            expect_unanswered(&mut live, &mut peer, commit).await;
            peer.finalized(0, "justo").await;
            expect_answered(&mut live, &mut peer, commit, "justo").await;
        });
    }
}

// The first segment would end the session without the second if the scan were shorter, and the
// second would not end it if the scan were longer.
#[test]
fn the_scan_after_a_stalled_commit_excludes_exactly_a_thousand_messages() {
    run(async {
        let commit = Commit::Final;
        let (mut live, mut peer, wire) = commit_waits_ahead_of_an_answer(commit).await;
        // The smallest messages there are, so all of them fit the wire.
        for _ in 0..999 {
            peer.send(Message::Pong("".into())).await;
        }
        peer.committed(0, "todavía no").await;
        peer.finalized(1, "ahora sí").await;
        commit_arrives_ahead_of_the_answer(&mut peer, &wire).await;
        expect_answered(&mut live, &mut peer, commit, "todavía no ahora sí").await;
    });
}

#[test]
fn a_short_dictation_ends_as_the_provider_answers_it() {
    #[derive(Clone, Copy)]
    enum Answer {
        Text(&'static str),
        TooLittleSpeech,
        Nothing,
    }
    for samples in [5_600, 16_000] {
        for answer in [
            Answer::Text("guarda"),
            Answer::Text(" "),
            Answer::TooLittleSpeech,
            Answer::Nothing,
        ] {
            run(async {
                let (mut live, mut peer, _wire) = roomy().await;
                let said = speech(0, samples);
                live.ingress.push(&said).unwrap();
                stop(&mut live);
                let heard = hear(&mut peer, samples).await;
                assert!(heard == said, "the audio changed");
                // The last audio has just left.
                let almost = QUIET - Duration::from_millis(1);
                peer.expect_nothing_for(almost).await;
                tick(Duration::from_millis(1)).await;
                match answer {
                    Answer::Text(text) => {
                        peer.finish(0, text).await;
                        let finished = live.session.finished().await;
                        if text.trim().is_empty() {
                            assert_eq!(finished, Err(LiveFailure::Silence));
                        } else {
                            assert_text(finished, text);
                        }
                    }
                    Answer::TooLittleSpeech => {
                        peer.expect(Sent::Commit).await;
                        peer.failure("insufficient_audio_activity").await;
                        let finished = live.session.finished().await;
                        assert_eq!(finished, Err(LiveFailure::ProviderFailed));
                    }
                    Answer::Nothing => {
                        peer.expect(Sent::Commit).await;
                        let session = &mut live.session;
                        let ended = ends_attended(session, &mut peer, LIVE_DRAIN_TIMEOUT).await;
                        let rest = LIVE_DRAIN_TIMEOUT - QUIET;
                        assert_eq!(ended, (Err(LiveFailure::DrainTimeout), rest));
                    }
                }
            });
        }
    }
}

#[test]
fn a_stop_on_a_commit_boundary_still_asks_for_the_final_segment() {
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        speak(&mut live, &mut peer, PERIOD - 1).await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        stop(&mut live);
        hear(&mut peer, CHUNK).await;
        peer.expect(Sent::Commit).await;
        // The answer takes longer than the quiet, and the final commit waits for it.
        peer.expect_nothing_for(2 * QUIET).await;
        peer.committed(0, "justo a tiempo").await;
        live.shows("justo a tiempo", "").await;
        peer.finish(1, "").await;
        assert_text(live.session.finished().await, "justo a tiempo");
    });
}

/// 25 s of speech, its commit unanswered, and `queued` chunks more. Returns when as much of them
/// as may leave has left.
async fn backlog(key: Arc<ResolvedKey>, queued: usize) -> (Dictation, Peer, Wire) {
    let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, ROOMY).await;
    speak(&mut live, &mut peer, PERIOD).await;
    peer.expect(Sent::Commit).await;
    live.ingress.push(&speech(0, queued * CHUNK)).unwrap();
    hear(&mut peer, UNANSWERED * CHUNK).await;
    (live, peer, wire)
}

// Keep: past about 36 s without a commit the provider commits on its own.
#[test]
fn at_most_five_seconds_of_audio_follow_a_commit_before_its_answer() {
    const QUEUED: usize = 100;
    let almost = ANSWER_BOUND - Duration::from_millis(100);
    run(async {
        let (mut live, mut peer, _wire) = backlog(Arc::new(KEY.into()), QUEUED).await;
        peer.expect_nothing_for(almost).await;
        peer.committed(0, "por fin").await;
        // What waited follows, and the next commit counts from the last one.
        let rest = hear(&mut peer, (QUEUED - UNANSWERED) * CHUNK).await;
        let expected = speech(0, QUEUED * CHUNK);
        assert!(rest == expected[UNANSWERED * CHUNK..], "the audio changed");
        speak(&mut live, &mut peer, PERIOD - QUEUED).await;
        peer.expect(Sent::Commit).await;
        peer.committed(1, "seguimos").await;
        live.shows("por fin seguimos", "").await;
    });
    run(async {
        let (mut live, mut peer, _wire) = backlog(Arc::new(KEY.into()), QUEUED).await;
        let ended = ends(&mut live.session, ANSWER_BOUND).await;
        assert_eq!(ended, (Err(LiveFailure::CommitTimeout), ANSWER_BOUND));
        assert_eq!(peer.rest().await, []);
    });
    run(async {
        let (mut live, mut peer, _wire) = backlog(Arc::new(KEY.into()), QUEUED).await;
        let room = QUEUE_CHUNKS - (QUEUED - UNANSWERED);
        live.ingress.push(&speech(0, room * CHUNK)).unwrap();
        let more = live.ingress.push(&speech(0, CHUNK));
        assert_eq!(more, Err(IngressClosed));
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::Overflow));
        assert_eq!(peer.rest().await, []);
    });
    for case in ["canceled", "dropped", "key replaced"] {
        run(async {
            let keys = Keys::new();
            let (live, mut peer, _wire) = backlog(keys.current(), QUEUED).await;
            let mut session = Some(live.session);
            match case {
                "canceled" => session.as_ref().unwrap().cancel(),
                "dropped" => session = None,
                _ => keys.save("invented-key-next"),
            }
            // The answer would let the audio go.
            peer.feed(Message::text(
                json!({ "message_type": "committed_transcript", "text": "tarde" }).to_string(),
            ))
            .await;
            assert_eq!(peer.rest().await, [], "{case}");
            if let Some(mut session) = session {
                let expected = match case {
                    "canceled" => LiveFailure::Canceled,
                    _ => LiveFailure::KeyChanged,
                };
                assert_eq!(session.finished().await, Err(expected));
            }
        });
    }
}

/// Plays `chunks` chunks at the speed of speech and answers every ping. `answer` gives the text
/// for each commit by its number. Returns the result, how many chunks had been heard at each
/// commit, and the number of pings.
async fn dictate(
    live: &mut Dictation,
    peer: &mut Peer,
    chunk: &[i16],
    chunks: usize,
    answer: impl Fn(usize) -> String,
) -> (Finished, Vec<usize>, usize) {
    let (mut heard, mut spoken, mut pings, mut commits) = (0, 0, 0, Vec::new());
    loop {
        let finished = live.session.finished().now_or_never();
        for sent in peer.arrived() {
            match sent {
                Sent::Audio(audio) => {
                    assert!(audio == chunk, "the audio changed");
                    heard += 1;
                }
                Sent::Commit => {
                    peer.committed(commits.len(), &answer(commits.len())).await;
                    commits.push(heard);
                }
                Sent::Ping => {
                    peer.flush().await;
                    pings += 1;
                }
                Sent::Close => {}
                other => panic!("received {other:?}"),
            }
        }
        if let Some(finished) = finished {
            return (finished, commits, pings);
        }
        if spoken < chunks {
            assert_eq!(live.ingress.push(chunk), Ok(()));
            spoken += 1;
        } else {
            live.session.stop(Instant::now());
            live.ingress.finish();
        }
        tick(Duration::from_millis(100)).await;
    }
}

#[test]
fn a_long_pause_and_the_longest_dictation_are_committed_every_25_seconds() {
    // A masked gap is 35 s of zeros. The words before and after it are in the answers.
    for (seconds, sample, said) in [(35, 0, true), (35, 0, false), (600, 7, true)] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            let chunk = [sample; CHUNK];
            let text = |commit: usize| match said {
                true => format!("tramo {commit}"),
                false => String::new(),
            };
            let chunks = seconds * 10;
            let (finished, commits, pings) =
                dictate(&mut live, &mut peer, &chunk, chunks, text).await;
            let mut expected: Vec<_> = (1..=chunks / PERIOD).map(|n| n * PERIOD).collect();
            expected.push(chunks);
            assert_eq!(commits, expected);
            assert_eq!(pings, seconds / 10, "{seconds}");
            if said {
                let all: Vec<_> = (0..commits.len()).map(text).collect();
                assert_text(finished, &all.join(" "));
            } else {
                assert_eq!(finished, Err(LiveFailure::Silence));
            }
        });
    }
}

#[test]
fn a_provider_that_floods_the_session_holds_up_nothing() {
    // Revisions, messages of an unknown type, and pings.
    for chatter in [Chatter::Revision, Chatter::Text, Chatter::Ping] {
        run(async {
            let (mut live, mut peer, wire) = roomy().await;
            wire.never_stop(chatter);
            let text = |commit| format!("tramo {commit}");
            let chunk = speech(0, CHUNK);
            let (finished, commits, _) = dictate(&mut live, &mut peer, &chunk, 300, text).await;
            assert_eq!(commits, [PERIOD, 300], "{chatter:?}");
            assert_text(finished, "tramo 0 tramo 1");
        });
    }
}

#[test]
fn each_documented_error_ends_the_session_and_only_a_refused_key_becomes_invalid() {
    for name in ERRORS {
        run(async {
            let keys = Keys::new();
            let key = keys.current();
            let mut live = start_with(Protocol::Scribe, Arc::clone(&key));
            let mut peer = live.listener.accept().await.open(Protocol::Scribe).await;
            peer.committed(0, "a medias").await;
            peer.failure(name).await;
            let finished = live.session.finished().await;
            let refused = name == "auth_error";
            let expected = match refused {
                true => LiveFailure::KeyRefused,
                false => LiveFailure::ProviderFailed,
            };
            assert_eq!(finished, Err(expected), "{name}");
            assert_eq!(key.is_current(), !refused, "{name}");
            let refusals = live.refusals.lock().unwrap().len();
            assert_eq!(refusals, usize::from(refused), "{name}");
            tick(Duration::from_secs(1)).await;
            assert!(!live.listener.has_connection(), "{name} was retried");
        });
    }
    // The answer is about a key that is no longer saved.
    run(async {
        let keys = Keys::new();
        let mut live = start_with(Protocol::Scribe, keys.current());
        let mut peer = live.listener.accept().await.open(Protocol::Scribe).await;
        peer.failure("auth_error").await;
        keys.save("invented-key-next");
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::KeyChanged));
        let refusals = live.refusals.lock().unwrap().len();
        assert_eq!(refusals, 0, "the session reported a key");
        let current = keys.current().is_current();
        assert!(current, "the new key became invalid");
    });
}

#[test]
fn an_unknown_message_changes_nothing_by_itself() {
    for closes in [false, true] {
        run(async {
            let (mut live, mut peer) = connected(Protocol::Scribe).await;
            peer.interim(0, "sigue").await;
            peer.say(json!({ "message_type": "invented_type", "error": PROVIDER_WORDS }))
                .await;
            live.shows("", "sigue").await;
            if closes {
                let (code, reason) = (CloseCode::Error, PROVIDER_WORDS.into());
                peer.send(Message::Close(Some(CloseFrame { code, reason })))
                    .await;
                let finished = live.session.finished().await;
                assert_eq!(finished, Err(LiveFailure::ClosedByProvider));
            } else {
                stop(&mut live);
                settle().await;
                tick(QUIET).await;
                peer.finish(0, "sigue aquí").await;
                assert_text(live.session.finished().await, "sigue aquí");
            }
        });
    }
}

#[test]
fn a_broken_message_or_connection_gives_one_error_and_no_partial_text() {
    use LiveFailure::*;
    let part = |code, last| {
        let part = "x".repeat(60 * 1024);
        Message::Frame(Frame::message(part, OpCode::Data(code), last))
    };
    let mut fragments = vec![part(Data::Text, false)];
    fragments.extend((0..4).map(|n| part(Data::Continue, n == 3)));
    for (case, messages, expected) in [
        (
            "no text",
            vec![Message::text(r#"{"message_type":"partial_transcript"}"#)],
            Malformed,
        ),
        ("binary", vec![Message::binary(vec![1, 2])], Malformed),
        (
            "large frame",
            vec![Message::text("x".repeat(64 * 1024 + 1))],
            Oversized,
        ),
        ("large message", fragments, Oversized),
        ("disconnect", vec![], Disconnected),
    ] {
        run(async {
            let (mut live, mut peer) = connected(Protocol::Scribe).await;
            peer.committed(0, "incompleto").await;
            live.shows("incompleto", "").await;
            let leaves = messages.is_empty();
            for message in messages {
                peer.feed(message).await;
            }
            let peer = (!leaves).then_some(peer);
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(expected), "{case}");
            tick(Duration::from_secs(1)).await;
            assert!(!live.listener.has_connection(), "{case} was retried");
            drop(peer);
        });
    }
}

#[test]
fn an_upgrade_the_provider_does_not_grant_is_final() {
    for status in [401, 403, 402, 429, 500, 503, 302] {
        run(async {
            let trap = Listener::bind();
            let keys = Keys::new();
            let key = keys.current();
            let mut live = start_with(Protocol::Scribe, Arc::clone(&key));
            let mut upgrade = live.listener.accept().await;
            let location = trap.origin.replace("ws://", "http://");
            upgrade
                .answer(&format!(
                    "HTTP/1.1 {status} No\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
                ))
                .await;
            let refused = matches!(status, 401 | 403);
            let expected = match refused {
                true => LiveFailure::KeyRefused,
                false => LiveFailure::UpgradeFailed,
            };
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(expected), "{status}");
            assert_eq!(key.is_current(), !refused, "{status}");
            tick(Duration::from_secs(1)).await;
            assert!(!trap.has_connection(), "{status} was followed");
            assert!(!live.listener.has_connection(), "{status} was retried");
        });
    }
}

#[test]
fn a_connection_that_is_refused_or_not_the_providers_never_receives_the_key() {
    run(async {
        // Nothing can listen on port 0, so this fails at once on every system.
        let origin = "ws://127.0.0.1:0";
        let key = Arc::new(KEY.into());
        let (mut session, _ingress, _, usage) = start_at(Protocol::Scribe, origin, key, None);
        let finished = session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ConnectFailed));
        assert_eq!(noted(&usage), None);
    });
    run(async {
        // The compiled origin over a connection to this test. Nothing resolves its name.
        let listener = Listener::bind();
        let (client, mut server) = listener.opened().await;
        let mut adapter = ScribeLive::new(&PLAIN);
        adapter.opened = Some(Box::new(client));
        let (mut session, _ingress, _, usage) = begin(adapter, Arc::new(KEY.into()), true);
        let mut heard = vec![0; 5];
        server.read_exact(&mut heard).await.unwrap();
        assert_eq!(heard[0], 22, "this is not a TLS handshake");
        let length = u16::from_be_bytes([heard[3], heard[4]]);
        let mut hello = vec![0; length.into()];
        server.read_exact(&mut hello).await.unwrap();
        let holds = |bytes: &[u8], part: &str| {
            let mut windows = bytes.windows(part.len());
            windows.any(|window| window == part.as_bytes())
        };
        assert!(holds(&hello, "api.elevenlabs.io"), "the wrong server name");
        server.write_all(b"HTTP/1.1 400 No\r\n\r\n").await.unwrap();
        let finished = session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ConnectFailed));
        assert_eq!(noted(&usage), None);
        let _ = server.read_to_end(&mut hello).await;
        assert!(!holds(&hello, KEY), "the key left");
        assert!(!listener.has_connection(), "the session tried again");
    });
}

#[test]
fn a_provider_that_reads_too_slowly_ends_the_session_in_time() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, _peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
        live.stall(&wire).await;
        let ended = ends(&mut live.session, WRITE_TIMEOUT).await;
        assert_eq!(ended, (Err(LiveFailure::WriteTimeout), WRITE_TIMEOUT));
    });
    // Two pings wait before the final text. Each answer finds room only after `delay`. The last
    // time the drain has only three seconds left when the commit has left.
    let ends_late = LIVE_DRAIN_TIMEOUT - QUIET - Duration::from_secs(3);
    for (delay, cancels, waited) in [
        (1_000, false, Duration::ZERO),
        (1_000, true, Duration::ZERO),
        (1_900, false, ends_late),
    ] {
        run(async {
            let delay = Duration::from_millis(delay);
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, wire) = wired(Protocol::Scribe, key, STALLS_SOON).await;
            let stopped = Instant::now();
            stop(&mut live);
            settle().await;
            tick(QUIET).await;
            peer.expect(Sent::Commit).await;
            assert_eq!(peer.attend(waited).await, []);
            peer.fill_the_wire().await;
            peer.long_ping().await;
            peer.long_ping().await;
            peer.finalized(0, "justo").await;
            settle().await;
            assert!(wire.is_stalled(), "the first answer has left");
            tick(delay).await;
            peer.make_room(LONG_ANSWER).await;
            settle().await;
            assert!(wire.is_stalled(), "the second answer has left");
            if QUIET + waited + 2 * delay > LIVE_DRAIN_TIMEOUT {
                let (finished, _) = ends(&mut live.session, LIVE_DRAIN_TIMEOUT).await;
                assert_eq!(finished, Err(LiveFailure::DrainTimeout));
                assert_eq!(stopped.elapsed(), LIVE_DRAIN_TIMEOUT);
                return;
            }
            tick(delay).await;
            if cancels {
                live.session.cancel();
            }
            peer.make_room(LONG_ANSWER).await;
            let rest = peer.rest().await;
            let finished = live.session.finished().await;
            if cancels {
                assert_eq!(rest, []);
                assert_eq!(finished, Err(LiveFailure::Canceled));
            } else {
                assert_eq!(rest, [Sent::Close]);
                assert_text(finished, "justo");
            }
        });
    }
}
