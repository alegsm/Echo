use std::collections::BTreeMap;

use serde::de::{value::MapAccessDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::providers::{keys::GroqSlot, ProviderId};

pub const APPLE_MODEL: &str = "apple-speech";

// Unit enums also accept externally tagged objects by default. Destination
// evidence and dashboard consent must carry the exact string IDs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub enum LocalModel {
    #[default]
    #[serde(rename = "parakeet-v3-q4-k-m")]
    Parakeet,
    #[serde(rename = "parakeet-v3-q8-0")]
    ParakeetQ8,
    #[serde(rename = "apple-speech")]
    AppleSpeech,
}

pub const LOCAL_MODEL: &str = "parakeet-v3-q4-k-m";
pub const LOCAL_MODEL_Q8: &str = "parakeet-v3-q8-0";

impl TryFrom<String> for LocalModel {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            LOCAL_MODEL => Ok(Self::Parakeet),
            LOCAL_MODEL_Q8 => Ok(Self::ParakeetQ8),
            APPLE_MODEL => Ok(Self::AppleSpeech),
            _ => Err("invalid local model"),
        }
    }
}

/// The installed model that may finish a Hosted dictation the provider failed. It is chosen apart
/// from Local mode. Only Apple Speech has a locale, and it needs one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostedFallback {
    pub model: LocalModel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

// A derived struct also accepts an array. The choice is a closed object.
impl<'de> Deserialize<'de> for HostedFallback {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            model: LocalModel,
            #[serde(default, deserialize_with = "explicit_value")]
            locale: Option<String>,
        }
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a fallback model object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Fields, A::Error> {
                Fields::deserialize(MapAccessDeserializer::new(map))
            }
        }
        let Fields { model, locale } = deserializer.deserialize_map(Object)?;
        Ok(Self { model, locale })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LocalStages {
    pub load_ms: Option<f64>,
    pub run_ms: f64,
}

pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
pub const MAX_HISTORY_PAGE: u32 = 200;
pub const MAX_AUDIO_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum StorageError {
    #[error("storage database operation failed")]
    Database,
    #[error("storage lock is unavailable")]
    LockUnavailable,
    #[error("invalid storage field: {0}")]
    Validation(&'static str),
    #[error("{resource} revision conflict: expected {expected}, actual {actual}")]
    RevisionConflict {
        resource: &'static str,
        expected: u64,
        actual: u64,
    },
    #[error("{0} was not found")]
    NotFound(&'static str),
    #[error("transcript id conflicts with different content")]
    TranscriptConflict,
}

impl From<rusqlite::Error> for StorageError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Database
    }
}

impl From<std::io::Error> for StorageError {
    fn from(_: std::io::Error) -> Self {
        Self::Database
    }
}

pub type StorageResult<T> = Result<T, StorageError>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum TranscriptionSource {
    #[default]
    Hosted,
    Local,
}

impl TryFrom<String> for TranscriptionSource {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "local" => Ok(Self::Local),
            "hosted" => Ok(Self::Hosted),
            _ => Err("invalid transcription source"),
        }
    }
}

/// How a Hosted model that can do both receives a recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum HostedMode {
    /// In finished pieces.
    #[default]
    Regular,
    /// While the user speaks, over one connection.
    Live,
}

impl TryFrom<String> for HostedMode {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "regular" => Ok(Self::Regular),
            "live" => Ok(Self::Live),
            _ => Err("invalid hosted mode"),
        }
    }
}

impl HostedMode {
    /// Whether Echo offers Live on the platform `os`, as `std::env::consts::OS` names it.
    pub(crate) fn live_runs_on(os: &str) -> bool {
        os == "macos"
    }
}

/// The platform this build runs on. A test build is a Mac everywhere, so that every platform
/// tests Live, and names another one where that matters.
pub(crate) const PLATFORM: &str = if cfg!(test) {
    "macos"
} else {
    std::env::consts::OS
};

