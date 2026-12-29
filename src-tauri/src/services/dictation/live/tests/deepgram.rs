//! Deepgram Nova-3 against a peer that speaks its documented messages. The order in which they
//! come, what Echo ignores and how much two results may overlap are Echo's own rules wherever a
//! comment says so: the documentation is silent there.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::time::{self, Instant};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::{LiveFailure, LIVE_DRAIN_TIMEOUT};
use super::harness::*;
use super::wire::Wire;
use crate::audio::AudioCapturePolicy;
use crate::providers::deepgram::Nova3Options;
use crate::providers::live::deepgram::Nova3Live;

/// More than any test here leaves unread.
const ROOMY: usize = 1024 * 1024;

/// A session over memory, where what has left has also arrived.
async fn roomy() -> (Dictation, Peer, Wire) {
    wired(Protocol::Deepgram, Arc::new(KEY.into()), ROOMY).await
}

fn stop(live: &mut Dictation) {
    live.session.stop(Instant::now());
    live.ingress.finish();
}

fn closes(code: CloseCode) -> Message {
    let reason = PROVIDER_WORDS.into();
    Message::Close(Some(CloseFrame { code, reason }))
}

/// A result from `start` to `end`, in milliseconds.
fn between(start: u32, end: u32, text: &str, is_final: bool) -> Value {
    let seconds = |milliseconds| f64::from(milliseconds) / 1_000.0;
    deepgram_results(seconds(start), seconds(end - start), text, is_final)
}

/// Stops, answers the stop with the summary and requires `expected` as the whole text.
async fn completes(mut live: Dictation, mut peer: Peer, expected: &str) {
    stop(&mut live);
    peer.expect(Sent::CloseStream).await;
    peer.say(deepgram_summary()).await;
    assert_text(live.session.finished().await, expected);
    assert_eq!(peer.rest().await, [Sent::Close]);
    assert!(!live.listener.has_connection(), "a second connection");
}

#[test]
fn the_provider_receives_the_settings_and_every_sample_as_it_was_captured() {
    // The second recording ends with a whole chunk, so nothing is left for a last message.
    for (key, tail) in [(KEY, 37), ("invented-key-next", 0)] {
        run(async {
            let keys = Keys::new();
            keys.save(key);
            let favorites = ["es", "en"].map(String::from);
            let phrasebook = ["Nébula Uno".to_owned()];
            let options = Nova3Options {
                favorites: &favorites,
                phrasebook: &phrasebook,
                ..MULTILINGUAL
            };
            let mut live = start_deepgram(&options, keys.current(), true);
            let upgrade = live.listener.accept().await;
            let asked_for = [Some(true), Some(true), None];
            assert_eq!(live.asked_for(), ("nova-3-live", asked_for, Some(1)));
            // Nothing but the end of the request is taken off, so an altered value shows.
            let head = upgrade.head.strip_suffix("\r\n\r\n").unwrap();
            let mut lines = head.split("\r\n");
            let expected = "GET /v1/listen?model=nova-3&smart_format=true&language=multi\
             &mip_opt_out=true&language_hint=es&language_hint=en&keyterm=N%C3%A9bula+Uno\
             &encoding=linear16&sample_rate=16000&interim_results=true&endpointing=100 HTTP/1.1";
            assert!(lines.next() == Some(expected), "the request line is wrong");
            let mut names = Vec::new();
            for line in lines {
                let (name, value) = line.split_once(": ").unwrap();
                names.push(name.to_ascii_lowercase());
                if name.eq_ignore_ascii_case("authorization") {
                    let documented = value == format!("Token {key}");
                    assert!(documented, "the header does not hold the current key");
                } else {
                    assert!(!value.contains(key), "another header holds the key");
                }
            }
            names.sort();
            let handshake = [
                "authorization",
                "connection",
                "host",
                "sec-websocket-key",
                "sec-websocket-version",
                "upgrade",
            ];
            assert!(names == handshake, "the upgrade has other headers");

            // Silence is audio like any other. The pieces fit no chunk.
            let mut captured = speech(0, 3 * CHUNK + 250);
            captured.extend(vec![0; 20 * CHUNK]);
            captured.extend(speech(9_000, 5 * CHUNK - 250 + tail));
            for piece in captured.chunks(441) {
                live.ingress.push(piece).unwrap();
            }
            stop(&mut live);
            let mut peer = upgrade.complete(Protocol::Deepgram).await;
            let mut heard = peer.audio(28).await;
            if tail > 0 {
                match peer.next().await {
                    Some(Sent::Audio(last)) => heard.extend(last),
                    other => panic!("expected audio, received {other:?}"),
                }
            }
            assert!(heard == captured, "the audio changed");
            peer.finish(0, "toma nota").await;
            assert_text(live.session.finished().await, "toma nota");
            // The silence counts, and so does a last chunk that is not full.
            let samples = Some(captured.len() as u64);
            let sent = Some(("succeeded", samples, Some(0), Some(1_500)));
            assert_eq!(live.noted(), sent);
        });
    }
}

