use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// Rows written before Local lack all destination evidence.
pub fn legacy_settings(settings: &PersistedSettings) -> serde_json::Value {
    let mut row = serde_json::to_value(settings).unwrap();
    for key in [
        "microphoneInput",
        "recordingSounds",
        "recordingSoundVolume",
        "transcriptionSource",
        "localModel",
        "appleSpeechLocale",
        "hostedFallback",
        "scribeKeepFillers",
        "deepgramShareAudio",
        "movedFromScribeV2",
        "languageMode",
        "favoriteLanguages",
        "unlistedLanguage",
    ] {
        row.as_object_mut().unwrap().remove(key);
    }
    row
}

/// A status as only native code can write it. No settings patch from a window may carry one.
pub fn status_patch(account: &str, status: &str) -> SettingsPatch {
    SettingsPatch {
        provider_key_statuses: Some([(account.into(), status.into())].into()),
        ..Default::default()
    }
}

/// Persists the Groq item both features use, as a later build writes it.
pub fn select_groq_row(path: &std::path::Path, slot: &str, metadata: Option<(bool, &str)>) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS provider_credentials(provider TEXT PRIMARY KEY, slot TEXT NOT NULL, saved INTEGER, status TEXT)",
        )
        .unwrap();
    connection
        .execute(
            "INSERT OR REPLACE INTO provider_credentials VALUES('groq',?1,?2,?3)",
            rusqlite::params![
                slot,
                metadata.map(|(saved, _)| saved),
                metadata.map(|(_, status)| status)
            ],
        )
        .unwrap();
}

pub fn initialized(path: &std::path::Path) -> EchoStorage {
    let storage = EchoStorage::open(path).unwrap();
    storage.initialize().unwrap();
    storage
}

pub fn transcript(id: &str, created_at: &str) -> TranscriptRecord {
    TranscriptRecord {
        id: id.into(),
        text: "hello".into(),
        created_at: created_at.into(),
        duration_ms: 1_000,
        provider_id: "groq-whisper-turbo".into(),
        provider_model: Some("whisper-large-v3-turbo".into()),
        fallback_from: None,
        language: Some("en".into()),
        prompt: Some("approved prompt".into()),
        timings: TranscriptTiming {
            recording_ms: 1_000.0,
            blob_ready_ms: 10.0,
            upload_ms: 20.0,
            stop_to_transcript_ms: 500.0,
            history_write_ms: Some(2.0),
            provider_ms: Some(450.0),
            backend_ms: Some(470.0),
        },
        audio: TranscriptAudioMetadata {
            mime_type: "audio/wav".into(),
            byte_size: 4_096,
        },
        insertion_mode: "pasted".into(),
        source: "desktop".into(),
        error_code: None,
    }
}

pub fn test_database(label: &str) -> std::path::PathBuf {
    let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!(
            "echo-storage-{label}-{}-{sequence}",
            std::process::id()
        ))
        .join("echo.sqlite3")
}

pub fn cleanup(path: &std::path::Path) {
    if let Some(directory) = path.parent() {
        let _ = std::fs::remove_dir_all(directory);
    }
}
