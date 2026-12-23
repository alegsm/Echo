use tauri::{AppHandle, Manager};

use crate::providers::ProviderId;
use crate::services::credentials;
use crate::services::dictation::{
    FrozenJobSettings, LanguageContext, SttJobError, SttJobErrorCode, SttJobStage,
};
use crate::storage::{EchoStorage, LanguageMode, PersistedSettings};

use super::errors::{credential_error, credential_unavailable, settings_unavailable};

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
    let provider_id = ProviderId::try_from(settings.provider_id.as_str()).map_err(|_| {
        SttJobError::new(
            SttJobErrorCode::UnsupportedProvider,
            SttJobStage::Settings,
            false,
            "Unsupported transcription provider.",
        )
    })?;
    let mut frozen = freeze_provider_settings(&settings, provider_id)?;
    if settings.transcription_source == crate::storage::TranscriptionSource::Local {
        frozen.prompt = None;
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
    }
    Ok(frozen)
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
    let language_context = language_context(settings)?;
    let prompt = transcription_prompt(provider_id, settings);
    Ok(FrozenJobSettings {
        voice_isolation: settings.voice_isolation,
        correction: None,
        activity: Default::default(),
        local: None,
        provider_id,
        language_context,
        language: settings.language.clone(),
        prompt,
        keyterms: settings.phrasebook_terms.clone(),
        paste_after_transcription: settings.paste_after_transcription,
        restore_clipboard: settings.restore_clipboard,
        diagnostics: settings.debug_logging_enabled,
    })
}

fn transcription_prompt(provider_id: ProviderId, settings: &PersistedSettings) -> Option<String> {
    if !provider_id.accepts_prompt() {
        return None;
    }
    let phrasebook = if settings.phrasebook_terms.is_empty() {
        None
    } else {
        let terms = settings.phrasebook_terms.join(", ");
        // The sentence is English, and Groq expects the prompt in the audio's language, so
        // it is sent only when English is the saved language. Auto-detect and every other
        // language get the bare terms, which carry no language of their own.
        Some(if saved_language_is_english(settings) {
            format!(
                "This is English dictation for software and product work. Use these exact spellings when heard: {terms}."
            )
        } else {
            format!("{terms}.")
        })
    };
    let prompt = [settings.custom_prompt.clone(), phrasebook]
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!prompt.is_empty()).then_some(prompt)
}

/// True when the saved language's primary subtag is "en" ("en", "en-US", "en-GB").
fn saved_language_is_english(settings: &PersistedSettings) -> bool {
    settings
        .language
        .as_deref()
        .and_then(|tag| tag.split('-').next())
        .is_some_and(|primary| primary.eq_ignore_ascii_case("en"))
}

pub(super) async fn resolve_credential(
    app: &AppHandle<impl tauri::Runtime>,
    settings: FrozenJobSettings,
) -> Result<String, SttJobError> {
    if settings.local.is_some() {
        return Err(SttJobError::invalid());
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        resolve_credential_with(
            &app.state::<credentials::CredentialService>(),
            &app.state::<EchoStorage>(),
            settings,
            |update| crate::commands::storage::events::emit_settings(&app, update),
        )
    })
    .await
    .map_err(|_| credential_unavailable())?
}

fn resolve_credential_with(
    service: &credentials::CredentialService,
    storage: &EchoStorage,
    settings: FrozenJobSettings,
    publish: impl FnOnce(&crate::storage::SettingsUpdate),
) -> Result<String, SttJobError> {
    service
        .resolve(storage, settings.provider_id, publish)
        .map_err(credential_error)
}