// The times are those of the documentation: a final to 3.260 s, then results from 3.260 s.
#[test]
fn a_revision_replaces_the_open_words_and_only_is_final_settles_them() {
    run(async {
        let (mut live, mut peer) = connected(Protocol::Deepgram).await;
        peer.say(json!({ "type": "SpeechStarted", "channel": [0, 1], "timestamp": 0.1 }))
            .await;
        // Each of these says `speech_final`.
        for (end, text) in [(1_100, "manda"), (2_200, "mándale the")] {
            peer.say(between(0, end, text, false)).await;
            live.shows("", text).await;
        }
        peer.say(between(0, 3_260, "Mándale the budget.", true))
            .await;
        live.shows("Mándale the budget.", "").await;
        // The speaker pauses, and Deepgram says so.
        peer.say(json!({ "type": "UtteranceEnd", "channel": [0, 1], "last_word_end": 3.1 }))
            .await;
        peer.say(between(3_260, 5_100, "and call", false)).await;
        live.shows("Mándale the budget.", " and call").await;
        peer.say(between(3_260, 8_490, "Y llama a Priya.", true))
            .await;
        live.shows("Mándale the budget. Y llama a Priya.", "").await;
        // Nothing came for eleven seconds of silence.
        peer.say(between(19_500, 20_300, " Thanks ", false)).await;
        live.shows("Mándale the budget. Y llama a Priya.", " Thanks")
            .await;
        stop(&mut live);
        peer.expect(Sent::CloseStream).await;
        peer.say(between(19_500, 20_500, "Thanks.", true)).await;
        peer.say(deepgram_summary()).await;
        let expected = "Mándale the budget. Y llama a Priya. Thanks.";
        assert_text(live.session.finished().await, expected);
    });
}

// That Deepgram sends any of this is not documented. What Echo does about it is its own rule.
#[test]
fn an_old_or_repeated_result_changes_nothing() {
    for stale in [
        between(0, 3_260, "guarda la nota", true),
        between(3_260, 4_000, "y", true),
        between(4_000, 4_900, "cierra", false),
        between(3_200, 3_900, "vieja", false),
        between(0, 9_000, "guarda la nota y cierra", false),
    ] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            peer.say(between(0, 3_260, "guarda la nota", true)).await;
            peer.say(between(3_260, 4_000, "y", true)).await;
            peer.say(between(4_000, 5_000, "cierra todo", false)).await;
            live.shows("guarda la nota y", " cierra todo").await;
            live.note_previews();
            peer.say(stale).await;
            settle().await;
            live.assert_no_new_preview();
            // The open words are still those that this one revises.
            peer.say(between(4_000, 5_000, "cierra todo ya", false))
                .await;
            live.shows("guarda la nota y", " cierra todo ya").await;
            peer.say(between(4_000, 5_100, "cierra todo ya", true))
                .await;
            settle().await;
            completes(live, peer, "guarda la nota y cierra todo ya").await;
        });
    }
}

// Keep: an old revision in place of newer words would lose them without an error. Each of these
// ends where the settled words end, and starts up to and over the 100 ms before that.
#[test]
fn a_revision_of_settled_audio_changes_neither_the_open_words_nor_the_end() {
    for start in [901, 900, 899] {
        for text in ["", "vieja"] {
            for (open, settles, expected) in [
                ("dos", true, Ok("uno dos")),
                ("dos", false, Err(LiveFailure::Unfinished)),
                // With nothing open, only the old revision could leave the dictation unfinished.
                ("", false, Ok("uno")),
            ] {
                run(async {
                    let (mut live, mut peer, _wire) = roomy().await;
                    peer.say(between(0, 1_000, "uno", true)).await;
                    let mut shown = String::new();
                    if !open.is_empty() {
                        peer.say(between(1_000, 2_000, open, false)).await;
                        shown = format!(" {open}");
                    }
                    live.shows("uno", &shown).await;
                    live.note_previews();
                    peer.say(between(start, 1_000, text, false)).await;
                    settle().await;
                    live.assert_no_new_preview();
                    if settles {
                        peer.say(between(1_000, 2_000, open, true)).await;
                    }
                    match expected {
                        Ok(expected) => completes(live, peer, expected).await,
                        Err(failure) => {
                            stop(&mut live);
                            peer.expect(Sent::CloseStream).await;
                            peer.say(deepgram_summary()).await;
                            assert_eq!(live.session.finished().await, Err(failure));
                        }
                    }
                });
            }
        }
    }
}

#[test]
fn a_revision_may_start_a_tenth_of_a_second_early_and_no_more() {
    for (start, replaces) in [(901, true), (900, true), (899, false)] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            peer.say(between(0, 1_000, "uno", true)).await;
            peer.say(between(1_000, 2_000, "dos", false)).await;
            live.shows("uno", " dos").await;
            live.note_previews();
            peer.say(between(start, 2_100, "dos o tres", false)).await;
            if replaces {
                live.shows("uno", " dos o tres").await;
            } else {
                settle().await;
                live.assert_no_new_preview();
            }
            peer.say(between(1_000, 2_200, "dos o tres", true)).await;
            completes(live, peer, "uno dos o tres").await;
        });
    }
}

// Keep: an old revision without words would take newer ones back, and the dictation would then
// complete without them.
#[test]
fn a_revision_that_ends_before_the_open_words_end_is_old() {
    // It starts before the open words, with them and after them.
    for (start, end) in [(900, 1_001), (900, 1_999), (1_000, 1_999), (1_500, 1_999)] {
        for text in ["", "vieja"] {
            for settles in [true, false] {
                run(async {
                    let (mut live, mut peer, _wire) = roomy().await;
                    peer.say(between(0, 1_000, "uno", true)).await;
                    peer.say(between(1_000, 2_000, "dos", false)).await;
                    live.shows("uno", " dos").await;
                    live.note_previews();
                    peer.say(between(start, end, text, false)).await;
                    settle().await;
                    live.assert_no_new_preview();
                    if settles {
                        peer.say(between(1_000, 2_000, "dos", true)).await;
                        completes(live, peer, "uno dos").await;
                        return;
                    }
                    stop(&mut live);
                    peer.expect(Sent::CloseStream).await;
                    peer.say(deepgram_summary()).await;
                    let finished = live.session.finished().await;
                    assert_eq!(finished, Err(LiveFailure::Unfinished));
                });
            }
        }
    }
}

