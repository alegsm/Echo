//! Trusted speech-to-text provider boundary.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{RequestBuilder, Response, StatusCode};

use crate::services::dictation::hosted_wait::{Waiting, HOSTED_TIMEOUT};
use crate::services::dictation::usage::RecordingUsage;
use crate::storage::{HostedUsage, UsagePurpose, UsageReport};

pub mod deepgram;
pub mod elevenlabs;
pub mod groq;
pub(crate) mod keys;
pub(crate) mod live;
pub mod openai;
pub(crate) mod retired;

const MAX_PROVIDER_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    http_client_builder().build()
}

fn http_client_builder() -> reqwest::ClientBuilder {
    let settings = http_client_settings();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .no_proxy()
        .connect_timeout(settings.connect_timeout)
        .timeout(settings.timeout)
}

/// For a recording with a local fallback. A request that fails goes to the local model, so the
/// client may not send it again by itself. Connections may still be reused: a kept one that the
/// provider had already closed is replaced only when no byte of the request was written to it.
pub(crate) fn single_attempt_builder() -> reqwest::ClientBuilder {
    http_client_builder().retry(reqwest::retry::never())
}

struct HttpClientSettings {
    connect_timeout: Duration,
    timeout: Duration,
}

fn http_client_settings() -> HttpClientSettings {
    HttpClientSettings {
        connect_timeout: Duration::from_secs(10),
        timeout: HOSTED_TIMEOUT,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderId {
    GroqWhisperTurbo,
    OpenAiTranscribe,
    ElevenLabsScribeV3,
    DeepgramNova3,
}

impl ProviderId {
    pub const ALL: [Self; 4] = [
        Self::GroqWhisperTurbo,
        Self::OpenAiTranscribe,
        Self::ElevenLabsScribeV3,
        Self::DeepgramNova3,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GroqWhisperTurbo => "groq-whisper-turbo",
            Self::OpenAiTranscribe => "openai-gpt-4o-mini-transcribe",
            Self::ElevenLabsScribeV3 => "elevenlabs-scribe-v3",
            Self::DeepgramNova3 => "deepgram-nova-3",
        }
    }

    /// The account of every current model.
    pub fn accounts() -> impl Iterator<Item = &'static str> {
        Self::ALL.into_iter().map(Self::account)
    }

    pub(crate) const fn reports_edge_confidence(self) -> bool {
        matches!(self, Self::GroqWhisperTurbo)
    }

    const fn transcript_pointer(self) -> &'static str {
        match self {
            Self::DeepgramNova3 => "/results/channels/0/alternatives/0/transcript",
            _ => "/text",
        }
    }

    const fn origin(self) -> &'static str {
        match self {
            Self::GroqWhisperTurbo => groq::TRANSCRIPTIONS_URL,
            Self::OpenAiTranscribe => openai::ORIGIN,
            Self::ElevenLabsScribeV3 => elevenlabs::ORIGIN,
            Self::DeepgramNova3 => deepgram::ORIGIN,
        }
    }

    pub const fn model(self) -> &'static str {
        match self {
            Self::GroqWhisperTurbo => "whisper-large-v3-turbo",
            Self::OpenAiTranscribe => "gpt-transcribe",
            Self::ElevenLabsScribeV3 => "scribe_v3",
            Self::DeepgramNova3 => "nova-3",
        }
    }
}

impl TryFrom<&str> for ProviderId {
    type Error = ProviderError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "groq-whisper-turbo" => Ok(Self::GroqWhisperTurbo),
            "openai-gpt-4o-mini-transcribe" => Ok(Self::OpenAiTranscribe),
            "elevenlabs-scribe-v3" => Ok(Self::ElevenLabsScribeV3),
            "deepgram-nova-3" => Ok(Self::DeepgramNova3),
            _ => Err(ProviderError::unsupported_provider()),
        }
    }
}

