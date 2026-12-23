use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::super::diagnostics::{LiveRecord, Stage};
use super::super::{IngressClosed, LiveFailure, LivePreview, LiveTranscript};
use super::harness::*;
use crate::providers::live::transport::{Endpoint, TransportError};
use crate::providers::live::{LiveEvent, LiveProvider, Malformed, Span};
use crate::services::credentials::polish::ResolvedKey;
use crate::test_support::clear_child_environment;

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

// The log facade accepts one logger per process, so this runs in a child process.
#[test]
fn each_session_logs_one_record_without_the_key_or_a_word() {
    const CHILD: &str = "ECHO_TEST_LIVE_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let name = "services::dictation::live::tests::diagnostics::each_session_logs_one_record_without_the_key_or_a_word";
        let status = clear_child_environment(&mut command)
            .env(CHILD, "1")
            .args(["--exact", name, "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    struct Records(Mutex<Vec<(log::Level, String)>>);
    static RECORDS: Records = Records(Mutex::new(Vec::new()));
    impl log::Log for Records {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            let line = record.args().to_string();
            self.0.lock().unwrap().push((record.level(), line));
        }
        fn flush(&self) {}
    }
    log::set_logger(&RECORDS).unwrap();
    // More than any build of Echo asks for, so that only the crate features hold back trace.
    log::set_max_level(log::LevelFilter::Trace);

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
        assert_eq!(text(live.session.finished().await), SPOKEN);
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

    let records = RECORDS.0.lock().unwrap().clone();
    let visible: Vec<_> = records
        .iter()
        .filter(|(level, _)| *level <= log::Level::Info)
        .map(|(_, line)| line.as_str())
        .collect();
    assert_eq!(
        visible,
        [
            "live_session provider=json_fixture stage=draining outcome=completed reason=none elapsed_ms=1200 audio_ms=300 queue_peak=3",
            "live_session provider=binary_fixture stage=streaming outcome=failed reason=closed_by_provider elapsed_ms=0 audio_ms=0 queue_peak=0",
            "live_session provider=binary_fixture stage=connecting outcome=failed reason=key_refused elapsed_ms=0 audio_ms=0 queue_peak=7",
            "live_session provider=json_fixture stage=draining outcome=canceled reason=canceled elapsed_ms=300 audio_ms=0 queue_peak=0",
        ]
    );
    assert!(records.iter().all(|(level, _)| *level < log::Level::Trace));
    let debug = records.iter().any(|(level, _)| *level == log::Level::Debug);
    assert!(
        debug,
        "the socket library's own records must reach this logger"
    );
    for (level, line) in &records {
        assert!(!line.contains(KEY), "a {level} record holds the key");
    }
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
    for error in [
        TransportError::Endpoint,
        TransportError::Connect,
        TransportError::KeyRefused,
        TransportError::Upgrade,
        TransportError::Disconnected,
        TransportError::Oversized,
        TransportError::Malformed,
    ] {
        printed.push(format!("{error:?}"));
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
