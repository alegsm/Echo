//! Two adapters for the loopback tests, one for each documented protocol shape. The message
//! names come from the providers' documentation. Every field that starts with `fixture_`, both
//! paths, both credential headers and the span numbers are invented here. They are not the
//! providers' and an adapter for a real provider must not copy them.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION};
use serde_json::{json, Value};

use super::transport::Connection;
use super::{
    pcm16le, Frame, KeepAlive, LiveAdapter, LiveEvent, LiveProvider, LiveReport, Malformed,
    PeriodicCommit, Span, StopActions, Tail,
};
use crate::providers::{sensitive_header, ProviderError, ProviderId};
use crate::storage::HostedUsage;

/// Base64 audio inside JSON text, committed by the client.
pub(crate) struct JsonFixture {
    pub origin: &'static str,
    pub opened: Option<Box<dyn Connection>>,
}

/// Binary audio, with results the provider finalizes itself.
pub(crate) struct BinaryFixture {
    pub origin: &'static str,
    pub opened: Option<Box<dyn Connection>>,
}

/// Both stand in for Nova-3 Live, which the app around them was told to use.
fn usage() -> (&'static str, HostedUsage) {
    let hosted = HostedUsage {
        multilingual: Some(true),
        training_opt_out: Some(true),
        terms: Some(1),
        ..HostedUsage::new(ProviderId::DeepgramNova3)
    };
    (super::deepgram::MODEL, hosted)
}

fn commit(commit: bool, audio: &[u8]) -> Frame {
    Frame::Text(
        json!({
            "message_type": "input_audio_chunk",
            "fixture_audio": STANDARD.encode(audio),
            "commit": commit,
        })
        .to_string(),
    )
}

fn control(name: &str) -> Frame {
    Frame::Text(json!({ "type": name }).to_string())
}

fn parsed(message: &str) -> Result<Value, Malformed> {
    serde_json::from_str(message).map_err(|_| Malformed)
}

fn span(message: &Value) -> Result<Span, Malformed> {
    let ordinal = message["fixture_span"].as_u64().ok_or(Malformed)?;
    Ok(Span {
        ordinal: usize::try_from(ordinal).map_err(|_| Malformed)?,
        separator: " ",
        text: message["fixture_text"]
            .as_str()
            .ok_or(Malformed)?
            .trim()
            .to_owned(),
    })
}

impl LiveAdapter for JsonFixture {
    fn provider(&self) -> LiveProvider {
        LiveProvider::JsonFixture
    }

    fn origin(&self) -> &'static str {
        self.origin
    }

    fn opened(&mut self) -> Option<Box<dyn Connection>> {
        self.opened.take()
    }

    fn path_and_query(&self) -> String {
        "/fixture/json?fixture_term=nebulosa".into()
    }

    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        let name = HeaderName::from_static("x-fixture-key");
        Ok((name, sensitive_header(key)?))
    }

    fn audio(&self, samples: &[i16]) -> Frame {
        commit(false, &pcm16le(samples))
    }

    fn tail(&self) -> Tail {
        Tail::Padded
    }

    fn audio_gap(&self) -> Option<Duration> {
        None
    }

    fn decode(&mut self, message: &str, _requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        let message = parsed(message)?;
        Ok(match message["message_type"].as_str().ok_or(Malformed)? {
            "fixture_partial" => Some(LiveEvent::Interim(span(&message)?)),
            "committed_transcript" => Some(LiveEvent::Committed {
                span: span(&message)?,
                acknowledges: true,
            }),
            "fixture_refused" => Some(LiveEvent::Refused),
            "fixture_failed" => Some(LiveEvent::Failed),
            _ => None,
        })
    }

    fn keep_alive(&self) -> Option<KeepAlive> {
        None
    }

    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        Some(PeriodicCommit {
            audio: Duration::from_secs(25),
            frame: commit(true, &[]),
            unanswered: None,
        })
    }

    fn stop(&self) -> StopActions {
        StopActions {
            quiet: Duration::from_millis(500),
            finish: commit(true, &[]),
            end: None,
            clean_close_ends: false,
        }
    }

    fn usage(&self) -> (&'static str, HostedUsage) {
        usage()
    }

    fn report(&self) -> Option<LiveReport> {
        None
    }
}

impl LiveAdapter for BinaryFixture {
    fn provider(&self) -> LiveProvider {
        LiveProvider::BinaryFixture
    }

    fn origin(&self) -> &'static str {
        self.origin
    }

    fn opened(&mut self) -> Option<Box<dyn Connection>> {
        self.opened.take()
    }

    fn path_and_query(&self) -> String {
        "/fixture/binary?fixture_term=nebulosa".into()
    }

    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        Ok((AUTHORIZATION, sensitive_header(&format!("Fixture {key}"))?))
    }

    fn audio(&self, samples: &[i16]) -> Frame {
        Frame::Binary(pcm16le(samples))
    }

    fn tail(&self) -> Tail {
        Tail::Padded
    }

    fn audio_gap(&self) -> Option<Duration> {
        None
    }

    /// `is_final` alone makes text final. `speech_final` says only that the speaker paused.
    fn decode(&mut self, message: &str, _requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        let message = parsed(message)?;
        match message["type"].as_str().ok_or(Malformed)? {
            "fixture_refused" => return Ok(Some(LiveEvent::Refused)),
            "fixture_failed" => return Ok(Some(LiveEvent::Failed)),
            "fixture_results" => {}
            _ => return Ok(None),
        }
        let span = span(&message)?;
        Ok(Some(if message["is_final"].as_bool().ok_or(Malformed)? {
            LiveEvent::Committed {
                span,
                acknowledges: message["from_finalize"] == true,
            }
        } else {
            LiveEvent::Interim(span)
        }))
    }

    fn keep_alive(&self) -> Option<KeepAlive> {
        Some(KeepAlive {
            idle: Duration::from_secs(4),
            frame: control("KeepAlive"),
        })
    }

    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        None
    }

    fn stop(&self) -> StopActions {
        StopActions {
            quiet: Duration::ZERO,
            finish: control("Finalize"),
            end: Some(control("CloseStream")),
            clean_close_ends: false,
        }
    }

    fn usage(&self) -> (&'static str, HostedUsage) {
        usage()
    }

    fn report(&self) -> Option<LiveReport> {
        None
    }
}