#[test]
fn a_revision_that_ends_before_the_open_words_start_is_old() {
    for settled in ["uno", ""] {
        let space = if settled.is_empty() { "" } else { " " };
        for (end, text, is_old) in [
            (2_000, "", true),
            (2_000, "vieja", true),
            (2_001, "vieja", true),
            (3_000, "nueva", false),
        ] {
            run(async {
                let (mut live, mut peer, _wire) = roomy().await;
                peer.say(between(0, 1_000, settled, true)).await;
                peer.say(between(2_000, 3_000, "dos", false)).await;
                live.shows(settled, &format!("{space}dos")).await;
                live.note_previews();
                peer.say(between(1_200, end, text, false)).await;
                if is_old {
                    settle().await;
                    live.assert_no_new_preview();
                } else {
                    live.shows(settled, &format!("{space}{text}")).await;
                }
                peer.say(between(2_000, 3_000, "dos", true)).await;
                completes(live, peer, &format!("{settled}{space}dos")).await;
            });
        }
    }
    // Once a revision has taken the words back, there are none that another could be older than.
    // To ignore its words would lose them without an error.
    for (start, end) in [(2_000, 2_900), (1_200, 2_000)] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            peer.say(between(0, 1_000, "uno", true)).await;
            peer.say(between(2_000, 3_000, "", false)).await;
            peer.say(between(start, end, "dos", false)).await;
            live.shows("uno", " dos").await;
            stop(&mut live);
            peer.expect(Sent::CloseStream).await;
            peer.say(deepgram_summary()).await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::Unfinished));
        });
    }
}

/// The result of a dictation of these finals, each a start, a duration and a text.
async fn dictates(finals: &[(f64, f64, &str)]) -> Finished {
    let (mut live, mut peer, _wire) = roomy().await;
    for (start, duration, text) in finals {
        let result = deepgram_results(*start, *duration, text, true);
        peer.feed(Message::text(result.to_string())).await;
        settle().await;
    }
    stop(&mut live);
    settle().await;
    peer.feed(Message::text(deepgram_summary().to_string()))
        .await;
    live.session.finished().await
}

// Keep: a final that covers words already settled would lose them or say them twice. The 100 ms
// are Echo's figure. Deepgram documents only that the next result starts where a final ended.
#[test]
fn a_final_may_start_a_tenth_of_a_second_early_and_no_more() {
    let (first, later) = ((0.0, 3.26, "uno"), 1.84);
    for (case, finals, joined) in [
        ("no overlap", [first, (3.26, later, "dos")], true),
        ("99 ms", [first, (3.161, later, "dos")], true),
        ("100 ms", [first, (3.16, later, "dos")], true),
        ("101 ms", [first, (3.159, later, "dos")], false),
        ("rounded to 100 ms", [first, (3.1596, later, "dos")], true),
        ("rounded to 101 ms", [first, (3.1594, later, "dos")], false),
        ("a gap", [first, (60.0, later, "dos")], true),
        // In floating point the first one ends more than 0.1 after the second one starts.
        ("0.3 + 0.1", [(0.3, 0.1, "uno"), (0.3, 0.5, "dos")], true),
        ("0.1 + 0.2", [(0.1, 0.2, "uno"), (0.2, 0.5, "dos")], true),
        // The order of arrival counts, not that of the starts.
        (
            "an earlier start",
            [(0.05, 0.05, "uno"), (0.0, 0.6, "dos")],
            true,
        ),
        ("both covered", [first, (0.0, 5.1, "uno dos")], false),
    ] {
        run(async {
            let finished = dictates(&finals).await;
            if joined {
                assert_text(finished, "uno dos");
            } else {
                assert_eq!(finished, Err(LiveFailure::Overlap), "{case}");
            }
        });
    }
}

// Keep: such a final would say settled words twice, and the next one would be held to its end.
#[test]
fn a_final_inside_settled_audio_ends_the_dictation_without_text() {
    for start in [901, 900, 899] {
        for end in [950, 1_000] {
            run(async {
                let (mut live, mut peer, _wire) = roomy().await;
                peer.say(between(0, 1_000, "uno", true)).await;
                peer.say(between(1_000, 2_000, "dos", false)).await;
                live.shows("uno", " dos").await;
                stop(&mut live);
                peer.expect(Sent::CloseStream).await;
                // Early for the settled end, not for an end that has moved back.
                let next = (end < 1_000).then(|| between(850, 1_200, "no dos", true));
                // Nobody hears what follows once the first one has ended the dictation.
                let mut rest = vec![between(start, end, "no", true)];
                rest.extend(next);
                rest.push(deepgram_summary());
                for message in rest {
                    peer.feed(Message::text(message.to_string())).await;
                }
                let finished = live.session.finished().await;
                assert_eq!(finished, Err(LiveFailure::Overlap), "{start} to {end}");
            });
        }
    }
}

#[test]
fn the_same_time_range_is_a_repeat_or_a_changed_final() {
    // 0.30000000000000004 and 0.3 are the same moment.
    let repeats = [
        (0.0, 0.1, "uno"),
        (0.1, 0.2, "dos"),
        (0.1, 0.19999999999999998, "dos"),
    ];
    run(async { assert_text(dictates(&repeats).await, "uno dos") });
    for changed in [(0.1, 0.2, "tres"), (0.0, 0.1, "una")] {
        run(async {
            let finals = [(0.0, 0.1, "uno"), (0.1, 0.2, "dos"), changed];
            assert_eq!(dictates(&finals).await, Err(LiveFailure::SpanOrder));
        });
    }
}

