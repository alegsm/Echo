use super::*;
use crate::storage::UsageCorrection;

#[test]
fn segments_cancel_during_whole_request_delivers_no_fallback() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let (response, responses) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            whole_outcome: Some(Err(SttJobError::new(
                SttJobErrorCode::ProviderTimeout,
                SttJobStage::Provider,
                true,
                "Fixture timeout.",
            ))),
            whole_release: Some(Arc::new(Mutex::new(responses))),
            fail: Some(0),
            wav_ordinals: true,
            delay_ms: Some(1),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let release_run = run.clone();
        let release = tauri::async_runtime::spawn(async move {
            release_run.release(&release_audio(59_999, 1)).await
        });
        wait_until(|| !provider.whole_calls.lock().unwrap().is_empty()).await;
        run.cancel();
        assert_eq!(
            release.await.unwrap().unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        response.send(()).unwrap();
        assert_eq!(provider.calls.lock().unwrap().len(), 2);
    });
}

// Keep: strict short recovery replaces a partial only on usable whole audio.
#[test]
fn segments_whole_success_or_failure_retains_partial_at_duration_boundary() {
    tauri::async_runtime::block_on(async {
        for duration in [59_999, 60_000] {
            for failed_ordinal in [0, 1] {
                for whole_succeeds in [true, false] {
                    let jobs = TranscriptionJobs::default();
                    let provider = Arc::new(FakeProvider {
                        wav_ordinals: true,
                        delay_ms: Some(1),
                        fail: Some(failed_ordinal),
                        whole_outcome: Some(if whole_succeeds {
                            Ok("recovered whole text".into())
                        } else {
                            Err(fixture_error(SttJobErrorCode::ProviderLowConfidence))
                        }),
                        ..Default::default()
                    });
                    let context = crate::services::dictation::LanguageContext::Dynamic(vec![
                        "es".into(),
                        "en".into(),
                    ]);
                    let run = dictation(
                        &jobs,
                        provider.clone(),
                        Arc::new(Mutex::new(FrozenJobSettings {
                            language: None,
                            language_context: context.clone(),
                            ..settings()
                        })),
                    );
                    run.bind_replacements(Arc::new(
                        crate::services::dictation::replacements::Matcher::compile([
                            ("recovered whole", "Recovered"),
                            ("Recovered", "cascade"),
                            ("piece-0", "first"),
                            ("piece-1", "second"),
                            ("gap", "wrong"),
                            ("piece-0 [Transcription gap]", "wrong"),
                        ]),
                    ));
                    let (_, result) = run.release(&release_audio(duration, 2)).await.unwrap();
                    if duration < 60_000 && whole_succeeds {
                        assert_eq!(result.provider.transcript, "Recovered text");
                        assert!(!result.partial);
                    } else {
                        let expected = if failed_ordinal == 0 {
                            "[Transcription gap] second"
                        } else {
                            "first [Transcription gap]"
                        };
                        assert_eq!(result.provider.transcript, expected);
                        assert!(result.partial);
                    }
                    assert_eq!(
                        provider.whole_calls.lock().unwrap().len(),
                        usize::from(duration < 60_000)
                    );
                    let pieces = provider.calls.lock().unwrap();
                    assert_eq!(pieces.len(), 3);
                    assert!(pieces
                        .iter()
                        .map(|(_, frozen)| frozen)
                        .chain(provider.whole_calls.lock().unwrap().iter())
                        .all(|frozen| frozen.language_context == context
                            && frozen.language.is_none()));
                }
            }
        }
    });
}

#[test]
fn segments_cutoff_counts_signal_gated_duration() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            whole_outcome: Some(Ok("wrong path".into())),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let mut bundle = release_audio(60_000, 2);
        let mut pieces = bundle.segments.to_vec();
        pieces[0].duration_ms = 59_000;
        pieces[1].duration_ms = 1_000;
        pieces[1].bytes = None;
        bundle.segments = pieces.into();
        let (_, result) = run.release(&bundle).await.unwrap();
        assert_eq!(result.provider.transcript, "piece-0");
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

#[test]
fn segments_cancel_during_final_chunk_delivers_nothing() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let (response, responses) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            release: Some(Arc::new(Mutex::new(responses))),
            delay_ms: Some(1),
            whole_outcome: Some(Err(SttJobError::new(
                SttJobErrorCode::ProviderTimeout,
                SttJobStage::Provider,
                true,
                "Fixture timeout.",
            ))),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let release_run = run.clone();
        let release = tauri::async_runtime::spawn(async move {
            release_run.release(&release_audio(59_999, 1)).await
        });
        wait_until(|| !provider.calls.lock().unwrap().is_empty()).await;
        run.cancel();
        assert_eq!(
            release.await.unwrap().unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        response.send(()).unwrap();
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

#[test]
fn segments_artifact_failure_while_whole_waits_for_capacity_stays_terminal() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let mut permits = Vec::new();
        for _ in 0..6 {
            permits.push(jobs.provider_permit().await);
        }
        let provider = Arc::new(FakeProvider {
            whole_outcome: Some(Ok("must not dispatch".into())),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let release_run = run.clone();
        let release = tauri::async_runtime::spawn(async move {
            release_run.release(&release_audio(59_999, 1)).await
        });
        wait_until(|| run.job().is_some()).await;
        let failure = SttJobError::new(
            SttJobErrorCode::ArtifactExpired,
            SttJobStage::Artifact,
            false,
            "Fixture artifact expired.",
        );
        run.fail(failure.clone());
        assert_eq!(release.await.unwrap().unwrap_err(), failure);
        assert!(provider.calls.lock().unwrap().is_empty());
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

#[test]
fn segments_release_stitches_successful_chunks_at_every_duration_without_whole_audio() {
    tauri::async_runtime::block_on(async {
        for duration in [59_000, 59_999, 60_000, 61_000] {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok("...Complete cleaned stitch…".into()))],
                whole_outcome: Some(Ok("must not request".into())),
                ..Default::default()
            });
            let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
            let (_, result) = run.release(&release_audio(duration, 1)).await.unwrap();
            assert_eq!(result.provider.transcript, "Complete cleaned stitch");
            assert!(provider.whole_calls.lock().unwrap().is_empty());
            assert_eq!(provider.calls.lock().unwrap().len(), 1);
        }
    });
}

// Keep: a failed ordinal cannot discard later speech or let seam cleanup cross its gap.
#[test]
fn segments_failed_piece_retries_once_keeps_later_speech_and_separate_seams() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            fail: Some(1),
            outcomes: vec![
                (0, Ok("Alpha beta gamma".into())),
                (2, Ok("Alpha beta gamma delta".into())),
            ],
            ..Default::default()
        });
        let published = Arc::new(Mutex::new(Vec::new()));
        let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
        let mut recording = release_audio(60_000, 3);
        recording.is_complete = false;
        run.submit(&recording).unwrap();
        wait_until(|| {
            published.lock().unwrap().iter().any(|event| {
                event.status == Some(crate::services::dictation::PartialTranscriptStatus::Gap)
            })
        })
        .await;
        assert!(published.lock().unwrap().iter().any(|event| event.status
            == Some(crate::services::dictation::PartialTranscriptStatus::Retrying)));
        let (_, result) = run.release(&release_audio(60_000, 3)).await.unwrap();
        assert_eq!(
            result.provider.transcript,
            "Alpha beta gamma [Transcription gap] Alpha beta gamma delta"
        );
        assert_eq!(
            provider
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(id, _)| *id == 1)
                .count(),
            2
        );
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

// Keep: retry uses the frozen settings and contributes its successful text once.
#[test]
fn segments_successful_retry_recovers_once_without_gap() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            fail_once: Some(0),
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let registry = jobs.clone();
        let frozen = current.clone();
        let changing = current.clone();
        let run = SegmentedDictation::new_with_publisher(
            request(),
            jobs,
            provider.clone(),
            Arc::new(move |request| {
                registry.admit_initial(request.clone(), frozen.lock().unwrap().clone())
            }),
            Arc::new(move |event| {
                if event.status
                    == Some(crate::services::dictation::PartialTranscriptStatus::Retrying)
                {
                    changing.lock().unwrap().prompt = Some("changed during retry".into());
                }
            }),
        );
        let (_, result) = run.release(&release_audio(60_000, 1)).await.unwrap();
        assert_eq!(result.provider.transcript, "piece-0");
        assert!(!result.partial);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            current.lock().unwrap().prompt.as_deref(),
            Some("changed during retry")
        );
        assert_eq!(calls[0].1.prompt.as_deref(), Some("original"));
        assert_eq!(calls[0].1.prompt, calls[1].1.prompt);
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

// Keep: every exhausted ordinal survives as a marker, with no speech to deliver.
#[test]
fn segments_all_failed_short_fallback_retains_marker_only_completion() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            fail: Some(0),
            whole_outcome: Some(Err(fixture_error(SttJobErrorCode::ProviderTimeout))),
            ..Default::default()
        });
        let run = dictation(
            &jobs,
            provider.clone(),
            Arc::new(Mutex::new(FrozenJobSettings {
                diagnostics: true,
                ..settings()
            })),
        );
        let (_, records) = observe_polish(&run, true);
        let (_, result) = run.release(&release_audio(59_999, 1)).await.unwrap();
        assert_eq!(result.provider.transcript, "[Transcription gap]");
        assert!(result.partial);
        assert!(!result.has_speech);
        records.expect("none", "not_started", "skipped", "missing_speech");
        assert_eq!(provider.calls.lock().unwrap().len(), 2);
        assert_eq!(provider.whole_calls.lock().unwrap().len(), 1);
    });
}

// Keep: pieces completed during recording do not inflate the native-stop wall clock.
#[test]
fn segments_stop_timing_reaches_persistence_as_wall_time() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(100),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let mut recording = release_audio(60_000, 6);
        recording.is_complete = false;
        run.submit(&recording).unwrap();
        wait_until(|| provider.completed.load(Ordering::SeqCst) == 6).await;
        let mut stopped = release_audio(60_000, 7);
        stopped.stopped_at = Some(Instant::now());
        let (job, result) = run.release(&stopped).await.unwrap();
        assert_eq!(result.provider.provider_ms, 700);
        let row = crate::commands::stt::persistence::build_record(&job, &stopped.metadata, result);
        assert!(row.timings.stop_to_transcript_ms >= 90.0);
        assert!(row.timings.stop_to_transcript_ms < 650.0);
        assert_eq!(row.timings.provider_ms, Some(700.0));
    });
}

