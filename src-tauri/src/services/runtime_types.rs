use serde::Serialize;

pub use crate::storage::TranscriptRecord;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EchoState {
    Idle,
    RequestingMicrophone,
    Recording,
    Stopping,
    Transcribing,
    Done,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EchoErrorCode {
    MicrophonePermissionDenied,
    MicrophoneUnavailable,
    VoiceIsolationUnavailable,
    CaptureFailed,
    EmptyAudio,
    HostedModelRequired,
    MissingProviderKey,
    ProviderTimeout,
    ProviderFailed,
    LocalFailed,
    HistoryWriteFailed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EchoSnapshot {
    pub voice_isolation_active: bool,
    pub mode: &'static str,
    pub native_modifier_available: Option<bool>,
    pub state: EchoState,
    pub transcription_source: crate::storage::TranscriptionSource,
    pub local_model: crate::storage::LocalModel,
    pub apple_speech_locale: Option<String>,
    pub active_provider_id: String,
    /// The next recording goes to the live version of that model.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
    pub active_shortcut: String,
    pub last_error: Option<EchoErrorCode>,
    pub last_transcript: Option<TranscriptRecord>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopStateEnvelope {
    pub sequence: u64,
    pub snapshot: EchoSnapshot,
}