/// What the user chose about how a provider treats the audio. Each field reaches only the
/// models that document it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestOptions {
    /// Scribe v3 leaves out filler words and false starts.
    pub remove_fillers: bool,
    /// Deepgram keeps the audio out of model training.
    pub training_opt_out: bool,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            remove_fillers: true,
            training_opt_out: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TranscriptionRequest {
    pub audio: Arc<[u8]>,
    pub mime_type: String,
    pub file_name: String,
    pub language: Option<String>,
    pub dynamic_languages: Vec<String>,
    pub prompt: Option<String>,
    pub keyterms: Vec<String>,
    pub options: RequestOptions,
    /// Debug log is on: providers may write numeric diagnostics, never transcript text.
    pub diagnostics: bool,
}

pub(super) struct VocabularyRules {
    pub max_terms: usize,
    pub max_chars: usize,
    pub max_words: usize,
    pub forbidden: &'static [char],
}

pub(super) fn vocabulary<'a>(
    terms: &'a [String],
    rules: &'a VocabularyRules,
) -> impl Iterator<Item = &'a str> {
    terms
        .iter()
        .map(String::as_str)
        .filter(|term| {
            term.chars().count() <= rules.max_chars
                && term.split_whitespace().count() <= rules.max_words
                && !term.contains(rules.forbidden)
        })
        .take(rules.max_terms)
}

/// Chooses terms for a model that cannot take the whole Phrasebook. The newest term is
/// offered first, so a term just added takes effect; one that does not fit is skipped. The
/// result keeps the saved order.
fn newest_that_fit<'a>(
    terms: &[&'a str],
    budget: usize,
    cost: impl Fn(&str) -> usize,
) -> Vec<&'a str> {
    let mut left = budget;
    let mut kept: Vec<_> = terms
        .iter()
        .rev()
        .copied()
        .filter(|term| {
            let rest = left.checked_sub(cost(term));
            left = rest.unwrap_or(left);
            rest.is_some()
        })
        .collect();
    kept.reverse();
    kept
}

/// The beginning of `text` that costs at most `budget`, cut at the last space that fits. The
/// cut falls at a character boundary instead when there is no space, or when the last space
/// would drop more than half of what fits, as in text written without spaces.
fn leading_text(text: &str, budget: usize, cost: impl Fn(&str) -> usize) -> &str {
    let mut left = budget;
    for (at, character) in text.char_indices() {
        let end = at + character.len_utf8();
        let Some(rest) = left.checked_sub(cost(&text[at..end])) else {
            // `end` includes the first character that does not fit: if that is the space
            // after a word, the whole word stays.
            return match text[..end].rfind(char::is_whitespace) {
                Some(space) if space >= at / 2 => text[..space].trim_end(),
                _ => &text[..at],
            };
        };
        left = rest;
    }
    text
}

/// What a model receives of the saved vocabulary and custom prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VocabularyFit {
    pub sent: usize,
    pub prompt_cut: bool,
}

pub(crate) fn vocabulary_fit(
    provider_id: ProviderId,
    custom_prompt: Option<&str>,
    terms: &[String],
) -> VocabularyFit {
    let (sent, prompt_cut) = match provider_id {
        ProviderId::GroqWhisperTurbo => {
            // Groq's English sentence never takes room from terms or prompt, so the
            // language does not change either answer.
            let prompt = groq::prompt(custom_prompt, terms, false);
            (prompt.terms, prompt.cut)
        }
        ProviderId::OpenAiTranscribe => (
            openai::keywords(terms).len(),
            openai::prompt(custom_prompt) != non_empty(custom_prompt),
        ),
        ProviderId::DeepgramNova3 => (deepgram::keyterms(terms).len(), false),
        ProviderId::ElevenLabsScribeV3 => (
            vocabulary(terms, &elevenlabs::VOCABULARY_RULES).count(),
            false,
        ),
    };
    VocabularyFit { sent, prompt_cut }
}