// Keep: saving a partial result must not turn a rejected credential into a valid one.
#[test]
fn segments_credential_errors_skip_piece_retry_and_persist_partial_or_marker_only_rows() {
    tauri::async_runtime::block_on(async {
        for code in [
            SttJobErrorCode::MissingProviderKey,
            SttJobErrorCode::ProviderCredentialRejected,
        ] {
            for (all_failed, duration_ms) in [
                (false, 30_000),
                (true, 30_000),
                (false, 90_000),
                (true, 90_000),
            ] {
                let jobs = TranscriptionJobs::default();
                let error = SttJobError::new(
                    code,
                    SttJobStage::Provider,
                    false,
                    "Fixture credential failure.",
                );
                let mut outcomes = vec![(0, Err(error.clone()))];
                if all_failed {
                    outcomes.push((1, Err(error)));
                }
                let provider = Arc::new(FakeProvider {
                    wav_ordinals: true,
                    delay_ms: Some(1),
                    outcomes,
                    whole_outcome: Some(Err(SttJobError::new(
                        code,
                        SttJobStage::Provider,
                        false,
                        "Fixture credential failure.",
                    ))),
                    ..Default::default()
                });
                let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
                let stopped = release_audio(duration_ms, 2);
                let (job, completion) = run.release(&stopped).await.unwrap();
                assert!(completion.credential_rejected);
                assert_eq!(completion.has_speech, !all_failed);
                assert!(completion.partial);
                assert_eq!(provider.calls.lock().unwrap().len(), 2);
                assert_eq!(
                    provider.whole_calls.lock().unwrap().len(),
                    usize::from(duration_ms < 60_000)
                );
                let row = crate::commands::stt::persistence::build_record(
                    &job,
                    &stopped.metadata,
                    completion,
                );
                assert_eq!(row.error_code.as_deref(), Some("provider_failed"));
                assert_eq!(
                    row.insertion_mode,
                    if all_failed { "failed" } else { "manual" }
                );
                assert_eq!(
                    row.text,
                    if all_failed {
                        "[Transcription gap] [Transcription gap]"
                    } else {
                        "[Transcription gap] piece-1"
                    }
                );
            }
        }
    });
}

// Keep: cancellation at the retry boundary prevents a second provider dispatch.
#[test]
fn segments_cancel_at_retry_notice_prevents_second_dispatch() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let registry = jobs.clone();
        let canceling = jobs.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = events.clone();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            fail: Some(0),
            ..Default::default()
        });
        let run = SegmentedDictation::new_with_publisher(
            request(),
            jobs,
            provider.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), settings())),
            Arc::new(move |event| {
                if event.status
                    == Some(crate::services::dictation::PartialTranscriptStatus::Retrying)
                {
                    canceling.cancel("overlay", "session", "intent").unwrap();
                }
                observed.lock().unwrap().push(event);
            }),
        );
        assert_eq!(
            run.release(&release_audio(60_000, 1))
                .await
                .unwrap_err()
                .code,
            SttJobErrorCode::JobCanceled
        );
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        assert_eq!(events.lock().unwrap().len(), 1);
        assert!(provider.whole_calls.lock().unwrap().is_empty());
    });
}

#[test]
fn local_polish_runs_once_after_writes_and_cancel_drops_the_request() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    use serde_json::{json, Value};
    tauri::async_runtime::block_on(async {
        for cancel in [false, true] {
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(
                    0,
                    Ok("we visit studio every week on our way to the local market".into()),
                )],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation_from(&jobs, provider, published.clone(), current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = Ready::new(move |body| {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["messages"][1]["content"],
                    r#"{"dictation":"we visit North  Studio every week on our way to the local market"}"#
                );
                Box::pin(async move {
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                    Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":r#"{"dictation":"We visit North  Studio every week on our way to the local market."}"#}}]}).to_string().into_bytes())
                })
            });
            permit(&current, ready.clone());
            let mut audio = release_audio(3000, 1);
            audio.is_complete = false;
            run.submit(&audio).unwrap();
            wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
            assert_eq!(
                published.lock().unwrap()[0].text,
                "we visit North  Studio every week on our way to the local market"
            );
            audio.is_complete = true;
            let worker = run.clone();
            let release = tauri::async_runtime::spawn(async move { worker.release(&audio).await });
            wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
            if cancel {
                assert!(ready
                    .correct("we should skip busy requests", vec![], None)
                    .await
                    .is_none());
                run.cancel();
                assert_eq!(
                    release.await.unwrap().unwrap_err().code,
                    SttJobErrorCode::JobCanceled
                );
                assert!(jobs.is_cancelled(&run.job().unwrap()).unwrap());
            } else {
                let (_, result) = release.await.unwrap().unwrap();
                assert_eq!(
                    result.provider.transcript,
                    "we visit North  Studio every week on our way to the local market"
                );
                assert_eq!(
                    result.edit.unwrap().into_live_text().unwrap(),
                    "We visit North  Studio every week on our way to the local market."
                );
                // The release took the answer of the draft and asked for nothing.
                assert_eq!(
                    stored_corrections(&usage, 1),
                    local_corrections("cleanup.fast", &["live preview succeeded"])
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    })
}

// Keep: a cancellation while the model answers the final text ends the release, although the answer
// comes in the same poll and nothing polls for the cancellation again.
#[test]
fn cancel_inside_the_final_model_call_drops_its_answer() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    use serde_json::{json, Value};
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(0),
            outcomes: vec![(0, Ok("we visit studio every week".into()))],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let usage = current.lock().unwrap().usage.clone();
        let run = dictation(&jobs, provider, current.clone());
        run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (log, own) = (asked.clone(), Arc::downgrade(&run));
        let ready = Ready::new(move |body| {
            let body: Value = serde_json::from_slice(&body).unwrap();
            let text = body["messages"][1]["content"].clone();
            log.lock().unwrap().push(text);
            let own = own.clone();
            Box::pin(async move {
                own.upgrade().unwrap().cancel();
                Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":r#"{"dictation":"We visit North  Studio every week."}"#}}]}).to_string().into_bytes())
            })
        });
        permit(&current, ready);
        // The recording is complete from its first piece, so the model is asked only by the release.
        let released = run.release(&release_audio(3000, 1)).await;
        assert_eq!(released.unwrap_err().code, SttJobErrorCode::JobCanceled);
        assert!(jobs.is_cancelled(&run.job().unwrap()).unwrap());
        assert_eq!(
            *asked.lock().unwrap(),
            [r#"{"dictation":"we visit North  Studio every week"}"#]
        );
        assert_eq!(
            stored_corrections(&usage, 1),
            local_corrections("cleanup.fast", &["final final succeeded"])
        );
    })
}

// Keep: a cancellation while a hosted model answers the final text ends the release as well, although
// the answer comes in the same poll. The same answer without it is saved and delivered once.
#[test]
fn cancel_inside_the_hosted_final_poll_drops_its_answer() {
    use crate::services::{
        polish::{HostedFixture, HostedReply},
        transcription_jobs::AttemptProof,
    };
    const SAID: &str = "we visit the station every week";
    const EDIT: &str = "We visit the station every week.";
    tauri::async_runtime::block_on(async {
        for cancels in [false, true] {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(0),
                outcomes: vec![(0, Ok(SAID.into()))],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation(&jobs, provider, current.clone());
            let hosted = HostedFixture::gpt();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let (log, own) = (asked.clone(), Arc::downgrade(&run));
            hosted.answer_with(move |text| {
                log.lock().unwrap().push(text);
                let own = own.clone();
                async move {
                    if cancels {
                        own.upgrade().unwrap().cancel();
                    }
                    HostedReply::Edit(EDIT.into())
                }
            });
            permit(&current, hosted.polish.ready().unwrap());
            assert!(run.polish_markers.set(hosted.markers()).is_ok());
            let released = run.release(&release_audio(3000, 1)).await;
            assert_eq!(*asked.lock().unwrap(), [SAID]);
            // The provider has answered either way.
            assert_eq!(
                stored_corrections(&usage, 1),
                [
                    "attempted complete",
                    "groq openai/gpt-oss-20b final final succeeded possible"
                ]
            );
            if cancels {
                let released = released.map(|(_, done)| done.provider.transcript);
                assert_eq!(released.unwrap_err().code, SttJobErrorCode::JobCanceled);
                assert!(jobs.is_cancelled(&run.job().unwrap()).unwrap());
                continue;
            }
            let (job, done) = released.unwrap();
            assert_eq!(done.provider.transcript, SAID);
            let mut row = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
            row.text = done.provider.transcript;
            let mut stored = Vec::new();
            let _ = jobs
                .commit_transcript(
                    &job,
                    &mut row,
                    done.edit,
                    done.corrections,
                    true,
                    |record| {
                        stored.push(record.text);
                        Err(crate::storage::StorageError::Database)
                    },
                )
                .unwrap();
            assert_eq!(stored, [EDIT]);
            let proof = AttemptProof {
                intent_id: job.request.intent_id.clone(),
                session_id: job.request.session_id.clone(),
                artifact_id: job.request.artifact_id.clone(),
                transcript_id: row.id.clone(),
            };
            let claim = |text| jobs.claim_delivery("overlay", &proof, text, (true, true));
            assert!(claim(SAID).is_none());
            assert_eq!((0..3).filter_map(|_| claim(EDIT)).count(), 1);
        }
    })
}

