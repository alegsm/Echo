use tauri::{AppHandle, Manager};

use crate::providers::deepgram::Nova3Options;
use crate::providers::live::scribe::ScribeOptions;
use crate::providers::{self, ProviderId, RequestOptions};
use crate::services::credentials::{
    self,
    polish::{KeyRef, ResolvedKey},
};
use crate::services::dictation::{
    usage::RecordingUsage, FrozenJobSettings, LanguageContext, SttJobError, SttJobErrorCode,
    SttJobStage,
};
use crate::storage::{
    EchoStorage, KeyStatus, LanguageMode, PersistedSettings, TranscriptionSource, PLATFORM,
};

use super::errors::{
    credential_error, credential_unavailable, missing_key, no_key, settings_unavailable,
};

pub(super) fn read_persisted_settings(
    app: &AppHandle<impl tauri::Runtime>,
) -> Result<PersistedSettings, SttJobError> {
    let storage = app.state::<EchoStorage>();
    Ok(storage
        .read_settings()
        .map_err(|_| settings_unavailable())?
        .settings)
}

pub(crate) fn freeze_settings(
    settings: PersistedSettings,
    models: &std::sync::Arc<crate::services::local_models::LocalModels>,
    speech: Option<&crate::services::apple_speech::AppleSpeech>,
) -> Result<FrozenJobSettings, SttJobError> {
    freeze_settings_on(PLATFORM, settings, models, speech)
}

/// `os` is the platform the recording runs on.
pub(super) fn freeze_settings_on(
    os: &str,
    settings: PersistedSettings,
    models: &std::sync::Arc<crate::services::local_models::LocalModels>,
    speech: Option<&crate::services::apple_speech::AppleSpeech>,
) -> Result<FrozenJobSettings, SttJobError> {
    // Local keeps the saved Hosted model only for a later switch, so a removed one is no error.
    let provider_id = match settings.transcription_source {
        TranscriptionSource::Hosted => Some(saved_provider(&settings)?),
        TranscriptionSource::Local => None,
    };
    let mut frozen = freeze_with(&settings, provider_id)?;
    if settings.transcription_source == TranscriptionSource::Local {
        frozen.language = None;
        frozen.keyterms.clear();
        use crate::services::local_engine::Engine;
        frozen.local = Some(match settings.selected_parakeet() {
            Some(id) => Engine::start(models.reserve(id)),
            None => {
                let locale = settings
                    .apple_speech_locale
                    .ok_or_else(settings_unavailable)?;
                let engine = Engine::apple(
                    speech
                        .ok_or_else(settings_unavailable)?
                        .recognition(&locale),
                );
                frozen.language = Some(locale);
                engine
            }
        });
    } else {
        if frozen.diagnostics {
            log_phrasebook_fit(&phrasebook_fit_on(os, &settings)?);
        }
        frozen.live = settings.runs_live(os);
        frozen.fallback = settings.hosted_fallback;
    }
    Ok(frozen)
}

fn saved_provider(settings: &PersistedSettings) -> Result<ProviderId, SttJobError> {
    if settings.needs_hosted_model() {
        return Err(SttJobError::hosted_model_required());
    }
    ProviderId::try_from(settings.provider_id.as_str()).map_err(|_| {
        SttJobError::new(
            SttJobErrorCode::UnsupportedProvider,
            SttJobStage::Settings,
            false,
            "Unsupported transcription provider.",
        )
    })
}

pub(crate) fn language_context(
    settings: &PersistedSettings,
) -> Result<LanguageContext, SttJobError> {
    Ok(match (settings.language_mode, &settings.language) {
        (LanguageMode::Automatic, None) => LanguageContext::Automatic,
        (LanguageMode::Dynamic, None) => {
            LanguageContext::Dynamic(settings.favorite_languages.clone())
        }
        (LanguageMode::Fixed, Some(tag)) => LanguageContext::Fixed(tag.clone()),
        _ => return Err(settings_unavailable()),
    })
}

pub(super) fn freeze_provider_settings(
    settings: &PersistedSettings,
    provider_id: ProviderId,
) -> Result<FrozenJobSettings, SttJobError> {
    freeze_with(settings, Some(provider_id))
}

fn freeze_with(
    settings: &PersistedSettings,
    provider_id: Option<ProviderId>,
) -> Result<FrozenJobSettings, SttJobError> {
    let language_context = language_context(settings)?;
    let (prompt, groq_terms) =
        provider_id.map_or((None, None), |id| transcription_prompt(id, settings));
    Ok(FrozenJobSettings {
        voice_isolation: settings.voice_isolation,
        correction: None,
        activity: Default::default(),
        local: None,
        fallback: None,
        provider_id,
        live: false,
        saved_key: None,
        language_context,
        language: settings.language.clone(),
        prompt,
        keyterms: settings.phrasebook_terms.clone(),
        options: RequestOptions {
            remove_fillers: !settings.scribe_keep_fillers,
            training_opt_out: !settings.deepgram_share_audio,
        },
        paste_after_transcription: settings.paste_after_transcription,
        restore_clipboard: settings.restore_clipboard,
        diagnostics: settings.debug_logging_enabled,
        usage: RecordingUsage::frozen(groq_terms),
    })
}

/// History stores this prompt, so it is fitted here rather than in the adapter. Groq's prompt
/// comes with the number of Phrasebook terms in it.
fn transcription_prompt(
    provider_id: ProviderId,
    settings: &PersistedSettings,
) -> (Option<String>, Option<usize>) {
    let custom = settings.custom_prompt.as_deref();
    match provider_id {
        ProviderId::GroqWhisperTurbo => {
            let prompt = providers::groq::prompt(
                custom,
                &settings.phrasebook_terms,
                saved_language_is_english(settings),
            );
            (prompt.text, Some(prompt.terms))
        }
        ProviderId::OpenAiTranscribe => {
            (providers::openai::prompt(custom).map(str::to_owned), None)
        }
        _ => (None, None),
    }
}

/// What the selected model receives of the saved Phrasebook and custom prompt, as counts
/// only. Local models receive neither.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhrasebookFit {
    provider_id: Option<&'static str>,
    saved: usize,
    sent: usize,
    prompt_cut: bool,
    /// The counts are those of the live version of that model.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    live: bool,
}