/// Trims a saved text value and treats blank as absent.
pub(super) fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// The two-letter primary subtag of a saved language ("pt-BR" -> "pt"). `None` for tags
/// without one: no adapter may substitute English, because providers detect the spoken
/// language when none is sent.
fn primary_subtag(tag: &str) -> Option<&str> {
    let primary = tag.split_once('-').map_or(tag, |(primary, _)| primary);
    (primary.len() == 2 && primary.bytes().all(|ch| ch.is_ascii_alphabetic())).then_some(primary)
}

/// The language code Groq, OpenAI and Scribe v3 receive for a saved tag. They publish no
/// list of supported codes, so a tag outside Echo's ten languages is sent as well; a filter
/// here would leave those tags to detection instead.
fn two_letter_code(tag: &str) -> Option<String> {
    primary_subtag(tag).map(str::to_ascii_lowercase)
}

/// The entry of a provider's documented code list that serves `tag`, ignoring case.
/// Trailing subtags are dropped until one matches ("es-MX" -> "es"). An unsupported code
/// makes a provider reject the whole request, so `None` must be left out.
fn documented_code(tag: &str, codes: &[&'static str]) -> Option<&'static str> {
    let mut tag = tag;
    loop {
        if let Some(code) = codes.iter().find(|code| code.eq_ignore_ascii_case(tag)) {
            return Some(code);
        }
        tag = tag.rsplit_once('-')?.0;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptionResult {
    pub transcript: String,
    pub provider_id: Option<ProviderId>,
    pub provider_model: &'static str,
    pub provider_ms: u128,
    pub edges: Option<TranscriptionEdges>,
}

/// Native-only confidence at the two edges of a chunk. Never sent to the renderer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SegmentConfidence {
    pub avg_logprob: f64,
    pub no_speech_prob: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TranscriptionEdges {
    pub first: Option<SegmentConfidence>,
    pub last: Option<SegmentConfidence>,
}

impl TranscriptionResult {
    pub(crate) fn usable_repair(&self) -> bool {
        !self.transcript.trim().is_empty()
            && (!self
                .provider_id
                .is_some_and(|id| id.reports_edge_confidence())
                || self
                    .edges
                    .is_some_and(|edges| edges.first.is_some() && edges.last.is_some()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderErrorCode {
    UnsupportedProvider,
    MissingCredential,
    CredentialRejected,
    InvalidAudio,
    Timeout,
    RequestFailed,
    InvalidResponse,
    EmptyTranscript,
    LowConfidence,
    Silence,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    pub code: ProviderErrorCode,
    message: &'static str,
}

impl ProviderError {
    pub const fn new(code: ProviderErrorCode, message: &'static str) -> Self {
        Self { code, message }
    }

    pub const fn unsupported_provider() -> Self {
        Self::new(
            ProviderErrorCode::UnsupportedProvider,
            "Unsupported transcription provider.",
        )
    }

    pub const fn missing_credential() -> Self {
        Self::new(
            ProviderErrorCode::MissingCredential,
            "Add and verify an API key for the selected provider before recording.",
        )
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for ProviderError {}

/// The recording that a request belongs to, and which part of it the request carries.
pub(crate) type Measured<'a> = (&'a RecordingUsage, UsagePurpose);

/// A request ready to be sent, and what it carries as counts and choices. The request can hold
/// Phrasebook terms, so this has no `Debug`.
pub(super) struct ProviderRequest {
    pub request: RequestBuilder,
    /// The audio in it, or `None` when its layout is unknown.
    pub samples: Option<u64>,
    pub usage: HostedUsage,
}

/// Checks a key. It belongs to no recording, so it is not measured.
pub async fn transcribe(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
) -> Result<TranscriptionResult, ProviderError> {
    let verdict = VerdictMode::Strict;
    transcribe_with_verdict(client, provider_id, request, api_key, verdict, None).await
}

/// Sends a repair or a whole recording.
pub(crate) async fn transcribe_strict(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    measured: Measured<'_>,
) -> Result<TranscriptionResult, ProviderError> {
    let verdict = VerdictMode::Strict;
    transcribe_with_verdict(
        client,
        provider_id,
        request,
        api_key,
        verdict,
        Some(measured),
    )
    .await
}

pub(crate) async fn transcribe_segment(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    measured: Measured<'_>,
) -> Result<TranscriptionResult, ProviderError> {
    let origin = provider_id.origin();
    send_segment(client, provider_id, request, api_key, origin, measured).await
}

/// `origin` is apart from [`transcribe_segment`] so tests can answer on loopback.
pub(crate) async fn send_segment(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
    measured: Measured<'_>,
) -> Result<TranscriptionResult, ProviderError> {
    let verdict = VerdictMode::CaptureSegment;
    let measured = Some(measured);
    send_with_verdict(
        client,
        provider_id,
        request,
        api_key,
        origin,
        verdict,
        measured,
    )
    .await
}

/// Sends one piece of a recording with a local fallback.
pub(crate) async fn transcribe_once(
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    measured: Measured<'_>,
) -> Result<TranscriptionResult, ProviderError> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    let client = match CLIENT.get() {
        Some(client) => client,
        None => {
            let built = single_attempt_builder()
                .build()
                .map_err(|_| request_failed())?;
            CLIENT.get_or_init(|| built)
        }
    };
    let origin = provider_id.origin();
    send_once(client, provider_id, request, api_key, origin, measured).await
}

/// `client` and `origin` are apart from [`transcribe_once`] so tests can answer on loopback.
pub(crate) async fn send_once(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
    measured: Measured<'_>,
) -> Result<TranscriptionResult, ProviderError> {
    if api_key.trim().is_empty() {
        return Err(ProviderError::missing_credential());
    }
    let started_at = Instant::now();
    let provider_request = build_request(provider_id, client, request, api_key, origin)?;
    let payload = exchange(provider_id, provider_request, Some(measured)).await?;
    // A reply without a transcript field is unreadable, not silent: the local model could still
    // hear the piece.
    if transcript_field(provider_id, &payload).is_none() {
        return Err(invalid_response());
    }
    let verdict = VerdictMode::CaptureSegment;
    transcription(provider_id, &payload, request, started_at, verdict)
}

#[derive(Clone, Copy)]
pub(super) enum VerdictMode {
    Strict,
    CaptureSegment,
}

async fn transcribe_with_verdict(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    verdict: VerdictMode,
    measured: Option<Measured<'_>>,
) -> Result<TranscriptionResult, ProviderError> {
    let origin = provider_id.origin();
    send_with_verdict(
        client,
        provider_id,
        request,
        api_key,
        origin,
        verdict,
        measured,
    )
    .await
}

async fn send_with_verdict(
    client: &reqwest::Client,
    provider_id: ProviderId,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
    verdict: VerdictMode,
    measured: Option<Measured<'_>>,
) -> Result<TranscriptionResult, ProviderError> {
    if api_key.trim().is_empty() {
        return Err(ProviderError::missing_credential());
    }

    let started_at = Instant::now();
    let provider_request = build_request(provider_id, client, request, api_key, origin)?;
    execute_with_verdict(
        provider_id,
        provider_request,
        request,
        started_at,
        verdict,
        measured,
    )
    .await
}

fn build_request(
    provider_id: ProviderId,
    client: &reqwest::Client,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
) -> Result<ProviderRequest, ProviderError> {
    match provider_id {
        ProviderId::GroqWhisperTurbo => groq::build_request(client, request, api_key, origin),
        ProviderId::OpenAiTranscribe => openai::build_request(client, request, api_key, origin),
        ProviderId::ElevenLabsScribeV3 => {
            elevenlabs::build_request(client, request, api_key, origin)
        }
        ProviderId::DeepgramNova3 => deepgram::build_request(client, request, api_key, origin),
    }
}

/// Builds a credential header value that reqwest redacts from its Debug output,
/// matching what `bearer_auth` does for the Bearer providers. A key that cannot be a
/// header value fails as a request failure, as it does at send time on those providers.
pub(super) fn sensitive_header(value: &str) -> Result<reqwest::header::HeaderValue, ProviderError> {
    let mut header = reqwest::header::HeaderValue::from_str(value).map_err(|_| request_failed())?;
    header.set_sensitive(true);
    Ok(header)
}

pub(super) fn multipart_file(
    request: &TranscriptionRequest,
) -> Result<reqwest::multipart::Part, ProviderError> {
    audio_part(
        bytes::Bytes::from_owner(Arc::clone(&request.audio)),
        request.file_name.clone(),
        &request.mime_type,
    )
}

fn audio_part(
    audio: bytes::Bytes,
    file_name: String,
    mime_type: &str,
) -> Result<reqwest::multipart::Part, ProviderError> {
    let length = audio.len() as u64;
    reqwest::multipart::Part::stream_with_length(audio, length)
        .file_name(file_name)
        .mime_str(mime_type)
        .map_err(|_| {
            ProviderError::new(
                ProviderErrorCode::InvalidAudio,
                "Recorded audio has an invalid MIME type.",
            )
        })
}

pub(super) async fn execute_with_verdict(
    provider_id: ProviderId,
    provider_request: ProviderRequest,
    input: &TranscriptionRequest,
    started_at: Instant,
    verdict: VerdictMode,
    measured: Option<Measured<'_>>,
) -> Result<TranscriptionResult, ProviderError> {
    let payload = exchange(provider_id, provider_request, measured).await?;
    transcription(provider_id, &payload, input, started_at, verdict)
}

/// Sends one request and reads its reply. A measured request is noted once it is built and right
/// before it starts, so one that never starts leaves no trace. Its outcome is noted before the
/// caller hears anything and does not depend on what the caller makes of the transcript.
async fn exchange(
    provider_id: ProviderId,
    provider_request: ProviderRequest,
    measured: Option<Measured<'_>>,
) -> Result<serde_json::Value, ProviderError> {
    let ProviderRequest {
        request,
        samples,
        usage: carried,
    } = provider_request;
    let (client, request) = request.build_split();
    let request = request.map_err(|_| request_failed())?;
    let submitted = measured.map(|(usage, purpose)| usage.submitted(purpose, samples, carried));
    let answered = async {
        match send(&client, request).await {
            Ok(response) => read_payload(response).await,
            Err(error) => Err(error),
        }
    };
    let reply = match measured {
        Some((usage, _)) => {
            let waiting = Waiting::Speech(provider_id.key_provider());
            usage.waits.watch(waiting, None, answered).await
        }
        None => answered.await,
    };
    if let Some(submitted) = submitted {
        let outcome = match &reply {
            Ok(payload) if transcript_field(provider_id, payload).is_some() => "succeeded",
            Err(error) if error.code == ProviderErrorCode::Timeout => "timeout",
            _ => "failed",
        };
        let reported = reply.as_ref().map(|payload| reported(provider_id, payload));
        submitted.settle(outcome, reported.unwrap_or_default());
    }
    reply
}

/// The numbers a reply gives about its own usage. Echo reads none from Groq and Scribe v3, so
/// theirs stay unknown.
fn reported(provider_id: ProviderId, payload: &serde_json::Value) -> UsageReport {
    match provider_id {
        ProviderId::OpenAiTranscribe => openai::reported(payload),
        ProviderId::DeepgramNova3 => deepgram::reported(payload),
        ProviderId::GroqWhisperTurbo | ProviderId::ElevenLabsScribeV3 => UsageReport::default(),
    }
}

/// Seconds as the nearest whole millisecond. A length that would round to nothing is unknown, not
/// zero, and so is one that the database cannot hold.
fn whole_ms(seconds: &serde_json::Value) -> Option<u64> {
    // A float cannot hold every whole number of this size.
    if let Some(seconds) = seconds.as_u64() {
        let ms = seconds.checked_mul(1_000)?;
        return i64::try_from(ms).is_ok().then_some(ms);
    }
    let seconds = seconds.as_f64().filter(|seconds| *seconds >= 0.0)?;
    let ms = (seconds * 1_000.0).round();
    // `i64::MAX as f64` is 2^63, the first value past the range.
    if ms >= i64::MAX as f64 || (ms == 0.0 && seconds > 0.0) {
        return None;
    }
    Some(ms as u64)
}

/// The samples in audio that Echo wrote itself.
fn pcm_samples(pcm: &[u8]) -> u64 {
    pcm.len() as u64 / 2
}

async fn send(
    client: &reqwest::Client,
    request: reqwest::Request,
) -> Result<Response, ProviderError> {
    client.execute(request).await.map_err(|error| {
        if error.is_timeout() {
            ProviderError::new(
                ProviderErrorCode::Timeout,
                "The transcription provider timed out.",
            )
        } else {
            request_failed()
        }
    })
}

async fn read_payload(mut response: Response) -> Result<serde_json::Value, ProviderError> {
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }

    let body = read_response_body(&mut response).await?;
    serde_json::from_slice(&body).map_err(|_| invalid_response())
}

fn transcript_field(provider_id: ProviderId, payload: &serde_json::Value) -> Option<&str> {
    payload
        .pointer(provider_id.transcript_pointer())
        .and_then(serde_json::Value::as_str)
}

fn transcription(
    provider_id: ProviderId,
    payload: &serde_json::Value,
    input: &TranscriptionRequest,
    started_at: Instant,
    verdict: VerdictMode,
) -> Result<TranscriptionResult, ProviderError> {
    let transcript = parse_transcript(provider_id, payload, input, verdict)?;

    Ok(TranscriptionResult {
        transcript,
        provider_id: Some(provider_id),
        provider_model: provider_id.model(),
        provider_ms: started_at.elapsed().as_millis(),
        edges: if provider_id == ProviderId::GroqWhisperTurbo {
            groq::edge_confidence(payload)
        } else {
            None
        },
    })
}

async fn read_response_body(response: &mut Response) -> Result<Vec<u8>, ProviderError> {
    let declared_size = response.content_length().unwrap_or_default();
    if declared_size > MAX_PROVIDER_RESPONSE_BYTES as u64 {
        return Err(response_too_large());
    }

    let mut body = Vec::with_capacity(declared_size as usize);
    while let Some(chunk) = response.chunk().await.map_err(response_read_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_PROVIDER_RESPONSE_BYTES {
            return Err(response_too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn response_read_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        ProviderError::new(
            ProviderErrorCode::Timeout,
            "The transcription provider timed out.",
        )
    } else {
        invalid_response()
    }
}

const fn response_too_large() -> ProviderError {
    ProviderError::new(
        ProviderErrorCode::InvalidResponse,
        "Transcription provider returned an oversized response.",
    )
}

fn parse_transcript(
    provider_id: ProviderId,
    payload: &serde_json::Value,
    input: &TranscriptionRequest,
    verdict: VerdictMode,
) -> Result<String, ProviderError> {
    if provider_id == ProviderId::GroqWhisperTurbo {
        if let Err(error) = groq::reject_low_confidence(payload) {
            match (verdict, error.code) {
                (VerdictMode::CaptureSegment, ProviderErrorCode::LowConfidence) => {}
                (VerdictMode::Strict, ProviderErrorCode::Silence) => {
                    // Probes and whole-artifact callers retain their existing verdict.
                    return Err(ProviderError {
                        code: ProviderErrorCode::LowConfidence,
                        ..error
                    });
                }
                _ => return Err(error),
            }
        }
    }

    let trailing = (provider_id == ProviderId::GroqWhisperTurbo)
        .then(|| groq::trailing_speech(payload, &input.audio))
        .flatten();
    if let (Some(trailing), true) = (&trailing, input.diagnostics) {
        log_quiet_tail_check(trailing);
    }
    trailing
        .as_ref()
        .and_then(|trailing| trailing.text.as_deref())
        .or_else(|| transcript_field(provider_id, payload))
        .map(str::trim)
        .filter(|transcript| !transcript.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            ProviderError::new(
                ProviderErrorCode::EmptyTranscript,
                "Transcription provider returned empty text.",
            )
        })
}

/// One record per reply of two or more segments, to tune the level rule from. It
/// describes the segment that settled the decision and carries numbers only, never text;
/// what could not be measured prints as "-".
fn log_quiet_tail_check(trailing: &groq::TrailingCheck) {
    use crate::audio::TailLevel;
    let (Some(decisive), true) = (&trailing.decisive, trailing.segments >= 2) else {
        return;
    };
    let seconds = |value: Option<f64>| value.map_or("-".into(), |value| format!("{value:.2}"));
    let (inside_ms, loud_ms, speech_rms, tail_peak_rms, ratio) = match decisive.level {
        Some(TailLevel::Short { inside_ms }) | Some(TailLevel::BelowFloor { inside_ms }) => {
            (Some(inside_ms), None, None, None, None)
        }
        Some(TailLevel::Judged {
            inside_ms,
            loud_ms,
            speech_rms,
            tail_peak_rms,
        }) => (
            Some(inside_ms),
            Some(loud_ms),
            Some(speech_rms),
            Some(tail_peak_rms),
            Some(tail_peak_rms / speech_rms),
        ),
        Some(TailLevel::Unusable) | None => (None, None, None, None, None),
    };
    let count = |value: Option<usize>| value.map_or("-".into(), |value| value.to_string());
    let level = |value: Option<f64>, places: usize| {
        value.map_or("-".into(), |value| format!("{value:.places$}"))
    };
    log::info!(
        "quiet_tail_check provider={} decision={} reason={} segments={} dropped={} start_s={} end_s={} inside_ms={} loud_ms={} speech_rms={} tail_peak_rms={} ratio={}",
        ProviderId::GroqWhisperTurbo.as_str(),
        if decisive.reason.dropped() { "dropped" } else { "kept" },
        reason_name(decisive.reason),
        trailing.segments,
        trailing.dropped,
        seconds(decisive.window.0),
        seconds(decisive.window.1),
        count(inside_ms),
        count(loud_ms),
        level(speech_rms, 4),
        level(tail_peak_rms, 4),
        level(ratio, 3),
    );
}

const fn reason_name(reason: groq::TailReason) -> &'static str {
    match reason {
        groq::TailReason::SkipRule => "skip_rule",
        groq::TailReason::Quiet => "quiet",
        groq::TailReason::FirstSegment => "first_segment",
        groq::TailReason::NoTimestamps => "no_timestamps",
        groq::TailReason::BelowFloor => "below_floor",
        groq::TailReason::Short => "short",
        groq::TailReason::Speech => "speech",
    }
}

fn status_error(status: StatusCode) -> ProviderError {
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return ProviderError::new(
            ProviderErrorCode::CredentialRejected,
            "The transcription provider rejected the API key.",
        );
    }

    ProviderError::new(
        ProviderErrorCode::RequestFailed,
        "The transcription provider rejected the request.",
    )
}

const fn invalid_response() -> ProviderError {
    ProviderError::new(
        ProviderErrorCode::InvalidResponse,
        "Transcription provider returned an invalid response.",
    )
}

const fn request_failed() -> ProviderError {
    ProviderError::new(
        ProviderErrorCode::RequestFailed,
        "The transcription provider failed.",
    )
}

#[cfg(test)]
mod tests;