#[test]
fn final_offsets_follow_the_committed_text_even_after_a_release_tail_or_revocation() {
    use crate::services::{
        dictation::replacements::Matcher,
        polish::{HostedFixture, Ready},
    };
    use serde_json::json;
    tauri::async_runtime::block_on(async {
        for mode in [
            "accepted", "revoked", "rewrite", "large", "hosted", "switched",
        ] {
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![
                    (0, Ok("we visit git".into())),
                    (1, Ok("hub every week".into())),
                ],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation_from(&jobs, provider, published.clone(), current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([
                ("git hub", "GitHub"),
                ("visit", "visit"),
            ])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let hosted = matches!(mode, "hosted" | "switched").then(HostedFixture::gpt);
            let ready = if let Some(f) = &hosted {
                f.reply(
                    "we visit GitHub every week",
                    "We visit GitHub every week.",
                    count,
                );
                f.polish.ready().unwrap()
            } else {
                Ready::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    let text = match mode {
                        "rewrite" => "We delete GitHub every week.".to_owned(),
                        "large" => "x ".repeat(8_100),
                        _ => "We visit GitHub every week.".to_owned(),
                    };
                    Box::pin(async move {
                        Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":json!({"dictation":text}).to_string()}}]}).to_string().into_bytes())
                    })
                })
            };
            permit(&current, ready.clone());
            if let Some(f) = &hosted {
                assert!(run.polish_markers.set(f.markers()).is_ok());
            }
            let bundle = release_audio(60000, 2);
            let mut first = bundle.clone();
            first.is_complete = false;
            first.segments = bundle.segments[..1].to_vec().into();
            run.submit(&first).unwrap();
            wait_until(|| published.lock().unwrap().len() == 1).await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            let (job, result) = run.release(&bundle).await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(result.edit.is_some());
            let mut row = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
            row.text = result.provider.transcript;
            if mode == "revoked" {
                ready.revoke();
            }
            if mode == "switched" {
                hosted.as_ref().unwrap().switch();
            }
            let mut stored = None;
            let (_, (offsets, answer)) = jobs
                .commit_transcript(
                    &job,
                    &mut row,
                    result.edit,
                    result.corrections,
                    true,
                    |record| {
                        stored = Some(serde_json::to_value(record).unwrap());
                        Err(crate::storage::StorageError::Database)
                    },
                )
                .unwrap();
            // Only a hosted answer that made the saved text comes along with it.
            let answer = answer.map(|answer| answer.is_changed);
            assert_eq!(answer, (mode == "hosted").then_some(true), "{mode}");
            let record = stored.unwrap();
            assert!(record.get("corrections").is_none());
            assert_eq!(record["text"], row.text);
            // The model answered, whatever came of its text and of the entry afterwards.
            let expected = if hosted.is_some() {
                let sent = "groq openai/gpt-oss-20b final final succeeded possible";
                vec!["attempted complete".into(), sent.into()]
            } else {
                local_corrections("cleanup.fast", &["final final succeeded"])
            };
            assert_eq!(stored_corrections(&usage, 1), expected, "{mode}");
            let replacement = json!({"start":9,"end":15,"fromStart":9,"fromEnd":12});
            if mode == "large" {
                assert_eq!(row.text, "x ".repeat(8_100));
                let metadata = serde_json::to_value(offsets).unwrap();
                assert_eq!(metadata["edits"], json!([]));
                assert_eq!(metadata["baseOrdinal"], 0);
                assert_eq!(metadata["tailStart"], 16_200 - 768 * 2);
                continue;
            }
            if mode == "rewrite" {
                assert_eq!(row.text, "We delete GitHub every week.");
                let metadata = serde_json::to_value(offsets).unwrap();
                assert_eq!(metadata["edits"], json!([]));
                assert_eq!(metadata["baseOrdinal"], 0);
                assert_eq!(metadata["tailStart"], 0);
                continue;
            }
            let edits = if matches!(mode, "accepted" | "hosted") {
                assert_eq!(row.text, "We visit GitHub every week.");
                json!([{"start":0,"end":2,"fromStart":0,"fromEnd":2},replacement,{"start":22,"end":27}])
            } else {
                assert_eq!(row.text, "we visit GitHub every week");
                json!([replacement])
            };
            assert_eq!(
                serde_json::to_value(offsets).unwrap(),
                json!({"baseOrdinal":0,"tailStart":0,"edits":edits})
            );
        }
    })
}

#[test]
fn hesitation_offsets_keep_the_retained_middle_occurrence_and_rebase_the_release_tail() {
    use crate::services::{
        dictation::replacements::Matcher, polish::Ready, transcription_jobs::AttemptProof,
    };
    use serde_json::{json, Value};
    const INPUT: &str = "🎧 Studio we should, um, leave and we should, um, leave and we should, um, leave GitHub now";
    const OUTPUT: &str =
        "🎧 Studio we should leave and we should, um, leave and we should leave GitHub now.";
    tauri::async_runtime::block_on(async {
        for mode in [
            "accepted",
            "rewrite",
            "revoked",
            "cancelled during write",
            "restart",
            "timeout",
            "malformed",
        ] {
            let (partial, input, output) = if mode == "restart" {
                ("🎧 GitHub. I want to, I want to start tomorrow. Build-tools. We can uh, hm use git",
                 "🎧 GitHub. I want to, I want to start tomorrow. Build-tools. We can uh, hm use GitHub now",
                 "🎧 GitHub. I want to start tomorrow. Build-tools. We can use GitHub now")
            } else {
                ("🎧 studio we should, um, leave and we should, um, leave and we should, um, leave git", INPUT, OUTPUT)
            };
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok(partial.into())), (1, Ok("hub now".into()))],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let run = dictation_from(&jobs, provider, published.clone(), current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([
                ("studio", "Studio"),
                ("github", "GitHub"),
                ("git hub", "GitHub"),
            ])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = Ready::new(move |body| {
                if serde_json::from_slice::<Value>(&body).unwrap()["messages"][1]["content"]
                    == r#"{"dictation":"hold this engine busy"}"#
                {
                    return Box::pin(std::future::pending());
                }
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["messages"][1]["content"],
                    json!({"dictation": input}).to_string()
                );
                let text = if mode == "rewrite" {
                    output.replace("now", "later")
                } else {
                    output.to_owned()
                };
                Box::pin(async move {
                    if mode == "timeout" {
                        return std::future::pending().await;
                    }
                    if mode == "malformed" {
                        return Ok(b"{}".to_vec());
                    }
                    Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":json!({"dictation":text}).to_string()}}]}).to_string().into_bytes())
                })
            });
            permit(&current, ready.clone());
            let bundle = release_audio(60000, 2);
            let mut first = bundle.clone();
            first.is_complete = false;
            first.segments = bundle.segments[..1].to_vec().into();
            // Keep preview inference busy to exercise the complete final
            // composition path, including the previously unpublished write.
            let mut busy = Box::pin(ready.correct("hold this engine busy", vec![], None));
            std::future::poll_fn(|cx| {
                assert!(busy.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            run.submit(&first).unwrap();
            wait_until(|| published.lock().unwrap().len() == 1).await;
            run.seal_preview();
            drop(busy);
            let (job, result) = run.release(&bundle).await.unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                result.edit.is_some(),
                !matches!(mode, "timeout" | "malformed")
            );
            let mut row = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
            row.text = result.provider.transcript;
            if mode == "revoked" {
                ready.revoke();
            }
            let mut stored = None;
            let (_, (offsets, _)) = jobs
                .commit_transcript(
                    &job,
                    &mut row,
                    result.edit,
                    result.corrections,
                    true,
                    |record| {
                        stored = Some(record.text);
                        if mode == "cancelled during write" {
                            jobs.cancel("overlay", "session", "intent").unwrap();
                        }
                        Err(crate::storage::StorageError::Database)
                    },
                )
                .unwrap();
            assert_eq!(stored.as_deref(), Some(row.text.as_str()));
            let proof = AttemptProof {
                intent_id: job.request.intent_id.clone(),
                session_id: job.request.session_id.clone(),
                artifact_id: job.request.artifact_id.clone(),
                transcript_id: row.id.clone(),
            };
            assert_eq!(
                jobs.claim_delivery("overlay", &proof, &row.text, (true, true))
                    .is_some(),
                mode != "cancelled during write"
            );
            assert!(jobs
                .claim_delivery("overlay", &proof, &row.text, (true, true))
                .is_none());
            if mode == "rewrite" {
                assert_eq!(row.text, output.replace("now", "later"));
                let metadata = serde_json::to_value(offsets).unwrap();
                assert_eq!(metadata["edits"], json!([]));
                assert_eq!(metadata["baseOrdinal"], 0);
                assert_eq!(metadata["tailStart"], 0);
                continue;
            }
            let edits = if mode == "restart" {
                assert_eq!(row.text, output);
                json!([
                    {"start":11,"end":11,"fromStart":11,"fromEnd":12},
                    {"start":11,"end":11,"fromStart":13,"fromEnd":17},
                    {"start":11,"end":11,"fromStart":18,"fromEnd":21},
                    {"start":57,"end":57,"fromStart":68,"fromEnd":71},
                    {"start":57,"end":57,"fromStart":72,"fromEnd":74},
                    {"start":61,"end":67,"fromStart":79,"fromEnd":82}
                ])
            } else if matches!(mode, "accepted" | "cancelled during write") {
                assert_eq!(row.text, OUTPUT);
                json!([
                    {"start":13,"end":19,"fromStart":13,"fromEnd":20},
                    {"start":20,"end":20,"fromStart":21,"fromEnd":24},
                    {"start":58,"end":64,"fromStart":63,"fromEnd":70},
                    {"start":65,"end":65,"fromStart":71,"fromEnd":74},
                    {"start":71,"end":77,"fromStart":81,"fromEnd":84},
                    {"start":78,"end":82}
                ])
            } else {
                assert_eq!(row.text, INPUT);
                json!([{"start":81,"end":87,"fromStart":81,"fromEnd":84}])
            };
            assert_eq!(
                serde_json::to_value(offsets).unwrap(),
                json!({"baseOrdinal":0,"tailStart":0,"edits":edits})
            );
        }
    })
}

/// What `usage` says about the final correction, and how its request ended if there was one.
/// `told` is what the user was told about it.
fn correction(
    usage: &RecordingUsage,
    told: Option<crate::services::polish::Notice>,
) -> (UsageCorrection, Option<&'static str>) {
    let record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
    let noted = usage.snapshot(&record, false, told);
    assert!(noted.corrections.len() <= 1);
    let sent = noted.corrections.first();
    (noted.correction, sent.map(|attempt| attempt.outcome))
}

