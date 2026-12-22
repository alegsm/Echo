pub(crate) mod apple_speech;
pub mod background_mode;
pub mod credentials;
pub mod dictation;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod helper_pipes;
pub(crate) mod local_engine;
pub mod local_models;
pub mod login_item;
#[cfg(target_os = "macos")]
pub mod overlay_recycle;
#[cfg(target_os = "macos")]
pub mod performance;
pub(crate) mod polish;
pub(crate) mod repeat_paste;
pub mod runtime;
pub mod transcript_delivery;
pub mod transcription_jobs;
pub mod updater;