// Whether Deepgram sends an empty final is not documented, so this is Echo's rule.
#[test]
fn an_empty_final_takes_the_open_words_back_and_settles_no_time() {
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        peer.say(between(0, 1_000, " ", true)).await;
        peer.say(between(1_000, 2_000, "uno", true)).await;
        peer.say(between(2_000, 2_500, "eh", false)).await;
        live.shows("uno", " eh").await;
        peer.say(between(2_000, 5_000, "", true)).await;
        live.shows("uno", "").await;
        // Both start inside the empty stretch.
        peer.say(between(2_500, 3_000, "do", false)).await;
        live.shows("uno", " do").await;
        peer.say(between(2_500, 4_000, "dos", true)).await;
        live.shows("uno dos", "").await;
        // Any number of them is accepted, wherever they lie.
        for start in [0, 4_000, 4_000] {
            peer.say(between(start, start + 1_000, "", true)).await;
        }
        settle().await;
        completes(live, peer, "uno dos").await;
    });
}

#[test]
fn only_scripts_without_spaces_join_without_one() {
    let forced = |language| Nova3Options {
        language: Some(language),
        ..MULTILINGUAL
    };
    // The text decides, whatever language was asked for.
    for options in [MULTILINGUAL, forced("ja"), forced("en")] {
        for (first, second, space) in [
            ("会議は三時です。", "資料を送って", false),
            ("資料を", "「カメラ」も", false),
            ("今天开会，", "请准备", false),
            ("วันนี้", "ประชุม", false),
            ("ＡＢＣ", "漢字", false),
            // Katakana and Hiragana outside the first plane.
            ("\u{1B000}", "\u{1B001}", false),
            ("오늘", "회의", true),
            ("資料を", "budget", true),
            ("budget", "を送って", true),
            ("ﾊﾝ", "ﾡ", true),
            ("mándale", "the budget", true),
        ] {
            run(async {
                let mut live = start_deepgram(&options, Arc::new(KEY.into()), true);
                let upgrade = live.listener.accept().await;
                let mut peer = upgrade.open(Protocol::Deepgram).await;
                let space = if space { " " } else { "" };
                peer.say(between(0, 1_000, first, true)).await;
                // An empty final has no last character.
                peer.say(between(1_000, 1_500, "", true)).await;
                peer.say(between(1_500, 1_900, second, false)).await;
                live.shows(first, &format!("{space}{second}")).await;
                let joined = format!("{first}{space}{second}");
                for (start, end, text) in [
                    (1_500, 2_000, second),
                    // A repeat must match the separator it had.
                    (0, 1_000, first),
                    (1_500, 2_000, second),
                ] {
                    peer.say(between(start, end, text, true)).await;
                    live.shows(&joined, "").await;
                }
                completes(live, peer, &joined).await;
            });
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum End {
    Summary,
    Close1000,
    CloseWithoutStatus,
}

impl End {
    fn message(self) -> Message {
        match self {
            Self::Summary => Message::text(deepgram_summary().to_string()),
            Self::Close1000 => closes(CloseCode::Normal),
            Self::CloseWithoutStatus => Message::Close(None),
        }
    }
}

const ENDS: [End; 3] = [End::Summary, End::Close1000, End::CloseWithoutStatus];

// Keep: text that ends early must be an error. The code of the close after `CloseStream` is not
// documented, so that a normal one completes the dictation is Echo's rule.
#[test]
fn the_summary_or_a_normal_close_completes_a_dictation_without_open_words() {
    for end in ENDS {
        for (settled, open, expected) in [
            ("todo listo", "", Ok("todo listo")),
            ("todo", "listo", Err(LiveFailure::Unfinished)),
            ("", "listo", Err(LiveFailure::Unfinished)),
            ("", "", Err(LiveFailure::Silence)),
        ] {
            run(async {
                let (mut live, mut peer, _wire) = roomy().await;
                stop(&mut live);
                peer.expect(Sent::CloseStream).await;
                // What Deepgram still had arrives after the request.
                peer.say(between(0, 1_000, settled, true)).await;
                peer.say(between(1_000, 2_000, open, false)).await;
                peer.send(end.message()).await;
                // The clock stands still, so no deadline can have ended it.
                let finished = live.session.finished().await;
                match expected {
                    Ok(text) => assert_text(finished, text),
                    Err(failure) => assert_eq!(finished, Err(failure), "{end:?}"),
                }
                // The end is an answer, unless it leaves words open. Only the summary says how
                // much audio that was, whatever became of the words.
                let outcome = match expected {
                    Err(LiveFailure::Unfinished) => "failed",
                    _ => "succeeded",
                };
                let reported = matches!(end, End::Summary).then_some(1_500);
                let sent = Some((outcome, Some(0), Some(0), reported));
                assert_eq!(live.noted(), sent, "{end:?}");
                let asked_for = [Some(true), Some(true), None];
                assert_eq!(live.asked_for(), ("nova-3-live", asked_for, Some(0)));
                tick(Duration::from_secs(1)).await;
                assert!(!live.listener.has_connection(), "{end:?} was retried");
            });
        }
    }
}

#[test]
fn nothing_ends_a_dictation_before_its_request_has_left() {
    let mut early = deepgram_summary();
    early["duration"] = json!(9);
    // Metadata that comes earlier changes nothing, and its duration is not the one of the end.
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        peer.say(early.clone()).await;
        peer.say(between(0, 1_000, "uno", true)).await;
        live.shows("uno", "").await;
        peer.say(early.clone()).await;
        live.session.stop(Instant::now());
        peer.say(early.clone()).await;
        settle().await;
        // The last audio comes after the stop.
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        live.ingress.finish();
        peer.audio(1).await;
        peer.finish(1, "dos").await;
        assert_text(live.session.finished().await, "uno dos");
        let samples = Some(CHUNK as u64);
        let sent = Some(("succeeded", samples, Some(0), Some(1_500)));
        assert_eq!(live.noted(), sent);
    });
    // The request has started, but it has not left.
    for closes in [false, true] {
        run(async {
            let key = Arc::new(KEY.into());
            let (mut live, mut peer, wire) = wired(Protocol::Deepgram, key, STALLS_SOON).await;
            peer.fill_the_wire().await;
            stop(&mut live);
            settle().await;
            assert!(wire.is_stalled(), "the request has left");
            peer.say(early.clone()).await;
            peer.say(between(0, 1_000, "uno", true)).await;
            live.shows("uno", "").await;
            if closes {
                peer.send(End::Close1000.message()).await;
                let finished = live.session.finished().await;
                assert_eq!(finished, Err(LiveFailure::ClosedByProvider));
                assert_eq!(live.noted(), left("failed", 0, Some(Duration::ZERO)));
                return;
            }
            peer.make_room(STALLS_SOON).await;
            peer.finish(1, "dos").await;
            assert_text(live.session.finished().await, "uno dos");
        });
    }
    // A normal close is no answer either, while the user speaks and after the stop.
    for (end, stopped) in [
        (End::Close1000, false),
        (End::CloseWithoutStatus, false),
        (End::Close1000, true),
    ] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            peer.say(between(0, 1_000, "uno", true)).await;
            live.shows("uno", "").await;
            if stopped {
                live.session.stop(Instant::now());
                settle().await;
            }
            peer.send(end.message()).await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::ClosedByProvider), "{end:?}");
        });
    }
}

