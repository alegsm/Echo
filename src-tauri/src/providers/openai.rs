//! OpenAI gpt-transcribe transcription.

use super::{
    documented_code, leading_text, multipart_file, newest_that_fit, non_empty, two_letter_code,
    vocabulary, ProviderError, ProviderId, TranscriptionRequest, VocabularyRules,
};

pub(super) const ORIGIN: &str = "https://api.openai.com";
const PATH: &str = "/v1/audio/transcriptions";
pub(super) const VOCABULARY_RULES: VocabularyRules = VocabularyRules {
    max_terms: usize::MAX,
    max_chars: usize::MAX,
    max_words: usize::MAX,
    forbidden: &['<', '>', '\r', '\n'],
};
/// OpenAI documents no limit, but warns that keywords can insert words nobody said.
const MAX_KEYWORDS: usize = 50;
/// OpenAI documents a prompt limit without its size, so the custom prompt is sent whole.
const MAX_PROMPT_BYTES: usize = usize::MAX;
/// The codes OpenAI documents beside the two-letter ones.
const LONGER_CODES: &[&str] = &["eng", "spa", "yue", "cmn", "zh-cn", "zh-tw", "zh-hk"];

pub(super) fn keywords(terms: &[String]) -> Vec<&str> {
    let terms: Vec<_> = vocabulary(terms, &VOCABULARY_RULES).collect();
    newest_that_fit(&terms, MAX_KEYWORDS, |_| 1)
}

/// The custom prompt alone. Phrasebook terms travel as keywords, where the cap applies.
pub(crate) fn prompt(custom: Option<&str>) -> Option<&str> {
    non_empty(custom).map(|custom| leading_text(custom, MAX_PROMPT_BYTES, str::len))
}

fn language_code(tag: &str) -> Option<String> {
    documented_code(tag, LONGER_CODES)
        .map(str::to_owned)
        .or_else(|| two_letter_code(tag))
}

pub(super) fn build_request(
    client: &reqwest::Client,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let mut form = reqwest::multipart::Form::new()
        .part("file", multipart_file(request)?)
        .text("model", ProviderId::OpenAiTranscribe.model());
    let tags = request.language.iter().chain(&request.dynamic_languages);
    for code in tags.filter_map(|tag| language_code(tag)) {
        form = form.text("languages[]", code);
    }
    for term in keywords(&request.keyterms) {
        form = form.text("keywords[]", term.to_owned());
    }
    if let Some(prompt) = non_empty(request.prompt.as_deref()) {
        form = form.text("prompt", prompt.to_owned());
    }
    Ok(client
        .post(format!("{origin}{PATH}"))
        .bearer_auth(api_key)
        .multipart(form))
}
