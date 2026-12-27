use serde_json::json;

use super::*;
use crate::providers::live::transport::Endpoint;

const AUTOMATIC: ScribeOptions<'static> = ScribeOptions {
    language: None,
    favorites: &[],
    phrasebook: &[],
    remove_fillers: false,
};
const FIXED_PART: &str = "/v1/speech-to-text/realtime?model_id=scribe_v3_live\
    &audio_format=pcm_16000&commit_strategy=manual";

fn terms<const N: usize>(terms: [&str; N]) -> [String; N] {
    terms.map(String::from)
}

fn text(frame: Frame) -> String {
    match frame {
        Frame::Text(text) => text,
        Frame::Binary(_) => panic!("Scribe takes no binary message"),
    }
}

// Keep: this host receives the key and the microphone audio.
#[test]
fn the_compiled_origin_is_the_providers_and_the_key_is_a_sensitive_header() {
    let adapter = ScribeLive::new(&AUTOMATIC);
    let is_origin = adapter.origin() == "wss://api.elevenlabs.io";
    assert!(is_origin, "another origin is compiled in");
    let endpoint = Endpoint::new(adapter.origin(), &adapter.path_and_query()).unwrap();
    let is_destination = endpoint.destination() == ("api.elevenlabs.io", 443);
    assert!(is_destination, "the session connects elsewhere");
    for key in ["invented-key-41c7", "invented-key-next"] {
        let (name, value) = adapter.credential(key).unwrap();
        assert!(name == "xi-api-key", "the key is in another header");
        assert!(value == key, "the header holds something else");
        assert!(value.is_sensitive(), "the header may be printed");
    }
}

#[test]
fn only_the_languages_and_the_filler_choice_in_use_are_sent() {
    let favorites = terms(["es", "en", "pt"]);
    let first_unknown = terms(["yue", "es", "en"]);
    let one_known = terms(["yue", "es"]);
    for (case, language, favorites, remove_fillers, expected) in [
        ("automatic", None, &[][..], false, ""),
        ("fillers", None, &[], true, "&no_verbatim=true"),
        // The favorites of an inactive mode stay on this computer.
        (
            "fixed",
            Some("pt-BR"),
            &favorites,
            false,
            "&language_code=pt",
        ),
        ("fixed without a code", Some("yue"), &favorites, false, ""),
        (
            "dynamic",
            None,
            &favorites,
            true,
            "&language_code=es&secondary_languages=en&secondary_languages=pt\
             &multilang_mode=true&no_verbatim=true",
        ),
        (
            "dynamic, first without a code",
            None,
            &first_unknown,
            false,
            "&language_code=es&secondary_languages=en&multilang_mode=true",
        ),
        (
            "dynamic, one code",
            None,
            &one_known,
            false,
            "&language_code=es",
        ),
    ] {
        let options = ScribeOptions {
            language,
            favorites,
            phrasebook: &[],
            remove_fillers,
        };
        let adapter = ScribeLive::new(&options);
        let sent = adapter.path_and_query();
        assert!(sent == format!("{FIXED_PART}{expected}"), "{case}");
        let (model, usage) = adapter.usage();
        assert_eq!(model, MODEL);
        assert_eq!(usage.provider, ProviderId::ElevenLabsScribeV3);
        let multilingual = expected.contains("&multilang_mode=true");
        assert_eq!(usage.multilingual, Some(multilingual), "{case}");
        assert_eq!(usage.training_opt_out, None);
        assert_eq!(usage.remove_fillers, Some(remove_fillers), "{case}");
        assert_eq!(usage.terms, Some(0), "{case}");
    }
}

fn kept(phrasebook: &[String]) -> Vec<&str> {
    ScribeOptions {
        phrasebook,
        ..AUTOMATIC
    }
    .keyterms()
}

#[test]
fn the_newest_terms_that_fit_are_sent_whole_and_in_saved_order() {
    let many: Vec<_> = (0..101).map(|term| format!("t{term}")).collect();
    assert!(kept(&many) == many[1..], "the oldest of 101 terms must go");

    // Two bytes a letter, so a limit counted in bytes would keep fewer.
    let [old, long, new] = [("á", 600), ("é", 601), ("ñ", 400)].map(|(l, n)| l.repeat(n));
    let fits = [old.clone(), new.clone()];
    assert!(kept(&fits) == fits, "1,000 characters fit");
    let skipped = [old.clone(), long, new.clone()];
    assert!(kept(&skipped) == fits, "only the term too long is skipped");
    let over = [format!("{old}x"), new.clone()];
    assert!(kept(&over) == [new], "1,001 characters do not fit");

    // What only the batch model refuses: long terms, many words and brackets.
    let batch = terms(["uno dos tres cuatro cinco seis siete [ocho] {nueve} diez once doce"]);
    assert!(kept(&batch) == batch, "a limit of the batch model applies");
}

