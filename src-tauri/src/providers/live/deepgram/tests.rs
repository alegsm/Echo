use serde_json::{json, Value};

use super::*;
use crate::providers::deepgram::MULTILINGUAL_CODES;
use crate::providers::live::transport::Endpoint;
use crate::providers::ProviderId;

const MULTILINGUAL: Nova3Options<'static> = Nova3Options {
    language: None,
    favorites: &[],
    phrasebook: &[],
    training_opt_out: true,
};
/// What follows the parameters that Regular sends too.
const LIVE_PART: &str = "&encoding=linear16&sample_rate=16000&interim_results=true&endpointing=100";

fn terms<const N: usize>(terms: [&str; N]) -> [String; N] {
    terms.map(String::from)
}

fn text(frame: Frame) -> String {
    match frame {
        Frame::Text(text) => text,
        Frame::Binary(_) => panic!("a control message is text"),
    }
}

// Keep: this host receives the key and the microphone audio.
#[test]
fn the_compiled_origin_is_the_providers_and_the_key_is_a_sensitive_header() {
    let adapter = Nova3Live::new(&MULTILINGUAL);
    let is_origin = adapter.origin() == "wss://api.deepgram.com";
    assert!(is_origin, "another origin is compiled in");
    let endpoint = Endpoint::new(adapter.origin(), &adapter.path_and_query()).unwrap();
    let is_destination = endpoint.destination() == ("api.deepgram.com", 443);
    assert!(is_destination, "the session connects elsewhere");
    for key in ["invented-key-41c7", "invented-key-next"] {
        let (name, value) = adapter.credential(key).unwrap();
        assert!(name == "authorization", "the key is in another header");
        let documented = value == format!("Token {key}");
        assert!(documented, "the header holds something else");
        assert!(value.is_sensitive(), "the header may be printed");
    }
}

#[test]
fn the_address_holds_the_settings_in_use_and_nothing_else() {
    let several = terms(["es-MX", "EN", "yue", "zh-HK"]);
    let one = terms(["pt-BR"]);
    let unlisted = terms(["yue"]);
    let phrasebook = terms(["Nébula Uno", "Priya & Co"]);
    let base = "/v1/listen?model=nova-3&smart_format=true&language=";
    for (case, language, favorites, phrasebook, training_opt_out, expected) in [
        (
            "automatic",
            None,
            &[][..],
            &[][..],
            true,
            "multi&mip_opt_out=true",
        ),
        ("audio shared", None, &[], &[], false, "multi"),
        (
            "forced",
            Some("de-AT"),
            &[],
            &[],
            true,
            "de-AT&mip_opt_out=true",
        ),
        ("forced, shorter code", Some("es-MX"), &[], &[], false, "es"),
        // Deepgram refuses a code it does not list.
        ("forced, unlisted", Some("yue"), &[], &[], false, "multi"),
        // The favorites of an inactive mode stay on this computer.
        (
            "forced with favorites",
            Some("en"),
            &several,
            &[],
            false,
            "en",
        ),
        (
            "forced, unlisted, with favorites",
            Some("yue"),
            &several,
            &[],
            false,
            "multi",
        ),
        (
            "one favorite",
            None,
            &one,
            &[],
            false,
            "multi&language_hint=pt",
        ),
        ("an unlisted favorite", None, &unlisted, &[], false, "multi"),
        (
            "everything",
            None,
            &several,
            &phrasebook,
            true,
            "multi&mip_opt_out=true&language_hint=es&language_hint=en&language_hint=zh-HK\
             &keyterm=N%C3%A9bula+Uno&keyterm=Priya+%26+Co",
        ),
    ] {
        let options = Nova3Options {
            language,
            favorites,
            phrasebook,
            training_opt_out,
        };
        let adapter = Nova3Live::new(&options);
        let sent = adapter.path_and_query();
        assert!(sent == format!("{base}{expected}{LIVE_PART}"), "{case}");
        let (model, usage) = adapter.usage();
        assert_eq!(model, MODEL);
        assert_eq!(usage.provider, ProviderId::DeepgramNova3);
        let multilingual = expected.starts_with("multi");
        assert_eq!(usage.multilingual, Some(multilingual), "{case}");
        assert_eq!(usage.training_opt_out, Some(training_opt_out), "{case}");
        assert_eq!(usage.remove_fillers, None);
        assert_eq!(usage.terms, Some(phrasebook.len()), "{case}");
    }
}

