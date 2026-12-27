use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::json;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::diagnostics::{self, Ending, Evidence, LiveRecord, Stage};
use super::super::{
    IngressClosed, LiveFailure, LivePreview, LiveSession, LiveTranscript, SpanError,
};
use super::harness::*;
use crate::providers::deepgram::Nova3Options;
use crate::providers::live::transport::{Endpoint, TransportError};
use crate::providers::live::{LiveEvent, LiveProvider, LiveReport, Malformed, Nova3Report, Span};
use crate::services::credentials::polish::ResolvedKey;

const SPOKEN: &str = "la clave es nebulosa";

/// Every way a session can fail, with the word its record gives for it.
const REASONS: [(LiveFailure, &str); 23] = [
    (LiveFailure::Canceled, "canceled"),
    (LiveFailure::MissingKey, "missing_key"),
    (LiveFailure::KeyChanged, "key_changed"),
    (LiveFailure::KeyRefused, "key_refused"),
    (LiveFailure::InvalidEndpoint, "invalid_endpoint"),
    (LiveFailure::ConnectFailed, "connect_failed"),
    (LiveFailure::UpgradeFailed, "upgrade_failed"),
    (LiveFailure::UpgradeTimeout, "upgrade_timeout"),
    (LiveFailure::Disconnected, "disconnected"),
    (LiveFailure::ClosedByProvider, "closed_by_provider"),
    (LiveFailure::PongTimeout, "pong_timeout"),
    (LiveFailure::CommitTimeout, "commit_timeout"),
    (LiveFailure::WriteTimeout, "write_timeout"),
    (LiveFailure::DrainTimeout, "drain_timeout"),
    (LiveFailure::Overflow, "overflow"),
    (LiveFailure::CaptureLost, "capture_lost"),
    (LiveFailure::Oversized, "oversized"),
    (LiveFailure::Malformed, "malformed"),
    (LiveFailure::SpanOrder, "span_order"),
    (LiveFailure::Overlap, "overlap"),
    (LiveFailure::ProviderFailed, "provider_failed"),
    (LiveFailure::Unfinished, "unfinished"),
    (LiveFailure::Silence, "silence"),
];

/// Every record this process writes. A failing test must not print one.
struct Records(Mutex<Vec<String>>);
static RECORDS: Records = Records(Mutex::new(Vec::new()));

impl log::Log for Records {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        self.0.lock().unwrap().push(record.args().to_string());
    }
    fn flush(&self) {}
}

fn capture_records() {
    log::set_logger(&RECORDS).unwrap();
    // More than any build of Echo asks for, so that only the crate features hold a record back.
    log::set_max_level(log::LevelFilter::Trace);
}

#[test]
fn a_close_reason_never_reaches_anything_echo_prints() {
    if !is_alone("diagnostics::a_close_reason_never_reaches_anything_echo_prints") {
        return;
    }
    capture_records();
    for protocol in PROTOCOLS {
        run(async {
            let (mut live, mut peer) = connected(protocol).await;
            live.note_previews();
            let code = CloseCode::Policy;
            let reason = format!("{KEY}: {SPOKEN}").into();
            peer.send(Message::Close(Some(CloseFrame { code, reason })))
                .await;
            let finished = live.session.finished().await;
            live.assert_no_new_preview();
            let failure = finished.unwrap_err();
            assert_eq!(failure, LiveFailure::ClosedByProvider);
            let printed = format!("{failure} {failure:?} {:?}", failure.code());
            assert!(is_clean(&printed), "the error repeats the close reason");
        });
    }
    let records = RECORDS.0.lock().unwrap();
    let clean = records.iter().all(|line| is_clean(line));
    assert!(clean, "a record repeats the close reason");
    let expected = PROTOCOLS.len();
    assert_eq!(records.len(), expected, "one record for each session");
}

fn is_clean(printed: &str) -> bool {
    [KEY, SPOKEN, "nebulosa", "clave"]
        .iter()
        .all(|secret| !printed.contains(secret))
}

/// Cancels a session from inside its own log record, the one moment between the end of the
/// conversation and the end of the task at which a test can act on the task's own thread.
struct CancelAtRecord(Mutex<Option<(LiveSession, Option<Finished>)>>);
static CANCEL_AT_RECORD: CancelAtRecord = CancelAtRecord(Mutex::new(None));

