//! ElevenLabs Scribe v3 transcription. It uploads raw PCM and states every option it depends on.

use super::{
    audio_part, pcm_samples, sensitive_header, two_letter_code, vocabulary, ProviderError,
    ProviderErrorCode, ProviderId, ProviderRequest, TranscriptionRequest, VocabularyRules,
};
use crate::storage::HostedUsage;
use std::sync::Arc;

pub(super) const ORIGIN: &str = "https://api.elevenlabs.io";
const PATH: &str = "/v1/speech-to-text";
pub(super) const VOCABULARY_RULES: VocabularyRules = VocabularyRules {
    max_terms: 100,
    max_chars: 50,
    max_words: 5,
    forbidden: &['<', '>', '{', '}', '[', ']', '\\'],
};
/// ElevenLabs documents no maximum, so every favorite after the first is sent.
const MAX_SECONDARY_LANGUAGES: usize = usize::MAX;

pub(super) fn build_request(
    client: &reqwest::Client,
    request: &TranscriptionRequest,
    api_key: &str,
    origin: &str,
) -> Result<ProviderRequest, ProviderError> {
    let wav = bytes::Bytes::from_owner(Arc::clone(&request.audio));
    // Any other layout would be transcribed, and billed, as noise.
    let pcm = crate::audio::wav::pcm16_mono_data(&wav).ok_or(ProviderError::new(
        ProviderErrorCode::InvalidAudio,
        "Recorded audio is not 16 kHz mono PCM.",
    ))?;
    let samples = Some(pcm_samples(pcm));
    let file = audio_part(
        wav.slice_ref(pcm),
        "echo-dictation.pcm".into(),
        "application/octet-stream",
    )?;

    let mut form = reqwest::multipart::Form::new()
        .text("model_id", ProviderId::ElevenLabsScribeV3.model())
        .text("file_format", "pcm_s16le_16")
        .text("no_verbatim", request.options.remove_fillers.to_string())
        .text("tag_audio_events", "false")
        .text("diarize", "false")
        .text("timestamps_granularity", "word");
    // The first favorite is the main language. ElevenLabs rejects secondary languages
    // without a main one.
    let main = request
        .language
        .as_ref()
        .or(request.dynamic_languages.first())
        .and_then(|tag| two_letter_code(tag));
    if let Some(main) = main {
        form = form.text("language_code", main);
        let secondary = request.dynamic_languages.iter().skip(1);
        for code in secondary
            .filter_map(|tag| two_letter_code(tag))
            .take(MAX_SECONDARY_LANGUAGES)
        {
            form = form.text("secondary_language_codes", code);
        }
    }
    let mut terms = 0;
    for term in vocabulary(&request.keyterms, &VOCABULARY_RULES) {
        form = form.text("keyterms", term.to_owned());
        terms += 1;
    }
    Ok(ProviderRequest {
        request: client
            .post(format!("{origin}{PATH}"))
            .header("xi-api-key", sensitive_header(api_key)?)
            .multipart(form.part("file", file)),
        samples,
        usage: HostedUsage {
            remove_fillers: Some(request.options.remove_fillers),
            terms: Some(terms),
            ..HostedUsage::new(ProviderId::ElevenLabsScribeV3)
        },
    })
}
