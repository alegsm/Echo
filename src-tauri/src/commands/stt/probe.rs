use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::providers::{self, ProviderErrorCode, ProviderId, RequestOptions, TranscriptionRequest};
use crate::services::credentials::polish::ResolvedKey;
use crate::services::dictation::SttJobError;
use crate::storage::KeyStatus;

use super::errors::provider_error;
use super::pipeline::ProviderResult;
use super::settings::{
    freeze_provider_settings, read_persisted_settings, record_key_status, resolve_credential,
};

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
    let handle = app.clone();
    probe_with(request, app, |provider, probe, key| async move {
        let client = handle.state::<reqwest::Client>();
        providers::transcribe(&client, provider, &probe, key.as_str()).await
    })
    .await
}

/// `send` is the provider request, replaceable so tests can answer it.
pub(super) async fn probe_with<F: Future<Output = ProviderResult>>(
    request: ProbeProviderRequest,
    app: AppHandle<impl tauri::Runtime>,
    send: impl FnOnce(ProviderId, TranscriptionRequest, Arc<ResolvedKey>) -> F,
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
    let key = Arc::new(resolve_credential(&app, settings).await?);
    let provider_started_at = Instant::now();
    let result = send(provider_id, probe, Arc::clone(&key)).await;
    let elapsed = provider_started_at.elapsed().as_millis();
    let (model, provider_ms) = match result {
        Ok(result) => (result.provider_model, result.provider_ms),
        Err(error)
            if matches!(
                error.code,
                ProviderErrorCode::EmptyTranscript | ProviderErrorCode::LowConfidence
            ) =>
        {
            (provider_id.model(), elapsed)
        }
        Err(error) => {
            if error.code == ProviderErrorCode::CredentialRejected
                && !key.refuse(|refused| {
                    record_key_status(&app, refused, KeyStatus::Invalid);
                })
            {
                return Err(SttJobError::invalid());
            }
            return Err(provider_error(error));
        }
    };
    // The key may have been replaced or removed while the provider was answering. The answer
    // then says nothing about the key that is saved now.
    if !record_key_status(&app, key.reference(), KeyStatus::Valid) {
        return Err(SttJobError::invalid());
    }
    Ok(response(provider_id, model, provider_ms, started_at))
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
    use crate::providers::{ProviderError, TranscriptionResult};
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::services::dictation::SttJobErrorCode;
    use crate::storage::{test_support::initialized, EchoStorage};

    const GROQ: ProviderId = ProviderId::GroqWhisperTurbo;

    type App = tauri::App<tauri::test::MockRuntime>;

    fn app(dir: &tempfile::TempDir, store: &CountingStore, status: KeyStatus) -> App {
        let app = tauri::test::mock_builder()
            .manage(CredentialService::new(store.clone()))
            .manage(initialized(&dir.path().join("db")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (service, storage) = (app.state::<CredentialService>(), app.state::<EchoStorage>());
        service.save(&storage, GROQ, "synthetic-1", |_| {}).unwrap();
        let key = service.resolve(&storage, GROQ, |_| {}).unwrap();
        assert!(record_key_status(app.handle(), key.reference(), status));
        app
    }

    fn metadata(app: &App) -> (bool, String) {
        let settings = app.state::<EchoStorage>().read_settings().unwrap().settings;
        let status = settings.provider_key_statuses.get(GROQ.account());
        // A key without a status was never checked.
        let status = status.map_or("unchecked", String::as_str).to_owned();
        (settings.key_saved(GROQ), status)
    }

    /// Checks the Groq key and answers the request with `answer` after `meanwhile` has run.
    fn check(
        app: &App,
        meanwhile: impl FnOnce(),
        answer: Result<(), ProviderErrorCode>,
    ) -> Result<(), SttJobErrorCode> {
        let request = ProbeProviderRequest {
            provider_id: GROQ.as_str().into(),
        };
        let send = |provider: ProviderId, _, key: Arc<ResolvedKey>| async move {
            assert_eq!(key.as_str(), "synthetic-1");
            meanwhile();
            match answer {
                Ok(()) => Ok(TranscriptionResult {
                    transcript: "fixture".into(),
                    provider_id: Some(provider),
                    provider_model: provider.model(),
                    provider_ms: 1,
                    edges: None,
                }),
                Err(code) => Err(ProviderError::new(code, "Fixture answer.")),
            }
        };
        tauri::async_runtime::block_on(probe_with(request, app.handle().clone(), send))
            .map(|_| ())
            .map_err(|error| error.code)
    }

    // Keep: a status says what the provider answered about the key. An outage or a timeout says
    // nothing, so it may neither clear a rejection nor hide that a key works.
    #[test]
    fn each_probe_outcome_records_only_what_it_proved() {
        use ProviderErrorCode::*;
        use SttJobErrorCode as Code;
        for before in [KeyStatus::Unchecked, KeyStatus::Valid, KeyStatus::Invalid] {
            for (answer, expected, status) in [
                (Ok(()), Ok(()), KeyStatus::Valid),
                (Err(EmptyTranscript), Ok(()), KeyStatus::Valid),
                (Err(LowConfidence), Ok(()), KeyStatus::Valid),
                (
                    Err(CredentialRejected),
                    Err(Code::ProviderCredentialRejected),
                    KeyStatus::Invalid,
                ),
                (Err(Timeout), Err(Code::ProviderTimeout), before),
                (Err(RequestFailed), Err(Code::ProviderFailed), before),
                (
                    Err(InvalidResponse),
                    Err(Code::ProviderInvalidResponse),
                    before,
                ),
            ] {
                let dir = tempfile::tempdir().unwrap();
                let app = app(&dir, &CountingStore::default(), before);
                assert_eq!(check(&app, || (), answer), expected);
                assert_eq!(metadata(&app), (true, status.as_str().into()), "{answer:?}");
            }
        }
        // The check stops before a request when the key cannot be read.
        for (denied, code, after) in [
            (true, Code::CredentialUnavailable, (true, "valid")),
            (false, Code::MissingProviderKey, (false, "unchecked")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = CountingStore::default();
            let app = app(&dir, &store, KeyStatus::Valid);
            if denied {
                store.deny_reads(true);
            } else {
                store.forget_keys();
            }
            assert_eq!(check(&app, || unreachable!(), Ok(())), Err(code));
            assert_eq!(metadata(&app), (after.0, after.1.into()));
        }
    }

    // Keep: an answer that arrives after the key was replaced, removed or lost describes a key
    // Echo no longer has. It may not mark the saved key valid or invalid.
    #[test]
    fn a_late_probe_result_never_describes_the_key_saved_since() {
        for change in ["replaced", "removed", "rotated outside"] {
            for answer in [Ok(()), Err(ProviderErrorCode::CredentialRejected)] {
                let dir = tempfile::tempdir().unwrap();
                let store = CountingStore::default();
                let app = app(&dir, &store, KeyStatus::Valid);
                let (service, storage) =
                    (app.state::<CredentialService>(), app.state::<EchoStorage>());
                let meanwhile = || match change {
                    "replaced" => service.save(&storage, GROQ, "synthetic-2", |_| {}).unwrap(),
                    "removed" => {
                        service.remove(&storage, GROQ.as_str(), |_| {}).unwrap();
                    }
                    _ => {
                        use crate::services::credentials::CredentialStore;
                        store
                            .write("app.echostt.desktop", GROQ, "synthetic-2")
                            .unwrap();
                        service.resolve(&storage, GROQ, |_| {}).unwrap();
                    }
                };
                assert_eq!(
                    check(&app, meanwhile, answer),
                    Err(SttJobErrorCode::InvalidJob),
                    "{change}"
                );
                let saved = change != "removed";
                assert_eq!(metadata(&app), (saved, "unchecked".into()), "{change}");
            }
        }
    }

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