impl log::Log for CancelAtRecord {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        // An answer can be taken from the session only once.
        if let Some((session, seen @ None)) = &mut *self.0.lock().unwrap() {
            if record.args().to_string().starts_with("live_session ") {
                session.cancel();
                *seen = session.finished().now_or_never();
            }
        }
    }
    fn flush(&self) {}
}

// Keep: a user who canceled must not see the text arrive afterwards.
#[test]
fn a_cancel_that_returned_is_never_followed_by_a_result() {
    if !is_alone("diagnostics::a_cancel_that_returned_is_never_followed_by_a_result") {
        return;
    }
    log::set_logger(&CANCEL_AT_RECORD).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    run(async {
        let (mut live, mut peer) = connected(Protocol::Binary).await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        *CANCEL_AT_RECORD.0.lock().unwrap() = Some((live.session, None));
        peer.finish(0, SPOKEN).await;
        settle().await;
        let ended = CANCEL_AT_RECORD.0.lock().unwrap().take();
        let (mut session, seen) = ended.unwrap();
        match seen {
            Some(finished) => assert_text(finished, SPOKEN),
            None => {
                let later = session.finished().await;
                assert_eq!(later, Err(LiveFailure::Canceled), "success after a cancel");
            }
        }
    });
}

#[test]
fn each_session_logs_one_record_without_the_key_or_a_word() {
    if !is_alone("diagnostics::each_session_logs_one_record_without_the_key_or_a_word") {
        return;
    }
    capture_records();

    run(async {
        let (mut live, mut peer) = connected(Protocol::Json).await;
        live.ingress.push(&speech(0, 3 * CHUNK)).unwrap();
        peer.audio(3).await;
        peer.interim(0, SPOKEN).await;
        live.shows("", SPOKEN).await;
        tick(Duration::from_millis(1_200)).await;
        live.session.stop(Instant::now());
        live.ingress.finish();
        settle().await;
        peer.finish(0, SPOKEN).await;
        assert_text(live.session.finished().await, SPOKEN);
    });
    run(async {
        let (mut live, mut peer) = connected(Protocol::Binary).await;
        peer.committed(0, SPOKEN).await;
        let reason = SPOKEN.into();
        let code = CloseCode::Normal;
        peer.send(Message::Close(Some(CloseFrame { code, reason })))
            .await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ClosedByProvider));
    });
    run(async {
        let mut live = start(Protocol::Binary);
        let mut upgrade = live.listener.accept().await;
        live.ingress.push(&speech(0, 7 * CHUNK)).unwrap();
        let answer = format!("HTTP/1.1 401 {SPOKEN}\r\nX-Echo: {KEY}\r\n\r\n{SPOKEN}");
        upgrade.answer(&answer).await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::KeyRefused));
    });
    run(async {
        let live = start(Protocol::Json);
        live.session.stop(Instant::now());
        tick(Duration::from_millis(300)).await;
        live.session.cancel();
        settle().await;
    });

    let records = RECORDS.0.lock().unwrap();
    assert!(
        *records == [
            "live_session provider=json_fixture stage=draining outcome=completed reason=none elapsed_ms=1200 audio_ms=300 queue_peak=3",
            "live_session provider=binary_fixture stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=0 queue_peak=0",
            "live_session provider=binary_fixture stage=connecting outcome=failed reason=key_refused elapsed_ms=0 audio_ms=0 queue_peak=7",
            "live_session provider=json_fixture stage=draining outcome=canceled reason=canceled elapsed_ms=300 audio_ms=0 queue_peak=0",
        ],
        "the four sessions wrote {} records, or one with other values",
        records.len()
    );
    let clean = records.iter().all(|line| is_clean(line));
    assert!(clean, "a record holds the key or a word");
}

