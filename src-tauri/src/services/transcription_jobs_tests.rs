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
        services::dictation::usage::CorrectionStarts,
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
                let (request, started) = if hosted.is_some() {
                    let luna = HostedModel::Luna;
                    let started = CorrectionStarts::Final(luna);
                    (CorrectionRequest::Hosted(luna), started)
                } else {
                    let (model, drafted) = (ModelId::Onivo, false);
                    let request = CorrectionRequest::Local(model, CorrectionPurpose::Final);
                    (request, CorrectionStarts::Local { model, drafted })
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
                    started,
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

// Keep: a hosted answer counts only while the permission that its recording froze still holds, also when
// that ends while the commit waits for the storage. This is as true for an answer that changed nothing.
// The speech is saved in any case, and only its own text can be pasted, once.
#[test]
fn a_hosted_answer_reaches_the_commit_only_under_the_permission_of_its_recording() {
    use crate::{
        services::{
            dictation::corrections::{Choices, Corrections, HostedAnswer},
            polish::{Correction, Dispatch, HostedFixture, HostedModel::Gpt},
        },
        storage::test_support::{initialized, transcript},
    };
    const HEARD: &str = "um caminamos a la estación";
    const EDIT: &str = "Caminamos a la estación.";
    let temp = tempfile::tempdir().unwrap();
    let storage = initialized(&temp.path().join("history.sqlite3"));
    let jobs = TranscriptionJobs::default();
    for is_changed in [true, false] {
        for how in [
            "kept",
            "not delivered",
            "canceled during the write",
            "off",
            "another key",
            "another model",
            "canceled",
        ] {
            let id = &format!("{how}, changed: {is_changed}");
            let hosted = HostedFixture::live(Gpt);
            let ready = hosted.polish.ready().unwrap();
            let edit = is_changed.then(|| {
                hosted.reply(HEARD, EDIT, Arc::default());
                let work = Dispatch {
                    markers: Some(hosted.markers()),
                    ..Dispatch::fixture()
                };
                let edit = ready.correct_for(HEARD, vec![], Some("es"), work);
                tauri::async_runtime::block_on(edit).unwrap()
            });
            let answer = HostedAnswer {
                activation: ready.activation().unwrap(),
                is_changed,
            };
            let [heard, edited] = [1, 2].map(|ordinal| Corrections::silent(Some(ordinal), 0));
            let choices = Choices {
                hosted: Some(answer),
                polished: Some(edited.clone()),
                original: Some(heard.clone()),
            };
            let mut frozen = settings();
            frozen.correction = Some(Correction::fixture(ready));
            let job = jobs.admit_initial(request(id, "s", "a"), frozen).unwrap();
            let mut row = transcript(id, "9998-01-01T00:00:00Z");
            row.text = HEARD.into();
            let (started, attempting) = std::sync::mpsc::sync_channel(0);
            let result = std::thread::scope(|scope| {
                // The storage is taken while the commit asks for it.
                let held = storage.transcript_writer(None);
                let pending = scope.spawn(|| {
                    started.send(()).unwrap();
                    let write = storage.corrected_transcript_writer(HEARD.into(), None, None);
                    let write = |record| {
                        if how == "canceled during the write" {
                            jobs.cancel("dashboard", "s", id).unwrap();
                        }
                        write(record)
                    };
                    let allow_delivery = how != "not delivered";
                    jobs.commit_transcript(&job, &mut row, edit, choices, allow_delivery, write)
                });
                attempting.recv().unwrap();
                match how {
                    "off" => hosted.off(),
                    "another key" => hosted.replace_key(Gpt),
                    "another model" => hosted.switch(),
                    "canceled" => drop(jobs.cancel("dashboard", "s", id).unwrap()),
                    _ => {}
                }
                drop(held);
                pending.join().unwrap()
            });
            let proof = AttemptProof {
                intent_id: id.clone(),
                session_id: "s".into(),
                artifact_id: "a".into(),
                transcript_id: id.clone(),
            };
            let claim = |text| jobs.claim_delivery("dashboard", &proof, text, (true, true));
            let stored = storage.get_transcript(id).unwrap();
            if how == "canceled" {
                assert_eq!(result.unwrap_err().code, SttJobErrorCode::JobCanceled);
                assert!(stored.is_none() && claim(HEARD).is_none() && claim(EDIT).is_none());
                continue;
            }
            let (saved, (left_marks, left)) = result.unwrap();
            assert!(saved.is_ok(), "{id}");
            assert_eq!(left, (how == "kept").then_some(answer), "{id}");
            // The permission held, so the answer is saved, and without a delivery nobody hears of it.
            let is_withheld = ["not delivered", "canceled during the write"].contains(&how);
            let is_edited = is_changed && (how == "kept" || is_withheld);
            let marks = if is_edited { edited } else { heard };
            let is_marked = !(is_edited && is_withheld);
            assert_eq!(left_marks, is_marked.then_some(marks), "{id}");
            let (text, other) = if is_edited {
                (EDIT, HEARD)
            } else {
                (HEARD, EDIT)
            };
            assert_eq!(
                (stored.unwrap().record.text, &*row.text),
                (text.into(), text)
            );
            let page = storage.list_history(200, None).unwrap();
            let original = page.originals.get(id).map(String::as_str);
            assert_eq!(original, is_edited.then_some(HEARD), "{id}");
            assert!(claim(other).is_none(), "{id}");
            assert_eq!(
                (claim(text).is_some(), claim(text).is_some()),
                (!is_withheld, false)
            );
        }
    }
}

// Keep: a saved entry gets the usage that comes late, whatever happens to its job from the write on.
// A dictation that was canceled before the write saves nothing, so nothing is added to it.
#[test]
fn late_usage_reaches_an_entry_whose_job_ended_during_its_write() {
    use crate::services::dictation::usage::RecordingUsage;
    use crate::storage::{
        test_support::{initialized, transcript},
        HostedUsage, UsagePurpose,
    };
    for case in ["saved", "before", "writing", "gone", "poisoned"] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite3");
        let storage = initialized(&path);
        let jobs = TranscriptionJobs::default();
        let job = jobs.admit_initial(request(case, "s", "a"), settings());
        let job = job.unwrap();
        let mut row = transcript(case, "9998-01-01T00:00:00Z");
        let usage = RecordingUsage::default();
        let hosted = HostedUsage::new(ProviderId::GroqWhisperTurbo);
        let open = usage.submitted(UsagePurpose::Segment, Some(320), hosted);
        let mut late = None;
        let write = storage.measured_transcript_writer(
            row.text.clone(),
            None,
            Some(usage.evidence(&row, false, None)),
            |rest| late = Some(rest),
        );
        let cancel = || jobs.cancel("dashboard", "s", case).unwrap();
        if case == "before" {
            cancel();
        }
        let commit = |record| {
            let result = write(record);
            match case {
                "writing" => drop(cancel()),
                "gone" => assert!(jobs.complete_success(&job).unwrap()),
                "poisoned" => {
                    let poison = || {
                        let _held = jobs.lock().unwrap();
                        panic!("fixture");
                    };
                    let done = std::thread::scope(|scope| scope.spawn(poison).join());
                    assert!(done.is_err());
                }
                _ => {}
            }
            result
        };
        let result = jobs.commit_transcript(&job, &mut row, None, Default::default(), true, commit);
        assert_eq!(
            result.is_ok(),
            matches!(case, "saved" | "writing"),
            "{case}"
        );
        assert_eq!(late.is_some(), case != "before", "{case}");
        if case == "saved" {
            let delivered = storage.update_transcript_delivery(case, 1, "copied", None);
            assert_eq!(delivered.unwrap().history_revision, 2);
        }
        drop(open);
        let Some(late) = late else {
            assert!(storage.get_transcript(case).unwrap().is_none());
            continue;
        };
        tauri::async_runtime::block_on(late.run());
        let saved: String = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT speech_coverage||' '||outcome FROM transcript_usage
                 JOIN transcript_usage_attempts USING(transcript_id)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, "complete canceled", "{case}");
        let revision = storage.get_transcript(case).unwrap().unwrap().revision;
        assert_eq!(revision, if case == "saved" { 2 } else { 1 }, "{case}");
    }
}