// Keep: a number that Deepgram lacks or gets wrong must cost the user nothing.
#[test]
fn a_summary_without_a_usable_duration_ends_the_dictation_all_the_same() {
    for (duration, reported) in [
        (json!(0), Some(0)),
        (json!(12.25), Some(12_250)),
        (json!(-1), None),
        (json!("1.5"), None),
        (json!(null), None),
    ] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            stop(&mut live);
            peer.expect(Sent::CloseStream).await;
            peer.say(between(0, 1_000, "todo listo", true)).await;
            let mut summary = deepgram_summary();
            summary["duration"] = duration;
            peer.say(summary).await;
            assert_text(live.session.finished().await, "todo listo");
            let sent = Some(("succeeded", Some(0), Some(0), reported));
            assert_eq!(live.noted(), sent);
        });
    }
}

// Keep: a normal close must not pass for the answer that the other protocols wait for.
#[test]
fn a_normal_close_completes_no_other_protocol() {
    for protocol in [Protocol::Json, Protocol::Binary, Protocol::Scribe] {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            peer.interim(0, "a medias").await;
            live.shows("", "a medias").await;
            stop(&mut live);
            settle().await;
            tick(Duration::from_millis(500)).await;
            peer.expect(peer.last_request()).await;
            settle().await;
            peer.send(End::Close1000.message()).await;
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::ClosedByProvider), "{protocol:?}");
        });
    }
}

