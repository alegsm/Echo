//! ElevenLabs Scribe v3 Live: base64 audio inside JSON text, in segments that Echo commits. The
//! messages are the ones ElevenLabs documented on 2026-12-23. Where its text and its schema
//! disagree about a field, the adapter does without the field.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Url;
use serde::Serialize;
use serde_json::Value;

#[cfg(test)]
use super::transport::Connection;
use super::{
    pcm16le, Frame, KeepAlive, LiveAdapter, LiveEvent, LiveProvider, LiveReport, Malformed,
    PeriodicCommit, Span, StopActions, Tail, SAMPLE_RATE,
};
use crate::providers::{sensitive_header, two_letter_code, ProviderError, ProviderId};
use crate::storage::HostedUsage;

const ORIGIN: &str = "wss://api.elevenlabs.io";
const PATH: &str = "/v1/speech-to-text/realtime";
/// What Echo asks for, and what History names as the model of the text.
pub(crate) const MODEL: &str = "scribe_v3_live";
const KEYTERMS: &str = "keyterms";
const MAX_KEYTERMS: usize = 100;
/// Unicode characters of all terms together.
const MAX_KEYTERM_CHARS: usize = 1_000;
/// ElevenLabs documents no longest address, so Echo sets its own. It covers every parameter.
const MAX_URL_BYTES: usize = 8_192;

/// What the settings ask of Scribe v3 Live. It can hold Phrasebook terms, so it has no `Debug`.
pub(crate) struct ScribeOptions<'a> {
    /// The saved tag of Fixed recognition.
    pub language: Option<&'a str>,
    /// The favorites of Dynamic recognition in order. Another mode passes none.
    pub favorites: &'a [String],
    /// The normalized Phrasebook in saved order.
    pub phrasebook: &'a [String],
    pub remove_fillers: bool,
}

impl<'a> ScribeOptions<'a> {
    /// The terms that are sent. The newest is offered first, one that does not fit is skipped,
    /// and the rest keep the saved order.
    pub(crate) fn keyterms(&self) -> Vec<&'a str> {
        let mut characters = MAX_KEYTERM_CHARS;
        let mut bytes = MAX_URL_BYTES.saturating_sub(self.url_without_keyterms().as_str().len());
        let mut fits = |term: &str| {
            let left = characters.checked_sub(term.chars().count());
            let Some(left) = left.zip(bytes.checked_sub(encoded_keyterm(term))) else {
                return false;
            };
            (characters, bytes) = left;
            true
        };
        let mut kept: Vec<_> = self
            .phrasebook
            .iter()
            .map(String::as_str)
            .rev()
            .filter(|term| fits(term))
            .take(MAX_KEYTERMS)
            .collect();
        kept.reverse();
        kept
    }

    fn url(&self) -> Url {
        let mut url = self.url_without_keyterms();
        for term in self.keyterms() {
            url.query_pairs_mut().append_pair(KEYTERMS, term);
        }
        url
    }

    fn url_without_keyterms(&self) -> Url {
        let codes: Vec<_> = match self.language {
            Some(tag) => two_letter_code(tag).into_iter().collect(),
            None => {
                let codes = self.favorites.iter();
                codes.filter_map(|tag| two_letter_code(tag)).collect()
            }
        };
        let mut url = endpoint();
        let mut query = url.query_pairs_mut();
        query
            .append_pair("model_id", MODEL)
            .append_pair("audio_format", "pcm_16000")
            .append_pair("commit_strategy", "manual");
        // Without a language Scribe detects it.
        if let Some((main, others)) = codes.split_first() {
            query.append_pair("language_code", main);
            for code in others {
                query.append_pair("secondary_languages", code);
            }
            if !others.is_empty() {
                query.append_pair("multilang_mode", "true");
            }
        }
        if self.remove_fillers {
            query.append_pair("no_verbatim", "true");
        }
        drop(query);
        url
    }
}

fn endpoint() -> Url {
    Url::parse(&format!("{ORIGIN}{PATH}")).expect("the compiled address is a URL")
}

