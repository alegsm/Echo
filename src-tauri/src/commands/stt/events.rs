use serde::Serialize;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

use crate::commands::events::HistoryCommittedEvent;
use crate::services::dictation::hosted_wait::{HostedWait, HostedWaits};
use crate::services::dictation::live::{LivePreviewEvent, LivePublisher};
use crate::services::dictation::{
    ActiveJob, PartialTranscriptEvent, SegmentPublisher, SttJobErrorCode,
};
use crate::services::runtime::DesktopStateEnvelope;

const DESKTOP_STATE_EVENT: &str = "echo-desktop-state";
const STT_JOB_EVENT: &str = "echo-stt-job";
const HISTORY_COMMITTED_EVENT: &str = "echo-history-committed";
const PARTIAL_TRANSCRIPT_EVENT: &str = "echo-partial-transcript";
const HOSTED_WAIT_EVENT: &str = "echo-hosted-wait";

pub(crate) fn overlay_partial_publisher(app: AppHandle<impl tauri::Runtime>) -> SegmentPublisher {
    Arc::new(move |event: PartialTranscriptEvent| {
        emit_partial_to_overlay(
            |target, name, payload| app.emit_to(target, name, payload),
            event,
        );
    })
}

/// The words of a live dictation go to the overlay alone, like finished pieces.
pub(crate) fn overlay_live_publisher(app: AppHandle<impl tauri::Runtime>) -> LivePublisher {
    Arc::new(move |event: LivePreviewEvent| {
        let _ = app.emit_to("overlay", PARTIAL_TRANSCRIPT_EVENT, event);
    })
}

fn emit_partial_to_overlay(
    emit: impl FnOnce(&str, &str, PartialTranscriptEvent) -> tauri::Result<()>,
    event: PartialTranscriptEvent,
) {
    let _ = emit("overlay", PARTIAL_TRANSCRIPT_EVENT, event);
}

/// Which companies are slow to answer `job`, for the overlay alone.
pub(super) fn overlay_waits(app: AppHandle<impl tauri::Runtime>, job: &ActiveJob) -> HostedWaits {
    let (request, job_sequence) = (job.request.clone(), job.job_sequence);
    HostedWaits::new(move |slow| {
        let event = HostedWaitEvent {
            intent_id: &request.intent_id,
            session_id: &request.session_id,
            job_sequence,
            slow,
        };
        let _ = app.emit_to("overlay", HOSTED_WAIT_EVENT, event);
    })
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostedWaitEvent<'a> {
    intent_id: &'a str,
    session_id: &'a str,
    job_sequence: u64,
    #[serde(flatten)]
    slow: HostedWait,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SttJobEvent {
    job_sequence: Option<u64>,
    session_id: String,
    intent_id: String,
    state: &'static str,
    error: Option<SttJobErrorCode>,
}

pub(super) struct JobEvent<'a> {
    pub job_sequence: Option<u64>,
    pub session_id: &'a str,
    pub intent_id: &'a str,
    pub state: &'static str,
    pub error: Option<SttJobErrorCode>,
}

pub(super) fn emit_state(app: &AppHandle<impl tauri::Runtime>, envelope: &DesktopStateEnvelope) {
    let _ = app.emit(DESKTOP_STATE_EVENT, envelope);
}

pub(super) fn emit_job(app: &AppHandle<impl tauri::Runtime>, event: JobEvent<'_>) {
    let _ = app.emit(
        STT_JOB_EVENT,
        SttJobEvent {
            job_sequence: event.job_sequence,
            session_id: event.session_id.to_string(),
            intent_id: event.intent_id.to_string(),
            state: event.state,
            error: event.error,
        },
    );
}

pub(super) fn emit_history_committed(
    app: &AppHandle<impl tauri::Runtime>,
    history_revision: u64,
    record_id: &str,
) {
    emit_history_mutation(app, history_revision, record_id, "append");
}

pub(super) fn emit_history_updated(
    app: &AppHandle<impl tauri::Runtime>,
    history_revision: u64,
    record_id: &str,
) {
    emit_history_mutation(app, history_revision, record_id, "update");
}