#[test]
fn an_upgrade_that_is_refused_is_final_and_only_a_refused_key_becomes_invalid() {
    for status in [400, 401, 402, 403, 429, 500, 503] {
        run(async {
            let keys = Keys::new();
            let key = keys.current();
            let mut live = start_with(Protocol::Deepgram, Arc::clone(&key));
            let mut upgrade = live.listener.accept().await;
            upgrade
                .answer(&format!(
                    "HTTP/1.1 {status} No\r\ndg-error: {PROVIDER_WORDS}\r\n\
                     dg-request-id: {PROVIDER_WORDS}\r\nContent-Length: 0\r\n\r\n"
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
            let refusals = live.refusals.lock().unwrap().len();
            assert_eq!(refusals, usize::from(refused), "{status}");
            tick(Duration::from_secs(1)).await;
            assert!(!live.listener.has_connection(), "{status} was retried");
        });
    }
}

// Keep: a part of a dictation that looks like all of it is the worst result.
#[test]
fn whatever_else_ends_the_connection_gives_one_error_and_no_text() {
    use LiveFailure::*;
    for (case, message, expected) in [
        ("1008", Some(closes(CloseCode::Policy)), ClosedByProvider),
        ("1011", Some(closes(CloseCode::Error)), ClosedByProvider),
        ("1001", Some(closes(CloseCode::Away)), ClosedByProvider),
        ("dropped", None, Disconnected),
        ("binary", Some(Message::binary(vec![1, 2])), Malformed),
        (
            "no text",
            Some(Message::text(r#"{"type":"Results"}"#)),
            Malformed,
        ),
    ] {
        for stopped in [false, true] {
            run(async {
                let keys = Keys::new();
                let key = keys.current();
                let mut live = start_with(Protocol::Deepgram, Arc::clone(&key));
                let upgrade = live.listener.accept().await;
                let mut peer = upgrade.open(Protocol::Deepgram).await;
                peer.committed(0, "incompleto").await;
                live.shows("incompleto", "").await;
                if stopped {
                    stop(&mut live);
                    peer.expect(Sent::CloseStream).await;
                    settle().await;
                }
                let peer = match message.clone() {
                    Some(message) => {
                        peer.send(message).await;
                        Some(peer)
                    }
                    None => {
                        drop(peer);
                        None
                    }
                };
                let finished = live.session.finished().await;
                assert_eq!(finished, Err(expected), "{case}");
                assert!(key.is_current(), "{case} says nothing about the key");
                tick(Duration::from_secs(1)).await;
                assert!(!live.listener.has_connection(), "{case} was retried");
                drop(peer);
            });
        }
    }
    // Deepgram never answers the request.
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        peer.committed(0, "incompleto").await;
        live.shows("incompleto", "").await;
        stop(&mut live);
        peer.expect(Sent::CloseStream).await;
        let ended = ends_attended(&mut live.session, &mut peer, LIVE_DRAIN_TIMEOUT).await;
        assert_eq!(ended, (Err(DrainTimeout), LIVE_DRAIN_TIMEOUT));
        assert_eq!(peer.rest().await, []);
    });
}

// Keep: a derived struct also takes its fields from an array, and what is no result would be text.
#[test]
fn an_array_in_place_of_an_object_gives_one_error_and_no_text() {
    let heard = json!({ "transcript": "dos" });
    for (case, channel) in [
        ("the channel", json!([[heard]])),
        ("the alternative", json!({ "alternatives": [["dos"]] })),
        ("another one", json!({ "alternatives": [heard, ["dos"]] })),
    ] {
        run(async {
            let (mut live, mut peer, _wire) = roomy().await;
            peer.say(between(0, 1_000, "uno", true)).await;
            live.shows("uno", "").await;
            stop(&mut live);
            peer.expect(Sent::CloseStream).await;
            let mut message = between(1_000, 2_000, "dos", true);
            message["channel"] = channel;
            for last in [message, deepgram_summary()] {
                peer.feed(Message::text(last.to_string())).await;
            }
            let finished = live.session.finished().await;
            assert_eq!(finished, Err(LiveFailure::Malformed), "{case}");
        });
    }
}

#[test]
fn errors_that_leave_the_stream_open_change_nothing() {
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        peer.say(between(0, 1_000, "sigue", false)).await;
        peer.failure("SchemaError").await;
        for message in ["ConfigureSuccess", "ConfigureFailure", "invented_type"] {
            peer.say(json!({ "type": message, "description": PROVIDER_WORDS }))
                .await;
        }
        live.shows("", "sigue").await;
        stop(&mut live);
        peer.finish(0, "sigue aquí").await;
        assert_text(live.session.finished().await, "sigue aquí");
    });
}

/// What Deepgram allows while the user speaks: 100 ms of audio every 80 ms, 1.25 times its speed.
const GAP: Duration = Duration::from_millis(80);
const MOMENT: Duration = Duration::from_millis(1);

/// The samples of the audio that has arrived by now, one entry for each message.
fn audio_so_far(peer: &mut Peer) -> Vec<Vec<i16>> {
    let messages = peer.arrived().into_iter();
    messages
        .map(|sent| match sent {
            Sent::Audio(samples) => samples,
            other => panic!("expected audio, received {other:?}"),
        })
        .collect()
}

/// The audio messages of a whole recording. Only the last one may be short.
fn messages(spoken: &[i16]) -> Vec<Sent> {
    let chunks = spoken.chunks(CHUNK);
    chunks.map(|chunk| Sent::Audio(chunk.to_vec())).collect()
}

/// Requires that one whole chunk leaves now, and adds it to `heard`.
async fn one_leaves(peer: &mut Peer, heard: &mut Vec<i16>) {
    settle().await;
    let chunks = audio_so_far(peer);
    let sizes: Vec<_> = chunks.iter().map(Vec::len).collect();
    assert_eq!(sizes, [CHUNK]);
    heard.extend(chunks.concat());
}

/// Requires that the next chunk leaves `GAP` from now and not a moment before.
async fn one_leaves_after_the_gap(peer: &mut Peer, heard: &mut Vec<i16>) {
    peer.expect_nothing_for(GAP - MOMENT).await;
    time::advance(MOMENT).await;
    one_leaves(peer, heard).await;
}

// Keep: Deepgram's streaming guide allows audio at up to 1.25 times the speed of speech. How the
// hosted service treats a faster burst is unknown, so audio that waited for the connection must
// not leave in one.
#[test]
fn audio_that_waited_leaves_no_faster_than_deepgram_allows_while_the_user_speaks() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, upgrade, _wire) = wired_upgrade(Protocol::Deepgram, key, ROOMY).await;
        let spoken = speech(0, 12 * CHUNK);
        let mut heard = Vec::new();
        live.ingress.push(&spoken[..8 * CHUNK]).unwrap();
        tick(Duration::from_millis(1_500)).await;
        let mut peer = upgrade.open(Protocol::Deepgram).await;
        one_leaves(&mut peer, &mut heard).await;
        for _ in 0..3 {
            one_leaves_after_the_gap(&mut peer, &mut heard).await;
        }
        // The session wakes late. That time is lost, and the next gap is a whole one.
        time::advance(GAP + Duration::from_millis(200)).await;
        one_leaves(&mut peer, &mut heard).await;
        for _ in 0..3 {
            one_leaves_after_the_gap(&mut peer, &mut heard).await;
        }
        // Speech that has caught up waits for nothing but the gap after the chunk before it.
        for chunk in spoken[8 * CHUNK..11 * CHUNK].chunks(CHUNK) {
            tick(Duration::from_millis(100)).await;
            live.ingress.push(chunk).unwrap();
            one_leaves(&mut peer, &mut heard).await;
        }
        tick(GAP / 2).await;
        live.ingress.push(&spoken[11 * CHUNK..]).unwrap();
        peer.expect_nothing_for(GAP / 2 - MOMENT).await;
        time::advance(MOMENT).await;
        one_leaves(&mut peer, &mut heard).await;
        assert!(heard == spoken, "the audio changed");
        // A gap that is over wakes nobody. What is left are the ten looks at the key in a second.
        tick(GAP).await;
        let looked = || live.session.control.signals().key_checks.get();
        let before = looked();
        for _ in 0..40 {
            tick(Duration::from_millis(25)).await;
        }
        assert_eq!(looked() - before, 10);
        peer.committed(0, "listo").await;
        live.shows("listo", "").await;
        completes(live, peer, "listo").await;
    });
}

