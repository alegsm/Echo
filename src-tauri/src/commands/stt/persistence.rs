use tauri::{AppHandle, Manager};

use crate::services::credentials::polish::KeyRef;
use crate::services::dictation::corrections::HostedFinal;
use crate::services::dictation::{ActiveJob, DictationCompletion, SttJobError};
use crate::services::runtime::{DesktopStateEnvelope, EchoErrorCode, EchoRuntime};
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::storage::{
    EchoStorage, KeyStatus, TranscriptAudioMetadata, TranscriptRecord, TranscriptTiming,
};

use super::errors::runtime_unavailable;
use super::events::{emit_history_committed, emit_job, emit_state, JobEvent};
use super::{DeliveryPlan, PersistenceStatus, TranscribeArtifactResult};

pub(super) struct SuccessfulTranscription {
    pub audio: crate::audio::AudioArtifactMetadata,
    pub provider: DictationCompletion,
    pub cleanup_warning: Option<EchoErrorCode>,
}

pub(super) fn persist_success(
    app: &AppHandle<impl tauri::Runtime>,
    jobs: &TranscriptionJobs,
    job: ActiveJob,
    mut completion: SuccessfulTranscription,
) -> Result<TranscribeArtifactResult, SttJobError> {
    if let Some(key) = proved_key(&completion.provider) {
        super::settings::record_key_status(app, key, KeyStatus::Valid);
    }
    let allow_delivery = completion.provider.has_speech && !completion.audio.interrupted;
    let edit = completion.provider.edit.take();
    let correction_notice = completion.provider.correction_notice;
    let choices = std::mem::take(&mut completion.provider.corrections);
    let mut record = build_record(&job, &completion.audio, completion.provider);
    let live = job.settings.live;
    let usage = (job.settings.usage).evidence(&record, live, correction_notice);
    let usage = Some(usage).filter(|(usage, _)| usage.is_valid(&record, live));
    // Do not block cancellation on an unrelated settings or history operation.
    // After acquiring storage, fence the transaction and delivery grant together.
    let (persistence, (marks, answer)) = {
        let storage = app.state::<EchoStorage>();
        // `commit_transcript` replaces the text only with a correction that is still allowed.
        let write = storage.measured_transcript_writer(
            record.text.clone(),
            job.settings.local.as_ref().map(|engine| engine.stages()),
            usage,
            // Nothing waits for it, and nothing that fails after the save takes it back.
            |late| drop(tauri::async_runtime::spawn(late.run())),
        );
        jobs.commit_transcript(&job, &mut record, edit, choices, allow_delivery, write)?
    };
    let saved = persistence.is_ok();
    let runtime_completion = RuntimeCompletion {
        record_revision: persistence
            .as_ref()
            .ok()
            .and_then(|mutation| mutation.transcript.as_ref())
            .map(|stored| stored.revision),
        warning: completion_warning(
            saved,
            record.error_code.is_some(),
            completion.cleanup_warning,
        ),
    };
    let snapshot = if completion.audio.interrupted {
        app.state::<EchoRuntime>()
            .recovered_to_history(job.job_sequence)
            .map_err(|_| runtime_unavailable())?
    } else {
        complete_runtime(app, &job, &record, runtime_completion)?
    };
    emit_completion(
        app,
        CompletionEvent {
            job: &job,
            record: &record,
            persistence: persistence.as_ref().ok(),
            snapshot: &snapshot,
        },
    );
    // Whoever switched the model off since the pass does not need to hear about it. The overlay is
    // told of an end after this check, which can reach it before this result does.
    let correction = job.settings.correction.as_ref();
    let permitted = correction.filter(|c| allow_delivery && !c.ready.revoked());
    let activation = permitted.and_then(|c| c.ready.activation());
    let notice = correction_notice.zip(activation);
    let accepted = answer.filter(|answer| activation == Some(answer.activation));
    // The saved text stays as it is, but nothing shows what a model that ended since made of it.
    let is_withdrawn = accepted.is_none() && answer.is_some_and(|answer| answer.is_changed);
    let hosted_final = accepted
        .filter(|_| job.request.owner == "overlay")
        .map(|answer| HostedFinal::new(answer, &record.text));
    Ok(TranscribeArtifactResult {
        job_sequence: job.job_sequence,
        transcript: record,
        corrections: marks.filter(|_| !is_withdrawn),
        correction_notice: notice.map(|(notice, _)| notice),
        correction_activation: notice.map(|(_, activation)| activation),
        hosted_final,
        snapshot,
        delivery: DeliveryPlan {
            paste_after_transcription: job.settings.paste_after_transcription,
            restore_clipboard: job.settings.restore_clipboard,
        },
        persistence: PersistenceStatus {
            saved,
            error_code: (!saved).then_some("history_write_failed"),
        },
    })
}

