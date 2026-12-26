use crate::providers::{keys::KeyProvider, retired, ProviderId};
use crate::services::local_models::ModelId;

use super::models::{
    HostedFallback, HostedMode, LanguageMode, LocalModel, PersistedSettings, SettingsField,
    SettingsPatch, StorageError, StorageResult, TranscriptRecord, TranscriptTiming,
    MAX_AUDIO_BYTES,
};

const LANGUAGES: [&str; 10] = ["en", "es", "pt", "fr", "de", "it", "nl", "ja", "ko", "zh"];

impl LocalModel {
    pub(crate) fn parakeet(self) -> Option<ModelId> {
        match self {
            Self::Parakeet => Some(ModelId::Q4),
            Self::ParakeetQ8 => Some(ModelId::Q8),
            Self::AppleSpeech => None,
        }
    }
}

impl HostedFallback {
    /// Whether the choice is well formed. It says nothing about what is installed.
    fn is_valid(&self) -> bool {
        match (self.model, &self.locale) {
            (LocalModel::AppleSpeech, Some(tag)) => {
                super::record_validation::validate_apple_locale(tag).is_ok()
            }
            (LocalModel::AppleSpeech, None) => false,
            (_, locale) => locale.is_none(),
        }
    }
}

impl PersistedSettings {
    /// Whether the account behind this model has a saved key. Absent metadata means no key.
    pub(crate) fn key_saved(&self, provider: ProviderId) -> bool {
        self.key_saved_for(provider.key_provider())
    }

    /// Whether Echo knows a saved key for this company. For Groq that is the selected item.
    pub(crate) fn key_saved_for(&self, provider: KeyProvider) -> bool {
        if provider == KeyProvider::Anthropic {
            return self.anthropic_key_saved;
        }
        let account = provider.address(None).account();
        self.provider_key_saved.get(account) == Some(&true)
    }

    /// Whether Hosted is active with a removed model that nothing replaces. Echo cannot
    /// record until the user chooses a model.
    pub(crate) fn needs_hosted_model(&self) -> bool {
        self.transcription_source == super::TranscriptionSource::Hosted
            && retired::account(&self.provider_id).is_some()
    }

    /// Whether a recording that starts now on the platform `os` goes to the live version of the
    /// chosen model while the user speaks. Nothing else decides it.
    pub(crate) fn runs_live(&self, os: &str) -> bool {
        HostedMode::live_runs_on(os)
            && self.transcription_source == super::TranscriptionSource::Hosted
            && self.chosen_mode() == HostedMode::Live
    }

    /// The mode saved for the chosen model. One without a live version has only Regular.
    fn chosen_mode(&self) -> HostedMode {
        match ProviderId::try_from(self.provider_id.as_str()) {
            Ok(ProviderId::ElevenLabsScribeV3) => self.scribe_mode,
            Ok(ProviderId::DeepgramNova3) => self.deepgram_mode,
            Ok(ProviderId::GroqWhisperTurbo | ProviderId::OpenAiTranscribe) | Err(_) => {
                HostedMode::Regular
            }
        }
    }

    /// The source and Local model, with the Apple Speech language while that model is active.
    fn model_choice(&self) -> (super::TranscriptionSource, super::LocalModel, Option<&str>) {
        let apple = self.transcription_source == super::TranscriptionSource::Local
            && self.local_model == super::LocalModel::AppleSpeech;
        let locale = self.apple_speech_locale.as_deref().filter(|_| apple);
        (self.transcription_source, self.local_model, locale)
    }

    pub(crate) fn selected_parakeet(&self) -> Option<ModelId> {
        if self.transcription_source != super::TranscriptionSource::Local {
            return None;
        }
        self.local_model.parakeet()
    }