// Status writes belong to native STT: the overlay cannot call dashboard-only settings commands.
pub(super) fn persist_provider_status(
    app: &AppHandle<impl tauri::Runtime>,
    settings: &FrozenJobSettings,
    status: &str,
) {
    if settings.local.is_some() {
        return;
    }
    let storage = app.state::<EchoStorage>();
    let service = app.try_state::<credentials::CredentialService>();
    let change = service
        .as_ref()
        .filter(|_| status == "invalid")
        .and_then(|service| service.polish.speech_change(settings.provider_id));
    let result = save_provider_status(&storage, settings, status);
    drop(change);
    match result {
        Ok(Some(update)) => {
            crate::commands::storage::events::emit_settings(app, &update);
        }
        Ok(None) => {}
        Err(_) => eprintln!("Provider credential status could not be saved."),
    }
}

fn save_provider_status(
    storage: &EchoStorage,
    frozen: &FrozenJobSettings,
    status: &str,
) -> crate::storage::StorageResult<Option<crate::storage::SettingsUpdate>> {
    let id = frozen.provider_id.account().as_str();
    loop {
        let current = storage.read_settings()?;
        if current
            .settings
            .provider_key_statuses
            .get(id)
            .is_some_and(|saved| saved == status)
        {
            return Ok(None);
        }
        match storage.update_settings(
            current.revision,
            crate::storage::SettingsPatch {
                provider_key_statuses: Some(
                    [(id.to_owned(), status.to_owned())].into_iter().collect(),
                ),
                ..Default::default()
            },
        ) {
            Err(crate::storage::StorageError::RevisionConflict { .. }) => continue,
            result => return result.map(Some),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_support::{cleanup, initialized, test_database};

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
                let settings =
                    freeze_provider_settings(&storage.read_settings().unwrap().settings, provider)
                        .unwrap();
                let error = resolve_credential_with(&service, &storage, settings, |_| {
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
                        [provider.account().as_str()],
                    denied
                );
                assert_eq!(store.calls(), ["construct", "read"]);
                drop(storage);
                cleanup(&path);
            }
        }
    }

    #[test]
    fn both_status_writers_revoke_only_the_rejected_transcription_reference() {
        use crate::services::local_models::LocalModels;
        use credentials::{
            polish::{Action, Provider, Source},
            tests::CountingStore,
            CredentialService,
        };
        let dir = tempfile::tempdir().unwrap();
        let models = std::sync::Arc::new(LocalModels::new(dir.path().into()));
        let app = tauri::test::mock_builder()
            .manage(models.clone())
            .manage(CredentialService::new(CountingStore::default()))
            .manage(initialized(&dir.path().join("db")))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let dashboard = tauri::WebviewWindowBuilder::new(&app, "dashboard", Default::default())
            .build()
            .unwrap();
        let db = app.state::<EchoStorage>();
        let service = app.state::<CredentialService>();
        let entries = || {
            serde_json::to_value(service.polish.snapshot().unwrap()).unwrap()["entries"]
                .as_array()
                .unwrap()
                .clone()
        };
        let save_valid = |id: ProviderId| {
            service.save(&db, id, "synthetic", |_| {}).unwrap();
            let settings = db.read_settings().unwrap().settings;
            let frozen = freeze_provider_settings(&settings, id).unwrap();
            save_provider_status(&db, &frozen, "valid").unwrap();
        };
        let reject = |id: ProviderId, from_dashboard: bool| {
            let current = db.read_settings().unwrap();
            if from_dashboard {
                tauri::async_runtime::block_on(
                    crate::commands::storage::settings::update_settings_with(
                        current.revision,
                        crate::storage::SettingsPatch {
                            provider_key_statuses: Some(
                                [(id.as_str().into(), "invalid".into())]
                                    .into_iter()
                                    .collect(),
                            ),
                            ..Default::default()
                        },
                        None,
                        dashboard.clone(),
                        || false,
                        |_, _| Ok(()),
                    ),
                )
                .unwrap();
            } else {
                let frozen = freeze_provider_settings(&current.settings, id).unwrap();
                persist_provider_status(app.handle(), &frozen, "invalid");
            }
            assert_eq!(
                db.read_settings().unwrap().settings.provider_key_statuses[id.as_str()],
                "invalid"
            );
        };
        for from_dashboard in [false, true] {
            let id = ProviderId::GroqWhisperTurbo;
            save_valid(id);
            let index = entries()
                .iter()
                .position(|e| e["provider"] == "groq" && e["source"] == "transcription")
                .unwrap();
            let job = service
                .polish
                .begin(
                    &models.engine,
                    Provider::Groq,
                    Source::Transcription,
                    entries()[index]["generation"].as_str().unwrap(),
                    Action::Inspect,
                )
                .unwrap();
            service.run_polish(&db, &models.engine, job).unwrap();
            let before = entries();
            assert_eq!(before[index]["presence"], "saved");
            reject(id, from_dashboard);
            for (i, entry) in entries().iter().enumerate() {
                if i == index {
                    assert_eq!(entry["presence"], "unknown");
                    assert_ne!(entry["generation"], before[i]["generation"]);
                } else {
                    assert_eq!(*entry, before[i])
                }
            }
            // AI Correction never observes the Voxtral speech key.
            let snapshot = || serde_json::to_value(service.polish.snapshot().unwrap()).unwrap();
            let before = snapshot();
            let id = ProviderId::MistralVoxtral3;
            save_valid(id);
            reject(id, from_dashboard);
            assert_eq!(snapshot(), before);
        }
    }

    #[test]
    fn provider_warnings_persist_and_repeated_status_does_not_write() {
        let path = test_database("echo-provider-status");
        let storage = initialized(&path);
        // Scribe v3 records its outcome against the key it shares with Scribe v2.
        for (id, account) in [
            (ProviderId::GroqWhisperTurbo, "groq-whisper-turbo"),
            (ProviderId::ElevenLabsScribeV3, "elevenlabs-scribe-v2"),
            (ProviderId::ElevenLabsScribeV2, "elevenlabs-scribe-v2"),
        ] {
            let before = storage
                .read_settings()
                .unwrap()
                .settings
                .provider_key_statuses;
            let frozen =
                freeze_provider_settings(&storage.read_settings().unwrap().settings, id).unwrap();
            for status in ["invalid", "valid"] {
                let update = save_provider_status(&storage, &frozen, status)
                    .unwrap()
                    .unwrap();
                let mut expected = before.clone();
                expected.insert(account.into(), status.into());
                assert_eq!(update.current.settings.provider_key_statuses, expected);
                assert!(save_provider_status(&storage, &frozen, status)
                    .unwrap()
                    .is_none());
            }
        }
        drop(storage);
        cleanup(&path);
    }

    // Keep: the English Phrasebook sentence is sent only for English. Auto-detect and every
    // other saved language get the terms alone, so the prompt never pulls non-English audio
    // towards English. The user's own prompt is passed through unchanged in every case.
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
            for provider in [ProviderId::GroqWhisperTurbo, ProviderId::OpenAiTranscribe] {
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
                assert_eq!(frozen.prompt.as_deref(), Some(phrasebook), "{language:?}");
                let settings = PersistedSettings {
                    custom_prompt: Some("Custom instruction".into()),
                    ..settings
                };
                let frozen = freeze_provider_settings(&settings, provider).unwrap();
                assert_eq!(
                    frozen.prompt,
                    Some(format!("Custom instruction\n\n{phrasebook}")),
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
                let phrasebook = if terms.is_empty() {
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
        let settings = PersistedSettings {
            custom_prompt: Some("Custom instruction".into()),
            phrasebook_terms: vec!["Sample".into(), "Echo".into()],
            ..Default::default()
        };
        assert_eq!(
            freeze_provider_settings(&settings, ProviderId::XaiStt)
                .unwrap()
                .keyterms,
            settings.phrasebook_terms
        );
        assert_eq!(
            freeze_provider_settings(&settings, ProviderId::XaiStt)
                .unwrap()
                .prompt,
            None
        );
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn frozen_local_recognition_evidence_is_independent_of_polish_eligibility() {
        use crate::services::{local_models::LocalModels, polish::Language};
        use crate::storage::{LocalModel, TranscriptionSource};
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
}