#[test]
fn the_longest_address_is_known_and_the_terms_keep_both_limits() {
    let favorites: Vec<_> = MULTILINGUAL_CODES
        .iter()
        .map(|code| code.to_string())
        .collect();
    // The length of the address and how many terms it holds.
    let sent = |phrasebook: &[String]| {
        let adapter = Nova3Live::new(&Nova3Options {
            favorites: &favorites,
            phrasebook,
            ..MULTILINGUAL
        });
        let sent = adapter.path_and_query();
        assert!(Endpoint::new(adapter.origin(), &sent).is_ok(), "no address");
        assert_eq!(sent.matches("&language_hint=").count(), 63);
        let length = adapter.origin().len() + sent.len();
        let terms = sent.matches("&keyterm=").count();
        assert_eq!(adapter.usage().1.terms, Some(terms), "another count");
        (length, terms)
    };
    assert_eq!(sent(&[]), (168 + 1_103, 0));
    // One character each, four bytes and twelve encoded ones, so 100 use the budget exactly.
    let mut longest: Vec<_> = ('\u{1F300}'..).take(100).map(String::from).collect();
    assert_eq!(sent(&longest), (3_371, 100));
    longest[99].push('a');
    assert_eq!(sent(&longest).1, 99, "501 fit");
    // Two bytes each, so the budget would hold 166.
    let many: Vec<_> = ('\u{0430}'..).take(101).map(String::from).collect();
    assert_eq!(sent(&many).1, 100, "101 terms were sent");
}

#[test]
fn audio_and_control_messages_are_the_documented_ones() {
    let adapter = Nova3Live::new(&MULTILINGUAL);
    let Frame::Binary(audio) = adapter.audio(&[1, -2, -1025]) else {
        panic!("audio is binary");
    };
    assert!(audio == [1, 0, 254, 255, 255, 251], "the audio is another");
    assert_eq!(adapter.tail(), Tail::Exact);
    let keep_alive = adapter.keep_alive().unwrap();
    assert_eq!(keep_alive.idle, Duration::from_secs(4));
    let documented = text(keep_alive.frame) == r#"{"type":"KeepAlive"}"#;
    assert!(documented, "the keep-alive message is another");
    let stop = adapter.stop();
    assert_eq!(stop.quiet, Duration::ZERO);
    let documented = text(stop.finish) == r#"{"type":"CloseStream"}"#;
    assert!(documented, "the stop message is another");
    assert!(stop.end.is_none() && stop.clean_close_ends);
    assert!(adapter.periodic_commit().is_none());
}

/// A complete final result from `start` to `start + 1`.
fn result(start: f64, transcript: &str) -> Value {
    json!({
        "type": "Results", "start": start, "duration": 1.0, "is_final": true,
        "channel": { "alternatives": [{ "transcript": transcript }] },
    })
}

#[test]
fn a_message_without_what_the_session_needs_is_malformed() {
    let mut messages: Vec<_> = [
        "{",
        "[]",
        r#"["Metadata"]"#,
        "null",
        "{}",
        r#"{"type":7}"#,
        r#"{"type":"Results"}"#,
        // No finite number.
        r#"{"type":"Results","start":1e999,"duration":1,"channel":{"alternatives":[{"transcript":"a"}]}}"#,
    ]
    .map(String::from)
    .into();
    for (field, wrong) in [
        ("/start", json!(null)),
        ("/start", json!("0")),
        ("/start", json!(-0.001)),
        ("/duration", json!(null)),
        ("/duration", json!(-1)),
        ("/is_final", json!(null)),
        ("/is_final", json!("true")),
        ("/channel", json!(null)),
        ("/channel/alternatives", json!([])),
        ("/channel/alternatives/0", json!({})),
        ("/channel/alternatives/0/transcript", json!(null)),
        ("/channel/alternatives/0/transcript", json!(["a"])),
    ] {
        let mut message = result(0.0, "a");
        *message.pointer_mut(field).unwrap() = wrong;
        messages.push(message.to_string());
    }
    for (case, message) in messages.iter().enumerate() {
        let mut adapter = Nova3Live::new(&MULTILINGUAL);
        assert!(adapter.decode(message, true).is_err(), "message {case}");
    }
}