/// The key this recording proved to work. A refused key was already recorded when the provider
/// answered, so a recording that lost speech to one proves nothing.
pub(super) fn proved_key(completion: &DictationCompletion) -> Option<KeyRef> {
    completion
        .credential
        .filter(|_| completion.has_speech && !completion.credential_rejected)
}

pub(super) fn completion_warning(
    saved: bool,
    partial: bool,
    cleanup_warning: Option<EchoErrorCode>,
) -> Option<EchoErrorCode> {
    if cleanup_warning.is_some() {
        log::warn!("capture_cleanup_failed code=capture_failed");
    }
    if !saved {
        Some(EchoErrorCode::HistoryWriteFailed)
    } else if partial {
        Some(EchoErrorCode::ProviderFailed)
    } else {
        cleanup_warning
    }
}

#[derive(Clone, Copy)]
struct RuntimeCompletion {
    record_revision: Option<u64>,
    warning: Option<EchoErrorCode>,
}

fn complete_runtime(
    app: &AppHandle<impl tauri::Runtime>,
    job: &ActiveJob,
    record: &TranscriptRecord,
    completion: RuntimeCompletion,
) -> Result<DesktopStateEnvelope, SttJobError> {
    let runtime = app.state::<EchoRuntime>();
    let result = match completion.warning {
        Some(warning) => runtime.job_completed_with_warning(
            job.job_sequence,
            record.to_owned(),
            completion.record_revision,
            warning,
        ),
        None => runtime.job_completed(
            job.job_sequence,
            record.to_owned(),
            completion.record_revision,
        ),
    };
    result.map_err(|_| runtime_unavailable())
}

struct CompletionEvent<'a> {
    job: &'a ActiveJob,
    record: &'a TranscriptRecord,
    persistence: Option<&'a crate::storage::HistoryMutation>,
    snapshot: &'a DesktopStateEnvelope,
}

fn emit_completion(app: &AppHandle<impl tauri::Runtime>, event: CompletionEvent<'_>) {
    emit_state(app, event.snapshot);
    emit_job(
        app,
        JobEvent {
            job_sequence: Some(event.job.job_sequence),
            session_id: &event.job.request.session_id,
            intent_id: &event.job.request.intent_id,
            state: "completed",
            error: None,
        },
    );
    if let Some(mutation) = event.persistence {
        emit_history_committed(app, mutation.history_revision, &event.record.id);
    }
}