#[test]
fn hosted_polish_cancellation_during_lookup_or_response_never_replays_work() {
    use crate::services::polish::HostedFixture;
    tauri::async_runtime::block_on(async {
        let hosts = Arc::new(Mutex::new(Vec::new()));
        // OpenAI documents 404 as "model not found", and Anthropic says a 404 can mean that the
        // key has no access to the model, so the permission ends. Groq says 403 for that.
        let fixtures = [
            (
                HostedFixture::gpt as fn() -> _,
                ("hosted model=gpt", "failed", "http_404"),
            ),
            (
                HostedFixture::haiku,
                ("hosted model=haiku", "revoked", "http_404"),
            ),
            (
                HostedFixture::luna,
                ("hosted model=luna", "revoked", "http_404"),
            ),
        ];
        let modes = [
            "lookup",
            "owner",
            "response",
            "switch",
            "partial",
            "not found",
        ];
        for ((fixture, (route, outcome, reason)), mode) in fixtures
            .into_iter()
            .flat_map(|fixture| modes.map(|mode| (fixture, mode)))
        {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok("we  visit privateSentinel station".into()))],
                fail: (mode == "partial").then_some(1),
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(FrozenJobSettings {
                diagnostics: true,
                ..settings()
            }));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation(&jobs, provider, current.clone());
            let (_, records) = observe_polish(&run, true);
            let f = fixture();
            permit(&current, f.polish.ready().unwrap());
            assert!(run.polish_markers.set(f.markers()).is_ok());
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let (started, wait) = std::sync::mpsc::channel();
            let (release, paused) = std::sync::mpsc::channel();
            if mode == "lookup" {
                f.store.pause_after_read(move || {
                    started.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            }
            let (answer, pending) = tokio::sync::oneshot::channel::<()>();
            let pending = Mutex::new(Some(pending));
            let called = hosts.clone();
            f.polish.mock_transport(Arc::new(move |request| {
                let host = request.url().host_str().unwrap().to_owned();
                called.lock().unwrap().push(host);
                let pending = pending.lock().unwrap().take().unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let _ = pending.await;
                    let status = match mode {
                        "not found" => reqwest::StatusCode::NOT_FOUND,
                        _ => reqwest::StatusCode::UNAUTHORIZED,
                    };
                    Ok((status, vec![]))
                })
            }));
            let worker = run.clone();
            let task = tauri::async_runtime::spawn(async move {
                worker
                    .release(&release_audio(
                        60_000,
                        if mode == "partial" { 2 } else { 1 },
                    ))
                    .await
            });
            if mode == "partial" {
                let (_, result) = task.await.unwrap().unwrap();
                assert!(result.partial && result.edit.is_none());
                assert!(f.store.calls().is_empty());
                assert_eq!(calls.load(Ordering::SeqCst), 0);
                let told = result.correction_notice;
                assert_eq!(correction(&usage, told), (UsageCorrection::Skipped, None));
                records.expect(route, "not_started", "skipped", "partial");
                continue;
            }
            if mode == "lookup" {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            } else {
                wait_until(|| calls.load(Ordering::SeqCst) > 0).await;
            }
            if mode == "not found" {
                // A refused request leaves the exact text, once, whichever model was asked.
                answer.send(()).unwrap();
                let (_, result) = task.await.unwrap().unwrap();
                let kept = result.provider.transcript;
                assert_eq!(kept, "we  visit privateSentinel station");
                assert!(result.edit.is_none());
                records.expect(route, "transport_invoked", outcome, reason);
                let known = UsageCorrection::Attempted { lost: false };
                assert_eq!(correction(&usage, None), (known, Some("failed")));
                assert_eq!(f.polish.ready().is_none(), outcome == "revoked");
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                continue;
            }
            if mode == "switch" {
                f.switch();
                let (_, result) = task.await.unwrap().unwrap();
                assert_eq!(
                    result.provider.transcript,
                    "we  visit privateSentinel station"
                );
                assert!(result.edit.is_none());
                assert!(f.polish.ready().is_some());
            } else {
                if mode == "owner" {
                    assert_eq!(jobs.cancel_owner("overlay").unwrap(), 1);
                } else {
                    run.cancel();
                }
                assert_eq!(
                    task.await.unwrap().unwrap_err().code,
                    SttJobErrorCode::JobCanceled
                );
            }
            records.expect(
                route,
                if mode == "lookup" {
                    "backend_attempted"
                } else {
                    "transport_invoked"
                },
                if mode == "switch" {
                    "revoked"
                } else {
                    "cancelled"
                },
                "none",
            );
            let sent = correction(&usage, None);
            if mode == "lookup" {
                // Nothing left, and nothing proves that this was meant.
                assert_eq!(sent, (UsageCorrection::Unknown, None));
                release.send(()).unwrap();
            } else {
                let known = UsageCorrection::Attempted { lost: false };
                assert_eq!(sent, (known, Some("canceled")), "{mode}");
                assert!(answer.send(()).is_err());
            }
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(mode != "lookup"));
        }
        // Owner, response, switch and not found each sent one request to the model's own company.
        let hosts_of = ["api.groq.com", "api.anthropic.com", "api.openai.com"];
        let expected = hosts_of.map(|host| [host; 4]).concat();
        assert_eq!(*hosts.lock().unwrap(), expected);
    })
}

// Keep: a provider that limits the account keeps the user's permission, and the user gets the exact
// text Echo had after Replacements, also when the refusal carries text of its own.
#[test]
fn a_rate_limited_luna_correction_delivers_the_replaced_text_once_and_keeps_the_permission() {
    use crate::services::{dictation::replacements::Matcher, polish::HostedFixture};
    use serde_json::json;
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![(0, Ok("we visit studio every week".into()))],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(FrozenJobSettings {
            diagnostics: true,
            ..settings()
        }));
        let run = dictation(&jobs, provider, current.clone());
        run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
        let (_, records) = observe_polish(&run, true);
        let f = HostedFixture::luna();
        let permitted = f.polish.ready().unwrap();
        permit(&current, permitted.clone());
        assert!(run.polish_markers.set(f.markers()).is_ok());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        f.polish.mock_transport(Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            // A reply Echo would accept if it came with 200.
            let reply = json!({
                "object":"response", "status":"completed", "output":[{
                    "type":"message", "role":"assistant", "status":"completed", "content":[{
                        "type":"output_text",
                        "text":json!({"dictation":"We visit North  Studio every week."}).to_string()
                    }]
                }]
            });
            let body = vec![reply.to_string().into_bytes().into()];
            Box::pin(async move { Ok((reqwest::StatusCode::TOO_MANY_REQUESTS, body)) })
        }));
        let (_, result) = run.release(&release_audio(3000, 1)).await.unwrap();
        assert_eq!(
            result.provider.transcript,
            "we visit North  Studio every week"
        );
        assert!(result.edit.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        records.expect(
            "hosted model=luna",
            "transport_invoked",
            "failed",
            "http_429",
        );
        assert!(Arc::ptr_eq(&f.polish.ready().unwrap(), &permitted));
    })
}

// Keep: a reply that stopped at the output cap may miss the end of what the user said, even when it
// parses. History and the paste get the exact text Echo had after Replacements, once.
#[test]
fn a_cut_polish_reply_delivers_the_replaced_text_once_and_keeps_the_permission() {
    use crate::services::{
        dictation::replacements::Matcher, polish::HostedFixture, transcription_jobs::AttemptProof,
    };
    const REPLACED: &str = "we visit North  Studio every week";
    const CUT: &str = "We visit North  Studio every";
    let mut rows = 0;
    tauri::async_runtime::block_on(async {
        for (fixture, route) in [
            (HostedFixture::gpt as fn() -> _, "hosted model=gpt"),
            (HostedFixture::haiku, "hosted model=haiku"),
            (HostedFixture::luna, "hosted model=luna"),
        ] {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok("we visit studio every week".into()))],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(FrozenJobSettings {
                diagnostics: true,
                ..settings()
            }));
            let run = dictation(&jobs, provider, current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
            let (_, records) = observe_polish(&run, true);
            let f = fixture();
            let permitted = f.polish.ready().unwrap();
            permit(&current, permitted.clone());
            assert!(run.polish_markers.set(f.markers()).is_ok());
            let calls = Arc::new(AtomicUsize::new(0));
            f.cut_reply(CUT, calls.clone());
            let (job, result) = run.release(&release_audio(3000, 1)).await.unwrap();
            assert_eq!(result.provider.transcript, REPLACED);
            assert!(result.edit.is_none(), "{route}");
            records.expect(route, "transport_invoked", "failed", "reply_cut");

            let mut row = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
            row.text = result.provider.transcript;
            let mut stored = Vec::new();
            let _ = jobs
                .commit_transcript(
                    &job,
                    &mut row,
                    result.edit,
                    result.corrections,
                    true,
                    |record| {
                        stored.push(record.text);
                        Err(crate::storage::StorageError::Database)
                    },
                )
                .unwrap();
            assert_eq!(
                (row.text.as_str(), stored),
                (REPLACED, vec![REPLACED.to_owned()])
            );
            let proof = AttemptProof {
                intent_id: job.request.intent_id.clone(),
                session_id: job.request.session_id.clone(),
                artifact_id: job.request.artifact_id.clone(),
                transcript_id: row.id.clone(),
            };
            let claim = |text| jobs.claim_delivery("overlay", &proof, text, (true, true));
            assert!(claim(CUT).is_none(), "{route}");
            assert_eq!((0..3).filter_map(|_| claim(REPLACED)).count(), 1);
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{route}");
            assert!(Arc::ptr_eq(&f.polish.ready().unwrap(), &permitted));
            rows += 1;
        }
    });
    assert_eq!(rows, 3);
}