// Keep: a refusal of any of these would turn every dictation into an error.
#[test]
fn fields_echo_does_not_use_may_be_missing_or_of_any_type() {
    for value in [
        json!(7),
        json!("a"),
        json!([7]),
        json!({ "a": 7 }),
        json!(null),
    ] {
        let mut adapter = Nova3Live::new(&MULTILINGUAL);
        let mut message = result(0.0, "a");
        for field in [
            "speech_final",
            "from_finalize",
            "metadata",
            "channel_index",
            "variant",
        ] {
            message[field] = value.clone();
        }
        let heard = &mut message["channel"]["alternatives"][0];
        for field in ["words", "confidence", "languages"] {
            heard[field] = value.clone();
        }
        // Without `is_final`, which the reference does not require, nothing is final.
        message.as_object_mut().unwrap().remove("is_final");
        let read = adapter.decode(&message.to_string(), false);
        assert!(matches!(read, Ok(Some(LiveEvent::Interim(_)))));
        message["is_final"] = json!(true);
        let read = adapter.decode(&message.to_string(), false);
        assert!(matches!(read, Ok(Some(LiveEvent::Committed { .. }))));
        let summary = json!({ "type": "Metadata", "duration": value });
        assert_eq!(summed_up(summary), value.as_u64().map(|_| 7_000));
    }
    assert_eq!(summed_up(json!({ "type": "Metadata" })), None);
    for (duration, expected) in [
        (json!(0), Some(0)),
        (json!(0.0), Some(0)),
        (json!(1.5), Some(1_500)),
        (json!(-1.5), None),
        (json!(1e300), None),
        (json!(u64::MAX), None),
    ] {
        let summary = json!({ "type": "Metadata", "duration": duration });
        assert_eq!(summed_up(summary), expected, "{duration}");
    }
}

/// The duration of a summary that Echo asked for. It must end the dictation.
fn summed_up(summary: Value) -> Option<u64> {
    let mut adapter = Nova3Live::new(&MULTILINGUAL);
    match adapter.decode(&summary.to_string(), true) {
        Ok(Some(LiveEvent::Finished { duration_ms })) => duration_ms,
        _ => panic!("the summary did not end the dictation"),
    }
}

#[test]
fn what_brings_no_text_is_ignored_and_the_unexpected_is_counted() {
    let mut adapter = Nova3Live::new(&MULTILINGUAL);
    let mut count = |message: Value, requested| {
        let read = adapter.decode(&message.to_string(), requested);
        assert!(matches!(read, Ok(None)), "a message did something");
        let report = adapter.report().unwrap();
        (report.unknown_messages, report.nova3.unwrap().schema_errors)
    };
    for known in [
        json!({ "type": "SpeechStarted", "channel": [0, 1], "timestamp": 9.54 }),
        json!({ "type": "UtteranceEnd", "channel": [0, 1], "last_word_end": 2.395 }),
    ] {
        assert_eq!(count(known, true), (0, 0));
    }
    assert_eq!(count(json!({ "type": "Metadata" }), false), (0, 0));
    let error = json!({ "type": "Error", "variant": "SchemaError", "description": "a" });
    assert_eq!(count(error, true), (0, 1));
    // The reference knows no other variant, and says that a fatal failure sends no such message.
    assert_eq!(
        count(json!({ "type": "Error", "variant": 7 }), true),
        (1, 1)
    );
    assert_eq!(count(json!({ "type": "ConfigureSuccess" }), true), (2, 1));
    assert_eq!(count(json!({ "type": "ConfigureFailure" }), true), (3, 1));
    assert_eq!(count(json!({ "type": "invented_type" }), true), (4, 1));
}