pub(super) fn phrasebook_fit(settings: &PersistedSettings) -> Result<PhrasebookFit, SttJobError> {
    phrasebook_fit_on(PLATFORM, settings)
}

/// `os` is the platform the next recording runs on.
fn phrasebook_fit_on(os: &str, settings: &PersistedSettings) -> Result<PhrasebookFit, SttJobError> {
    let saved = settings.phrasebook_terms.len();
    if settings.transcription_source == TranscriptionSource::Local {
        return Ok(PhrasebookFit {
            provider_id: None,
            saved,
            sent: 0,
            prompt_cut: false,
            live: false,
        });
    }
    let provider_id = saved_provider(settings)?;
    let live = settings.runs_live(os);
    let fit = providers::vocabulary_fit(
        provider_id,
        settings.custom_prompt.as_deref(),
        &settings.phrasebook_terms,
    );
    // Scribe v3 takes fewer terms in Live. Nova-3 takes the same in both modes.
    let sent = if live && provider_id == ProviderId::ElevenLabsScribeV3 {
        let route = freeze_with(settings, Some(provider_id))?;
        scribe_options(&route).keyterms().len()
    } else {
        fit.sent
    };
    Ok(PhrasebookFit {
        provider_id: Some(provider_id.as_str()),
        saved,
        sent,
        prompt_cut: fit.prompt_cut,
        live,
    })
}

/// The tag of Fixed recognition and the favorites of Dynamic recognition.
fn asked_languages(route: &FrozenJobSettings) -> (Option<&str>, &[String]) {
    match &route.language_context {
        LanguageContext::Automatic => (None, &[]),
        LanguageContext::Dynamic(favorites) => (None, favorites),
        LanguageContext::Fixed(tag) => (Some(tag), &[]),
    }
}

/// What Scribe v3 Live is asked for in a recording with these settings.
pub(super) fn scribe_options(route: &FrozenJobSettings) -> ScribeOptions<'_> {
    let (language, favorites) = asked_languages(route);
    ScribeOptions {
        language,
        favorites,
        phrasebook: &route.keyterms,
        remove_fillers: route.options.remove_fillers,
    }
}

/// What Nova-3 Live is asked for in a recording with these settings.
pub(super) fn nova_3_options(route: &FrozenJobSettings) -> Nova3Options<'_> {
    let (language, favorites) = asked_languages(route);
    Nova3Options {
        language,
        favorites,
        phrasebook: &route.keyterms,
        training_opt_out: route.options.training_opt_out,
    }
}

/// One record per recording whose model does not receive the whole Phrasebook or custom
/// prompt. It carries counts only, never a term or prompt text.
fn log_phrasebook_fit(fit: &PhrasebookFit) {
    if let Some(provider) = fit
        .provider_id
        .filter(|_| fit.sent < fit.saved || fit.prompt_cut)
    {
        log::info!(
            "phrasebook_fit provider={provider} saved={} sent={} prompt_cut={}",
            fit.saved,
            fit.sent,
            fit.prompt_cut,
        );
    }
}

/// True when the saved language's primary subtag is "en" ("en", "en-US", "en-GB").
fn saved_language_is_english(settings: &PersistedSettings) -> bool {
    settings
        .language
        .as_deref()
        .and_then(|tag| tag.split('-').next())
        .is_some_and(|primary| primary.eq_ignore_ascii_case("en"))
}

/// Reads the key that is saved now. A live recording and one with a local fallback never get a key
/// that is known to be refused, and learn why they have none.
pub(super) async fn resolve_credential(
    app: &AppHandle<impl tauri::Runtime>,
    settings: FrozenJobSettings,
) -> Result<ResolvedKey, SttJobError> {
    read_blocking(app, settings, resolve_for).await
}

/// Reads the key for one upload of a recording that is sent in pieces. Only the key that was
/// saved when the recording started may carry it.
pub(super) async fn resolve_key_at_start(
    app: &AppHandle<impl tauri::Runtime>,
    settings: FrozenJobSettings,
) -> Result<ResolvedKey, SttJobError> {
    read_blocking(app, settings, resolve_key_at_start_with).await
}

type Publish<'a> = &'a dyn Fn(&crate::storage::SettingsUpdate);
type ReadKey = fn(
    &credentials::CredentialService,
    &EchoStorage,
    &FrozenJobSettings,
    Publish<'_>,
) -> Result<ResolvedKey, SttJobError>;

async fn read_blocking(
    app: &AppHandle<impl tauri::Runtime>,
    settings: FrozenJobSettings,
    read: ReadKey,
) -> Result<ResolvedKey, SttJobError> {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        read(
            &app.state::<credentials::CredentialService>(),
            &app.state::<EchoStorage>(),
            &settings,
            &|update| crate::commands::storage::events::emit_settings(&app, update),
        )
    })
    .await
    .map_err(|_| credential_unavailable())?
}

fn resolve_for(
    service: &credentials::CredentialService,
    storage: &EchoStorage,
    settings: &FrozenJobSettings,
    publish: Publish<'_>,
) -> Result<ResolvedKey, SttJobError> {
    let provider = settings.hosted_provider()?;
    if settings.live || settings.has_fallback() {
        return service
            .resolve_unrefused(storage, provider, publish)
            .map_err(no_key);
    }
    resolve_credential_with(service, storage, provider, publish)
}

/// A key that changed since the start is not read. One that changes during the read, or that the
/// read shows to be another one, is not handed out. A failed read keeps its own error.
pub(super) fn resolve_key_at_start_with(
    service: &credentials::CredentialService,
    storage: &EchoStorage,
    settings: &FrozenJobSettings,
    publish: Publish<'_>,
) -> Result<ResolvedKey, SttJobError> {
    let saved = settings
        .saved_key
        .filter(|key| service.polish.is_current(*key))
        .ok_or_else(missing_key)?;
    let key = resolve_for(service, storage, settings, publish)?;
    if key.reference() != saved || !key.is_current() {
        return Err(missing_key());
    }
    Ok(key)
}

fn resolve_credential_with(
    service: &credentials::CredentialService,
    storage: &EchoStorage,
    provider: ProviderId,
    publish: impl FnOnce(&crate::storage::SettingsUpdate),
) -> Result<ResolvedKey, SttJobError> {
    service
        .resolve(storage, provider, publish)
        .map_err(credential_error)
}

