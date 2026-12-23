use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::providers::{self, ProviderErrorCode, ProviderId, RequestOptions, TranscriptionRequest};
use crate::services::dictation::SttJobError;

use super::errors::provider_error;
use super::settings::{freeze_provider_settings, read_persisted_settings, resolve_credential};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProbeProviderRequest {
    provider_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeProviderResponse {
    ok: bool,
    provider_id: String,
    provider_model: String,
    timings: ProbeTimings,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbeTimings {
    provider_ms: u128,
    backend_ms: u128,
}

pub async fn probe_provider(
    request: ProbeProviderRequest,
    app: AppHandle<impl tauri::Runtime>,
) -> Result<ProbeProviderResponse, SttJobError> {
    let started_at = Instant::now();
    let provider_id =
        ProviderId::try_from(request.provider_id.as_str()).map_err(|_| SttJobError::invalid())?;
    let settings = read_persisted_settings(&app)?;
    // A key check would contact a provider the user has not chosen yet.
    if settings.needs_hosted_model() {
        return Err(SttJobError::hosted_model_required());
    }
    let settings = freeze_provider_settings(&settings, provider_id)?;
    let probe = probe_request(settings.options);
    let api_key = resolve_credential(&app, settings).await?;
    let provider_started_at = Instant::now();
    let client = app.state::<reqwest::Client>();
    let result = providers::transcribe(&client, provider_id, &probe, &api_key).await;
    let provider_ms = provider_started_at.elapsed().as_millis();
    match result {
        Ok(result) => Ok(response(
            provider_id,
            result.provider_model,
            result.provider_ms,
            started_at,
        )),
        Err(error)
            if matches!(
                error.code,
                ProviderErrorCode::EmptyTranscript | ProviderErrorCode::LowConfidence
            ) =>
        {
            Ok(response(
                provider_id,
                provider_id.model(),
                provider_ms,
                started_at,
            ))
        }
        Err(error) => Err(provider_error(error)),
    }
}

/// 800 ms of silence, sent with the same options as a recording.
fn probe_request(options: RequestOptions) -> TranscriptionRequest {
    TranscriptionRequest {
        audio: Arc::from(crate::audio::encode_wav(&vec![0.0; 12_800], 16_000, 1)),
        mime_type: "audio/wav".to_string(),
        file_name: "echo-provider-probe.wav".to_string(),
        dynamic_languages: Vec::new(),
        language: Some("en".to_string()),
        prompt: None,
        keyterms: Vec::new(),
        options,
        diagnostics: false,
    }
}

fn response(
    provider_id: ProviderId,
    provider_model: &str,
    provider_ms: u128,
    started_at: Instant,
) -> ProbeProviderResponse {
    ProbeProviderResponse {
        ok: true,
        provider_id: provider_id.as_str().to_string(),
        provider_model: provider_model.to_string(),
        timings: ProbeTimings {
            provider_ms,
            backend_ms: started_at.elapsed().as_millis(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep: the key check follows the user's privacy and cleanup options, and its audio is
    // the PCM that Scribe v3 accepts.
    #[test]
    fn probe_request_keeps_the_frozen_options_and_sends_800_ms_of_pcm() {
        for (remove_fillers, training_opt_out) in [(true, false), (false, true)] {
            let options = RequestOptions {
                remove_fillers,
                training_opt_out,
            };
            let request = probe_request(options);
            assert_eq!(request.options, options);
            let pcm = crate::audio::wav::pcm16_mono_data(&request.audio).unwrap();
            assert_eq!(pcm.len(), 25_600);
        }
    }
}