// The order of the rules is Echo's. Deepgram documents no late, repeated or empty result.
#[test]
fn the_settled_end_only_moves_forward_and_every_old_result_is_counted() {
    let mut adapter = Nova3Live::new(&MULTILINGUAL);
    for (step, (start, end, text, is_final, expected)) in [
        // Nothing is settled yet, so even a result without a duration is taken.
        (0, 0, "a", false, ("open", 0, 0)),
        (0, 0, "a", true, ("final", 0, 0)),
        (0, 0, "a", false, ("ignored", 1, 0)),
        (0, 1_000, "b", true, ("final", 1, 1_000)),
        (950, 1_000, "", false, ("ignored", 2, 1_000)),
        (1_000, 1_000, "c", false, ("ignored", 3, 1_000)),
        (1_000, 1_000, "c", true, ("overlap", 3, 1_000)),
        (900, 950, "c", true, ("overlap", 3, 1_000)),
        // Early for the end at 1000, not for one at 950.
        (850, 1_200, "c", true, ("overlap", 3, 1_000)),
        (850, 1_200, "c", false, ("ignored", 4, 1_000)),
        // A repeat, although it lies inside settled audio.
        (0, 1_000, "b", true, ("final", 5, 1_000)),
        // No words, although it lies inside settled audio.
        (900, 950, "", true, ("open", 5, 1_000)),
        (2_000, 3_000, "c", false, ("open", 5, 1_000)),
        (2_000, 2_900, "c", false, ("ignored", 6, 1_000)),
        (1_000, 2_000, "c", false, ("ignored", 7, 1_000)),
        (900, 1_001, "c", true, ("final", 7, 1_001)),
        // Open words that cover no time: what ends where they start is old, although it does not
        // end before they do.
        (2_000, 2_000, "d", false, ("open", 7, 1_001)),
        (1_200, 2_000, "d", false, ("ignored", 8, 1_001)),
        (1_200, 2_001, "d", false, ("open", 8, 1_001)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut message = result(0.0, text);
        message["start"] = json!(f64::from(start) / 1_000.0);
        message["duration"] = json!(f64::from(end - start) / 1_000.0);
        message["is_final"] = json!(is_final);
        let read = match adapter.decode(&message.to_string(), false) {
            Ok(None) => "ignored",
            Ok(Some(LiveEvent::Interim(_))) => "open",
            Ok(Some(LiveEvent::Committed { .. })) => "final",
            Ok(Some(LiveEvent::Overlap)) => "overlap",
            _ => "something else",
        };
        let report = adapter.report().unwrap().nova3.unwrap();
        let seen = (read, report.stale_results, report.last_final_ms);
        assert_eq!(seen, expected, "step {step}");
    }
}

/// Whether a space goes between two finals that end and start with these characters.
fn is_spaced(before: char, after: char) -> bool {
    let mut adapter = Nova3Live::new(&MULTILINGUAL);
    let mut separator =
        |start, text: String| match adapter.decode(&result(start, &text).to_string(), false) {
            Ok(Some(LiveEvent::Committed { span, .. })) => span.separator,
            _ => panic!("the final was not taken"),
        };
    separator(0.0, format!("x{before}"));
    match separator(1.0, format!("{after}x")) {
        "" => false,
        " " => true,
        _ => panic!("another separator"),
    }
}

// Keep: one entry too many joins two Korean or Latin words, one too few breaks Japanese text.
#[test]
fn the_scripts_without_spaces_are_exactly_these_ranges() {
    // The first and the last character of each range, and their neighbors. The ideographic space
    // U+3000 is white space, which never reaches the edge of a final.
    for (first, last) in [
        ('\u{0E00}', '\u{0E7F}'),   // Thai
        ('\u{3001}', '\u{30FF}'),   // CJK punctuation, Hiragana, Katakana
        ('\u{31F0}', '\u{31FF}'),   // Katakana for Ainu
        ('\u{3400}', '\u{4DBF}'),   // Han, extension A
        ('\u{4E00}', '\u{9FFF}'),   // Han
        ('\u{F900}', '\u{FAFF}'),   // Han, compatibility
        ('\u{FF01}', '\u{FF9F}'),   // Fullwidth forms and halfwidth Katakana
        ('\u{FFE0}', '\u{FFE6}'),   // Fullwidth signs
        ('\u{1AFF0}', '\u{1B16F}'), // Kana outside the first plane, four blocks in a row
        ('\u{20000}', '\u{3FFFF}'), // Han, the two planes kept for it
    ] {
        for edge in [first, last] {
            let place = u32::from(edge);
            assert!(!is_spaced(edge, '漢'), "after U+{place:04X}");
            assert!(!is_spaced('漢', edge), "before U+{place:04X}");
        }
        for outside in [u32::from(first) - 1, u32::from(last) + 1] {
            let Some(outside) = char::from_u32(outside).filter(|c| !c.is_whitespace()) else {
                continue;
            };
            let place = u32::from(outside);
            assert!(is_spaced(outside, '漢'), "after U+{place:04X}");
            assert!(is_spaced('漢', outside), "before U+{place:04X}");
        }
    }
    // Each Hangul block, halfwidth letters included, and other scripts.
    for spaced in [
        '한', '\u{1100}', '\u{3131}', '\u{FFA1}', 'a', 'ñ', '5', '.', 'я', '\u{0627}',
    ] {
        let place = u32::from(spaced);
        assert!(is_spaced(spaced, '漢'), "after U+{place:04X}");
        assert!(is_spaced('漢', spaced), "before U+{place:04X}");
        assert!(is_spaced(spaced, spaced), "between two U+{place:04X}");
    }
}
