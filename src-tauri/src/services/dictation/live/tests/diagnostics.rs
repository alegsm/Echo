use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::diagnostics::{LiveRecord, Stage};
use super::super::{
    IngressClosed, LiveFailure, LivePreview, LiveSession, LiveTranscript, SpanError,
};
use super::harness::*;
use crate::providers::live::transport::{Endpoint, TransportError};
use crate::providers::live::{LiveEvent, LiveProvider, Malformed, Span};
use crate::services::credentials::polish::ResolvedKey;

const SPOKEN: &str = "la clave es nebulosa";

/// Every way a session can fail, with the word its record gives for it.
const REASONS: [(LiveFailure, &str); 21] = [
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
    (LiveFailure::ProviderFailed, "provider_failed"),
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
            let preview = freeze(&live.session);
            let code = CloseCode::Policy;
            let reason = format!("{KEY}: {SPOKEN}").into();
            peer.send(Message::Close(Some(CloseFrame { code, reason })))
                .await;
            let finished = live.session.finished().await;
            preview.assert_unchanged();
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
        let upgrade = live.listener.accept().await;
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
    assert!(records.iter().all(|line| is_clean(line)));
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