    /// The validated settings after `patch`, and the fields it changed.
    pub fn patched(&self, patch: SettingsPatch) -> StorageResult<(Self, Vec<SettingsField>)> {
        let chosen = patch.provider_id.as_deref();
        if chosen.is_some_and(|id| ProviderId::try_from(id).is_err()) {
            return Err(StorageError::Validation("providerId"));
        }
        let mut statuses = patch.provider_key_statuses.iter().flatten();
        if statuses.any(|(id, _)| !is_account(id)) {
            return Err(StorageError::Validation("providerKeyStatuses"));
        }
        let chosen = chosen.is_some();
        let mut next = self.clone();
        let mut changed = Vec::new();
        apply_capture_settings(&mut next, &patch, &mut changed);
        apply_provider_settings(&mut next, &patch, &mut changed);
        apply_background_settings(&mut next, &patch, &mut changed);
        apply_output_settings(&mut next, patch, &mut changed);
        // Any saved model choice accepts the move, and so does saving Scribe v3 again.
        if next.moved_from_scribe_v2 && (chosen || next.model_choice() != self.model_choice()) {
            next.moved_from_scribe_v2 = false;
            if !changed.contains(&SettingsField::ProviderId) {
                changed.push(SettingsField::ProviderId);
            }
        }
        if next.needs_hosted_model()
            && self.transcription_source != super::TranscriptionSource::Hosted
        {
            return Err(StorageError::Validation("providerId"));
        }
        next.validate()?;
        Ok((next, changed))
    }

    pub fn validate(&mut self) -> StorageResult<()> {
        if self.recording_sound_volume > 100 {
            return Err(StorageError::Validation("recordingSoundVolume"));
        }
        if self.microphone_input.as_ref().is_some_and(|key| {
            key.len() != 64 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            return Err(StorageError::Validation("microphoneInput"));
        }
        self.push_to_talk_shortcut =
            bounded_trimmed(&self.push_to_talk_shortcut, 128, "pushToTalkShortcut")?;
        self.fallback_shortcut =
            optional_bounded(self.fallback_shortcut.take(), 128, "fallbackShortcut")?;
        if let Some(tag) = &self.apple_speech_locale {
            super::record_validation::validate_apple_locale(tag)?;
        } else if self.local_model == super::LocalModel::AppleSpeech {
            return Err(StorageError::Validation("appleSpeechLocale"));
        }
        if self.hosted_fallback.as_ref().is_some_and(|f| !f.is_valid()) {
            return Err(StorageError::Validation("hostedFallback"));
        }
        // `patched` lets no patch name a removed model; one can only come from a stored row.
        if ProviderId::try_from(self.provider_id.as_str()).is_err()
            && retired::account(&self.provider_id).is_none()
        {
            return Err(StorageError::Validation("providerId"));
        }
        for account in ProviderId::accounts() {
            self.provider_key_saved
                .entry(account.into())
                .or_insert(false);
        }
        validate_provider_maps(self)?;
        // Of a removed model, only a key Echo may still have to delete matters.
        self.provider_key_statuses.retain(|id, _| is_account(id));
        self.provider_key_saved
            .retain(|id, saved| *saved || is_account(id));
        normalize_phrasebook(&mut self.phrasebook_terms)?;
        self.language = super::record_validation::validate_language(self.language.take())?;
        if (self.language_mode == LanguageMode::Fixed) != self.language.is_some() {
            return Err(StorageError::Validation("languageMode"));
        }
        let favorites = &self.favorite_languages;
        if favorites.len() > LANGUAGES.len()
            || (self.language_mode == LanguageMode::Dynamic && favorites.len() < 2)
            || favorites.iter().enumerate().any(|(index, id)| {
                !LANGUAGES.contains(&id.as_str()) || favorites[..index].contains(id)
            })
        {
            return Err(StorageError::Validation("favoriteLanguages"));
        }
        if let Some(tag) = &self.unlisted_language {
            if super::record_validation::validate_language(Some(tag.clone()))?.as_ref() != Some(tag)
                || LANGUAGES.contains(&tag.as_str())
                || self
                    .language
                    .as_deref()
                    .is_some_and(|active| !LANGUAGES.contains(&active))
            {
                return Err(StorageError::Validation("unlistedLanguage"));
            }
        }
        self.custom_prompt = optional_bounded(self.custom_prompt.take(), 8_000, "customPrompt")?;
        if self
            .history_retention_days
            .is_some_and(|days| !(1..=3650).contains(&days))
        {
            return Err(StorageError::Validation("historyRetentionDays"));
        }
        Ok(())
    }
}

pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 1_000_000;

pub(super) fn validate_transcript_text(text: &str) -> StorageResult<()> {
    if text.len() > MAX_TRANSCRIPT_BYTES {
        return Err(StorageError::Validation("transcript.text"));
    }
    Ok(())
}

impl TranscriptRecord {
    pub fn validate(&mut self) -> StorageResult<()> {
        self.id = bounded_trimmed(&self.id, 128, "transcript.id")?;
        validate_transcript_text(&self.text)?;
        if self.duration_ms > i64::MAX as u64 {
            return Err(StorageError::Validation("transcript.durationMs"));
        }
        super::record_validation::validate_rfc3339(&self.created_at)?;
        if self.provider_id == "local" {
            match (self.provider_model.as_deref(), self.language.as_deref()) {
                (Some(super::LOCAL_MODEL | super::LOCAL_MODEL_Q8), None) => (),
                (Some(super::APPLE_MODEL), Some(tag)) => {
                    super::record_validation::validate_apple_locale(tag)?
                }
                _ => return Err(StorageError::Validation("transcript.providerModel")),
            }
            if self.prompt.is_some() || self.source != "desktop" {
                return Err(StorageError::Validation("transcript.providerModel"));
            }
        } else {
            validate_history_provider(&self.provider_id)?;
            self.language = super::record_validation::validate_language(self.language.take())?;
        }
        self.validate_fallback_from()?;
        self.provider_model =
            optional_bounded(self.provider_model.take(), 128, "transcript.providerModel")?;
        self.prompt = optional_bounded(self.prompt.take(), 8_000, "transcript.prompt")?;
        self.timings.validate()?;
        if self.audio.byte_size > MAX_AUDIO_BYTES {
            return Err(StorageError::Validation("transcript.audio.byteSize"));
        }
        if !super::record_validation::valid_audio_mime(&self.audio.mime_type) {
            return Err(StorageError::Validation("transcript.audio.mimeType"));
        }
        if !matches!(
            self.insertion_mode.as_str(),
            "pasted" | "copied" | "manual" | "failed"
        ) {
            return Err(StorageError::Validation("transcript.insertionMode"));
        }
        if !matches!(self.source.as_str(), "web" | "desktop") {
            return Err(StorageError::Validation("transcript.source"));
        }
        if self
            .error_code
            .as_deref()
            .is_some_and(|code| !super::record_validation::valid_error_code(code))
        {
            return Err(StorageError::Validation("transcript.errorCode"));
        }
        Ok(())
    }