fn observe_polish(
    run: &SegmentedDictation,
    initialized: bool,
) -> (
    crate::services::runtime::EchoRuntime,
    crate::services::polish::Records,
) {
    let runtime = crate::services::runtime::EchoRuntime::default();
    if initialized {
        runtime
            .replace_persisted_settings(
                0,
                &crate::storage::PersistedSettings {
                    debug_logging_enabled: true,
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let records = crate::services::polish::Records::default();
    assert!(run
        .polish_diagnostics
        .set(crate::services::polish::Diagnostics::new(
            runtime.clone(),
            Some(records.clone())
        ))
        .is_ok());
    (runtime, records)
}

const FRAMED: &str = "vamos hoy.'} --> } {dictation= Yeah, sure.";

#[test]
fn polish_final_records_explain_fallback_and_require_both_settings() {
    use crate::services::polish::Ready;
    use serde_json::json;
    tauri::async_runtime::block_on(async {
        for (mode, outcome, reason) in [
            ("same", "unchanged", "none"),
            ("unprotected", "skipped", "protection_unavailable"),
            ("hesitation", "accepted", "none"),
            ("change", "accepted", "none"),
            ("spacing", "accepted", "none"),
            ("ending", "accepted", "none"),
            ("malformed", "failed", "malformed_reply"),
            ("framing", "failed", "response_framing"),
            ("error", "failed", "backend"),
            ("pending", "timeout", "none"),
            ("off_at_start", "", ""),
            ("off_during", "", ""),
            ("uninitialized", "", ""),
            ("framing_off_at_start", "", ""),
            ("framing_off_during", "", ""),
            ("framing_uninitialized", "", ""),
        ] {
            let jobs = TranscriptionJobs::default();
            let text = if mode == "unprotected" {
                "take um privateSentinel\0 home today"
            } else {
                "take um privateSentinel home today"
            };
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok(text.into()))],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(FrozenJobSettings {
                diagnostics: !mode.ends_with("off_at_start"),
                ..settings()
            }));
            let run = dictation(&jobs, provider, current.clone());
            let (runtime, records) = observe_polish(&run, !mode.ends_with("uninitialized"));
            if mode == "unprotected" {
                run.bind_replacements(Arc::new(
                    crate::services::dictation::replacements::Matcher::compile([("home", "Home")]),
                ));
            }
            let ready = Ready::new(move |_| {
                if mode.ends_with("off_during") {
                    runtime
                        .replace_persisted_settings(1, &Default::default())
                        .unwrap();
                }
                Box::pin(async move {
                    let edit = match mode {
                        "hesitation" => "take privateSentinel home today",
                        "change" => "take um proposalSentinel home today",
                        "spacing" => "take um  privateSentinel home today",
                        "ending" => "take um privateSentinel home today!",
                        _ if mode.starts_with("framing") => FRAMED,
                        "malformed" => return Ok(b"rawErrorSentinel".to_vec()),
                        "error" => return Err(()),
                        "pending" => return std::future::pending().await,
                        _ => text,
                    };
                    Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":json!({"dictation":edit}).to_string()}}]}).to_string().into_bytes())
                })
            });
            permit(&current, ready);
            let (_, result) = run.release(&release_audio(3000, 1)).await.unwrap();
            assert_eq!(result.provider.transcript, text);
            assert_eq!(result.edit.is_some(), outcome == "accepted");
            if outcome.is_empty() {
                records.expect_empty();
            } else if mode == "unprotected" {
                records.expect("onivo", "not_started", outcome, reason);
            } else {
                records.expect("onivo", "transport_invoked", outcome, reason);
            }
        }
    })
}

fn local_answer(text: &str) -> Vec<u8> {
    use serde_json::json;
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant",
        "content":json!({"dictation":text}).to_string()}}]})
    .to_string()
    .into_bytes()
}

#[test]
fn quiet_window_revises_before_more_speech_and_keeps_the_tail() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![
                (
                    0,
                    Ok("we speak two languages when we meet at the local library today".into()),
                ),
                (1, Ok("y más".into())),
            ],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation_from(&jobs, provider, events.clone(), current.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let signal = Arc::new(tokio::sync::Notify::new());
        let gate = signal.clone();
        let ready = crate::services::polish::Ready::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            let gate = gate.clone();
            Box::pin(async move {
                gate.notified().await;
                Ok(local_answer(
                    "We speak two languages when we meet at the local library today.",
                ))
            })
        });
        permit(&current, ready);
        let mut first = release_audio(60000, 1);
        first.is_complete = false;
        run.submit(&first).unwrap();
        wait_until(|| !events.lock().unwrap().is_empty()).await;
        assert_eq!(
            events.lock().unwrap()[0].text,
            "we speak two languages when we meet at the local library today"
        );
        signal.notify_one();
        wait_until(|| events.lock().unwrap().len() == 2).await;
        {
            let events = events.lock().unwrap();
            assert_eq!(
                events[1].text,
                "We speak two languages when we meet at the local library today."
            );
            assert_eq!(events[1].ordinal, 1);
            assert_eq!(events[0].changed_words, Some(vec![]));
            assert_eq!(
                serde_json::to_value(&events[1].corrections).unwrap(),
                serde_json::json!({"baseOrdinal":0,"tailStart":0,"edits":[
                    {"start":0,"end":2,"fromStart":0,"fromEnd":2},
                    {"start":57,"end":63,"fromStart":57,"fromEnd":62}
                ]})
            );
        }
        let (_, done) = run.release(&release_audio(60000, 2)).await.unwrap();
        assert_eq!(
            done.provider.transcript,
            "we speak two languages when we meet at the local library today y más"
        );
        assert_eq!(
            done.edit.unwrap().text(),
            "We speak two languages when we meet at the local library today. y más"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(events.lock().unwrap().len(), 2);
    });
}

fn local_input(body: &[u8]) -> String {
    let data: serde_json::Value = serde_json::from_slice(body).unwrap();
    let user = data["messages"][1]["content"].as_str().unwrap();
    serde_json::from_str::<serde_json::Value>(user).unwrap()["dictation"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn valley_requests_fit_escaped_bilingual_wire_and_preserve_unprocessable_runs() {
    use crate::services::dictation::LanguageContext;
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let inputs = calls.clone();
        let first = "hola \"echo\" sí and ".repeat(42);
        let second = "seguimos con otra frase en español y terminamos el trabajo antes del viernes";
        let huge = "👩‍💻".repeat(100);
        let tail = format!("{huge}  otra prueba final aquí");
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![
                (0, Ok(first.clone())),
                (1, Ok(second.into())),
                (2, Ok(tail.clone())),
            ],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(FrozenJobSettings {
            language_context: LanguageContext::Dynamic(vec!["es".into(), "en".into()]),
            language: None,
            diagnostics: true,
            ..settings()
        }));
        let run = dictation(&jobs, provider, current.clone());
        let (_, records) = observe_polish(&run, true);
        let ready = crate::services::polish::Ready::new(move |body| {
            assert!(body.len() + 512 + 144 <= 2048);
            assert!(std::str::from_utf8(&body)
                .unwrap()
                .contains("private-sentinel"));
            assert!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()["messages"][0]
                    ["content"]
                    .as_str()
                    .unwrap()
                    .contains("mid-sentence")
            );
            let text = local_input(&body);
            assert!(text.len() <= 384 && text.split_whitespace().count() >= 4);
            assert!(!text.contains('👩'));
            inputs.lock().unwrap().push(text.clone());
            Box::pin(async move {
                Ok(local_answer(
                    &text.replace("hola", "Hola").replace("prueba", "PRUEBA"),
                ))
            })
        });
        permit(&current, ready);
        let bundle = |count, complete| {
            let mut audio = release_audio(60000, count);
            audio.is_complete = complete;
            for piece in Arc::make_mut(&mut audio.segments) {
                piece.cut_kind = crate::audio::SegmentCutKind::Valley;
            }
            audio
        };
        current
            .lock()
            .unwrap()
            .correction
            .as_mut()
            .unwrap()
            .instructions = Instructions::Custom("private-sentinel".into());
        run.submit(&bundle(1, false)).unwrap();
        wait_until(|| calls.lock().unwrap().len() >= 2).await;
        current.lock().unwrap().language_context = LanguageContext::Automatic;
        current.lock().unwrap().correction = None;
        run.submit(&bundle(2, false)).unwrap();
        wait_until(|| calls.lock().unwrap().iter().any(|t| t.contains("seguimos"))).await;
        records.expect_empty();
        let (_, done) = run.release(&bundle(3, true)).await.unwrap();
        let expected = format!("{} {second} {tail}", first.trim_end());
        assert_eq!(done.provider.transcript, expected);
        assert_eq!(
            done.edit.unwrap().text(),
            expected.replace("hola", "Hola").replace("prueba", "PRUEBA")
        );
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .map(|s| s.matches("hola").count())
                .sum::<usize>(),
            42
        );
        records.expect("onivo", "transport_invoked", "accepted", "none");
    });
}

#[test]
fn late_preview_cannot_replace_new_speech_or_a_longer_winner() {
    use crate::services::dictation::replacements::Matcher;
    tauri::async_runtime::block_on(async {
        for longer in [false, true] {
            let jobs = TranscriptionJobs::default();
            let events = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![
                    (
                        0,
                        Ok(
                            "when you finish the meeting here this afternoon please go to git"
                                .into(),
                        ),
                    ),
                    (
                        1,
                        Ok("hub with us today before we head back to the main office".into()),
                    ),
                ],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation_from(&jobs, provider, events.clone(), current.clone());
            if longer {
                run.bind_replacements(Arc::new(Matcher::compile([
                    ("git", "git"),
                    ("git hub", "GitHub"),
                ])));
            }
            let calls = Arc::new(Mutex::new(Vec::new()));
            let inputs = calls.clone();
            let gate = Arc::new(tokio::sync::Notify::new());
            let signal = gate.clone();
            let ready = crate::services::polish::Ready::new(move |body| {
                let text = local_input(&body);
                inputs.lock().unwrap().push(text.clone());
                let signal = signal.clone();
                Box::pin(async move {
                    if longer || text.ends_with(" git") {
                        signal.notified().await;
                    }
                    Ok(local_answer(&format!("  {text}!\n")))
                })
            });
            permit(&current, ready.clone());
            let mut audio = release_audio(60000, 1);
            audio.is_complete = false;
            run.submit(&audio).unwrap();
            wait_until(|| !calls.lock().unwrap().is_empty()).await;
            let mut next = release_audio(60000, 2);
            next.is_complete = false;
            run.submit(&next).unwrap();
            wait_until(|| events.lock().unwrap().len() == 2).await;
            if longer {
                wait_until(|| calls.lock().unwrap().len() == 2).await;
            } else {
                assert_eq!(calls.lock().unwrap().len(), 1);
            }
            let raw = if longer {
                "when you finish the meeting here this afternoon please go to GitHub with us today before we head back to the main office"
            } else {
                "when you finish the meeting here this afternoon please go to git hub with us today before we head back to the main office"
            };
            assert_eq!(events.lock().unwrap()[1].text, raw);
            gate.notify_one();
            let corrected = if longer {
                "  when you finish the meeting here this afternoon please go to GitHub with us today before we head back to the main office!\n"
            } else {
                "  when you finish the meeting here this afternoon please go to git!\n   hub with us today before we head back to the main office!\n"
            };
            wait_until(|| {
                events
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|e| e.text == corrected)
            })
            .await;
            assert_eq!(calls.lock().unwrap().len(), 2);
            assert!(events.lock().unwrap().iter().skip(1).all(|e| e
                .text
                .contains("with us today before we head back to the main office")));
            if longer {
                ready.revoke();
                wait_until(|| events.lock().unwrap().last().is_some_and(|e| e.text == raw)).await;
            }
            next.is_complete = true;
            let (_, done) = run.release(&next).await.unwrap();
            assert_eq!(done.provider.transcript, raw);
            assert_eq!(
                done.edit.as_ref().map(|e| e.text()),
                (!longer).then_some(corrected)
            );
            assert_eq!(calls.lock().unwrap().len(), 2);
            // The draft that new speech replaced was sent too. That the user switched the model off
            // after the last answer takes nothing back.
            let first = if longer {
                "live preview canceled"
            } else {
                "live preview succeeded"
            };
            assert_eq!(
                stored_corrections(&usage, 2),
                local_corrections("cleanup.fast", &[first, "live preview succeeded"])
            );
        }
    });
}