// Keep: an entry whose text could not be delivered still gets the usage that comes after that. Neither
// that nor a restart changes its History, and it stays the one that a repeated paste uses.
#[test]
fn late_usage_after_a_failed_delivery_keeps_the_entry_that_is_pasted_again() {
    use crate::services::dictation::usage::RecordingUsage;
    use crate::storage::{
        test_support::{initialized, transcript},
        EchoStorage, HostedUsage, UsagePurpose, UsageReport,
    };
    const OPENAI: ProviderId = ProviderId::OpenAiTranscribe;
    for error in ["insertion_failed", "clipboard_failed"] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.sqlite3");
        let storage = initialized(&path);
        // The older entry could be pasted again. The newer one never can.
        let mut older = transcript("older", "9998-01-01T00:00:00Z");
        older.text = "older words".into();
        storage.append_transcript(older).unwrap();
        let mut newer = transcript("newer", "9998-01-03T00:00:00Z");
        newer.text = "newer words".into();
        newer.insertion_mode = "failed".into();
        newer.error_code = Some("provider_failed".into());
        storage.append_transcript(newer).unwrap();

        let jobs = TranscriptionJobs::default();
        let job = jobs.admit_initial(request("intent", "s", "a"), settings());
        let mut row = transcript(error, "9998-01-02T00:00:00Z");
        row.text = format!("words after {error}");
        row.provider_id = OPENAI.as_str().into();
        row.provider_model = Some(OPENAI.model().into());
        let usage = RecordingUsage::default();
        let open = usage.submitted(UsagePurpose::Segment, Some(320), HostedUsage::new(OPENAI));
        let evidence = usage.evidence(&row, false, None);
        let attempt = evidence.0.attempts[0].id;
        let mut late = None;
        let write =
            storage.measured_transcript_writer(row.text.clone(), None, Some(evidence), |rest| {
                late = Some(rest)
            });
        let saved = jobs.commit_transcript(
            &job.unwrap(),
            &mut row,
            None,
            Default::default(),
            true,
            write,
        );
        saved.unwrap().0.unwrap();
        let revision = jobs.delivery_revision("dashboard", "s", "intent", error);
        let failed =
            storage.update_transcript_delivery(error, revision.unwrap(), "failed", Some(error));
        failed.unwrap();
        jobs.complete_delivery("dashboard", "intent").unwrap();

        let stored = |sql: &str| -> Vec<String> {
            let db = rusqlite::Connection::open(&path).unwrap();
            let mut rows = db.prepare(sql).unwrap();
            let rows = rows.query_map([], |row| row.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        let measured = || {
            [
                "SELECT concat_ws(' ',transcript_id,speech_coverage,correction_coverage,
                                  correction_state) FROM transcript_usage",
                "SELECT concat_ws(' ',transcript_id,attempt_id,stage,provider,model,mode,purpose,
                                  outcome,charge_state,multilingual,training_opt_out,
                                  remove_fillers) FROM transcript_usage_attempts",
                "SELECT concat_ws(' ',transcript_id,attempt_id,kind,value,source)
                 FROM transcript_usage_units ORDER BY kind",
            ]
            .map(stored)
        };
        let expected = |coverage: &str, outcome: &str, tokens: [&str; 4]| {
            let [audio, input, output, text] = tokens;
            let units = [
                ("audio_input_tokens", audio),
                ("billable_ms", "unavailable"),
                ("effective_terms", "unavailable"),
                ("increment_ms", "unavailable"),
                ("input_tokens", input),
                ("minimum_ms", "unavailable"),
                ("output_tokens", output),
                ("reported_ms", "unavailable"),
                ("submitted_samples_16khz", "320 measured"),
                ("text_input_tokens", text),
            ];
            let (provider, model) = (OPENAI.as_str(), OPENAI.model());
            [
                vec![format!("{error} {coverage} unmeasured unknown")],
                vec![format!(
                    "{error} {attempt} speech {provider} {model} regular segment {outcome} possible"
                )],
                Vec::from(units.map(|(kind, value)| format!("{error} {attempt} {kind} {value}"))),
            ]
        };
        let repeated = |storage: &EchoStorage| {
            let bound = storage.repeat_revision().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let candidate = storage.repeat_candidate(bound, deadline).unwrap();
            assert!(storage.repeat_current(bound));
            candidate.expect("an entry to paste again")
        };
        let before = storage.list_history(10, None).unwrap();
        let unfinished = expected("incomplete", "pending", ["unavailable"; 4]);
        assert_eq!(measured(), unfinished);
        let bound = storage.repeat_revision().unwrap();
        let candidate = repeated(&storage);
        assert_eq!(candidate.text, row.text);

        let reported = UsageReport {
            ms: None,
            input_tokens: Some(14),
            output_tokens: Some(0),
            audio_input_tokens: Some(10),
            text_input_tokens: Some(4),
        };
        open.settle("succeeded", reported);
        tauri::async_runtime::block_on(late.expect("a request to wait for").run());
        assert!(storage.repeat_current(bound));

        let finished = expected(
            "complete",
            "succeeded",
            ["10 reported", "14 reported", "0 reported", "4 reported"],
        );
        let check = |storage: &EchoStorage| {
            assert_eq!(measured(), finished);
            let entry = storage.get_transcript(error).unwrap().unwrap();
            assert_eq!(entry.revision, 2);
            assert_eq!(entry.record.insertion_mode, "failed");
            assert_eq!(entry.record.error_code.as_deref(), Some(error));
            // The candidate is the same one, down to its ID and its revision.
            assert!(repeated(storage) == candidate);
            let page = storage.list_history(10, None).unwrap();
            assert_eq!((page.revision, page.total_count), (before.revision, 3));
            assert_eq!(page.records, before.records);
        };
        check(&storage);
        drop(storage);
        check(&initialized(&path));
    }
}