/// Starts the local fallback of a recording, or nothing when its helper, model or language is not
/// installed any more. It checks what choosing the model in settings checks. It reads files and
/// may ask Apple Speech, so it runs off the async threads.
pub(super) fn open_fallback(
    choice: &crate::storage::HostedFallback,
    models: &std::sync::Arc<crate::services::local_models::LocalModels>,
    speech: Option<&crate::services::apple_speech::AppleSpeech>,
    live: &crate::services::dictation::DispatchGate,
) -> Option<std::sync::Arc<crate::services::local_engine::Engine>> {
    use crate::services::local_engine::Engine;
    if let Some(id) = choice.model.parakeet() {
        if !models.helper_available() {
            return None;
        }
        let reservation = models.reserve(id);
        reservation.verify(|| live()).ok()?;
        return Some(Engine::start(reservation));
    }
    let (speech, locale) = (speech?, choice.locale.as_deref()?);
    speech
        .installed(locale)
        .then(|| Engine::apple(speech.recognition(locale)))
}

/// Records what the provider answered for `key`. Only native code writes a key's status, because
/// only it knows which key was sent. Answers false when nothing could be recorded for that key.
pub(super) fn record_key_status(
    app: &AppHandle<impl tauri::Runtime>,
    key: KeyRef,
    status: KeyStatus,
) -> bool {
    app.state::<credentials::CredentialService>()
        .record_status(&app.state::<EchoStorage>(), key, status, |update| {
            crate::commands::storage::events::emit_settings(app, update)
        })
        .unwrap_or_else(|_| {
            eprintln!("Provider credential status could not be saved.");
            false
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_support::{cleanup, initialized, test_database};
    use crate::storage::HostedMode;

    // Keep: a removed model blocks Hosted work and the key check that would contact a provider,
    // while Local keeps recording with the same saved id.
    #[test]
    fn a_removed_hosted_model_blocks_hosted_work_and_key_checks_but_not_local() {
        use crate::services::{credentials::tests::CountingStore, local_models::LocalModels};
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let path = dir.path().join("settings.sqlite3");
        let store = CountingStore::default();
        let app = tauri::test::mock_builder()
            .manage(credentials::CredentialService::new(store.clone()))
            .manage(initialized(&path))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let storage = app.state::<EchoStorage>();
        storage
            .set_provider_key_saved("deepgram-nova-3", true)
            .unwrap();
        for id in providers::retired::ACCOUNTS {
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "UPDATE settings SET value_json=json_set(value_json,'$.providerId',?1)",
                    [id],
                )
                .unwrap();
            let hosted = storage.read_settings().unwrap().settings;
            let required = SttJobError::hosted_model_required();
            assert_eq!(
                serde_json::to_value(&required).unwrap(),
                serde_json::json!({
                    "code": "hosted_model_required", "stage": "settings", "retryable": false,
                    "message": "Choose a transcription model in Transcription > Hosted models.",
                })
            );
            assert_eq!(
                freeze_settings(hosted.clone(), &models, None).unwrap_err(),
                required
            );
            assert_eq!(phrasebook_fit(&hosted).unwrap_err(), required);
            // The app manages no HTTP client, so a check that got further would panic.
            for checked in ["deepgram-nova-3", id] {
                let request = serde_json::json!({"providerId": checked});
                let error = tauri::async_runtime::block_on(super::super::probe::probe_provider(
                    serde_json::from_value(request).unwrap(),
                    app.handle().clone(),
                ))
                .unwrap_err();
                let refused = if checked == id {
                    SttJobErrorCode::InvalidJob
                } else {
                    SttJobErrorCode::HostedModelRequired
                };
                assert_eq!(error.code, refused);
            }

            let local = PersistedSettings {
                transcription_source: TranscriptionSource::Local,
                phrasebook_terms: vec!["Fixture".into()],
                ..hosted
            };
            let fit = phrasebook_fit(&local).unwrap();
            assert_eq!((fit.provider_id, fit.saved, fit.sent), (None, 1, 0));
            let frozen = freeze_settings(local, &models, None).unwrap();
            assert_eq!(frozen.provider_id, None);
            assert!(frozen.hosted_provider().is_err());
            frozen.local.unwrap().stop();
        }
        assert!(store.calls().is_empty());
    }

    // Keep: a recording keeps the fallback it started with. Only a Hosted recording has one, and
    // freezing it neither starts an engine nor asks whether the choice is still installed.
    #[test]
    fn only_a_hosted_recording_freezes_the_fallback_and_starts_no_engine() {
        use crate::services::local_models::LocalModels;
        use crate::storage::{HostedFallback, LocalModel};
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let choice = Some(HostedFallback {
            model: LocalModel::AppleSpeech,
            locale: Some("en-GB".into()),
        });
        let mut settings = PersistedSettings {
            hosted_fallback: choice.clone(),
            local_model: LocalModel::ParakeetQ8,
            ..Default::default()
        };
        let hosted = freeze_settings(settings.clone(), &models, None).unwrap();
        assert_eq!(hosted.fallback, choice);
        assert_eq!(hosted.provider_id, Some(ProviderId::GroqWhisperTurbo));
        assert!(hosted.local.is_none());
        assert_eq!(models.engine.status().sequence, 0);
        // Check key uses the same settings and must never answer with a local model.
        let check = freeze_provider_settings(&settings, ProviderId::DeepgramNova3).unwrap();
        assert_eq!(check.fallback, None);
        settings.transcription_source = TranscriptionSource::Local;
        let local = freeze_settings(settings, &models, None).unwrap();
        assert_eq!(local.fallback, None);
        local.local.unwrap().stop();
    }

    // Keep: the saved choice can be removed or replaced on disk while a recording runs. Only the
    // chosen edition or language counts, never another one that happens to be installed.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn the_fallback_opens_only_the_chosen_model_while_it_is_installed() {
        use crate::services::{apple_speech::AppleSpeech, local_models::LocalModels};
        use crate::storage::{HostedFallback, LocalModel, LOCAL_MODEL_Q8};
        let dir = tempfile::tempdir().unwrap();
        // Two tiny files stand in for the models. The Parakeet helper only has to be there, and
        // nothing exists at the path of the Apple one.
        use std::os::unix::fs::PermissionsExt;
        let helper = dir.path().canonicalize().unwrap().join("helper");
        std::fs::write(&helper, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let models = LocalModels::fixture(dir.path().into(), None, helper.clone());
        let speech = AppleSpeech::fixture(dir.path().join("absent"), true);
        let parakeet = HostedFallback {
            model: LocalModel::ParakeetQ8,
            locale: None,
        };
        let apple = HostedFallback {
            model: LocalModel::AppleSpeech,
            locale: Some("en-GB".into()),
        };
        let live: crate::services::dictation::DispatchGate = std::sync::Arc::new(|| true);
        let open = |choice| open_fallback(choice, &models, Some(&speech), &live);
        let engine = open(&parakeet).expect("the installed model");
        assert_eq!(engine.model(), LOCAL_MODEL_Q8);
        engine.stop();
        assert!(open(&apple).is_none());
        assert!(open_fallback(&apple, &models, None, &live).is_none());
        // The other edition stays.
        let other = HostedFallback {
            model: LocalModel::Parakeet,
            locale: None,
        };
        std::fs::remove_file(dir.path().join("models/small-q8.gguf")).unwrap();
        assert!(open(&parakeet).is_none());
        open(&other).expect("the other edition").stop();
        // Its helper goes too.
        std::fs::remove_file(helper).unwrap();
        assert!(open(&other).is_none());
    }

    // Keep: a key the provider already refused is known from saved settings. A recording with a
    // fallback goes local without unlocking the store. Every other recording asks as before.
    #[test]
    fn a_refused_key_is_not_read_again_for_a_recording_with_a_fallback() {
        use crate::services::credentials::{tests::CountingStore, CredentialService};
        use crate::storage::{HostedFallback, LocalModel};
        let provider = ProviderId::DeepgramNova3;
        let dir = tempfile::tempdir().unwrap();
        let store = CountingStore::default();
        let app = tauri::test::mock_builder()
            .manage(CredentialService::new(store.clone()))
            .manage(initialized(&dir.path().join("settings.sqlite3")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let storage = app.state::<EchoStorage>();
        let service = app.state::<CredentialService>();
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        let settings = storage.read_settings().unwrap().settings;
        let plain = freeze_provider_settings(&settings, provider).unwrap();
        let configured = FrozenJobSettings {
            fallback: Some(HostedFallback {
                model: LocalModel::ParakeetQ8,
                locale: None,
            }),
            ..plain.clone()
        };
        let resolve = |settings: &FrozenJobSettings| {
            store.reset_calls();
            let result =
                tauri::async_runtime::block_on(resolve_credential(app.handle(), settings.clone()));
            (result, store.calls().len())
        };
        let (key, reads) = resolve(&configured);
        assert_eq!(reads, 2, "construct and read");
        assert!(record_key_status(
            app.handle(),
            key.unwrap().reference(),
            KeyStatus::Invalid
        ));
        let (refused, reads) = resolve(&configured);
        let code = refused.err().unwrap().code;
        assert_eq!(code, SttJobErrorCode::ProviderCredentialRejected);
        assert_eq!(reads, 0);
        let (asked, reads) = resolve(&plain);
        assert!(asked.is_ok() && reads == 2);
    }

    // Keep: explicit check and transcription share missing-vs-denied reconciliation and public error codes.
    #[test]
    fn credentials_resolution_distinguishes_missing_items_from_access_denial() {
        use crate::services::credentials::{
            tests::CountingStore, CredentialService, CredentialStore,
        };
        for provider in ProviderId::ALL {
            for denied in [false, true] {
                let path = test_database("echo-resolve");
                let storage = initialized(&path);
                let store = CountingStore::default();
                let service = CredentialService::new(store.clone());
                service
                    .save(&storage, provider, "synthetic-fixture", |_| {})
                    .unwrap();
                if denied {
                    store.deny_reads(true);
                } else {
                    store.delete("app.echostt.desktop", provider).unwrap();
                }
                store.reset_calls();
                let updates = std::cell::Cell::new(0);
                let error = resolve_credential_with(&service, &storage, provider, |_| {
                    updates.set(updates.get() + 1);
                })
                .unwrap_err();
                assert_eq!(
                    error.code,
                    if denied {
                        SttJobErrorCode::CredentialUnavailable
                    } else {
                        SttJobErrorCode::MissingProviderKey
                    }
                );
                assert_eq!(updates.get(), if denied { 0 } else { 1 });
                assert_eq!(
                    storage.read_settings().unwrap().settings.provider_key_saved
                        [provider.account()],
                    denied
                );
                assert_eq!(store.calls(), ["construct", "read"]);
                drop(storage);
                cleanup(&path);
            }
        }
    }

    // Keep: a recording and Check key are the two places a provider can refuse a key. Each ends
    // correction with that key and records the refusal, and touches no other permission.
    #[test]
    fn both_status_writers_revoke_only_the_rejected_transcription_reference() {
        use super::super::{pipeline, probe};
        use crate::providers::{keys::KeyProvider, ProviderError, ProviderErrorCode};
        use crate::services::local_models::LocalModels;
        use credentials::{polish::Action, tests::CountingStore, CredentialService};
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let app = tauri::test::mock_builder()
            .manage(models.clone())
            .manage(CredentialService::new(CountingStore::default()))
            .manage(initialized(&dir.path().join("db")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let db = app.state::<EchoStorage>();
        let service = app.state::<CredentialService>();
        let entries = || {
            serde_json::to_value(service.polish.snapshot().unwrap()).unwrap()["entries"]
                .as_array()
                .unwrap()
                .clone()
        };
        let status = |id: ProviderId| {
            let settings = db.read_settings().unwrap().settings;
            settings.provider_key_statuses[id.account()].clone()
        };
        let save_valid = |id: ProviderId| {
            service.save(&db, id, "synthetic", |_| {}).unwrap();
            let key = service.resolve(&db, id, |_| {}).unwrap().reference();
            assert!(record_key_status(app.handle(), key, KeyStatus::Valid));
            assert_eq!(status(id), "valid");
        };
        let refused = || {
            Err(ProviderError::new(
                ProviderErrorCode::CredentialRejected,
                "Fixture key rejected.",
            ))
        };
        let reject = |id: ProviderId, from_check: bool| {
            let error = tauri::async_runtime::block_on(async {
                if from_check {
                    let request = serde_json::json!({"providerId": id.as_str()});
                    let request = serde_json::from_value(request).unwrap();
                    let handle = app.handle().clone();
                    probe::probe_with(request, handle, |_, _, _| async { refused() })
                        .await
                        .unwrap_err()
                } else {
                    let settings = db.read_settings().unwrap().settings;
                    let frozen = freeze_provider_settings(&settings, id).unwrap();
                    let handle = app.handle().clone();
                    let cell = pipeline::DictationCredential::recording(move |key| {
                        record_key_status(&handle, key, KeyStatus::Invalid);
                    });
                    pipeline::transcribe_strict_wav_with(
                        &cell,
                        std::sync::Arc::new(|| true),
                        || resolve_credential(app.handle(), frozen),
                        |_| async { refused() },
                    )
                    .await
                    .unwrap_err()
                }
            });
            assert_eq!(error.code, SttJobErrorCode::ProviderCredentialRejected);
            assert_eq!(status(id), "invalid");
        };
        for from_check in [false, true] {
            let id = ProviderId::GroqWhisperTurbo;
            save_valid(id);
            let index = KeyProvider::Groq as usize;
            assert_eq!(entries()[index]["provider"], "groq");
            let job = service
                .polish
                .begin(
                    &models.engine,
                    KeyProvider::Groq,
                    entries()[index]["generation"].as_str().unwrap(),
                    Action::Inspect,
                )
                .unwrap();
            service
                .run_polish(&db, &models.engine, job, |_| {})
                .unwrap();
            let before = entries();
            assert_eq!(before[index]["presence"], "saved");
            reject(id, from_check);
            for (i, entry) in entries().iter().enumerate() {
                if i == index {
                    assert_eq!(entry["presence"], "unknown");
                    assert_ne!(entry["generation"], before[i]["generation"]);
                } else {
                    assert_eq!(*entry, before[i])
                }
            }
            // A refused Deepgram key says nothing about any other company's key.
            let id = ProviderId::DeepgramNova3;
            let index = id.key_provider() as usize;
            save_valid(id);
            let before = entries();
            reject(id, from_check);
            for (i, entry) in entries().iter().enumerate() {
                assert_eq!(*entry == before[i], i != index, "{entry}");
            }
        }
    }

    #[test]
    fn provider_warnings_persist_and_repeated_status_does_not_write() {
        use credentials::{tests::CountingStore, CredentialService};
        let path = test_database("echo-provider-status");
        let storage = initialized(&path);
        let service = CredentialService::new(CountingStore::default());
        // Scribe v3 records its outcome under the name its key was first saved with.
        for (id, account) in [
            (ProviderId::GroqWhisperTurbo, "groq-whisper-turbo"),
            (ProviderId::ElevenLabsScribeV3, "elevenlabs-scribe-v2"),
        ] {
            service.save(&storage, id, "synthetic", |_| {}).unwrap();
            let key = service.resolve(&storage, id, |_| {}).unwrap().reference();
            let before = storage
                .read_settings()
                .unwrap()
                .settings
                .provider_key_statuses;
            for status in [KeyStatus::Invalid, KeyStatus::Valid] {
                let mut expected = before.clone();
                expected.insert(account.into(), status.as_str().into());
                let published = std::cell::RefCell::new(None);
                let record = || {
                    service
                        .record_status(&storage, key, status, |update| {
                            let statuses = &update.current.settings.provider_key_statuses;
                            published.replace(Some(statuses.clone()));
                        })
                        .unwrap()
                };
                assert!(record());
                assert_eq!(published.take(), Some(expected));
                assert!(record());
                assert_eq!(published.take(), None);
            }
        }
        drop(storage);
        cleanup(&path);
    }

    // Keep: each switch reaches its own request option, and both options stay on by default.
    #[test]
    fn frozen_options_follow_their_own_model_switch() {
        for (scribe_keep_fillers, deepgram_share_audio) in
            [(false, false), (true, false), (false, true)]
        {
            let settings = PersistedSettings {
                scribe_keep_fillers,
                deepgram_share_audio,
                ..Default::default()
            };
            for provider in [ProviderId::ElevenLabsScribeV3, ProviderId::DeepgramNova3] {
                assert_eq!(
                    freeze_provider_settings(&settings, provider)
                        .unwrap()
                        .options,
                    RequestOptions {
                        remove_fillers: !scribe_keep_fillers,
                        training_opt_out: !deepgram_share_audio,
                    }
                );
            }
        }
    }

    // Keep: the English Phrasebook sentence is sent only for English. Auto-detect and every
    // other saved language get the terms alone, so the prompt never pulls non-English audio
    // towards English. The user's own prompt is passed through unchanged when it fits. OpenAI
    // receives the terms as keywords, so its prompt never repeats them.
    #[test]
    fn frozen_prompt_uses_the_english_sentence_only_for_english() {
        const ENGLISH: &str = "This is English dictation for software and product work. Use these exact spellings when heard: Sample, Echo.";
        const NEUTRAL: &str = "Sample, Echo.";
        for (language, phrasebook) in [
            (None, NEUTRAL),
            (Some(""), NEUTRAL),
            (Some("es"), NEUTRAL),
            (Some("pt-BR"), NEUTRAL),
            (Some("fil"), NEUTRAL),
            (Some("en"), ENGLISH),
            (Some("en-US"), ENGLISH),
            (Some("en-GB"), ENGLISH),
            (Some("EN"), ENGLISH),
        ] {
            for (provider, phrasebook) in [
                (ProviderId::GroqWhisperTurbo, Some(phrasebook)),
                (ProviderId::OpenAiTranscribe, None),
            ] {
                let settings = PersistedSettings {
                    language_mode: if language.is_some() {
                        LanguageMode::Fixed
                    } else {
                        LanguageMode::Automatic
                    },
                    language: language.map(str::to_owned),
                    phrasebook_terms: vec!["Sample".into(), "Echo".into()],
                    ..Default::default()
                };
                let frozen = freeze_provider_settings(&settings, provider).unwrap();
                assert_eq!(frozen.prompt.as_deref(), phrasebook, "{language:?}");
                let settings = PersistedSettings {
                    custom_prompt: Some("Custom instruction".into()),
                    ..settings
                };
                let frozen = freeze_provider_settings(&settings, provider).unwrap();
                let custom = ["Custom instruction"].into_iter().chain(phrasebook);
                assert_eq!(
                    frozen.prompt,
                    Some(custom.collect::<Vec<_>>().join("\n\n")),
                    "{language:?}"
                );
            }
        }
        // Without Phrasebook terms the custom prompt travels alone, whatever the language.
        let settings = PersistedSettings {
            custom_prompt: Some("Custom instruction".into()),
            language: None,
            ..Default::default()
        };
        let frozen = freeze_provider_settings(&settings, ProviderId::GroqWhisperTurbo).unwrap();
        assert_eq!(frozen.prompt.as_deref(), Some("Custom instruction"));
    }

    /// The Phrasebook terms that a Groq request of this recording is said to carry.
    fn counted_terms(frozen: &FrozenJobSettings) -> Option<usize> {
        use crate::storage::{test_support::transcript, HostedUsage, UsagePurpose};
        let request = HostedUsage::new(ProviderId::GroqWhisperTurbo);
        let _sent = (frozen.usage).submitted(UsagePurpose::Segment, None, request);
        let record = transcript("any", "2026-01-01T00:00:00Z");
        let noted = frozen.usage.snapshot(&record, false, None);
        noted.attempts[0].hosted.unwrap().terms
    }

    #[test]
    fn segments_frozen_prompt_keeps_custom_then_phrasebook_and_defaults_to_none() {
        for provider in [ProviderId::GroqWhisperTurbo, ProviderId::OpenAiTranscribe] {
            for terms in [vec![], vec!["Sample".into(), "Echo".into()]] {
                let settings = PersistedSettings {
                    custom_prompt: Some("Custom instruction".into()),
                    phrasebook_terms: terms.clone(),
                    language_mode: crate::storage::LanguageMode::Fixed,
                    language: Some("en".into()),
                    ..Default::default()
                };
                let frozen = freeze_provider_settings(&settings, provider).unwrap();
                assert_eq!(frozen.keyterms, terms);
                let groq = provider == ProviderId::GroqWhisperTurbo;
                assert_eq!(counted_terms(&frozen), groq.then_some(terms.len()));
                let phrasebook = if terms.is_empty() || provider == ProviderId::OpenAiTranscribe {
                    String::new()
                } else {
                    "\n\nThis is English dictation for software and product work. Use these exact spellings when heard: Sample, Echo.".into()
                };
                assert_eq!(
                    frozen.prompt.as_deref(),
                    Some(format!("Custom instruction{phrasebook}").as_str())
                );
            }
            let frozen = freeze_provider_settings(&PersistedSettings::default(), provider).unwrap();
            assert_eq!(frozen.prompt, None);
        }
        // Only the terms that fit beside the custom prompt are counted.
        let settings = PersistedSettings {
            custom_prompt: Some("a ".repeat(300)),
            phrasebook_terms: (0..100).map(|n| format!("term{n}")).collect(),
            ..Default::default()
        };
        let frozen = freeze_provider_settings(&settings, ProviderId::GroqWhisperTurbo).unwrap();
        let sent = frozen.prompt.as_ref().unwrap().matches("term").count();
        assert!((1..100).contains(&sent), "{sent}");
        assert_eq!(counted_terms(&frozen), Some(sent));
        let settings = PersistedSettings {
            custom_prompt: Some("Custom instruction".into()),
            phrasebook_terms: vec!["Sample".into(), "Echo".into()],
            ..Default::default()
        };
        assert_eq!(
            freeze_provider_settings(&settings, ProviderId::DeepgramNova3)
                .unwrap()
                .keyterms,
            settings.phrasebook_terms
        );
        assert_eq!(
            freeze_provider_settings(&settings, ProviderId::DeepgramNova3)
                .unwrap()
                .prompt,
            None
        );
    }

    // Keep: Debug log says when a model does not receive the whole Phrasebook or custom
    // prompt, with counts only, and the dashboard reads the same counts. The log facade
    // accepts one logger per process, so this runs in a child process.
    #[test]
    fn phrasebook_fit_is_logged_only_with_diagnostics_and_never_with_text() {
        const CHILD: &str = "ECHO_TEST_PHRASEBOOK_FIT_LOG_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            let status = crate::test_support::clear_child_environment(&mut command)
                .env(CHILD, "1")
                .args([
                    "--exact",
                    "commands::stt::settings::tests::phrasebook_fit_is_logged_only_with_diagnostics_and_never_with_text",
                    "--nocapture",
                ])
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        struct Records(std::sync::Mutex<Vec<String>>);
        static RECORDS: Records = Records(std::sync::Mutex::new(Vec::new()));
        impl log::Log for Records {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, record: &log::Record<'_>) {
                self.0.lock().unwrap().push(record.args().to_string());
            }
            fn flush(&self) {}
        }
        log::set_logger(&RECORDS).unwrap();
        log::set_max_level(log::LevelFilter::Info);

        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(crate::services::local_models::LocalModels::new(
            dir.path().into(),
        ));
        let app = tauri::test::mock_builder()
            .manage(initialized(&dir.path().join("db")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap()
        };
        let (dashboard, overlay) = (window("dashboard"), window("overlay"));
        let read = |patch: serde_json::Value| {
            let storage = app.state::<EchoStorage>();
            let revision = storage.read_settings().unwrap().revision;
            storage
                .update_settings(revision, serde_json::from_value(patch).unwrap())
                .unwrap();
            let fit =
                tauri::async_runtime::block_on(super::super::get_phrasebook_fit(dashboard.clone()))
                    .unwrap();
            serde_json::to_value(fit).unwrap()
        };
        let fixtures = |count: usize| -> Vec<String> {
            (0..count).map(|i| format!("Fixture {i:03}")).collect()
        };
        let logged = |provider: ProviderId, debug: bool, terms: &[String], prompt: &str| {
            RECORDS.0.lock().unwrap().clear();
            let settings = PersistedSettings {
                provider_id: provider.as_str().into(),
                debug_logging_enabled: debug,
                phrasebook_terms: terms.to_vec(),
                custom_prompt: Some(prompt.into()),
                ..Default::default()
            };
            freeze_settings(settings, &models, None).unwrap();
            RECORDS.0.lock().unwrap().clone()
        };
        let long = "invented words ".repeat(40);
        // Scribe v3 takes no term over 50 characters, however new it is.
        let newest_too_long = [fixtures(2), vec!["x".repeat(51)]].concat();
        // A Fixture term costs 9 of Groq's estimated tokens and 12 of Deepgram's.
        for (provider, terms, prompt, sent, cut) in [
            (
                ProviderId::GroqWhisperTurbo,
                fixtures(100),
                "Short note",
                24,
                false,
            ),
            (
                ProviderId::GroqWhisperTurbo,
                fixtures(2),
                long.as_str(),
                2,
                true,
            ),
            (ProviderId::GroqWhisperTurbo, vec![], long.as_str(), 0, true),
            (
                ProviderId::OpenAiTranscribe,
                fixtures(100),
                long.as_str(),
                50,
                false,
            ),
            (ProviderId::DeepgramNova3, fixtures(100), "", 41, false),
            (
                ProviderId::ElevenLabsScribeV3,
                newest_too_long,
                long.as_str(),
                2,
                false,
            ),
        ] {
            let (id, saved) = (provider.as_str(), terms.len());
            assert_eq!(
                logged(provider, true, &terms, prompt),
                [format!(
                    "phrasebook_fit provider={id} saved={saved} sent={sent} prompt_cut={cut}"
                )]
            );
            assert!(logged(provider, false, &terms, prompt).is_empty());
            assert_eq!(
                read(serde_json::json!({
                    "providerId": id, "phrasebookTerms": terms, "customPrompt": prompt
                })),
                serde_json::json!({
                    "providerId": id, "saved": saved, "sent": sent, "promptCut": cut
                })
            );
        }
        for provider in ProviderId::ALL {
            assert!(logged(provider, true, &fixtures(2), "Short note").is_empty());
        }
        // Groq would take these terms and cut this prompt. Local uses neither.
        assert_eq!(
            read(serde_json::json!({
                "providerId": "groq-whisper-turbo", "transcriptionSource": "local",
                "phrasebookTerms": fixtures(2), "customPrompt": long
            })),
            serde_json::json!({"providerId": null, "saved": 2, "sent": 0, "promptCut": false})
        );
        assert_eq!(
            tauri::async_runtime::block_on(super::super::get_phrasebook_fit(overlay)).unwrap_err(),
            "window_not_authorized"
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn frozen_local_recognition_evidence_is_independent_of_polish_eligibility() {
        use crate::services::{local_models::LocalModels, polish::Language};
        use crate::storage::LocalModel;
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let speech =
            crate::services::apple_speech::AppleSpeech::fixture(dir.path().join("unused"), true);
        for (model, mode, tag, expected) in [
            (
                LocalModel::Parakeet,
                LanguageMode::Fixed,
                Some("en-US"),
                Language::English,
            ),
            (
                LocalModel::ParakeetQ8,
                LanguageMode::Dynamic,
                None,
                Language::Bilingual,
            ),
            (
                LocalModel::AppleSpeech,
                LanguageMode::Automatic,
                None,
                Language::English,
            ),
            (
                LocalModel::AppleSpeech,
                LanguageMode::Fixed,
                Some("es"),
                Language::Unsupported,
            ),
            (
                LocalModel::AppleSpeech,
                LanguageMode::Dynamic,
                None,
                Language::Bilingual,
            ),
        ] {
            let settings = PersistedSettings {
                transcription_source: TranscriptionSource::Local,
                local_model: model,
                apple_speech_locale: Some("en-GB".into()),
                language: tag.map(str::to_owned),
                language_mode: mode,
                favorite_languages: vec!["en".into(), "es".into()],
                ..Default::default()
            };
            let frozen = freeze_settings(settings, &models, Some(&speech)).unwrap();
            assert_eq!(
                frozen.language.as_deref(),
                (model == LocalModel::AppleSpeech).then_some("en-GB")
            );
            assert_eq!(Language::for_job(&frozen), expected);
            frozen.local.unwrap().stop();
        }
    }

    /// The Hosted choice under which Scribe v3 Live hears the user.
    fn live_choice() -> PersistedSettings {
        PersistedSettings {
            provider_id: ProviderId::ElevenLabsScribeV3.as_str().into(),
            scribe_mode: HostedMode::Live,
            ..Default::default()
        }
    }

    /// The Hosted choice under which Nova-3 Live hears the user.
    fn live_nova_3() -> PersistedSettings {
        PersistedSettings {
            provider_id: ProviderId::DeepgramNova3.as_str().into(),
            deepgram_mode: HostedMode::Live,
            ..Default::default()
        }
    }

    // Keep: one place decides that a recording is live, and each of its four conditions counts.
    // Without one of them the recording is the one Regular makes. The mode of another model
    // changes nothing.
    #[test]
    fn a_recording_is_live_only_in_the_live_mode_of_its_own_model_on_a_mac() {
        use crate::services::local_models::LocalModels;
        use HostedMode::{Live, Regular};
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let mut lives = Vec::new();
        for os in ["macos", "windows", "linux"] {
            for source in [TranscriptionSource::Hosted, TranscriptionSource::Local] {
                for provider in ProviderId::ALL {
                    for (scribe_mode, deepgram_mode) in [
                        (Regular, Regular),
                        (Regular, Live),
                        (Live, Regular),
                        (Live, Live),
                    ] {
                        let case = format!(
                            "{os} {source:?} {provider:?} Scribe {scribe_mode:?} \
                             Nova-3 {deepgram_mode:?}"
                        );
                        let settings = PersistedSettings {
                            transcription_source: source,
                            provider_id: provider.as_str().into(),
                            scribe_mode,
                            deepgram_mode,
                            ..Default::default()
                        };
                        let regular = PersistedSettings {
                            scribe_mode: Regular,
                            deepgram_mode: Regular,
                            ..settings.clone()
                        };
                        let expected = os == "macos"
                            && source == TranscriptionSource::Hosted
                            && match provider {
                                ProviderId::ElevenLabsScribeV3 => scribe_mode == Live,
                                ProviderId::DeepgramNova3 => deepgram_mode == Live,
                                _ => false,
                            };
                        if expected {
                            lives.push((provider, scribe_mode, deepgram_mode));
                        }
                        assert_eq!(settings.runs_live(os), expected, "{case}");
                        let frozen = freeze_settings_on(os, settings.clone(), &models, None);
                        let frozen = frozen.unwrap();
                        assert_eq!(frozen.live, expected, "{case}");
                        assert_eq!(frozen.provider_id, regular_provider(&regular), "{case}");
                        if let Some(engine) = frozen.local {
                            engine.stop();
                        }
                        let fit = |settings: &PersistedSettings| {
                            let fit = phrasebook_fit_on(os, settings).unwrap();
                            serde_json::to_value(fit).unwrap()
                        };
                        let mut same = fit(&regular);
                        if expected {
                            same["live"] = true.into();
                        }
                        assert_eq!(fit(&settings), same, "{case}");
                    }
                }
            }
        }
        // Two choices of a model and its mode, each with either mode of the other model.
        assert_eq!(
            lives,
            [
                (ProviderId::ElevenLabsScribeV3, Live, Regular),
                (ProviderId::ElevenLabsScribeV3, Live, Live),
                (ProviderId::DeepgramNova3, Regular, Live),
                (ProviderId::DeepgramNova3, Live, Live),
            ]
        );
    }

    fn regular_provider(settings: &PersistedSettings) -> Option<ProviderId> {
        (settings.transcription_source == TranscriptionSource::Hosted)
            .then(|| ProviderId::try_from(settings.provider_id.as_str()).unwrap())
    }

    // Keep: Check key sends its short silence as one request, whatever the mode is, so it can
    // never open a live session.
    #[test]
    fn check_key_stays_a_recorded_request_while_live_is_selected() {
        for settings in [live_choice(), live_nova_3()] {
            assert!(settings.runs_live(PLATFORM));
            for provider in ProviderId::ALL {
                let check = freeze_provider_settings(&settings, provider).unwrap();
                assert!(!check.live, "{provider:?}");
                assert_eq!(check.provider_id, Some(provider));
            }
        }
    }

    // Keep: Scribe v3 Live takes fewer terms than Scribe v3. Settings and the Debug log report
    // what the live request really holds.
    #[test]
    fn the_phrasebook_fit_of_a_live_selection_counts_what_the_live_request_holds() {
        // Twenty terms of 49 characters use 980 of its 1,000, and Scribe v3 takes them all.
        let terms: Vec<_> = (0..30)
            .map(|i| format!("{i:02}{}", "x".repeat(47)))
            .collect();
        let live = PersistedSettings {
            phrasebook_terms: terms.clone(),
            ..live_choice()
        };
        let fit = |os: &str| serde_json::to_value(phrasebook_fit_on(os, &live).unwrap()).unwrap();
        assert_eq!(
            fit("macos"),
            serde_json::json!({
                "providerId": "elevenlabs-scribe-v3", "saved": 30, "sent": 20,
                "promptCut": false, "live": true
            })
        );
        assert_eq!(
            fit("windows"),
            serde_json::json!({
                "providerId": "elevenlabs-scribe-v3", "saved": 30, "sent": 30, "promptCut": false
            })
        );
        let models = std::sync::Arc::new(crate::services::local_models::LocalModels::new(
            tempfile::tempdir().unwrap().path().into(),
        ));
        let route = freeze_settings(live, &models, None).unwrap();
        assert!(
            scribe_options(&route).keyterms() == terms[10..],
            "other terms"
        );
    }

    // Keep: Nova-3 takes the same terms in both modes, and never the count of Scribe v3 Live.
    #[test]
    fn the_phrasebook_fit_of_a_live_nova_3_selection_is_that_of_regular() {
        // A term costs twelve of the 500 tokens. Scribe v3 Live would take ninety of them.
        let live = PersistedSettings {
            phrasebook_terms: (0..100).map(|i| format!("Fixture {i:03}")).collect(),
            ..live_nova_3()
        };
        let regular = PersistedSettings {
            deepgram_mode: HostedMode::Regular,
            ..live.clone()
        };
        let fit = |os: &str, settings: &PersistedSettings| {
            serde_json::to_value(phrasebook_fit_on(os, settings).unwrap()).unwrap()
        };
        let mut counts = serde_json::json!({
            "providerId": "deepgram-nova-3", "saved": 100, "sent": 41, "promptCut": false
        });
        assert_eq!(fit("macos", &regular), counts);
        assert_eq!(fit("windows", &live), counts);
        counts["live"] = true.into();
        assert_eq!(fit("macos", &live), counts);
    }

    // Keep: a live recording asks the network only with a key that may still work, with a
    // fallback or without one. One known to be refused is not even read.
    #[test]
    fn a_live_recording_never_gets_a_missing_or_refused_key() {
        use crate::services::credentials::{tests::CountingStore, CredentialService};
        let provider = ProviderId::ElevenLabsScribeV3;
        let dir = tempfile::tempdir().unwrap();
        let store = CountingStore::default();
        let app = tauri::test::mock_builder()
            .manage(CredentialService::new(store.clone()))
            .manage(initialized(&dir.path().join("settings.sqlite3")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let storage = app.state::<EchoStorage>();
        let service = app.state::<CredentialService>();
        let models = std::sync::Arc::new(crate::services::local_models::LocalModels::new(
            dir.path().into(),
        ));
        let live = freeze_settings(live_choice(), &models, None).unwrap();
        assert!(live.live && !live.has_fallback());
        let resolve = |settings: &FrozenJobSettings| {
            store.reset_calls();
            let result =
                tauri::async_runtime::block_on(resolve_credential(app.handle(), settings.clone()));
            (result, store.calls().len())
        };
        let refusal = |result: Result<ResolvedKey, SttJobError>| result.err().unwrap().code;
        let (missing, reads) = resolve(&live);
        assert_eq!(refusal(missing), SttJobErrorCode::MissingProviderKey);
        assert_eq!(reads, 0);
        service
            .save(&storage, provider, "synthetic-fixture", |_| {})
            .unwrap();
        let (key, reads) = resolve(&live);
        assert_eq!(reads, 2, "construct and read");
        let key = key.unwrap().reference();
        assert!(record_key_status(app.handle(), key, KeyStatus::Invalid));
        let (refused, reads) = resolve(&live);
        assert_eq!(
            refusal(refused),
            SttJobErrorCode::ProviderCredentialRejected
        );
        assert_eq!(reads, 0);
        service
            .save(&storage, provider, "synthetic-other", |_| {})
            .unwrap();
        assert!(resolve(&live).0.is_ok(), "a new key works again");
    }
}