/// Ends one Scribe session in every way that leaves another record. Each field a provider can fill
/// holds words that Echo must not repeat. The usage is the same with and without the Debug log.
async fn end_scribe_sessions(debug_log: bool) {
    let start = || start_scribe(&PLAIN, Arc::new(KEY.into()), debug_log);
    let odd = json!({ "message_type": PROVIDER_WORDS, "error": KEY, PROVIDER_WORDS: SPOKEN });

    let mut live = start();
    let mut peer = live.listener.accept().await.open(Protocol::Scribe).await;
    peer.say(json!({
        "message_type": "session_started",
        "session_id": PROVIDER_WORDS,
        "config": { "keyterms": [SPOKEN], "language_code": PROVIDER_WORDS },
        "resume_token": KEY,
    }))
    .await;
    peer.say(json!({ "message_type": "warning", "warning": PROVIDER_WORDS }))
        .await;
    peer.say(odd.clone()).await;
    peer.say(odd.clone()).await;
    peer.committed(0, SPOKEN).await;
    peer.say(json!({
        "message_type": "committed_transcript_with_timestamps",
        "text": SPOKEN,
        "language_code": PROVIDER_WORDS,
        "words": [{ "text": SPOKEN }],
    }))
    .await;
    live.shows(SPOKEN, "").await;
    live.ingress.push(&speech(0, 5_600)).unwrap();
    live.session.stop(Instant::now());
    live.ingress.finish();
    for _ in 0..4 {
        let is_audio = matches!(peer.next().await, Some(Sent::Audio(_)));
        assert!(is_audio, "the session sent something else");
    }
    settle().await;
    tick(Duration::from_millis(500)).await;
    peer.finish(1, "").await;
    assert_text(live.session.finished().await, SPOKEN);
    let open = Some(Duration::from_millis(500));
    assert_eq!(live.noted(), left("succeeded", 5_600, open));

    // Before any audio has left, and after.
    for speaks in [false, true] {
        let mut live = start();
        let mut peer = live.listener.accept().await.open(Protocol::Scribe).await;
        if speaks {
            live.ingress.push(&speech(0, CHUNK)).unwrap();
            peer.audio(1).await;
        }
        let name = if speaks {
            "transcriber_error"
        } else {
            "quota_exceeded"
        };
        peer.failure(name).await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ProviderFailed));
        let samples = if speaks { CHUNK } else { 0 };
        let sent = left("failed", samples, Some(Duration::ZERO));
        assert_eq!(live.noted(), sent);
    }

    for (status, failure) in [
        (401, LiveFailure::KeyRefused),
        (302, LiveFailure::UpgradeFailed),
        (503, LiveFailure::UpgradeFailed),
    ] {
        let mut live = start();
        let mut upgrade = live.listener.accept().await;
        upgrade
            .answer(&format!(
                "HTTP/1.1 {status} {PROVIDER_WORDS}\r\nX-Echo: {KEY}\r\n\r\n{SPOKEN}"
            ))
            .await;
        assert_eq!(live.session.finished().await, Err(failure));
        assert_eq!(live.noted(), left("failed", 0, None));
    }

    let mut live = start();
    let mut upgrade = live.listener.accept().await;
    upgrade.answer(&format!("{PROVIDER_WORDS}\r\n\r\n")).await;
    let finished = live.session.finished().await;
    assert_eq!(finished, Err(LiveFailure::UpgradeFailed));

    // A type this build does not know, and then the longest reason a close can carry.
    let mut live = start();
    let mut peer = live.listener.accept().await.open(Protocol::Scribe).await;
    live.ingress.push(&speech(0, CHUNK)).unwrap();
    peer.audio(1).await;
    peer.say(odd).await;
    let mut reason = format!("{KEY} {SPOKEN} {PROVIDER_WORDS} ");
    reason.push_str(&"x".repeat(123 - reason.len()));
    let (code, reason) = (CloseCode::Policy, reason.into());
    peer.send(Message::Close(Some(CloseFrame { code, reason })))
        .await;
    let finished = live.session.finished().await;
    assert_eq!(finished, Err(LiveFailure::ClosedByProvider));

    let mut live = start();
    let _peer = live.listener.accept().await.open(Protocol::Scribe).await;
    live.session.cancel();
    assert_eq!(live.session.finished().await, Err(LiveFailure::Canceled));
}