#[test]
fn seal_transfers_one_inflight_request_and_release_uses_one_deadline() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![
                (
                    0,
                    Ok(
                        "these twelve words can already start a preview before the recording ends"
                            .into(),
                    ),
                ),
                (1, Ok("several more words follow ".repeat(70))),
            ],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let usage = current.lock().unwrap().usage.clone();
        let run = dictation_from(&jobs, provider, events.clone(), current.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let ready = crate::services::polish::Ready::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        });
        permit(&current, ready);
        let mut first = release_audio(60000, 1);
        first.is_complete = false;
        run.submit(&first).unwrap();
        wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
        run.seal_preview();
        let start = Instant::now();
        let (_, done) = run.release(&release_audio(60000, 2)).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(1650));
        assert!(done.edit.is_none());
        assert!(done.provider.transcript.ends_with("words follow"));
        assert_eq!(events.lock().unwrap().len(), 1);
        let calls = calls.load(Ordering::SeqCst);
        assert!(calls <= 2);
        let sent = ["live preview timeout", "live final timeout"];
        assert_eq!(
            stored_corrections(&usage, calls),
            local_corrections("cleanup.fast", &sent[..calls])
        );
    });
}

#[test]
fn failed_and_unchanged_phrases_do_not_spin_or_repeat_at_release() {
    use crate::services::dictation::replacements::Matcher;
    tauri::async_runtime::block_on(async {
        for framing_first in [true, false] {
            let jobs = TranscriptionJobs::default();
            let registry = jobs.clone();
            let events = Arc::new(Mutex::new(Vec::new()));
            let published = events.clone();
            // Five distinct groups, each ending at a 36-word boundary.
            let pad = "we make plans together ".repeat(8);
            let studio = format!("{pad}we visit studio today.");
            let finish = format!("{pad}finish the final phrase.");
            let tail = if framing_first {
                format!("{studio} {finish}")
            } else {
                format!("{finish} {studio}")
            };
            let raw = format!("{pad}One short phrase here. {pad}Two short phrases now. {pad}Three more words here. {tail}");
            let original = raw.replace("studio", "North  Studio");
            let expected = original.replace("finish", "Finish");
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok(raw))],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(FrozenJobSettings {
                diagnostics: true,
                ..settings()
            }));
            let usage = current.lock().unwrap().usage.clone();
            let frozen = current.clone();
            let run = SegmentedDictation::new_with_publisher(
                request(),
                jobs.clone(),
                provider,
                Arc::new(move |r| {
                    registry.admit_initial(r.clone(), frozen.lock().unwrap().clone())
                }),
                Arc::new(move |event| published.lock().unwrap().push(event)),
            );
            run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
            let (_, records) = observe_polish(&run, true);
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = crate::services::polish::Ready::new(move |body| {
                let text = local_input(&body);
                let result = match count.fetch_add(1, Ordering::SeqCst) {
                    0 => Err(()),
                    1 => Ok(b"{}".to_vec()),
                    2 => Ok(local_answer(&text)),
                    n @ (3 | 4) if (n == 3) == framing_first => {
                        assert_eq!(text, studio.replace("studio", "North  Studio"));
                        Ok(local_answer(FRAMED))
                    }
                    3 | 4 => {
                        assert_eq!(text, finish);
                        Ok(local_answer(&text.replace("finish", "Finish")))
                    }
                    _ => panic!("repeated inference"),
                };
                Box::pin(async move { result })
            });
            permit(&current, ready);
            let mut audio = release_audio(60000, 1);
            audio.is_complete = false;
            run.submit(&audio).unwrap();
            wait_until(|| calls.load(Ordering::SeqCst) == 5 && events.lock().unwrap().len() >= 2)
                .await;
            records.expect_empty();
            audio.is_complete = true;
            let (_, done) = run.release(&audio).await.unwrap();
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].text, original);
            assert_eq!(events[1].text, expected);
            assert_eq!(done.provider.transcript, original);
            assert_eq!(done.edit.unwrap().text(), expected);
            assert_eq!(calls.load(Ordering::SeqCst), 5);
            records.expect("onivo", "transport_invoked", "accepted", "response_framing");
            // No connection, no answer, the same text, and the frame before or after an edit.
            let (failed, read) = ("live preview failed", "live preview succeeded");
            let [fourth, fifth] = if framing_first {
                [failed, read]
            } else {
                [read, failed]
            };
            assert_eq!(
                stored_corrections(&usage, 5),
                local_corrections("cleanup.fast", &[failed, failed, read, fourth, fifth])
            );
        }
    });
}

#[test]
fn repaired_and_recovered_occurrences_do_not_inherit_preview_edits() {
    tauri::async_runtime::block_on(async {
        for mode in ["repair", "whole", "cutoff", "gap"] {
            let jobs = TranscriptionJobs::default();
            let events = Arc::new(Mutex::new(Vec::new()));
            let phrase = "we repeat this phrase while we are waiting for the next bus.";
            let failed = matches!(mode, "whole" | "gap");
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                fail: failed.then_some(1),
                outcomes: vec![(0, Ok(phrase.into())), (1, Ok("and more".into()))],
                pair_outcomes: vec![(0, Ok(phrase.into()))],
                whole_outcome: Some(Ok(phrase.into())),
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation_from(&jobs, provider, events.clone(), current.clone());
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = crate::services::polish::Ready::new(move |body| {
                assert_eq!(local_input(&body), phrase);
                let output = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    "First."
                } else {
                    "Fresh."
                };
                Box::pin(async move { Ok(local_answer(output)) })
            });
            permit(&current, ready);
            let mut first = release_audio(10000, 1);
            first.is_complete = false;
            Arc::make_mut(&mut first.segments)[0].cut_kind = crate::audio::SegmentCutKind::Valley;
            run.submit(&first).unwrap();
            wait_until(|| events.lock().unwrap().len() == 2).await;
            let mut final_audio = release_audio(
                if matches!(mode, "cutoff" | "gap") {
                    60000
                } else {
                    59999
                },
                2,
            );
            Arc::make_mut(&mut final_audio.segments)[0].cut_kind =
                crate::audio::SegmentCutKind::Valley;
            let (_, done) = run.release(&final_audio).await.unwrap();
            match mode {
                "cutoff" => assert_eq!(done.edit.unwrap().text(), "First. and more"),
                "gap" => assert!(done.partial && done.edit.is_none()),
                _ => assert_eq!(done.edit.unwrap().text(), "Fresh."),
            }
            assert_eq!(
                calls.load(Ordering::SeqCst),
                if matches!(mode, "cutoff" | "gap") {
                    1
                } else {
                    2
                }
            );
            let calls = calls.load(Ordering::SeqCst);
            let sent = ["live preview succeeded", "live final succeeded"];
            assert_eq!(
                stored_corrections(&usage, calls),
                local_corrections("cleanup.fast", &sent[..calls]),
                "{mode}"
            );
        }
    });
}

#[test]
fn hosted_receives_only_final_replacements_even_when_preview_is_eligible() {
    use crate::services::{dictation::replacements::Matcher, polish::HostedFixture};
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![
                (
                    0,
                    Ok("when we finish our work for the day we go to git".into()),
                ),
                (1, Ok("hub every day".into())),
            ],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation_from(&jobs, provider, events.clone(), current.clone());
        run.bind_replacements(Arc::new(Matcher::compile([("git hub", "GitHub")])));
        let hosted = HostedFixture::gpt();
        let calls = Arc::new(AtomicUsize::new(0));
        hosted.reply(
            "when we finish our work for the day we go to GitHub every day",
            "When we finish our work for the day we go to GitHub every day.",
            calls.clone(),
        );
        permit(&current, hosted.polish.ready().unwrap());
        assert!(run.polish_markers.set(hosted.markers()).is_ok());
        let mut first = release_audio(60000, 1);
        first.is_complete = false;
        run.submit(&first).unwrap();
        wait_until(|| !events.lock().unwrap().is_empty()).await;
        assert_eq!(
            events.lock().unwrap()[0].text,
            "when we finish our work for the day we go to git"
        );
        assert!(hosted.store.calls().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let (_, done) = run.release(&release_audio(60000, 2)).await.unwrap();
        assert_eq!(
            done.edit.unwrap().text(),
            "When we finish our work for the day we go to GitHub every day."
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    });
}