    /// Only a local model can finish for a failed Hosted one, and only for a model Echo offers.
    /// History applies this to every row it writes and every row it reads.
    pub(super) fn validate_fallback_from(&self) -> StorageResult<()> {
        let valid = self.fallback_from.as_deref().is_none_or(|hosted| {
            self.provider_id == "local" && ProviderId::try_from(hosted).is_ok()
        });
        valid
            .then_some(())
            .ok_or(StorageError::Validation("transcript.fallbackFrom"))
    }
}

impl TranscriptTiming {
    fn validate(&self) -> StorageResult<()> {
        let values = [
            Some(self.recording_ms),
            Some(self.blob_ready_ms),
            Some(self.upload_ms),
            Some(self.stop_to_transcript_ms),
            self.history_write_ms,
            self.provider_ms,
            self.backend_ms,
        ];
        if values
            .into_iter()
            .flatten()
            .any(|value| !value.is_finite() || value < 0.0)
        {
            return Err(StorageError::Validation("transcript.timings"));
        }
        Ok(())
    }
}

fn apply_capture_settings(
    next: &mut PersistedSettings,
    patch: &SettingsPatch,
    changed: &mut Vec<SettingsField>,
) {
    apply(
        &mut next.microphone_input,
        patch.microphone_input.clone().into_change(),
        SettingsField::MicrophoneInput,
        changed,
    );
    apply(
        &mut next.voice_isolation,
        patch.voice_isolation,
        SettingsField::VoiceIsolation,
        changed,
    );
    apply(
        &mut next.recording_sounds,
        patch.recording_sounds,
        SettingsField::RecordingSounds,
        changed,
    );
    apply(
        &mut next.recording_sound_volume,
        patch.recording_sound_volume,
        SettingsField::RecordingSoundVolume,
        changed,
    );
    apply(
        &mut next.push_to_talk_shortcut,
        patch.push_to_talk_shortcut.clone(),
        SettingsField::PushToTalkShortcut,
        changed,
    );
    apply(
        &mut next.fallback_shortcut,
        patch.fallback_shortcut.clone().into_change(),
        SettingsField::FallbackShortcut,
        changed,
    );
    let language = patch.language.clone().into_change();
    let mode = patch.language_mode.or_else(|| {
        language.as_ref().map(|tag| {
            if tag.is_some() {
                LanguageMode::Fixed
            } else {
                LanguageMode::Automatic
            }
        })
    });
    // A legacy client knows only the active tag. Retain a displaced unlisted
    // choice, and clear its inactive copy when it becomes active again.
    let inactive = patch.unlisted_language.clone().into_change().or_else(|| {
        let new = language.as_ref()?.as_deref();
        if new.is_some_and(|tag| !LANGUAGES.contains(&tag)) {
            Some(None)
        } else {
            next.language
                .clone()
                .filter(|tag| !LANGUAGES.contains(&tag.as_str()))
                .map(Some)
        }
    });
    apply(
        &mut next.language_mode,
        mode,
        SettingsField::LanguageMode,
        changed,
    );
    apply(
        &mut next.favorite_languages,
        patch.favorite_languages.clone(),
        SettingsField::FavoriteLanguages,
        changed,
    );
    apply(
        &mut next.unlisted_language,
        inactive,
        SettingsField::UnlistedLanguage,
        changed,
    );
    apply(
        &mut next.language,
        language,
        SettingsField::Language,
        changed,
    );
    apply(
        &mut next.custom_prompt,
        patch.custom_prompt.clone().into_change(),
        SettingsField::CustomPrompt,
        changed,
    );
}

fn apply_provider_settings(
    next: &mut PersistedSettings,
    patch: &SettingsPatch,
    changed: &mut Vec<SettingsField>,
) {
    apply(
        &mut next.transcription_source,
        patch.transcription_source,
        SettingsField::TranscriptionSource,
        changed,
    );
    apply(
        &mut next.local_model,
        patch.local_model,
        SettingsField::LocalModel,
        changed,
    );
    apply(
        &mut next.apple_speech_locale,
        patch.apple_speech_locale.clone().map(Some),
        SettingsField::AppleSpeechLocale,
        changed,
    );
    apply(
        &mut next.hosted_fallback,
        patch.hosted_fallback.clone().into_change(),
        SettingsField::HostedFallback,
        changed,
    );
    apply(
        &mut next.scribe_keep_fillers,
        patch.scribe_keep_fillers,
        SettingsField::ScribeKeepFillers,
        changed,
    );
    apply(
        &mut next.scribe_mode,
        patch.scribe_mode,
        SettingsField::ScribeMode,
        changed,
    );
    apply(
        &mut next.deepgram_mode,
        patch.deepgram_mode,
        SettingsField::DeepgramMode,
        changed,
    );
    apply(
        &mut next.deepgram_share_audio,
        patch.deepgram_share_audio,
        SettingsField::DeepgramShareAudio,
        changed,
    );
    apply(
        &mut next.provider_id,
        patch.provider_id.clone(),
        SettingsField::ProviderId,
        changed,
    );
    merge_map(
        &mut next.provider_key_saved,
        patch.provider_key_saved.clone(),
        SettingsField::ProviderKeySaved,
        changed,
    );
    merge_map(
        &mut next.provider_key_statuses,
        patch.provider_key_statuses.clone(),
        SettingsField::ProviderKeyStatuses,
        changed,
    );
}

fn merge_map<T: PartialEq>(
    target: &mut std::collections::BTreeMap<String, T>,
    patch: Option<std::collections::BTreeMap<String, T>>,
    field: SettingsField,
    changed: &mut Vec<SettingsField>,
) {
    let Some(patch) = patch else {
        return;
    };
    let mut changed_value = false;
    for (key, value) in patch {
        if target.get(&key) != Some(&value) {
            target.insert(key, value);
            changed_value = true;
        }
    }
    if changed_value {
        changed.push(field);
    }
}

fn apply_background_settings(
    next: &mut PersistedSettings,
    patch: &SettingsPatch,
    changed: &mut Vec<SettingsField>,
) {
    apply(
        &mut next.run_in_background,
        patch.run_in_background,
        SettingsField::RunInBackground,
        changed,
    );
    apply(
        &mut next.launch_at_login,
        patch.launch_at_login,
        SettingsField::LaunchAtLogin,
        changed,
    );
}

fn apply_output_settings(
    next: &mut PersistedSettings,
    patch: SettingsPatch,
    changed: &mut Vec<SettingsField>,
) {
    apply(
        &mut next.phrasebook_terms,
        patch.phrasebook_terms,
        SettingsField::PhrasebookTerms,
        changed,
    );
    apply(
        &mut next.paste_after_transcription,
        patch.paste_after_transcription,
        SettingsField::PasteAfterTranscription,
        changed,
    );
    apply(
        &mut next.restore_clipboard,
        patch.restore_clipboard,
        SettingsField::RestoreClipboard,
        changed,
    );
    apply(
        &mut next.recopy_on_double_tap,
        patch.recopy_on_double_tap,
        SettingsField::RecopyOnDoubleTap,
        changed,
    );
    apply(
        &mut next.debug_logging_enabled,
        patch.debug_logging_enabled,
        SettingsField::DebugLoggingEnabled,
        changed,
    );
    apply(
        &mut next.history_retention_days,
        patch.history_retention_days.into_change(),
        SettingsField::HistoryRetentionDays,
        changed,
    );
}

fn apply<T: PartialEq>(
    target: &mut T,
    value: Option<T>,
    field: SettingsField,
    changed: &mut Vec<SettingsField>,
) {
    if let Some(value) = value {
        if *target != value {
            *target = value;
            changed.push(field);
        }
    }
}

/// History keeps rows made with every model Echo ever offered.
fn validate_history_provider(value: &str) -> StorageResult<()> {
    if ProviderId::try_from(value).is_ok() || retired::is_retired(value) {
        return Ok(());
    }
    Err(StorageError::Validation("providerId"))
}

/// Key maps name accounts only, so a model whose key has another name never appears in them.
fn is_account(value: &str) -> bool {
    ProviderId::accounts().any(|account| account == value)
}

fn validate_provider_maps(settings: &PersistedSettings) -> StorageResult<()> {
    let known = |id: &str| is_account(id) || retired::account(id).is_some();
    if settings.provider_key_saved.keys().any(|id| !known(id)) {
        return Err(StorageError::Validation("providerKeySaved"));
    }
    if settings.provider_key_statuses.iter().any(|(id, status)| {
        !known(id) || !matches!(status.as_str(), "unchecked" | "valid" | "invalid")
    }) {
        return Err(StorageError::Validation("providerKeyStatuses"));
    }
    Ok(())
}

fn normalize_phrasebook(terms: &mut Vec<String>) -> StorageResult<()> {
    let mut normalized = Vec::new();
    for term in terms.drain(..) {
        let term = bounded_trimmed(&term, 128, "phrasebookTerms")?;
        if !normalized.contains(&term) {
            normalized.push(term);
        }
    }
    if normalized.len() > 100 {
        return Err(StorageError::Validation("phrasebookTerms"));
    }
    *terms = normalized;
    Ok(())
}

fn bounded_trimmed(value: &str, max: usize, field: &'static str) -> StorageResult<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > max {
        return Err(StorageError::Validation(field));
    }
    Ok(value.to_string())
}

fn optional_bounded(
    value: Option<String>,
    max: usize,
    field: &'static str,
) -> StorageResult<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.trim().is_empty() {
        return Ok(None);
    }
    bounded_trimmed(&value, max, field).map(Some)
}