#[test]
fn a_scribe_record_holds_closed_evidence_and_exists_only_while_the_debug_log_is_on() {
    if !is_alone(
        "diagnostics::a_scribe_record_holds_closed_evidence_and_exists_only_while_the_debug_log_is_on",
    ) {
        return;
    }
    capture_records();
    run(end_scribe_sessions(false));
    let records = std::mem::take(&mut *RECORDS.0.lock().unwrap());
    assert_eq!(records.len(), 0, "records without the Debug log");

    run(end_scribe_sessions(true));
    let records = RECORDS.0.lock().unwrap();
    let expected = [
        "stage=draining outcome=completed reason=none elapsed_ms=500 audio_ms=350 queue_peak=4 unknown_messages=2 unsolicited_commits=1",
        "stage=streaming outcome=failed reason=provider_failed elapsed_ms=0 audio_ms=0 queue_peak=0 provider_error=quota_exceeded failed=before_audio unknown_messages=0 unsolicited_commits=0",
        "stage=streaming outcome=failed reason=provider_failed elapsed_ms=0 audio_ms=100 queue_peak=1 provider_error=transcriber_error failed=after_audio unknown_messages=0 unsolicited_commits=0",
        "stage=connecting outcome=failed reason=key_refused elapsed_ms=0 audio_ms=0 queue_peak=0 provider_error=unknown failed=before_audio http_status=4xx unknown_messages=0 unsolicited_commits=0",
        "stage=connecting outcome=failed reason=upgrade_failed elapsed_ms=0 audio_ms=0 queue_peak=0 provider_error=unknown failed=before_audio http_status=3xx unknown_messages=0 unsolicited_commits=0",
        "stage=connecting outcome=failed reason=upgrade_failed elapsed_ms=0 audio_ms=0 queue_peak=0 provider_error=unknown failed=before_audio http_status=5xx unknown_messages=0 unsolicited_commits=0",
        "stage=connecting outcome=failed reason=upgrade_failed elapsed_ms=0 audio_ms=0 queue_peak=0 provider_error=unknown failed=before_audio unknown_messages=0 unsolicited_commits=0",
        "stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=100 queue_peak=1 provider_error=unknown failed=after_audio unknown_messages=1 unsolicited_commits=0",
        "stage=streaming outcome=canceled reason=canceled elapsed_ms=0 audio_ms=0 queue_peak=0 unknown_messages=0 unsolicited_commits=0",
    ];
    assert_eq!(records.len(), expected.len(), "one record for each session");
    for (at, (record, expected)) in records.iter().zip(expected).enumerate() {
        let expected = format!("live_session provider=scribe_v3_live {expected}");
        assert!(*record == expected, "record {at} has other values");
        let clean = is_clean(record) && !record.contains(PROVIDER_WORDS);
        assert!(clean, "record {at} repeats what it must not");
    }
}

/// The longest reason a close can carry, with everything in it that Echo must not repeat.
fn close(code: CloseCode) -> Message {
    let mut reason = format!("{KEY} {SPOKEN} {PROVIDER_WORDS} ");
    reason.push_str(&"x".repeat(123 - reason.len()));
    let reason = reason.into();
    Message::Close(Some(CloseFrame { code, reason }))
}