#[test]
fn the_whole_encoded_address_stays_within_its_limit() {
    const LIMIT: usize = 8_192;
    let length = |options: &ScribeOptions| {
        let adapter = ScribeLive::new(options);
        adapter.origin().len() + adapter.path_and_query().len()
    };
    let name = "&keyterms=".len();
    // One character, four bytes and twelve encoded ones.
    let new = "🌌".repeat(650);
    let rest = LIMIT - length(&AUTOMATIC) - (name + 12 * 650) - name;
    assert!(650 + rest < 1_000, "the character limit must not decide");
    for (extra, sent) in [(0, 2), (1, 1)] {
        let phrasebook = ["a".repeat(rest + extra), new.clone()];
        let options = ScribeOptions {
            phrasebook: &phrasebook,
            ..AUTOMATIC
        };
        let kept = options.keyterms() == phrasebook[2 - sent..];
        assert!(kept, "{sent} terms fit");
        let counted = ScribeLive::new(&options).usage().1.terms;
        assert_eq!(counted, Some(sent), "a term that was left out counts");
        assert!(length(&options) <= LIMIT, "the address is too long");
        if extra == 0 {
            assert!(length(&options) == LIMIT, "the address could be longer");
            // Every other parameter takes from the same limit.
            let options = ScribeOptions {
                remove_fillers: true,
                ..options
            };
            let kept = options.keyterms() == phrasebook[1..];
            assert!(kept, "the filler choice takes no room");
        }
    }
}

#[test]
fn audio_and_commits_are_the_documented_messages() {
    let adapter = ScribeLive::new(&AUTOMATIC);
    // These bytes need both characters that the URL alphabet of base64 replaces.
    let chunk = text(adapter.audio(&[1, -2, -1025]));
    let documented = r#"{"message_type":"input_audio_chunk","audio_base_64":"AQD+///7","commit":false,"sample_rate":16000}"#;
    assert!(chunk == documented, "the audio message is another");
    let commit = r#"{"message_type":"input_audio_chunk","audio_base_64":"","commit":true,"sample_rate":16000}"#;
    let stop = adapter.stop();
    assert!(text(stop.finish) == commit, "the final commit is another");
    assert!(stop.end.is_none());
    let periodic = adapter.periodic_commit().unwrap();
    let is_commit = text(periodic.frame) == commit;
    assert!(is_commit, "the periodic commit is another");
    assert!(adapter.keep_alive().is_none());

    // The session relies on every frame being far smaller than what the socket library keeps.
    let around = commit.len() + 1;
    let hundred_ms = text(adapter.audio(&[0; 1_600])).len();
    assert_eq!(hundred_ms - around, 4_268);
    let second = text(adapter.audio(&[0; 16_000])).len();
    assert_eq!(second - around, 42_668);
    assert!(second + 131 < 44 * 1024);
}

#[test]
fn a_message_without_what_the_documentation_requires_is_malformed() {
    for (case, message) in [
        "{",
        "[]",
        "null",
        "{}",
        r#"{"message_type":7}"#,
        r#"{"message_type":"partial_transcript"}"#,
        r#"{"message_type":"partial_transcript","text":null}"#,
        r#"{"message_type":"committed_transcript"}"#,
        r#"{"message_type":"committed_transcript","text":["a"]}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","words":[]}"#,
        r#"{"message_type":"session_started","session_id":"a"}"#,
        r#"{"message_type":"session_started","session_id":"a","config":"b"}"#,
        r#"{"message_type":"session_started","config":{}}"#,
        r#"{"message_type":"warning"}"#,
        r#"{"message_type":"quota_exceeded"}"#,
        r#"{"message_type":"auth_error","error":{"text":"a"}}"#,
        // These optional fields have a documented type.
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a","words":7}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a","words":{}}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a","language_code":[]}"#,
        r#"{"message_type":"session_started","session_id":"a","config":{"commit_strategy":true}}"#,
        r#"{"message_type":"session_started","session_id":"a","config":{"commit_strategy":null}}"#,
    ]
    .into_iter()
    .enumerate()
    {
        let mut adapter = ScribeLive::new(&AUTOMATIC);
        assert!(adapter.decode(message, true).is_err(), "message {case}");
        assert_eq!(adapter.report(), Some(LiveReport::default()), "{case}");
    }
}