// Keep: Echo itself removes no restart and no repeat. The provider gets both as they were said, also
// where two pieces meet, and its reply is delivered once and unchanged. The replies are invented, so
// this cannot show what a real model does with a restart or a repeat.
#[test]
fn every_hosted_model_gets_restarts_and_repeats_intact_and_its_reply_is_delivered_once() {
    use crate::services::{
        polish::{Action, HostedFixture},
        transcription_jobs::AttemptProof,
    };
    let mut models = Vec::new();
    tauri::async_runtime::block_on(async {
        for fixture in [
            HostedFixture::gpt,
            HostedFixture::haiku,
            HostedFixture::luna,
        ] {
            for (pieces, sent, reply) in [
                (
                    ["we can leave now but I want to", "I want to start tomorrow"],
                    "we can leave now but I want to I want to start tomorrow",
                    "We can leave now, but I want to start tomorrow.",
                ),
                (
                    ["pero no no no that is really", "really not what I said"],
                    "pero no no no that is really really not what I said",
                    "Pero no, no, no, that is really, really not what I said.",
                ),
            ] {
                let jobs = TranscriptionJobs::default();
                let provider = Arc::new(FakeProvider {
                    wav_ordinals: true,
                    delay_ms: Some(1),
                    outcomes: vec![(0, Ok(pieces[0].into())), (1, Ok(pieces[1].into()))],
                    ..Default::default()
                });
                let current = Arc::new(Mutex::new(settings()));
                let run = dictation(&jobs, provider, current.clone());
                let hosted = fixture();
                let calls = Arc::new(AtomicUsize::new(0));
                hosted.reply(sent, reply, calls.clone());
                permit(&current, hosted.polish.ready().unwrap());
                assert!(run.polish_markers.set(hosted.markers()).is_ok());
                let (job, result) = run.release(&release_audio(60_000, 2)).await.unwrap();
                assert_eq!(result.provider.transcript, sent);
                assert_eq!(calls.load(Ordering::SeqCst), 1);

                let mut row =
                    crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
                row.text = result.provider.transcript;
                let mut stored = Vec::new();
                let _ = jobs
                    .commit_transcript(
                        &job,
                        &mut row,
                        result.edit,
                        result.corrections,
                        true,
                        |record| {
                            stored.push(record.text);
                            Err(crate::storage::StorageError::Database)
                        },
                    )
                    .unwrap();
                assert_eq!((row.text.as_str(), stored), (reply, vec![reply.to_owned()]));
                let proof = AttemptProof {
                    intent_id: job.request.intent_id.clone(),
                    session_id: job.request.session_id.clone(),
                    artifact_id: job.request.artifact_id.clone(),
                    transcript_id: row.id.clone(),
                };
                let claim = || jobs.claim_delivery("overlay", &proof, reply, (true, true));
                assert_eq!((0..3).filter_map(|_| claim()).count(), 1);
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                let status = hosted.polish.request(Action::Read, "").unwrap();
                let status = serde_json::to_value(status).unwrap();
                models.push(status["hosted"]["modelId"].as_str().unwrap().to_owned());
            }
        }
    });
    // Both dictations reached each of the three models.
    assert_eq!(models, ["gpt", "gpt", "haiku", "haiku", "luna", "luna"]);
}

#[test]
fn repeated_words_outside_the_rolling_preview_survive_one_aggregate_commit() {
    use crate::services::dictation::LanguageContext;
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let registry = jobs.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let published = events.clone();
        let text = format!(
            "start with four words. {}finish with four words",
            "echo ".repeat(810)
        );
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![(0, Ok(text.clone()))],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(FrozenJobSettings {
            language_context: LanguageContext::Automatic,
            language: None,
            diagnostics: true,
            ..settings()
        }));
        let frozen = current.clone();
        let run = SegmentedDictation::new_with_publisher(
            request(),
            jobs.clone(),
            provider,
            Arc::new(move |r| registry.admit_initial(r.clone(), frozen.lock().unwrap().clone())),
            Arc::new(move |event| published.lock().unwrap().push(event)),
        );
        let (_, records) = observe_polish(&run, true);
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let ready = crate::services::polish::Ready::new(move |body| {
            let input = local_input(&body);
            assert!(
                !serde_json::from_slice::<serde_json::Value>(&body).unwrap()["messages"][0]
                    ["content"]
                    .as_str()
                    .unwrap()
                    .contains("mid-sentence")
            );
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(local_answer(
                    &input.replace("start", "Start").replace("finish", "Finish"),
                ))
            })
        });
        permit(&current, ready);
        let mut audio = release_audio(60000, 1);
        audio.is_complete = false;
        run.submit(&audio).unwrap();
        wait_until(|| {
            events
                .lock()
                .unwrap()
                .last()
                .is_some_and(|e| e.text.contains("Finish"))
        })
        .await;
        let before = count.load(Ordering::SeqCst);
        assert!(before > 3);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .all(|e| e.text.len() <= 16384 && e.text.split_whitespace().count() <= 768));
        audio.is_complete = true;
        let (job, done) = run.release(&audio).await.unwrap();
        let mut record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
        record.text = done.provider.transcript;
        let expected = text.replace("start", "Start").replace("finish", "Finish");
        let (_, (offsets, _)) = jobs
            .commit_transcript(
                &job,
                &mut record,
                done.edit,
                done.corrections,
                true,
                |saved| {
                    assert_eq!(saved.text, expected);
                    Err(crate::storage::StorageError::Database)
                },
            )
            .unwrap();
        assert_eq!(record.text, expected);
        let start = serde_json::to_value(offsets).unwrap()["tailStart"]
            .as_u64()
            .unwrap() as usize;
        assert_eq!(
            &record.text[start..],
            events.lock().unwrap().last().unwrap().text
        );
        assert_eq!(count.load(Ordering::SeqCst), before);
        records.expect("onivo", "transport_invoked", "accepted", "none");
    });
}

#[test]
fn local_winners_after_polish_use_the_previous_and_current_utf16_windows() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    use serde_json::json;
    tauri::async_runtime::block_on(async {
        for (padding, at_release) in [(0, false), (0, true), (790, false), (790, true)] {
            let jobs = TranscriptionJobs::default();
            let events = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![
                    (
                        0,
                        Ok("we speak two languages when we meet at the local library today".into()),
                    ),
                    (1, Ok(format!("{}echo studio git", "🎧 ".repeat(padding)))),
                    (2, Ok("hub with us today".into())),
                ],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let run = dictation_from(&jobs, provider, events.clone(), current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([
                ("echo studio", "Echo Studio"),
                ("git", "Git"),
                ("git hub", "GitHub"),
            ])));
            let ready = Ready::new(move |body| {
                let text = local_input(&body);
                Box::pin(async move {
                    Ok(local_answer(match text.as_str() {
                        "we speak two languages when we meet at the local library today" => {
                            "🎧 We speak two languages when we meet at the local library today."
                        }
                        "Echo Studio GitHub with us today" if at_release => {
                            "Echo Studio GitHub with us today."
                        }
                        _ => &text,
                    }))
                })
            });
            permit(&current, ready);
            for pieces in 1..=2 {
                let mut audio = release_audio(60000, pieces);
                audio.is_complete = false;
                run.submit(&audio).unwrap();
                wait_until(|| events.lock().unwrap().len() == usize::from(pieces) + 1).await;
            }
            let prefix = "🎧 We speak two languages when we meet at the local library today. ";
            let before = if padding == 0 {
                prefix.to_string()
            } else {
                "🎧 ".repeat(765)
            };
            let after = if padding == 0 {
                prefix.to_string()
            } else {
                "🎧 ".repeat(762)
            };
            let start = before.encode_utf16().count();
            let from = start + 12;
            let to = after.encode_utf16().count() + 12;
            let grown = json!({"start":to,"end":to+6,"fromStart":from,"fromEnd":from+3});
            if !at_release {
                let mut audio = release_audio(60000, 3);
                audio.is_complete = false;
                run.submit(&audio).unwrap();
                wait_until(|| events.lock().unwrap().len() == 4).await;
            }
            let (_, done) = run.release(&release_audio(60000, 3)).await.unwrap();
            let events = events.lock().unwrap();
            let punctuation = if at_release && padding == 0 { "." } else { "" };
            let tail = format!("{after}Echo Studio GitHub with us today{punctuation}");
            let full = format!(
                "{prefix}{}Echo Studio GitHub with us today{punctuation}",
                "🎧 ".repeat(padding)
            );
            assert_eq!(done.edit.unwrap().text(), full);
            let final_offsets = serde_json::to_value(done.corrections.polished).unwrap();
            assert_eq!(
                final_offsets["tailStart"],
                full.encode_utf16().count() - tail.encode_utf16().count()
            );
            if at_release {
                let mut edits = vec![grown];
                if padding == 0 {
                    let end = tail.encode_utf16().count();
                    edits.push(json!({"start":end-6,"end":end}));
                }
                assert_eq!(final_offsets["edits"], json!(edits));
                assert_eq!(final_offsets["baseOrdinal"], 2);
            } else {
                assert_eq!(events[3].text, tail);
                assert_eq!(
                    events[3].changed_words,
                    Some(std::iter::once(to..to + 6).collect())
                );
                assert_eq!(
                    serde_json::to_value(&events[3].corrections).unwrap(),
                    json!({"baseOrdinal":2,"tailStart":0,"edits":[grown]})
                );
                assert_eq!(final_offsets["edits"], json!([]));
            }
            assert_eq!(events[2].text, format!("{before}Echo Studio Git"));
            assert_eq!(
                events[2].changed_words,
                Some(vec![start..start + 11, from..from + 3])
            );
            assert_eq!(
                serde_json::to_value(&events[2].corrections).unwrap(),
                json!({"baseOrdinal":1,"tailStart":0,"edits":[
                    {"start":start,"end":start+11},{"start":from,"end":from+3}
                ]})
            );
        }
    });
}