// Keep: a flush can take longer than the gap within one poll, when the system lets other threads
// run first. A gap counted from before it would be over already, and the next chunk would follow
// at once. Only audio that has left begins a gap.
#[test]
fn the_gap_begins_when_the_audio_has_left() {
    run(async {
        let (mut live, mut peer, wire, slow) =
            slowly_flushed(Protocol::Deepgram, STALLS_SOON).await;
        let spoken = speech(0, 6 * CHUNK);
        let mut heard = Vec::new();
        let began = Instant::now();
        slow.takes(GAP + Duration::from_millis(10));
        live.ingress.push(&spoken).unwrap();
        one_leaves(&mut peer, &mut heard).await;
        assert_eq!(began.elapsed(), Duration::from_millis(90));
        assert!(!wire.is_stalled(), "the next chunk left without a gap");
        one_leaves_after_the_gap(&mut peer, &mut heard).await;
        // The answer to a ping is no audio.
        tick(GAP / 2).await;
        peer.send(Message::Ping("half".into())).await;
        peer.expect_nothing_for(GAP / 2 - MOMENT).await;
        time::advance(MOMENT).await;
        settle().await;
        // That chunk stays unread, so the one after it finds too little room and waits for it.
        tick(GAP).await;
        assert!(wire.is_stalled(), "the audio still leaves");
        tick(GAP / 2).await;
        one_leaves(&mut peer, &mut heard).await;
        one_leaves(&mut peer, &mut heard).await;
        assert!(!wire.is_stalled(), "the audio still waits");
        one_leaves_after_the_gap(&mut peer, &mut heard).await;
        one_leaves_after_the_gap(&mut peer, &mut heard).await;
        assert!(heard == spoken, "the audio changed");
        peer.committed(0, "listo").await;
        live.shows("listo", "").await;
        completes(live, peer, "listo").await;
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    /// The user stops, and the end of the recording follows.
    Signal,
    /// The recording ends, and nobody has stopped it.
    Finish,
    /// The recording is as long as one can be.
    Limit,
}

// Keep: the pace is for the time while the user speaks. After the stop it would only delay the
// text. The clock stands still from the stop to the result, so a chunk that still waited for a gap
// would never arrive. The first two stops come over a real connection.
#[test]
fn a_stop_ends_the_gap_and_the_rest_leaves_at_once() {
    for stop in [Stop::Signal, Stop::Finish, Stop::Limit] {
        run(async {
            let into_the_gap = GAP / 2;
            let limit = Instant::now() + AudioCapturePolicy::default().maximum_capture_duration;
            let (mut live, mut peer) = if stop == Stop::Limit {
                let key = Arc::new(KEY.into());
                let (live, upgrade, _) = wired_upgrade(Protocol::Deepgram, key, ROOMY).await;
                // So that no ping is due at the limit itself.
                tick(Duration::from_secs(1)).await;
                let mut peer = upgrade.open(Protocol::Deepgram).await;
                while Instant::now() < limit - into_the_gap {
                    let left = limit - into_the_gap - Instant::now();
                    tick(left.min(Duration::from_secs(2))).await;
                    let idle = |sent: &Sent| matches!(sent, Sent::Ping | Sent::KeepAlive);
                    assert!(peer.arrived().iter().all(idle), "more than an idle session");
                    peer.flush().await;
                }
                (live, peer)
            } else {
                connected(Protocol::Deepgram).await
            };
            let spoken = speech(0, 7 * CHUNK + 37);
            let (before, after) = spoken.split_at(5 * CHUNK + 700);
            live.ingress.push(before).unwrap();
            let mut heard = peer.audio(1).await;
            peer.expect_nothing_for(into_the_gap - MOMENT).await;
            time::advance(MOMENT).await;
            let stopped = Instant::now();
            match stop {
                Stop::Signal => live.session.stop(stopped),
                Stop::Limit => assert_eq!(stopped, limit),
                Stop::Finish => {
                    live.ingress.push(after).unwrap();
                    live.ingress.finish();
                }
            }
            if stop != Stop::Finish {
                heard.extend(peer.audio(4).await);
                // The microphone has not ended yet, so neither does the stream.
                settle().await;
                assert_eq!(peer.arrived(), [], "{stop:?}");
                live.ingress.push(after).unwrap();
                live.ingress.finish();
            }
            heard.extend(peer.audio(7 - heard.len() / CHUNK).await);
            let Some(Sent::Audio(tail)) = peer.next().await else {
                panic!("{stop:?}: the last samples are missing");
            };
            heard.extend(tail);
            assert!(heard == spoken, "{stop:?}: the audio changed");
            peer.finish(0, "toma nota").await;
            assert_text(live.session.finished().await, "toma nota");
            assert_eq!(Instant::now(), stopped, "{stop:?} took time");
        });
    }
}

// Keep: the time of the drain runs from the stop, whatever is still open then. Here that is the
// connection, all of the audio and the answer.
#[test]
fn a_stop_before_the_connection_leaves_no_gap_and_no_more_time() {
    run(async {
        let key = Arc::new(KEY.into());
        let (mut live, upgrade, _wire) = wired_upgrade(Protocol::Deepgram, key, ROOMY).await;
        let spoken = speech(0, 9 * CHUNK + 37);
        live.ingress.push(&spoken).unwrap();
        let stopped = Instant::now();
        stop(&mut live);
        tick(Duration::from_millis(1_500)).await;
        let mut peer = upgrade.open(Protocol::Deepgram).await;
        settle().await;
        let mut sent = peer.arrived();
        assert_eq!(sent.pop(), Some(Sent::CloseStream));
        assert!(sent == messages(&spoken), "the audio changed");
        // Some of the text is final, but the last of it never comes.
        peer.committed(0, "incompleto").await;
        live.shows("incompleto", "").await;
        let (finished, _) = ends_attended(&mut live.session, &mut peer, LIVE_DRAIN_TIMEOUT).await;
        assert_eq!(finished, Err(LiveFailure::DrainTimeout));
        assert_eq!(stopped.elapsed(), LIVE_DRAIN_TIMEOUT);
        assert_eq!(peer.rest().await, []);
    });
}

// Keep: Deepgram holds a number or a date back until it knows how to write it, and may say it only
// after `CloseStream`. To leave before that would lose the last words.
#[test]
fn the_last_words_may_come_only_after_the_request() {
    let displaced = [
        between(1_000, 3_000, "nos vemos el tres", false),
        // It settles only the first half of what is open and takes the rest back.
        between(1_000, 2_000, "nos vemos", true),
    ];
    let held = [
        between(1_000, 2_000, "nos vemos", true),
        between(2_000, 3_000, "el tres", false),
    ];
    let last = between(2_000, 3_200, "el 3 de mayo.", true);
    let whole = "La cita: nos vemos el 3 de mayo.";
    for end in ENDS {
        for (case, before, last, expected) in [
            ("held", &held, Some(&last), Ok(whole)),
            ("displaced", &displaced, Some(&last), Ok(whole)),
            ("held for ever", &held, None, Err(LiveFailure::Unfinished)),
            // A known limit: nothing says that the words taken back are still owed.
            ("never again", &displaced, None, Ok("La cita: nos vemos")),
        ] {
            run(async {
                let (mut live, mut peer, _wire) = roomy().await;
                let spoken = speech(0, 2 * CHUNK + 37);
                live.ingress.push(&spoken).unwrap();
                peer.say(between(0, 1_000, "La cita:", true)).await;
                for message in before {
                    peer.say(message.clone()).await;
                }
                stop(&mut live);
                settle().await;
                let mut sent = peer.arrived();
                assert_eq!(sent.pop(), Some(Sent::CloseStream), "{case}");
                assert!(sent == messages(&spoken), "{case}: the audio changed");
                // Echo neither leaves nor asks again while Deepgram thinks.
                let nearly = LIVE_DRAIN_TIMEOUT - Duration::from_millis(100);
                assert_eq!(peer.attend(nearly).await, [], "{case}");
                if let Some(last) = last {
                    peer.say(last.clone()).await;
                    settle().await;
                    assert_eq!(peer.arrived(), [], "{case}: gone before the end");
                }
                peer.send(end.message()).await;
                let finished = live.session.finished().await;
                match expected {
                    Ok(text) => assert_text(finished, text),
                    Err(failure) => assert_eq!(finished, Err(failure), "{case}"),
                }
            });
        }
    }
}

// Keep: Deepgram closes a connection that hears nothing for about 12 s.
#[test]
fn a_microphone_that_stalls_keeps_the_connection_open() {
    run(async {
        let (mut live, mut peer, _wire) = roomy().await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        peer.audio(1).await;
        let (mut kept_alive, mut pings) = (Vec::new(), 0);
        for second in 1..=35 {
            tick(Duration::from_secs(1)).await;
            for sent in peer.arrived() {
                match sent {
                    Sent::KeepAlive => kept_alive.push(second),
                    Sent::Ping => pings += 1,
                    other => panic!("received {other:?}"),
                }
            }
            peer.flush().await;
        }
        assert_eq!(kept_alive, [4, 8, 12, 16, 20, 24, 28, 32]);
        assert_eq!(pings, 3);
        // While audio leaves, nothing else has to.
        for chunk in 0..60 {
            live.ingress.push(&speech(chunk * CHUNK, CHUNK)).unwrap();
            tick(Duration::from_millis(100)).await;
        }
        let rest = peer.arrived();
        assert!(!rest.contains(&Sent::KeepAlive), "audio is a message too");
        peer.flush().await;
        peer.committed(0, "sigo aquí").await;
        live.shows("sigo aquí", "").await;
        completes(live, peer, "sigo aquí").await;
    });
}

#[test]
fn a_connection_that_is_not_the_providers_never_receives_the_key() {
    run(async {
        // The compiled origin over a connection to this test. Nothing resolves its name.
        let listener = Listener::bind();
        let (client, mut server) = listener.opened().await;
        let mut adapter = Nova3Live::new(&MULTILINGUAL);
        adapter.opened = Some(Box::new(client));
        let (mut session, _ingress, _, usage) = begin(adapter, Arc::new(KEY.into()), true);
        let mut heard = vec![0; 5];
        server.read_exact(&mut heard).await.unwrap();
        assert_eq!(heard[0], 22, "this is not a TLS handshake");
        drop(server);
        let finished = session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ConnectFailed));
        assert_eq!(noted(&usage), None);
        assert!(!listener.has_connection(), "the session tried again");
    });
}