// Keep: ElevenLabs documents no type for these, so a refusal would end a healthy session.
#[test]
fn a_field_without_a_documented_type_is_ignored_whatever_it_holds() {
    let config = [
        "sample_rate",
        "audio_format",
        "language_code",
        "vad_silence_threshold_secs",
        "vad_threshold",
        "min_speech_duration_ms",
        "min_silence_duration_ms",
        "model_id",
        "enable_logging",
        "include_timestamps",
        "include_language_detection",
        "keyterms",
        "no_verbatim",
    ];
    for value in [
        json!(7),
        json!("a"),
        json!([7]),
        json!({ "a": 7 }),
        json!(null),
    ] {
        let mut adapter = ScribeLive::new(&AUTOMATIC);
        let mut decode = |message: Value| adapter.decode(&message.to_string(), true);
        for field in config {
            let read = decode(json!({
                "message_type": "session_started", "session_id": "a", "config": { field: value },
            }));
            assert!(matches!(read, Ok(None)), "{field} was read");
        }
        let read = decode(json!({
            "message_type": "session_started", "session_id": "a", "config": {},
            "resume_token": value,
        }));
        assert!(matches!(read, Ok(None)), "resume_token was read");
        let read = decode(json!({
            "message_type": "partial_transcript", "text": "a", "language_code": value,
        }));
        let is_interim = matches!(read, Ok(Some(LiveEvent::Interim(_))));
        assert!(is_interim, "the language_code of a partial was read");
        let read = decode(json!({
            "message_type": "committed_transcript", "text": "a", "segment_index": value,
        }));
        let acknowledges = matches!(
            read,
            Ok(Some(LiveEvent::Committed {
                acknowledges: true,
                ..
            }))
        );
        assert!(acknowledges, "segment_index was read");
        assert_eq!(adapter.report(), Some(LiveReport::default()));
    }
}

#[test]
fn what_the_session_does_not_need_is_ignored_and_only_unknown_types_are_counted() {
    let mut adapter = ScribeLive::new(&AUTOMATIC);
    for (case, message) in [
        // With the token the documentation's text names and its schema does not.
        r#"{"message_type":"session_started","session_id":"a","config":{},"resume_token":"b"}"#,
        r#"{"message_type":"session_started","session_id":"a","config":{
            "sample_rate":16000,"audio_format":"pcm_16000","language_code":"es",
            "commit_strategy":"manual","vad_silence_threshold_secs":1.5,"vad_threshold":0.4,
            "min_speech_duration_ms":100,"min_silence_duration_ms":100,"model_id":"c",
            "enable_logging":true,"include_timestamps":false,"include_language_detection":false,
            "keyterms":["d"],"no_verbatim":false,"invented_field":7}}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a"}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a","language_code":null,"words":null}"#,
        r#"{"message_type":"committed_transcript_with_timestamps","text":"a","language_code":"es","words":[{}]}"#,
        r#"{"message_type":"warning","warning":"a"}"#,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches!(adapter.decode(message, true), Ok(None)), "{case}");
    }
    assert_eq!(adapter.report(), Some(LiveReport::default()));

    let mut count = |requested, message| {
        let read = adapter.decode(message, requested);
        assert!(read.is_ok(), "a message was refused");
        let report = adapter.report().unwrap();
        (report.unknown_messages, report.unsolicited_commits)
    };
    let unknown = r#"{"message_type":"invented_type","text":7}"#;
    let committed = r#"{"message_type":"committed_transcript","text":"","segment_index":4}"#;
    assert_eq!(count(true, unknown), (1, 0));
    assert_eq!(count(true, committed), (1, 0));
    assert_eq!(count(false, committed), (1, 1));

    adapter.report.unknown_messages = u32::MAX;
    adapter.report.unsolicited_commits = u32::MAX;
    for message in [unknown, committed] {
        let read = adapter.decode(message, false);
        assert!(read.is_ok(), "a message was refused");
    }
    let report = adapter.report().unwrap();
    let counts = (report.unknown_messages, report.unsolicited_commits);
    assert_eq!(counts, (u32::MAX, u32::MAX));
}