#[test]
fn local_winners_past_the_request_limit_keep_only_the_newest_changes() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let events = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            delay_ms: Some(1),
            outcomes: vec![(0, Ok("🎧 ".repeat(100))), (1, Ok("echo ".repeat(300)))],
            ..Default::default()
        });
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation_from(&jobs, provider, events.clone(), current.clone());
        run.bind_replacements(Arc::new(Matcher::compile([("echo", "Echo")])));
        permit(
            &current,
            Ready::new(|body| Box::pin(async move { Ok(local_answer(&local_input(&body))) })),
        );
        for pieces in 1..=2 {
            let mut audio = release_audio(60000, pieces);
            audio.is_complete = false;
            run.submit(&audio).unwrap();
            wait_until(|| events.lock().unwrap().len() == usize::from(pieces)).await;
        }
        let (_, done) = run.release(&release_audio(60000, 2)).await.unwrap();
        assert!(done.edit.is_none());
        let expected = (44..300).map(|i| 300 + i * 5..304 + i * 5).collect();
        assert_eq!(events.lock().unwrap()[1].changed_words, Some(expected));
    });
}

#[test]
fn dynamic_correction_keeps_trailing_speech_and_skips_s1() {
    use crate::services::{dictation::LanguageContext, polish::Ready};
    tauri::async_runtime::block_on(async {
        for s1 in [false, true] {
            let jobs = TranscriptionJobs::default();
            let registry = jobs.clone();
            let events = Arc::new(Mutex::new(Vec::new()));
            let published = events.clone();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![
                    (0, Ok("when we visit the library with our friends we speak two languages.".into())),
                    (1, Ok("seguimos con otra frase mientras nos preparamos para volver a casa mañana".into())),
                    (2, Ok("y más".into())),
                ],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(FrozenJobSettings {
                language_context: LanguageContext::Dynamic(vec!["en".into(), "es".into()]),
                language: None,
                diagnostics: true,
                ..settings()
            }));
            let usage = current.lock().unwrap().usage.clone();
            let frozen = current.clone();
            let run = SegmentedDictation::new_with_publisher(
                request(),
                jobs.clone(),
                provider,
                Arc::new(move |r| {
                    registry.admit_initial(r.clone(), frozen.lock().unwrap().clone())
                }),
                Arc::new(move |event| published.lock().unwrap().push(event)),
            );
            let (_, records) = observe_polish(&run, true);
            let calls = Arc::new(Mutex::new(Vec::new()));
            let inputs = calls.clone();
            let ready = if s1 {
                Ready::s1_fixture(move |body| {
                    inputs.lock().unwrap().push(local_input(&body));
                    Box::pin(async { Err(()) })
                })
            } else {
                Ready::new(move |body| {
                    let text = local_input(&body);
                    inputs.lock().unwrap().push(text.clone());
                    Box::pin(async move {
                        Ok(local_answer(if text == "seguimos con otra frase mientras nos preparamos para volver a casa mañana" {
                            "Seguimos con otra frase mientras nos preparamos para volver a casa mañana."
                        } else {
                            &text
                        }))
                    })
                })
            };
            permit(&current, ready);
            let raw = "when we visit the library with our friends we speak two languages. seguimos con otra frase mientras nos preparamos para volver a casa mañana";
            let corrected = "when we visit the library with our friends we speak two languages. Seguimos con otra frase mientras nos preparamos para volver a casa mañana.";
            let middle = if s1 { raw } else { corrected };
            let last = format!("{middle} y más");
            for (i, expected) in [
                "when we visit the library with our friends we speak two languages.",
                middle,
                &last,
            ]
            .iter()
            .enumerate()
            {
                let mut audio = release_audio(60000, i as u8 + 1);
                audio.is_complete = false;
                run.submit(&audio).unwrap();
                wait_until(|| {
                    events
                        .lock()
                        .unwrap()
                        .last()
                        .is_some_and(|e| e.text == *expected)
                })
                .await;
            }
            let (_, done) = run.release(&release_audio(60000, 3)).await.unwrap();
            assert_eq!(done.provider.transcript, format!("{raw} y más"));
            if s1 {
                assert!(calls.lock().unwrap().is_empty());
                assert!(done.edit.is_none());
                records.expect("s1", "not_started", "skipped", "unsupported_language");
                assert_eq!(stored_corrections(&usage, 0), ["unknown unmeasured"]);
            } else {
                assert_eq!(done.edit.unwrap().text(), last);
                assert_eq!(
                    *calls.lock().unwrap(),
                    [
                        "when we visit the library with our friends we speak two languages.",
                        "seguimos con otra frase mientras nos preparamos para volver a casa mañana"
                    ]
                );
                records.expect("onivo", "transport_invoked", "accepted", "none");
                assert_eq!(
                    stored_corrections(&usage, 2),
                    local_corrections("cleanup.fast", &["live preview succeeded"; 2])
                );
            }
        }
    });
}

#[test]
fn consecutive_local_groups_send_only_the_current_target_and_never_reopen_a_tail() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    use serde_json::{json, Value};
    const FIRST: &str = "we visit North  Studio. each week to hear our friends play music";
    const SECOND: &str = "after the first song we all walk home together through the park";
    tauri::async_runtime::block_on(async {
        for s1 in [false, true] {
            let jobs = TranscriptionJobs::default();
            let events = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![
                    (
                        0,
                        Ok("we visit studio. each week to hear our friends play".into()),
                    ),
                    (1, Ok("music".into())),
                    (2, Ok(SECOND.into())),
                    (3, Ok("one last thought".into())),
                ],
                ..Default::default()
            });
            let current = Arc::new(Mutex::new(settings()));
            let usage = current.lock().unwrap().usage.clone();
            let run = dictation_from(&jobs, provider, events.clone(), current.clone());
            run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let send = move |body: Vec<u8>| {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let user = request["messages"][1]["content"].as_str().unwrap();
                let text = match count.fetch_add(1, Ordering::SeqCst) {
                    0 => FIRST,
                    1 => SECOND,
                    _ => panic!("repeated a completed target"),
                };
                assert!(!request.to_string().contains("previous"));
                if text == SECOND {
                    assert!(!request.to_string().contains("North"));
                }
                let edit = format!("{text}!");
                let reply = if s1 {
                    let mut lines = user.lines();
                    assert_eq!(
                        lines.next(),
                        Some("[Styling: semi-formal] [Structure: prose] [Context: general]")
                    );
                    assert_eq!(lines.collect::<Vec<_>>(), [text]);
                    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":edit}}]}).to_string().into_bytes()
                } else {
                    let expected = json!({"dictation":text});
                    assert_eq!(serde_json::from_str::<Value>(user).unwrap(), expected);
                    local_answer(&edit)
                };
                Box::pin(async move { Ok(reply) })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<Vec<u8>, ()>> + Send>,
                    >
            };
            let ready = if s1 {
                Ready::s1_fixture(send)
            } else {
                Ready::new(send)
            };
            permit(&current, ready);
            for (pieces, expected) in [
                (1, FIRST.trim_end_matches(" music").to_string()),
                (2, format!("{FIRST}!")),
                (3, format!("{FIRST}! {SECOND}!")),
            ] {
                let mut audio = release_audio(60000, pieces);
                audio.is_complete = false;
                run.submit(&audio).unwrap();
                wait_until(|| {
                    events
                        .lock()
                        .unwrap()
                        .last()
                        .is_some_and(|e| e.text == expected)
                })
                .await;
                assert_eq!(calls.load(Ordering::SeqCst), usize::from(pieces) - 1);
            }
            let (_, done) = run.release(&release_audio(60000, 4)).await.unwrap();
            assert_eq!(
                done.edit.unwrap().text(),
                format!("{FIRST}! {SECOND}! one last thought")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            let model = if s1 { "s1-mini" } else { "cleanup.fast" };
            assert_eq!(
                stored_corrections(&usage, 2),
                local_corrections(model, &["live preview succeeded"; 2])
            );
        }
    });
}

#[test]
fn voice_isolation_preserves_gaps_in_repair_and_whole_recovery_only_below_a_minute() {
    tauri::async_runtime::block_on(async {
        for duration in [59_999, 60_000] {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                fail: Some(3),
                whole_outcome: Some(Ok("recovered".into())),
                ..Default::default()
            });
            let run = dictation(
                &jobs,
                provider.clone(),
                Arc::new(Mutex::new(FrozenJobSettings {
                    voice_isolation: true,
                    ..settings()
                })),
            );
            let mut bundle = release_audio(duration, 4);
            let pieces = Arc::make_mut(&mut bundle.segments);
            pieces[0].cut_kind = crate::audio::SegmentCutKind::Valley;
            pieces[2].bytes = None;
            for (piece, start) in pieces.iter_mut().zip([19, 108, 417, 32011]) {
                piece.protected_samples =
                    Some(start..start + if piece.bytes.is_some() { 16 } else { 0 });
            }
            let mut live = bundle.clone();
            live.is_complete = false;
            live.segments = Arc::from(&bundle.segments[..3]);
            run.submit(&live).unwrap();
            wait_until(|| provider.completed.load(Ordering::SeqCst) == 2).await;
            if duration < 60_000 {
                wait_until(|| provider.pair_completed.load(Ordering::SeqCst) == 1).await;
            }
            let (_, result) = run.release(&bundle).await.unwrap();
            assert_eq!(result.partial, duration == 60_000);
            assert!(bundle.pair_wav(1).is_none() && bundle.pair_wav(2).is_none());
            let mut expected = vec![0; (32011 - 19 + 16) * 2];
            for piece in bundle.segments.iter().filter(|s| s.bytes.is_some()) {
                let offset = (piece.protected_samples.as_ref().unwrap().start - 19) * 2;
                expected[offset..offset + 32].copy_from_slice(&piece.bytes.as_ref().unwrap()[44..]);
            }
            let mut calls = provider.calls.lock().unwrap().clone();
            calls.sort_by_key(|(id, _)| *id);
            assert_eq!(
                calls.iter().map(|call| call.0).collect::<Vec<_>>(),
                [0, 1, 3, 3]
            );
            assert!(calls.iter().all(|c| c.1.voice_isolation));
            let wavs = provider.reconstructed.lock().unwrap();
            if duration < 60_000 {
                assert_eq!(wavs.len(), 2);
                assert_eq!(
                    crate::audio::wav::pcm16_mono_data(&wavs[0]).unwrap(),
                    &expected[..(108 - 19 + 16) * 2]
                );
                assert_eq!(
                    crate::audio::wav::pcm16_mono_data(&wavs[1]).unwrap(),
                    expected
                );
            } else {
                assert!(wavs.is_empty());
            }
        }
    });
}