/// How many bytes `term` adds to an address, its separator and name included.
fn encoded_keyterm(term: &str) -> usize {
    let mut url = endpoint();
    let without = url.as_str().len();
    url.query_pairs_mut().append_pair(KEYTERMS, term);
    url.as_str().len() - without
}

#[derive(Serialize)]
struct InputAudioChunk {
    message_type: &'static str,
    audio_base_64: String,
    commit: bool,
    sample_rate: u32,
}

fn chunk(audio: &[u8], commit: bool) -> Frame {
    let chunk = InputAudioChunk {
        message_type: "input_audio_chunk",
        audio_base_64: STANDARD.encode(audio),
        commit,
        sample_rate: SAMPLE_RATE,
    };
    Frame::Text(serde_json::to_string(&chunk).expect("a chunk has only plain fields"))
}

/// The errors ElevenLabs documents. The provider's own words about one are never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScribeError {
    Other,
    Auth,
    QuotaExceeded,
    CommitThrottled,
    UnacceptedTerms,
    RateLimited,
    QueueOverflow,
    ResourceExhausted,
    SessionTimeLimitExceeded,
    Input,
    InvalidRequest,
    ChunkSizeExceeded,
    InsufficientAudioActivity,
    Transcriber,
}

impl ScribeError {
    const ALL: [Self; 14] = [
        Self::Other,
        Self::Auth,
        Self::QuotaExceeded,
        Self::CommitThrottled,
        Self::UnacceptedTerms,
        Self::RateLimited,
        Self::QueueOverflow,
        Self::ResourceExhausted,
        Self::SessionTimeLimitExceeded,
        Self::Input,
        Self::InvalidRequest,
        Self::ChunkSizeExceeded,
        Self::InsufficientAudioActivity,
        Self::Transcriber,
    ];

    /// The message type that announces the error.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Other => "error",
            Self::Auth => "auth_error",
            Self::QuotaExceeded => "quota_exceeded",
            Self::CommitThrottled => "commit_throttled",
            Self::UnacceptedTerms => "unaccepted_terms",
            Self::RateLimited => "rate_limited",
            Self::QueueOverflow => "queue_overflow",
            Self::ResourceExhausted => "resource_exhausted",
            Self::SessionTimeLimitExceeded => "session_time_limit_exceeded",
            Self::Input => "input_error",
            Self::InvalidRequest => "invalid_request",
            Self::ChunkSizeExceeded => "chunk_size_exceeded",
            Self::InsufficientAudioActivity => "insufficient_audio_activity",
            Self::Transcriber => "transcriber_error",
        }
    }

    fn documented(message_type: &str) -> Option<Self> {
        let mut all = Self::ALL.into_iter();
        all.find(|error| error.as_str() == message_type)
    }
}

/// Refuses a field of another type than the documented one. It may be absent. Echo checks only the
/// fields whose type in a response ElevenLabs documents, and ignores every other field.
fn check_optional(
    object: &Value,
    field: &str,
    is_documented: fn(&Value) -> bool,
) -> Result<(), Malformed> {
    let accepted = object.get(field).is_none_or(is_documented);
    accepted.then_some(()).ok_or(Malformed)
}

pub(crate) struct ScribeLive {
    path_and_query: String,
    usage: HostedUsage,
    /// The number of the segment that Scribe is still revising.
    segment: usize,
    report: LiveReport,
    /// Where a test listens. A build without tests knows only `ORIGIN`.
    #[cfg(test)]
    pub origin: &'static str,
    #[cfg(test)]
    pub opened: Option<Box<dyn Connection>>,
}

impl ScribeLive {
    pub(crate) fn new(options: &ScribeOptions) -> Self {
        let url = options.url();
        let count = |name| url.query_pairs().filter(|(key, _)| key == name).count();
        Self {
            path_and_query: url.as_str()[ORIGIN.len()..].to_owned(),
            usage: HostedUsage {
                multilingual: Some(count("multilang_mode") > 0),
                remove_fillers: Some(count("no_verbatim") > 0),
                terms: Some(count(KEYTERMS)),
                ..HostedUsage::new(ProviderId::ElevenLabsScribeV3)
            },
            segment: 0,
            report: LiveReport::default(),
            #[cfg(test)]
            origin: ORIGIN,
            #[cfg(test)]
            opened: None,
        }
    }