pub(super) fn explicit_value<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Whether committed deletions have also removed historical WAL frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupStatus {
    Complete,
    Pending,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum LanguageMode {
    #[default]
    Automatic,
    Dynamic,
    Fixed,
}

impl TryFrom<String> for LanguageMode {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "automatic" => Ok(Self::Automatic),
            "dynamic" => Ok(Self::Dynamic),
            "fixed" => Ok(Self::Fixed),
            _ => Err("invalid language mode"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PersistedSettings {
    pub microphone_input: Option<String>,
    #[serde(default)]
    pub voice_isolation: bool,
    #[serde(default)]
    pub recording_sounds: bool,
    #[serde(default = "default_sound_volume")]
    pub recording_sound_volume: u8,
    #[serde(default)]
    pub transcription_source: TranscriptionSource,
    #[serde(default)]
    pub local_model: LocalModel,
    pub apple_speech_locale: Option<String>,
    pub hosted_fallback: Option<HostedFallback>,
    /// Off asks Scribe v3 to leave out filler words and false starts.
    #[serde(default)]
    pub scribe_keep_fillers: bool,
    /// Off a Mac a stored Live is kept and has no effect.
    #[serde(default)]
    pub scribe_mode: HostedMode,
    /// The same for Nova-3, so that each provider keeps its own choice.
    #[serde(default)]
    pub deepgram_mode: HostedMode,
    /// Off opts every Deepgram request out of model training.
    #[serde(default)]
    pub deepgram_share_audio: bool,
    pub push_to_talk_shortcut: String,
    pub fallback_shortcut: Option<String>,
    /// The model the user chose. It names a removed model with no replacement until the user
    /// chooses another one.
    pub provider_id: String,
    /// The stored row still names Scribe v2, so `provider_id` is an unacknowledged move to
    /// Scribe v3. Output only: input that names this field is refused, and it is never stored.
    #[serde(skip_deserializing, skip_serializing_if = "std::ops::Not::not")]
    pub moved_from_scribe_v2: bool,
    pub provider_key_statuses: BTreeMap<String, String>,
    pub provider_key_saved: BTreeMap<String, bool>,
    /// The saved Groq choice, from its own table. With `Legacy` the Groq entries of the two maps
    /// above describe that item. The stored row always describes the speech item.
    #[serde(skip)]
    pub(crate) groq_slot: Option<GroqSlot>,
    /// Whether Echo knows a saved Anthropic key, from the same table. No speech model uses it, so
    /// the maps above never name it.
    #[serde(skip)]
    pub(crate) anthropic_key_saved: bool,
    pub phrasebook_terms: Vec<String>,
    #[serde(default)]
    pub language_mode: LanguageMode,
    #[serde(default)]
    pub favorite_languages: Vec<String>,
    pub unlisted_language: Option<String>,
    pub language: Option<String>,
    pub custom_prompt: Option<String>,
    pub paste_after_transcription: bool,
    pub restore_clipboard: bool,
    /// Rows written before this switch existed read it as on.
    #[serde(default = "default_recopy_on_double_tap")]
    pub recopy_on_double_tap: bool,
    pub debug_logging_enabled: bool,
    pub history_retention_days: Option<u32>,
    /// Rows written by 0.3.2 lack the Background fields; they read as off.
    #[serde(default)]
    pub run_in_background: bool,
    #[serde(default)]
    pub launch_at_login: bool,
}

pub(super) fn default_sound_volume() -> u8 {
    50
}

fn default_recopy_on_double_tap() -> bool {
    true
}

impl Default for PersistedSettings {
    fn default() -> Self {
        Self {
            microphone_input: None,
            voice_isolation: false,
            recording_sounds: false,
            recording_sound_volume: default_sound_volume(),
            transcription_source: TranscriptionSource::Hosted,
            local_model: LocalModel::default(),
            apple_speech_locale: None,
            hosted_fallback: None,
            scribe_keep_fillers: false,
            scribe_mode: HostedMode::Regular,
            deepgram_mode: HostedMode::Regular,
            deepgram_share_audio: false,
            push_to_talk_shortcut: if cfg!(any(target_os = "windows", target_os = "linux")) {
                "Control+Windows"
            } else {
                "Fn"
            }
            .into(),
            fallback_shortcut: Some("CommandOrControl+Shift+Space".into()),
            provider_id: "groq-whisper-turbo".into(),
            moved_from_scribe_v2: false,
            provider_key_statuses: BTreeMap::new(),
            groq_slot: None,
            anthropic_key_saved: false,
            provider_key_saved: ProviderId::accounts()
                .map(|account| (account.into(), false))
                .collect(),
            phrasebook_terms: Vec::new(),
            language_mode: LanguageMode::Automatic,
            favorite_languages: Vec::new(),
            unlisted_language: None,
            language: None,
            custom_prompt: None,
            paste_after_transcription: true,
            restore_clipboard: true,
            recopy_on_double_tap: true,
            debug_logging_enabled: false,
            history_retention_days: Some(30),
            run_in_background: false,
            launch_at_login: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub microphone_input: PatchValue<String>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub voice_isolation: Option<bool>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub recording_sounds: Option<bool>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub recording_sound_volume: Option<u8>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub transcription_source: Option<TranscriptionSource>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub local_model: Option<LocalModel>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub apple_speech_locale: Option<String>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub hosted_fallback: PatchValue<HostedFallback>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub scribe_keep_fillers: Option<bool>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub scribe_mode: Option<HostedMode>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub deepgram_mode: Option<HostedMode>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub deepgram_share_audio: Option<bool>,
    pub push_to_talk_shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub fallback_shortcut: PatchValue<String>,
    pub provider_id: Option<String>,
    /// Only native code knows what a provider answered, so a window can name neither map.
    #[serde(skip)]
    pub provider_key_statuses: Option<BTreeMap<String, String>>,
    #[serde(skip)]
    pub provider_key_saved: Option<BTreeMap<String, bool>>,
    pub phrasebook_terms: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub language: PatchValue<String>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub language_mode: Option<LanguageMode>,
    #[serde(
        default,
        deserialize_with = "explicit_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub favorite_languages: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub unlisted_language: PatchValue<String>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub custom_prompt: PatchValue<String>,
    pub paste_after_transcription: Option<bool>,
    pub restore_clipboard: Option<bool>,
    pub recopy_on_double_tap: Option<bool>,
    pub debug_logging_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "PatchValue::is_missing")]
    pub history_retention_days: PatchValue<u32>,
    pub run_in_background: Option<bool>,
    pub launch_at_login: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PatchValue<T> {
    #[default]
    Missing,
    Value(Option<T>),
}

impl<T> PatchValue<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
    pub fn into_change(self) -> Option<Option<T>> {
        match self {
            Self::Missing => None,
            Self::Value(value) => Some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchValue<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(Self::Value)
    }
}

impl<T: Serialize> Serialize for PatchValue<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Missing => serializer.serialize_none(),
            Self::Value(value) => value.serialize(serializer),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsEnvelope {
    pub revision: u64,
    pub settings: PersistedSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsField {
    MicrophoneInput,
    VoiceIsolation,
    RecordingSounds,
    RecordingSoundVolume,
    PushToTalkShortcut,
    FallbackShortcut,
    TranscriptionSource,
    LocalModel,
    AppleSpeechLocale,
    HostedFallback,
    ScribeKeepFillers,
    ScribeMode,
    DeepgramMode,
    DeepgramShareAudio,
    ProviderId,
    ProviderKeyStatuses,
    ProviderKeySaved,
    PhrasebookTerms,
    Language,
    LanguageMode,
    FavoriteLanguages,
    UnlistedLanguage,
    CustomPrompt,
    PasteAfterTranscription,
    RestoreClipboard,
    RecopyOnDoubleTap,
    DebugLoggingEnabled,
    HistoryRetentionDays,
    RunInBackground,
    LaunchAtLogin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsUpdate {
    pub cleanup_status: CleanupStatus,
    pub previous: SettingsEnvelope,
    pub current: SettingsEnvelope,
    pub changed_fields: Vec<SettingsField>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptTiming {
    pub recording_ms: f64,
    pub blob_ready_ms: f64,
    pub upload_ms: f64,
    pub stop_to_transcript_ms: f64,
    pub history_write_ms: Option<f64>,
    pub provider_ms: Option<f64>,
    pub backend_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptAudioMetadata {
    pub mime_type: String,
    pub byte_size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscriptRecord {
    pub id: String,
    pub text: String,
    pub created_at: String,
    pub duration_ms: u64,
    pub provider_id: String,
    pub provider_model: Option<String>,
    /// The Hosted model that failed before a local one wrote this text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_from: Option<String>,
    pub language: Option<String>,
    pub prompt: Option<String>,
    pub timings: TranscriptTiming,
    pub audio: TranscriptAudioMetadata,
    pub insertion_mode: String,
    pub source: String,
    pub error_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredTranscript {
    pub revision: u64,
    pub record: TranscriptRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryCursor {
    pub created_at: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryPage {
    pub cleanup_status: CleanupStatus,
    #[serde(skip)]
    pub purged: bool,
    pub revision: u64,
    pub records: Vec<StoredTranscript>,
    /// By transcript ID, the text before the AI Correction that changed it. It stays out of
    /// `TranscriptRecord`, which job results, the runtime state and the overlay also receive.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub originals: BTreeMap<String, String>,
    pub next_cursor: Option<HistoryCursor>,
    pub total_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMutation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup_status: Option<CleanupStatus>,
    pub history_revision: u64,
    pub transcript: Option<StoredTranscript>,
    pub record_id: Option<String>,
    pub affected_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetentionPreview {
    pub history_revision: u64,
    pub retention_days: Option<u32>,
    pub delete_count: u64,
    pub retain_count: u64,
}