/// Ends one Nova-3 session in every way that leaves another record. Each field a provider can
/// fill holds words that Echo must not repeat.
async fn end_deepgram_sessions() {
    let phrasebook = [SPOKEN.to_owned()];
    let options = Nova3Options {
        phrasebook: &phrasebook,
        ..MULTILINGUAL
    };
    let start = || start_deepgram(&options, Arc::new(KEY.into()), true);
    let odd = json!({ "type": PROVIDER_WORDS, "error": KEY, PROVIDER_WORDS: SPOKEN });

    // Ended by the summary, with everything on the way that Echo counts.
    let mut live = start();
    let mut peer = live.listener.accept().await.open(Protocol::Deepgram).await;
    peer.failure("SchemaError").await;
    peer.say(odd.clone()).await;
    peer.say(json!({ "type": "ConfigureFailure", "description": SPOKEN }))
        .await;
    for start in [0.25, 0.25] {
        let result = deepgram_results(start, 0.984, SPOKEN, true);
        peer.say(result).await;
    }
    peer.say(deepgram_results(0.0, 0.5, SPOKEN, false)).await;
    peer.say(deepgram_results(1.234, 5.0, "", true)).await;
    peer.interim(2, SPOKEN).await;
    live.shows(SPOKEN, &format!(" {SPOKEN}")).await;
    live.ingress.push(&speech(0, 5_600)).unwrap();
    tick(Duration::from_millis(300)).await;
    stop_now(&mut live);
    for _ in 0..4 {
        let is_audio = matches!(peer.next().await, Some(Sent::Audio(_)));
        assert!(is_audio, "the session sent something else");
    }
    peer.expect(Sent::CloseStream).await;
    settle().await;
    tick(Duration::from_millis(200)).await;
    peer.say(deepgram_results(2.0, 1.0, "", true)).await;
    peer.say(deepgram_summary()).await;
    assert_text(live.session.finished().await, SPOKEN);

    // Ended by a normal close, without and with open words.
    for open in [false, true] {
        let mut live = start();
        let mut peer = live.listener.accept().await.open(Protocol::Deepgram).await;
        peer.committed(0, SPOKEN).await;
        if open {
            peer.interim(1, SPOKEN).await;
        }
        stop_now(&mut live);
        peer.expect(Sent::CloseStream).await;
        settle().await;
        peer.send(close(CloseCode::Normal)).await;
        let finished = live.session.finished().await;
        if open {
            assert_eq!(finished, Err(LiveFailure::Unfinished));
        } else {
            assert_text(finished, SPOKEN);
        }
    }

    // A final that covers settled words.
    let mut live = start();
    let mut peer = live.listener.accept().await.open(Protocol::Deepgram).await;
    peer.committed(1, SPOKEN).await;
    peer.committed(0, SPOKEN).await;
    let finished = live.session.finished().await;
    assert_eq!(finished, Err(LiveFailure::Overlap));

    // A final that came again with other words.
    let mut live = start();
    let mut peer = live.listener.accept().await.open(Protocol::Deepgram).await;
    peer.committed(0, SPOKEN).await;
    peer.committed(0, "otra").await;
    let finished = live.session.finished().await;
    assert_eq!(finished, Err(LiveFailure::SpanOrder));

    for (status, failure) in [
        (402, LiveFailure::UpgradeFailed),
        (403, LiveFailure::KeyRefused),
    ] {
        let mut live = start();
        let mut upgrade = live.listener.accept().await;
        upgrade
            .answer(&format!(
                "HTTP/1.1 {status} {PROVIDER_WORDS}\r\ndg-error: {KEY} nebulosa {PROVIDER_WORDS}\r\n\r\n{SPOKEN}"
            ))
            .await;
        assert_eq!(live.session.finished().await, Err(failure));
    }

    // The last code is a normal one, before the user has stopped.
    for code in [CloseCode::Policy, CloseCode::Error, CloseCode::Normal] {
        let mut live = start();
        let mut peer = live.listener.accept().await.open(Protocol::Deepgram).await;
        live.ingress.push(&speech(0, CHUNK)).unwrap();
        peer.audio(1).await;
        peer.send(close(code)).await;
        let finished = live.session.finished().await;
        assert_eq!(finished, Err(LiveFailure::ClosedByProvider));
    }

    let live = start();
    let _peer = live.listener.accept().await.open(Protocol::Deepgram).await;
    live.session.cancel();
    settle().await;
}

fn stop_now(live: &mut Dictation) {
    live.session.stop(Instant::now());
    live.ingress.finish();
}

#[test]
fn a_nova_3_record_has_fields_of_its_own_and_repeats_nothing() {
    if !is_alone("diagnostics::a_nova_3_record_has_fields_of_its_own_and_repeats_nothing") {
        return;
    }
    capture_records();
    run(end_deepgram_sessions());
    let records = RECORDS.0.lock().unwrap();
    let expected = [
        "stage=draining outcome=completed reason=none elapsed_ms=500 audio_ms=350 queue_peak=3 ended_by=summary unknown_messages=2 schema_errors=1 stale_results=2 last_final_ms=1234 drain_ms=200",
        "stage=draining outcome=completed reason=none elapsed_ms=0 audio_ms=0 queue_peak=0 ended_by=close unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=1000 drain_ms=0",
        "stage=draining outcome=failed reason=unfinished elapsed_ms=0 audio_ms=0 queue_peak=0 failed=before_audio ended_by=close unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=1000 drain_ms=0",
        "stage=streaming outcome=failed reason=overlap elapsed_ms=0 audio_ms=0 queue_peak=0 failed=before_audio ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=2000 drain_ms=0",
        "stage=streaming outcome=failed reason=span_order elapsed_ms=0 audio_ms=0 queue_peak=0 failed=before_audio ended_by=none unknown_messages=0 schema_errors=0 stale_results=1 last_final_ms=1000 drain_ms=0",
        "stage=connecting outcome=failed reason=upgrade_failed elapsed_ms=0 audio_ms=0 queue_peak=0 failed=before_audio http_status=4xx ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
        "stage=connecting outcome=failed reason=key_refused elapsed_ms=0 audio_ms=0 queue_peak=0 failed=before_audio http_status=4xx ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
        "stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=100 queue_peak=1 failed=after_audio close_code=1008 ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
        "stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=100 queue_peak=1 failed=after_audio close_code=1011 ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
        "stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=100 queue_peak=1 failed=after_audio close_code=other ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
        "stage=streaming outcome=canceled reason=canceled elapsed_ms=0 audio_ms=0 queue_peak=0 ended_by=none unknown_messages=0 schema_errors=0 stale_results=0 last_final_ms=0 drain_ms=0",
    ];
    assert_eq!(records.len(), expected.len(), "one record for each session");
    // The adapter counts a repeat and a changed final in one place, and the first record holds a
    // repeat. The changed final is checked before it, so that a failure here is about that alone.
    let is_changed = |line: &&str| line.contains(" reason=span_order ");
    let changed = expected.iter().position(is_changed).unwrap();
    let line = format!("live_session provider=nova-3-live {}", expected[changed]);
    let holds = records[changed] == line;
    assert!(holds, "the record of the changed final has other values");
    for (at, (record, expected)) in records.iter().zip(expected).enumerate() {
        let expected = format!("live_session provider=nova-3-live {expected}");
        assert!(*record == expected, "record {at} has other values");
        let clean = is_clean(record) && !record.contains(PROVIDER_WORDS);
        assert!(clean, "record {at} repeats what it must not");
    }
}