    fn span(&self, text: &str) -> Span {
        Span {
            ordinal: self.segment,
            separator: " ",
            text: text.trim().to_owned(),
        }
    }
}

impl LiveAdapter for ScribeLive {
    fn provider(&self) -> LiveProvider {
        LiveProvider::ScribeV3Live
    }

    #[cfg(not(test))]
    fn origin(&self) -> &'static str {
        ORIGIN
    }

    #[cfg(test)]
    fn origin(&self) -> &'static str {
        self.origin
    }

    #[cfg(test)]
    fn opened(&mut self) -> Option<Box<dyn Connection>> {
        self.opened.take()
    }

    fn path_and_query(&self) -> String {
        self.path_and_query.clone()
    }

    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        let name = HeaderName::from_static("xi-api-key");
        Ok((name, sensitive_header(key)?))
    }

    fn audio(&self, samples: &[i16]) -> Frame {
        chunk(&pcm16le(samples), false)
    }

    fn tail(&self) -> Tail {
        Tail::Exact
    }

    fn audio_gap(&self) -> Option<Duration> {
        None
    }

    /// Scribe numbers no segment and does not say what a commit answers. So the order of the
    /// messages gives the number, and `requested` says whether a segment is eligible as the answer.
    /// One that is not counts as unsolicited. Scribe may have committed it on its own, but it can
    /// also be a genuine answer: a commit can be delivered before the flush Echo observed.
    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        let message: Value = serde_json::from_str(message).map_err(|_| Malformed)?;
        let required = |field: &str| message[field].as_str().ok_or(Malformed);
        match required("message_type")? {
            "partial_transcript" => {
                let span = self.span(required("text")?);
                return Ok(Some(LiveEvent::Interim(span)));
            }
            "committed_transcript" => {
                let span = self.span(required("text")?);
                self.segment += 1;
                if !requested {
                    let count = &mut self.report.unsolicited_commits;
                    *count = count.saturating_add(1);
                }
                return Ok(Some(LiveEvent::Committed {
                    span,
                    acknowledges: requested,
                }));
            }
            "session_started" => {
                required("session_id")?;
                message["config"].as_object().ok_or(Malformed)?;
                check_optional(&message["config"], "commit_strategy", Value::is_string)?;
            }
            // It repeats the committed text before it.
            "committed_transcript_with_timestamps" => {
                required("text")?;
                check_optional(&message, "language_code", |code| {
                    code.is_null() || code.is_string()
                })?;
                check_optional(&message, "words", |words| {
                    words.is_null() || words.is_array()
                })?;
            }
            "warning" => {
                required("warning")?;
            }
            other => {
                if let Some(error) = ScribeError::documented(other) {
                    required("error")?;
                    self.report.provider_error = Some(error);
                    return Ok(Some(match error {
                        ScribeError::Auth => LiveEvent::Refused,
                        _ => LiveEvent::Failed,
                    }));
                }
                let count = &mut self.report.unknown_messages;
                *count = count.saturating_add(1);
            }
        }
        Ok(None)
    }

    fn keep_alive(&self) -> Option<KeepAlive> {
        // The provider closes after 15 s without a message, but the microphone never pauses.
        None
    }

    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        Some(PeriodicCommit {
            audio: Duration::from_secs(25),
            frame: chunk(&[], true),
            // Scribe documents a commit of its own after about 36 s of audio. At most 30 s are
            // uncommitted while each answer Echo accepts belongs to the commit it is taken for.
            unanswered: Some(Duration::from_secs(5)),
        })
    }

    fn stop(&self) -> StopActions {
        StopActions {
            quiet: Duration::from_millis(500),
            finish: chunk(&[], true),
            end: None,
            clean_close_ends: false,
        }
    }

    fn usage(&self) -> (&'static str, HostedUsage) {
        (MODEL, self.usage)
    }

    fn report(&self) -> Option<LiveReport> {
        Some(self.report)
    }
}

#[cfg(test)]
mod tests;