pub(super) fn build_record(
    job: &ActiveJob,
    audio: &crate::audio::AudioArtifactMetadata,
    completion: DictationCompletion,
) -> TranscriptRecord {
    let provider = completion.provider;
    // Local text for a Hosted job came from the fallback, which never saw its language or prompt.
    let fallback = job
        .settings
        .fallback
        .as_ref()
        .filter(|_| provider.provider_id.is_none());
    TranscriptRecord {
        id: uuid::Uuid::new_v4().to_string(),
        text: provider.transcript,
        created_at: job.request.created_at.clone(),
        duration_ms: audio.duration_ms,
        provider_id: provider
            .provider_id
            .map_or("local", |id| id.as_str())
            .to_string(),
        provider_model: Some(provider.provider_model.to_string()),
        fallback_from: fallback
            .and(job.settings.provider_id)
            .map(|hosted| hosted.as_str().to_string()),
        language: match fallback {
            Some(choice) => choice.locale.clone(),
            None => job.settings.language.clone(),
        },
        prompt: job.settings.prompt.clone().filter(|_| fallback.is_none()),
        timings: TranscriptTiming {
            recording_ms: audio.duration_ms as f64,
            blob_ready_ms: 0.0,
            upload_ms: 0.0,
            stop_to_transcript_ms: completion.stop_to_transcript_ms as f64,
            history_write_ms: None,
            provider_ms: provider.provider_id.map(|_| provider.provider_ms as f64),
            backend_ms: provider.provider_id.map(|_| provider.provider_ms as f64),
        },
        audio: TranscriptAudioMetadata {
            mime_type: audio.mime_type.to_string(),
            byte_size: audio.byte_size as u64,
        },
        insertion_mode: if completion.has_speech {
            "manual"
        } else {
            "failed"
        }
        .to_string(),
        source: "desktop".to_string(),
        error_code: completion.partial.then(|| "provider_failed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::stt::settings::freeze_provider_settings;
    use crate::providers::{ProviderId, TranscriptionResult};
    use crate::services::dictation::JobRequest;
    use crate::storage::{HostedFallback, LanguageMode, LocalModel, PersistedSettings};

    // Keep: History names the model that wrote the words and the Hosted model that failed. The
    // Hosted language and prompt never reached the local model, so its row carries neither.
    #[test]
    fn a_hosted_job_finished_locally_names_both_models_and_a_hosted_result_names_one() {
        for (model, name, locale) in [
            (LocalModel::Parakeet, crate::storage::LOCAL_MODEL, None),
            (LocalModel::ParakeetQ8, crate::storage::LOCAL_MODEL_Q8, None),
            (
                LocalModel::AppleSpeech,
                crate::storage::APPLE_MODEL,
                Some("en-GB"),
            ),
        ] {
            let hosted = ProviderId::OpenAiTranscribe;
            let settings = PersistedSettings {
                language_mode: LanguageMode::Fixed,
                language: Some("es".into()),
                custom_prompt: Some("Invented note".into()),
                ..Default::default()
            };
            let mut settings = freeze_provider_settings(&settings, hosted).unwrap();
            settings.fallback = Some(HostedFallback {
                model,
                locale: locale.map(str::to_owned),
            });
            let job = ActiveJob {
                job_sequence: 1,
                request: JobRequest {
                    owner: "overlay".into(),
                    artifact_id: "artifact".into(),
                    session_id: "session".into(),
                    intent_id: "intent".into(),
                    artifact_intent_id: "intent".into(),
                    created_at: "2026-12-01T00:00:00Z".into(),
                },
                settings,
            };
            let audio = crate::audio::AudioArtifactMetadata {
                interrupted: false,
                artifact_id: "artifact".into(),
                session_id: "session".into(),
                intent_id: "intent".into(),
                purpose: crate::audio::CapturePurpose::PushToTalk,
                mime_type: "audio/wav",
                sample_rate: 16_000,
                channel_count: 1,
                byte_size: 44,
                duration_ms: 1_000,
            };
            let record = |provider_id: Option<ProviderId>, provider_model| {
                let completion = DictationCompletion {
                    edit: None,
                    correction_notice: None,
                    corrections: Default::default(),
                    gap_ranges: vec![],
                    provider: TranscriptionResult {
                        transcript: "Invented words".into(),
                        provider_id,
                        provider_model,
                        provider_ms: 5,
                        edges: None,
                    },
                    partial: false,
                    credential_rejected: false,
                    credential: None,
                    has_speech: true,
                    stop_to_transcript_ms: 9,
                };
                let mut record = build_record(&job, &audio, completion);
                record.validate().unwrap();
                record
            };
            let local = record(None, name);
            assert_eq!(local.provider_id, "local");
            assert_eq!(local.provider_model.as_deref(), Some(name));
            assert_eq!(local.fallback_from.as_deref(), Some(hosted.as_str()));
            assert_eq!(local.language.as_deref(), locale);
            assert_eq!(local.prompt, None);
            assert_eq!(local.source, "desktop");
            assert_eq!(local.error_code, None);

            let row = record(Some(hosted), hosted.model());
            assert_eq!(row.provider_id, hosted.as_str());
            assert_eq!(row.fallback_from, None);
            assert_eq!(row.language.as_deref(), Some("es"));
            assert_eq!(row.prompt.as_deref(), Some("Invented note"));
        }
    }
}