/// The variants named, all of them: a missing one does not compile.
macro_rules! all {
    ($type:ident: $($name:ident),+ $(,)?) => {{
        let _ = |value: $type| match value {
            $($type::$name => (),)+
        };
        [$($type::$name),+]
    }};
}

/// The rows of a table in the architecture reference whose first cell is code, cell by cell.
fn table_rows(section: &str, heading: &str) -> Vec<Vec<String>> {
    let (_, table) = section.split_once(heading).unwrap();
    let rows = table
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with('|'));
    let cells = |row: &str| {
        let cells = row.trim_matches('|').split('|');
        cells
            .map(|cell| cell.trim().trim_matches('`').to_owned())
            .collect()
    };
    rows.filter(|row| row.starts_with("| `"))
        .map(cells)
        .collect()
}

/// The fields of these records, each with its kind and the providers whose line has it.
fn fields_of(records: &[String]) -> BTreeSet<(String, String, String)> {
    let mut printed = BTreeMap::<String, (&str, BTreeSet<&str>)>::new();
    for record in records {
        let fields = record.strip_prefix("live_session ").unwrap();
        let provider = if fields.starts_with("provider=scribe_v3_live ") {
            "Scribe v3"
        } else {
            "Nova-3"
        };
        for field in fields.split(' ') {
            let (name, value) = field.split_once('=').unwrap();
            // The one closed word that is all digits is a code, not a quantity.
            let kind = if value.parse::<u64>().is_err() || name == "close_code" {
                "closed word"
            } else if name.ends_with("_ms") {
                "duration"
            } else {
                "count"
            };
            let entry = printed
                .entry(name.to_owned())
                .or_insert((kind, BTreeSet::new()));
            assert_eq!(entry.0, kind, "{name} is of two kinds");
            entry.1.insert(provider);
        }
    }
    printed
        .into_iter()
        .map(|(name, (kind, providers))| {
            let line = match providers.len() {
                2 => "both",
                _ => providers.first().unwrap(),
            };
            (name, kind.to_owned(), line.to_owned())
        })
        .collect()
}

