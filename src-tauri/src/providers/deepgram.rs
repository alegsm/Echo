//! Deepgram Nova-3 transcription.

use super::{
    documented_code, newest_that_fit, sensitive_header, vocabulary, ProviderError, ProviderId,
    TranscriptionRequest, VocabularyRules,
};
use std::sync::Arc;

pub(super) const ORIGIN: &str = "https://api.deepgram.com";
const PATH: &str = "/v1/listen";
pub(super) const VOCABULARY_RULES: VocabularyRules = VocabularyRules {
    max_terms: 100,
    max_chars: usize::MAX,
    max_words: usize::MAX,
    forbidden: &[],
};
/// Deepgram rejects a request whose key terms pass 500 tokens and does not document how it
/// counts them, so a term costs its UTF-8 bytes plus one.
const KEYTERM_BUDGET: usize = 500;
/// The codes Deepgram documents for Nova-3 in one language, read on 2026-12-22.
#[rustfmt::skip]
const SINGLE_LANGUAGE_CODES: &[&str] = &[
    "ab", "ady", "af", "af-ZA", "ak", "sq", "am", "ar", "ar-AE", "ar-SA", "ar-QA", "ar-KW",
    "ar-SY", "ar-LB", "ar-PS", "ar-JO", "ar-EG", "ar-SD", "ar-TD", "ar-MA", "ar-DZ", "ar-TN",
    "ar-IQ", "ar-IR", "hy", "as", "as-IN", "az", "eu", "be", "bn", "brx", "bs", "bg", "ca",
    "ckb", "zh-HK", "zh", "zh-CN", "zh-Hans", "zh-TW", "zh-Hant", "hr", "cs", "cs-CZ", "da",
    "da-DK", "dv", "nl", "mhr", "en", "en-US", "en-AU", "en-GB", "en-IN", "en-NZ", "et", "fi",
    "nl-BE", "fr", "fr-CA", "gl", "ka", "ka-GE", "de", "de-DE", "de-AT", "de-CH", "el", "gu",
    "gu-IN", "ha", "he", "hi", "hu", "is", "is-IS", "id", "it", "ja", "kbd", "kab", "kln", "kn",
    "ks", "kk", "kk-KZ", "rw", "kok", "ko", "ko-KR", "ky", "lv", "lt", "lg", "luo", "mk", "ms",
    "ml", "mr", "mn", "ne", "kmr", "no", "or", "ps", "ps-AF", "fa", "pl", "pt", "pt-BR",
    "pt-PT", "pa", "pa-IN", "ro", "ru", "sat", "sr", "sd", "si", "sk", "sl", "nr", "es",
    "es-419", "sw", "sv", "sv-SE", "tl", "dav", "ta", "te", "th", "th-TH", "tn", "tr", "tr-TR",
    "uk", "ur", "ug", "uz", "uz-UZ", "ve", "vi", "cy", "fy", "yo", "zu",
];
/// The codes of its multilingual model, the only list Deepgram gives for a language hint.
#[rustfmt::skip]
const MULTILINGUAL_CODES: &[&str] = &[
    "af", "ar", "be", "bn", "bs", "bg", "ca", "zh-HK", "zh", "zh-CN", "zh-Hans", "hr", "cs",
    "da", "nl", "en", "en-US", "en-GB", "en-AU", "en-NZ", "en-IN", "en-CA", "et", "fi", "nl-BE",
    "fr", "gl", "de", "el", "gu", "he", "hi", "hu", "id", "it", "ja", "kn", "ko", "lv", "lt",
    "mk", "ms", "mr", "no", "fa", "pl", "pt", "ro", "ru", "sr", "sk", "sl", "es", "sv", "tl",
    "ta", "te", "th", "tr", "uk", "vi", "xh", "zu",
];

pub(super) fn keyterms(terms: &[String]) -> Vec<&str> {
    let terms: Vec<_> = vocabulary(terms, &VOCABULARY_RULES).collect();
    newest_that_fit(&terms, KEYTERM_BUDGET, |term| term.len() + 1)
}

pub(super) fn build_request(
    client: &reqwest::Client,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let mut query = vec![
        ("model", ProviderId::DeepgramNova3.model()),
        ("smart_format", "true"),
        // Deepgram assumes English when `language` is omitted; `multi` makes it detect.
        (
            "language",
            request
                .language
                .as_deref()
                .and_then(|tag| documented_code(tag, SINGLE_LANGUAGE_CODES))
                .unwrap_or("multi"),
        ),
    ];
    if request.options.training_opt_out {
        query.push(("mip_opt_out", "true"));
    }
    query.extend(
        request
            .dynamic_languages
            .iter()
            .filter_map(|tag| documented_code(tag, MULTILINGUAL_CODES))
            .map(|code| ("language_hint", code)),
    );
    query.extend(
        keyterms(&request.keyterms)
            .into_iter()
            .map(|term| ("keyterm", term)),
    );
    Ok(client
        .post(format!("{origin}{PATH}"))
        .query(&query)
        .header(
            reqwest::header::AUTHORIZATION,
            sensitive_header(&format!("Token {api_key}"))?,
        )
        .header(reqwest::header::CONTENT_TYPE, &request.mime_type)
        .body(bytes::Bytes::from_owner(Arc::clone(&request.audio))))
}
