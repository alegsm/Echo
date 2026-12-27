use crate::providers::ProviderId;

use super::*;

#[test]
fn cancellation_before_admission_is_remembered() {
    let jobs = TranscriptionJobs::default();
    assert!(jobs
        .cancel("dashboard", "session-1", "intent-1")
        .unwrap()
        .is_none());

    let error = jobs
        .admit_initial(request("intent-1", "session-1", "artifact-1"), settings())
        .expect_err("tombstone must reject late admission");

    assert_eq!(error.code, SttJobErrorCode::JobCanceled);
    let duplicate = jobs
        .admit_initial(request("intent-1", "session-1", "artifact-1"), settings())
        .expect_err("tombstone must reject every duplicate until expiry");
    assert_eq!(duplicate.code, SttJobErrorCode::JobCanceled);
}

#[test]
fn canceled_running_work_remains_inside_the_global_cap() {
    let jobs = TranscriptionJobs::default();
    // Six active jobs exhaust admission even when one is canceled but still running.
    let active: Vec<_> = (0..6)
        .map(|index| {
            jobs.admit_initial(
                request(
                    &format!("intent-{index}"),
                    &format!("session-{index}"),
                    &format!("artifact-{index}"),
                ),
                settings(),
            )
            .unwrap()
        })
        .collect();
    jobs.cancel("dashboard", "session-0", "intent-0").unwrap();

    let error = jobs
        .admit_initial(request("intent-6", "session-6", "artifact-6"), settings())
        .expect_err("canceled provider work must still count as active");
    assert_eq!(error.code, SttJobErrorCode::TooManyJobs);

    assert!(!jobs.complete_success(&active[0]).unwrap());
    jobs.admit_initial(request("intent-6", "session-6", "artifact-6"), settings())
        .expect("capacity should return after provider completion");
}

#[test]
fn delivery_proof_is_bound_and_consumed_once() {
    let jobs = TranscriptionJobs::default();
    let active = jobs
        .admit_initial(request("intent-1", "session-1", "artifact-1"), settings())
        .unwrap();
    assert!(jobs.idle_sequence(&[]).is_none());
    jobs.authorize_delivery(&active, "transcript-1", 7).unwrap();
    jobs.complete_success(&active).unwrap();
    assert!(jobs.idle_sequence(&[]).is_none());
    let proof = AttemptProof {
        intent_id: "intent-1".into(),
        session_id: "session-1".into(),
        artifact_id: "artifact-1".into(),
        transcript_id: "transcript-1".into(),
    };
    let claim = jobs
        .claim_delivery("dashboard", &proof, "", (true, true))
        .unwrap();
    drop(claim);
    assert!(jobs.idle_sequence(&[]).is_none());

    let invalid = jobs.delivery_revision("dashboard", "session-other", "intent-1", "transcript-1");
    assert_eq!(invalid.unwrap_err().code, SttJobErrorCode::InvalidJob);
    assert_eq!(
        jobs.delivery_revision("dashboard", "session-1", "intent-1", "transcript-1")
            .unwrap(),
        7
    );
    jobs.complete_delivery("dashboard", "intent-1").unwrap();
    assert_eq!(jobs.idle_sequence(&[]), Some(active.job_sequence));
    assert!(jobs
        .delivery_revision("dashboard", "session-1", "intent-1", "transcript-1")
        .is_err());
}

fn request(intent_id: &str, session_id: &str, artifact_id: &str) -> JobRequest {
    JobRequest {
        owner: "dashboard".to_string(),
        artifact_id: artifact_id.to_string(),
        session_id: session_id.to_string(),
        intent_id: intent_id.to_string(),
        artifact_intent_id: intent_id.to_string(),
        created_at: "2026-09-09T12:00:00Z".to_string(),
    }
}