fn emit_history_mutation(
    app: &AppHandle<impl tauri::Runtime>,
    history_revision: u64,
    record_id: &str,
    action: &'static str,
) {
    let _ = app.emit(
        HISTORY_COMMITTED_EVENT,
        HistoryCommittedEvent {
            history_revision,
            record_id: Some(record_id),
            action,
            affected_count: Some(1),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::dictation::DraftTag;

    #[test]
    fn partial_transcript_events_target_only_the_overlay_and_tolerate_emit_failure() {
        let emitted = std::sync::Mutex::new(Vec::new());
        emit_partial_to_overlay(
            |target, name, payload| {
                emitted
                    .lock()
                    .unwrap()
                    .push((target.to_string(), name.to_string(), payload));
                Err(std::io::Error::other("overlay unavailable").into())
            },
            PartialTranscriptEvent {
                session_id: "session".into(),
                job_sequence: 1,
                changed_words: None,
                corrections: None,
                can_correct: Some(false),
                status: None,
                draft: None,
                dictation_id: "intent".into(),
                ordinal: 2,
                text: "segment text".into(),
            },
        );
        assert_eq!(
            *emitted.lock().unwrap(),
            vec![(
                "overlay".to_string(),
                PARTIAL_TRANSCRIPT_EVENT.to_string(),
                PartialTranscriptEvent {
                    session_id: "session".into(),
                    job_sequence: 1,
                    changed_words: None,
                    corrections: None,
                    can_correct: Some(false),
                    status: None,
                    draft: None,
                    dictation_id: "intent".into(),
                    ordinal: 2,
                    text: "segment text".into(),
                },
            )]
        );
    }

    // Keep: the overlay reads these names, and the words of a dictation go to no other window.
    #[test]
    fn live_words_reach_the_overlay_alone_with_every_field_the_overlay_reads() {
        use tauri::Listener;
        let app = tauri::test::mock_app();
        let heard = Arc::<std::sync::Mutex<Vec<_>>>::default();
        for label in ["overlay", "dashboard"] {
            let window = tauri::WebviewWindowBuilder::new(&app, label, Default::default())
                .build()
                .unwrap();
            let heard = heard.clone();
            window.listen(PARTIAL_TRANSCRIPT_EVENT, move |event| {
                let payload = event.payload().to_owned();
                heard.lock().unwrap().push((label, payload));
            });
        }
        let publish = overlay_live_publisher(app.handle().clone());
        let mut event = LivePreviewEvent {
            live: true,
            session_id: "session".into(),
            job_sequence: 4,
            dictation_id: "intent".into(),
            ordinal: 2,
            text: "una muestra".into(),
            changed_words: std::iter::once(4..11).collect(),
            draft: None,
        };
        publish(event.clone());
        event.ordinal = 3;
        event.changed_words.clear();
        publish(event.clone());
        // The whole text of a recording with drafts, and then an edit of it.
        for (ordinal, activation) in [(4, None), (5, Some(9))] {
            event.ordinal = ordinal;
            event.draft = Some(DraftTag {
                revision: 7,
                activation,
            });
            publish(event.clone());
        }
        let payload = |ordinal: u32, changed: &str, draft: &str| {
            format!(
                r#"{{"live":true,"sessionId":"session","jobSequence":4,"dictationId":"intent","ordinal":{ordinal},"text":"una muestra","changedWords":[{changed}]{draft}}}"#
            )
        };
        let edit = r#","draft":{"revision":7,"activation":9}"#;
        assert_eq!(
            *heard.lock().unwrap(),
            [
                ("overlay", payload(2, r#"{"start":4,"end":11}"#, "")),
                ("overlay", payload(3, "", "")),
                ("overlay", payload(4, "", r#","draft":{"revision":7}"#)),
                ("overlay", payload(5, "", edit)),
            ]
        );
    }

    // Keep: live dictation added its own payload and left these bytes as they were.
    #[test]
    fn a_finished_piece_is_written_as_before() {
        let mut event = PartialTranscriptEvent {
            session_id: "session".into(),
            job_sequence: 4,
            dictation_id: "intent".into(),
            ordinal: 2,
            text: "una muestra".into(),
            can_correct: None,
            corrections: None,
            changed_words: None,
            status: None,
            draft: None,
        };
        let written = |event: &PartialTranscriptEvent| serde_json::to_string(event).unwrap();
        assert_eq!(
            written(&event),
            r#"{"sessionId":"session","jobSequence":4,"dictationId":"intent","ordinal":2,"text":"una muestra"}"#
        );
        event.can_correct = Some(true);
        event.changed_words = Some(std::iter::once(4..11).collect());
        event.draft = Some(DraftTag {
            revision: 7,
            activation: Some(9),
        });
        assert_eq!(
            written(&event),
            r#"{"sessionId":"session","jobSequence":4,"dictationId":"intent","ordinal":2,"text":"una muestra","canCorrect":true,"changedWords":[{"start":4,"end":11}],"draft":{"revision":7,"activation":9}}"#
        );
        event.draft = None;
        event.status = Some(crate::services::dictation::PartialTranscriptStatus::Gap);
        assert_eq!(
            written(&event),
            r#"{"sessionId":"session","jobSequence":4,"dictationId":"intent","ordinal":2,"text":"una muestra","canCorrect":true,"changedWords":[{"start":4,"end":11}],"status":"gap"}"#
        );
    }

    // Keep: the overlay reads these names and shows nothing that belongs to another recording. The
    // payload has a company and never why it is slow, what was said or which key was used.
    #[test]
    fn slow_companies_are_named_with_every_field_the_overlay_reads() {
        use crate::providers::keys::KeyProvider::{self, *};
        use crate::services::dictation::hosted_wait::SlowCorrection;
        let correction = |company: KeyProvider, activation| SlowCorrection {
            company,
            activation,
        };
        let written = |slow| {
            serde_json::to_string(&HostedWaitEvent {
                intent_id: "intent",
                session_id: "session",
                job_sequence: 4,
                slow,
            })
            .unwrap()
        };
        let names = r#""intentId":"intent","sessionId":"session","jobSequence":4"#;
        let slow = HostedWait {
            revision: 3,
            speech: Some(ElevenLabs),
            draft: Some(correction(Anthropic, 7)),
            last: Some(correction(OpenAi, 8)),
        };
        assert_eq!(
            written(slow),
            format!(
                r#"{{{names},"revision":3,"speech":"elevenlabs","draft":{{"company":"anthropic","activation":7}},"final":{{"company":"openai","activation":8}}}}"#
            )
        );
        let over = HostedWait {
            revision: 4,
            ..Default::default()
        };
        assert_eq!(written(over), format!(r#"{{{names},"revision":4}}"#));
        let ids = [Groq, Deepgram].map(|company| serde_json::to_string(&company).unwrap());
        assert_eq!(ids, [r#""groq""#, r#""deepgram""#]);
    }
}
