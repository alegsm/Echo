//! The hosted speech models Echo no longer offers. Settings and History rows written while
//! they were offered still name them.

/// Read as Scribe v3, which uses the same ElevenLabs key.
pub(crate) const SCRIBE_V2: &str = "elevenlabs-scribe-v2";

/// Models with no replacement. No current model uses their accounts, so Echo may only delete
/// the keys saved for them.
pub(crate) const ACCOUNTS: [&str; 2] = ["xai-stt", "mistral-voxtral-3"];

/// The retired account `id` names, or `None` for a current model or an unknown ID.
pub(crate) fn account(id: &str) -> Option<&'static str> {
    ACCOUNTS.into_iter().find(|account| *account == id)
}

pub(crate) fn is_retired(id: &str) -> bool {
    id == SCRIBE_V2 || account(id).is_some()
}