// Keep: the log line is closed words and numbers, and the tables in the architecture reference
// are the only place that says what they mean.
#[test]
fn the_architecture_reference_lists_exactly_the_fields_and_reasons_of_a_record() {
    if !is_alone(
        "diagnostics::the_architecture_reference_lists_exactly_the_fields_and_reasons_of_a_record",
    ) {
        return;
    }
    capture_records();
    run(end_scribe_sessions(true));
    run(end_deepgram_sessions());
    let mut records = std::mem::take(&mut *RECORDS.0.lock().unwrap());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/architecture.md");
    // Windows can check the file out with its own line ends.
    let docs = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    let (_, section) = docs.split_once("### Live session diagnostics\n").unwrap();
    let section = section.split("\n#").next().unwrap();
    let listed: BTreeSet<_> = table_rows(section, "| Field | Kind | Line | Meaning |")
        .into_iter()
        .map(|row| (row[0].clone(), row[1].clone(), row[2].clone()))
        .collect();
    assert_eq!(listed, fields_of(&records));

    let failures = all!(LiveFailure: Canceled, MissingKey, KeyChanged, KeyRefused, InvalidEndpoint,
        ConnectFailed, UpgradeFailed, UpgradeTimeout, Disconnected, ClosedByProvider, PongTimeout,
        CommitTimeout, WriteTimeout, DrainTimeout, Overflow, CaptureLost, Oversized, Malformed,
        SpanOrder, Overlap, ProviderFailed, Unfinished, Silence);
    // No session above ends in most of these ways, and a field may belong to one of them alone.
    let lines: Vec<_> = failures
        .into_iter()
        .map(Some)
        .chain([None])
        .map(|failure| {
            let record = LiveRecord {
                provider: LiveProvider::Nova3Live,
                stage: Stage::Draining,
                failure,
                elapsed_ms: 0,
                audio_ms: 0,
                queue_peak: 0,
                evidence: Some(Evidence {
                    report: LiveReport {
                        nova3: Some(Nova3Report::default()),
                        ..LiveReport::default()
                    },
                    audio_left: true,
                    upgrade_answered: None,
                    ended_by: Some(Ending::Summary),
                    closed_with: Some(diagnostics::CloseCode::Other),
                    drain_ms: 0,
                }),
            };
            record.to_string()
        })
        .collect();
    let reasons: BTreeSet<_> = lines
        .iter()
        .map(|line| {
            let (_, reason) = line.split_once(" reason=").unwrap();
            reason.split(' ').next().unwrap().to_owned()
        })
        .collect();
    records.extend(lines);
    assert_eq!(listed, fields_of(&records));
    let listed: BTreeSet<_> = table_rows(section, "| Reason | What happened |")
        .into_iter()
        .flat_map(|row| {
            let words = row[0]
                .split(", ")
                .map(|word| word.trim_matches('`').to_owned());
            words.collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(listed, reasons);
}

#[test]
fn nothing_the_session_can_print_holds_the_key_or_a_word() {
    let span = || Span {
        ordinal: 4,
        separator: " ",
        text: SPOKEN.into(),
    };
    let key: Arc<ResolvedKey> = Arc::new(KEY.into());
    let endpoint = Endpoint::new("wss://live.invalid", "/fixture?term=nebulosa").unwrap();
    let finished = LiveEvent::Finished {
        duration_ms: Some(1_500),
    };
    let mut printed = vec![
        format!("{:?}", span()),
        format!("{:?}", LiveEvent::Interim(span())),
        format!(
            "{:?}",
            LiveEvent::Committed {
                span: span(),
                acknowledges: true
            }
        ),
        format!("{:?} {:?}", LiveEvent::Refused, LiveEvent::Failed),
        format!("{:?} {:?}", LiveEvent::Overlap, finished),
        format!(
            "{:?}",
            LivePreview {
                text: SPOKEN.into(),
                committed: 8,
            }
        ),
        format!(
            "{:?}",
            LiveTranscript {
                text: SPOKEN.into(),
                key: key.reference(),
            }
        ),
        format!("{endpoint:?} {Malformed:?} {IngressClosed:?}"),
    ];
    for error in [SpanError::Order, SpanError::Limit] {
        printed.push(format!("{error:?} {}", LiveFailure::from(error)));
    }
    for error in [
        TransportError::Endpoint,
        TransportError::Connect,
        TransportError::KeyRefused,
        TransportError::Upgrade,
        TransportError::Disconnected,
        TransportError::Oversized,
        TransportError::Malformed,
    ] {
        printed.push(format!("{error:?} {}", LiveFailure::from(error)));
    }
    for (failure, reason) in REASONS {
        assert_eq!(failure.to_string(), reason);
        let record = LiveRecord {
            provider: LiveProvider::BinaryFixture,
            stage: Stage::Draining,
            failure: Some(failure),
            elapsed_ms: 12,
            audio_ms: 34,
            queue_peak: 56,
            evidence: None,
        };
        let line = record.to_string();
        let expected = if failure == LiveFailure::Canceled {
            "canceled"
        } else {
            "failed"
        };
        assert_eq!(
            line,
            format!("live_session provider=binary_fixture stage=draining outcome={expected} reason={reason} elapsed_ms=12 audio_ms=34 queue_peak=56")
        );
        printed.extend([line, format!("{record:?} {failure:?}")]);
    }
    for line in printed {
        for secret in [KEY, "nebulosa", "clave", "live.invalid"] {
            assert!(!line.contains(secret), "found in {}", line.len());
        }
    }
}