fn settings() -> FrozenJobSettings {
    FrozenJobSettings {
        voice_isolation: false,
        correction: None,
        activity: Default::default(),
        local: None,
        fallback: None,
        provider_id: Some(ProviderId::GroqWhisperTurbo),
        live: false,
        saved_key: None,
        language_context: crate::services::dictation::LanguageContext::Fixed("en".into()),
        language: Some("en".to_string()),
        prompt: Some("Echo, Sample".to_string()),
        keyterms: Vec::new(),
        options: Default::default(),
        paste_after_transcription: true,
        restore_clipboard: true,
        diagnostics: false,
        usage: Default::default(),
    }
}

#[test]
fn failed_initial_intent_cannot_be_readmitted() {
    let jobs = TranscriptionJobs::default();
    let original = request("one", "session", "artifact");
    let job = jobs.admit_initial(original.clone(), settings()).unwrap();
    jobs.complete_failure(&job).unwrap();
    assert_eq!(
        jobs.admit_initial(original, settings()).unwrap_err().code,
        SttJobErrorCode::JobCanceled
    );
    assert!(jobs
        .admit_initial(request("new", "session-new", "artifact-new"), settings())
        .is_ok());
}

#[test]
fn segments_repair_slot_leaves_five_permits_and_returns_on_drop() {
    use std::future::Future;
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let repair = jobs.repair_slot().await;
        let permit = jobs.provider_permit().await;
        let mut another = Box::pin(jobs.repair_slot());
        std::future::poll_fn(|cx| {
            assert!(another.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let mut chunks = Vec::new();
        for _ in 0..5 {
            chunks.push(jobs.provider_permit().await);
        }
        let mut seventh = Box::pin(jobs.provider_permit());
        std::future::poll_fn(|cx| {
            assert!(seventh.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        drop(permit);
        let returned = seventh.await;
        drop(repair);
        let next_repair = another.await;
        drop((returned, next_repair, chunks));
    });
}

#[test]
fn cancellation_and_disposal_fence_history_and_unsaved_delivery() {
    let jobs = TranscriptionJobs::default();
    let mut record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
    let job = jobs
        .admit_initial(request("canceled", "s", "a"), settings())
        .unwrap();
    jobs.cancel("dashboard", "s", "canceled").unwrap();
    assert!(jobs
        .commit_transcript(
            &job,
            &mut record,
            None,
            Default::default(),
            true,
            |_| panic!("canceled history write")
        )
        .is_err());
    for (intent, dispose) in [("cancel", false), ("dispose", true)] {
        let job = jobs
            .admit_initial(request(intent, "s", "a"), settings())
            .unwrap();
        record.id = intent.into();
        let (result, _) = jobs
            .commit_transcript(&job, &mut record, None, Default::default(), true, |_| {
                Err(crate::storage::StorageError::Database)
            })
            .unwrap();
        assert!(result.is_err());
        let id = AttemptProof {
            intent_id: intent.into(),
            session_id: "s".into(),
            artifact_id: "a".into(),
            transcript_id: intent.into(),
        };
        let claim = |text, policy| jobs.claim_delivery("dashboard", &id, text, policy);
        assert!(claim("substitute", (true, true)).is_none());
        assert!(claim(&record.text, (false, true)).is_none());
        assert!(jobs
            .delivery_revision("dashboard", "s", intent, intent)
            .is_err());
        assert!(jobs.idle_sequence(&[]).is_none());
        let issued = claim(&record.text, (true, true)).unwrap();
        assert!(jobs.idle_sequence(&[]).is_some());
        assert!(issued.live());
        assert!(claim(&record.text, (true, true)).is_none());
        if dispose {
            jobs.cancel_owner("dashboard").unwrap();
        } else {
            jobs.cancel("dashboard", "s", intent).unwrap();
        }
        assert!(!issued.live());
    }
}

#[test]
fn polish_commit_selects_one_record_after_storage_and_allows_cancel_during_write() {
    use crate::{
        services::polish::{HostedModel, ModelId, Ready},
        storage::{
            test_support::{initialized, transcript},
            CorrectionAttempt, CorrectionPurpose, CorrectionReport, CorrectionRequest,
            UsageCorrection, UsageCoverage, UsageSnapshot,
        },
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("history.sqlite3");
    let storage = initialized(&path);
    let db = rusqlite::Connection::open(&path).unwrap();
    let jobs = TranscriptionJobs::default();
    let original = "we  walk to the station";
    let accepted = " \t🎧 Mañana\nSur_42\u{2028}¡Ana!\u{2029} \r\n";
    use crate::services::polish::HostedFixture;
    for phase in [
        "live",
        "revoked",
        "canceled",
        "writing",
        "hosted",
        "off",
        "luna",
        "luna canceled",
    ] {
        let canceled = matches!(phase, "canceled" | "luna canceled");
        let job = jobs
            .admit_initial(request(phase, "s", "a"), settings())
            .unwrap();
        let hosted = match phase {
            "hosted" | "off" => Some(HostedFixture::gpt()),
            "luna" | "luna canceled" => Some(HostedFixture::luna()),
            _ => None,
        };
        let engine = if let Some(f) = &hosted {
            f.reply(original, accepted, Arc::default());
            f.polish.ready().unwrap()
        } else {
            Ready::new(move |_| {
                Box::pin(async move {
                    Ok(serde_json::json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":serde_json::json!({"dictation":accepted}).to_string()}}]}).to_string().into_bytes())
                })
            })
        };
        let work = crate::services::polish::Dispatch {
            markers: hosted.as_ref().map(|f| f.markers()),
            ..crate::services::polish::Dispatch::fixture()
        };
        let edit = engine.correct_for(original, vec![], Some("en"), work);
        let edit = tauri::async_runtime::block_on(edit).unwrap();
        let mut row = transcript(phase, "2026-01-01T00:00:00Z");
        row.text = original.into();
        let cancel = || jobs.cancel("dashboard", "s", phase).unwrap();
        let (started, attempting) = std::sync::mpsc::sync_channel(0);
        let result = std::thread::scope(|scope| {
            // Keep SQLite reserved while the commit thread enters acquisition.
            let held = storage.transcript_writer(None);
            let pending = scope.spawn(|| {
                started.send(()).unwrap();
                let request = if hosted.is_some() {
                    CorrectionRequest::Hosted(HostedModel::Luna)
                } else {
                    CorrectionRequest::Local(ModelId::Onivo, CorrectionPurpose::Final)
                };
                let usage = UsageSnapshot {
                    speech: UsageCoverage::Unmeasured,
                    correction: UsageCorrection::Attempted { lost: false },
                    attempts: vec![],
                    corrections: vec![CorrectionAttempt {
                        id: uuid::Uuid::new_v4(),
                        request,
                        outcome: "succeeded",
                        reported: CorrectionReport::default(),
                    }],
                    previewed: false,
                };
                let write = storage.corrected_transcript_writer(original.into(), None, Some(usage));
                jobs.commit_transcript(
                    &job,
                    &mut row,
                    Some(edit),
                    Default::default(),
                    true,
                    |chosen| {
                        if phase == "writing" {
                            cancel();
                        }
                        write(chosen)
                    },
                )
            });
            attempting.recv().unwrap();
            if canceled {
                cancel();
            }
            if phase == "revoked" {
                engine.revoke();
            }
            if phase == "off" {
                use crate::services::polish::Action;
                let polish = &hosted.as_ref().unwrap().polish;
                let status = polish.request(Action::Read, "").unwrap();
                polish.request(Action::Off, &status.generation).unwrap();
            }
            drop(held);
            pending.join().unwrap()
        });
        let proof = AttemptProof {
            intent_id: phase.into(),
            session_id: "s".into(),
            artifact_id: "a".into(),
            transcript_id: phase.into(),
        };
        let claim = |text: &str| jobs.claim_delivery("dashboard", &proof, text, (true, true));
        let usage: usize = db
            .query_row(
                "SELECT count(*) FROM transcript_usage JOIN transcript_usage_attempts
                 USING(transcript_id) WHERE transcript_id=?1 AND stage='correction'",
                [phase],
                |row| row.get(0),
            )
            .unwrap();
        // The request was made, whichever text is saved.
        assert_eq!(usage, usize::from(!canceled), "{phase}");
        if canceled {
            assert!(result.is_err());
            assert!(storage.get_transcript(phase).unwrap().is_none());
            assert!(claim(accepted).is_none());
            continue;
        }
        let expected = if matches!(phase, "revoked" | "off") {
            original
        } else {
            accepted
        };
        assert_eq!(row.text, expected);
        assert_eq!(
            result.unwrap().0.unwrap().transcript.unwrap().record.text,
            expected
        );
        assert_eq!(
            storage.get_transcript(phase).unwrap().unwrap().record.text,
            expected
        );
        assert!(claim(if expected == accepted {
            original
        } else {
            accepted
        })
        .is_none());
        if expected == accepted {
            assert!(claim(expected.trim()).is_none());
        }
        assert_eq!(claim(expected).is_some(), phase != "writing");
        assert!(claim(expected).is_none());
    }
}

// Keep: the entry keeps the text before AI Correction only when a correction changed the text
// that is saved. A permission that ended after the reply changes nothing, so it keeps nothing.
#[test]
fn commit_keeps_the_earlier_text_only_of_a_correction_that_changed_the_saved_text() {
    use crate::{
        services::polish::{Dispatch, HostedFixture, Ready},
        storage::test_support::{initialized, transcript},
    };
    const EARLIER: &str = "um we walk to the station";
    const EDIT: &str = "We walk to the station.";
    let temp = tempfile::tempdir().unwrap();
    let storage = initialized(&temp.path().join("history.sqlite3"));
    let jobs = TranscriptionJobs::default();
    let mut kept = vec![];
    for (phase, saved) in [
        ("hosted", Some(EDIT)),
        ("local", Some(EDIT)),
        ("local, same text", Some(EARLIER)),
        ("local, revoked after the reply", Some(EARLIER)),
        ("hosted, switched after the reply", Some(EARLIER)),
        ("no correction", Some(EARLIER)),
        ("canceled", None),
    ] {
        let hosted = phase.starts_with("hosted").then(HostedFixture::gpt);
        let engine = match &hosted {
            Some(hosted) => {
                hosted.reply(EARLIER, EDIT, Arc::default());
                hosted.polish.ready().unwrap()
            }
            None => Ready::new(|_| panic!("the local edit is made here")),
        };
        let local = |text: &str| {
            let local = crate::services::polish::Correction::fixture(engine.clone())
                .local()
                .unwrap();
            Some(local.edit(text.into()))
        };
        let edit = match (&hosted, phase) {
            (Some(hosted), _) => {
                let work = Dispatch {
                    markers: Some(hosted.markers()),
                    ..Dispatch::fixture()
                };
                let edit = engine.correct_for(EARLIER, vec![], Some("en"), work);
                tauri::async_runtime::block_on(edit)
            }
            (None, "no correction") => None,
            (None, "local, same text") => local(EARLIER),
            (None, _) => local(EDIT),
        };
        assert_eq!(edit.is_none(), phase == "no correction", "{phase}");
        match phase {
            "local, revoked after the reply" => engine.revoke(),
            "hosted, switched after the reply" => hosted.as_ref().unwrap().switch(),
            _ => {}
        }
        let job = jobs
            .admit_initial(request(phase, "s", "a"), settings())
            .unwrap();
        if phase == "canceled" {
            jobs.cancel("dashboard", "s", phase).unwrap();
        }
        let mut row = transcript(phase, "9998-01-01T00:00:00Z");
        row.text = EARLIER.into();
        let write = storage.corrected_transcript_writer(row.text.clone(), None, None);
        let result = jobs.commit_transcript(&job, &mut row, edit, Default::default(), true, write);
        assert_eq!(result.is_ok(), saved.is_some(), "{phase}");
        let stored = storage.get_transcript(phase).unwrap();
        let stored = stored.map(|stored| stored.record.text);
        assert_eq!(stored.as_deref(), saved, "{phase}");
        let page = storage.list_history(200, None).unwrap();
        if let Some(text) = page.originals.get(phase) {
            kept.push((phase, text.clone()));
        }
    }
    assert_eq!(
        kept,
        ["hosted", "local"].map(|phase| (phase, EARLIER.to_owned()))
    );
}
