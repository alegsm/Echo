use super::*;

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
fn polish_runs_once_after_final_writes_and_cancel_drops_the_request() {
    use crate::services::{dictation::replacements::Matcher, polish::Ready};
    use serde_json::{json, Value};
    tauri::async_runtime::block_on(async {
        for cancel in [false, true] {
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok("we visit studio every week".into()))],
                ..Default::default()
            });
            let run = dictation_with_publisher(&jobs, provider, published.clone());
            run.bind_replacements(Arc::new(Matcher::compile([("studio", "North  Studio")])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = Ready::new(move |body| {
                count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap()["messages"][1]["content"],
                    r#"{"dictation":"we visit North  Studio every week"}"#
                );
                Box::pin(async move {
                    if cancel {
                        std::future::pending::<()>().await;
                    }
                    Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":r#"{"dictation":"We visit North  Studio every week."}"#}}]}).to_string().into_bytes())
                })
            });
            assert!(run.polish.set(ready.clone()).is_ok());
            let mut audio = release_audio(3000, 1);
            audio.is_complete = false;
            run.submit(&audio).unwrap();
            wait_until(|| !published.lock().unwrap().is_empty()).await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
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
                    "we visit North  Studio every week"
                );
                assert_eq!(
                    result.edit.unwrap().into_live_text().unwrap(),
                    "We visit North  Studio every week."
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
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
            let run = dictation_with_publisher(&jobs, provider, published.clone());
            run.bind_replacements(Arc::new(Matcher::compile([
                ("git hub", "GitHub"),
                ("visit", "visit"),
            ])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let hosted = matches!(mode, "hosted" | "switched").then(HostedFixture::qwen);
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
            assert!(run.polish.set(ready.clone()).is_ok());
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
            let (_, offsets) = jobs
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
            let record = stored.unwrap();
            assert!(record.get("corrections").is_none());
            assert_eq!(record["text"], row.text);
            let replacement = json!({"start":9,"end":15,"fromStart":9,"fromEnd":12});
            if mode == "large" {
                assert_eq!(row.text, "x ".repeat(8_100));
                assert!(offsets.is_none());
                continue;
            }
            if mode == "rewrite" {
                assert_eq!(row.text, "We delete GitHub every week.");
                assert!(offsets.is_none());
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
            let run = dictation_with_publisher(&jobs, provider, published.clone());
            run.bind_replacements(Arc::new(Matcher::compile([
                ("studio", "Studio"),
                ("github", "GitHub"),
                ("git hub", "GitHub"),
            ])));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let ready = Ready::new(move |body| {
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
            assert!(run.polish.set(ready.clone()).is_ok());
            let bundle = release_audio(60000, 2);
            let mut first = bundle.clone();
            first.is_complete = false;
            first.segments = bundle.segments[..1].to_vec().into();
            run.submit(&first).unwrap();
            wait_until(|| published.lock().unwrap().len() == 1).await;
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
            let (_, offsets) = jobs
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
                assert!(offsets.is_none());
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

#[test]
fn hosted_polish_cancellation_during_lookup_or_response_never_replays_work() {
    use crate::services::polish::HostedFixture;
    tauri::async_runtime::block_on(async {
        for mode in ["lookup", "owner", "response", "switch", "partial"] {
            let jobs = TranscriptionJobs::default();
            let provider = Arc::new(FakeProvider {
                wav_ordinals: true,
                delay_ms: Some(1),
                outcomes: vec![(0, Ok("we  visit privateSentinel station".into()))],
                fail: (mode == "partial").then_some(1),
                ..Default::default()
            });
            let run = dictation(
                &jobs,
                provider,
                Arc::new(Mutex::new(FrozenJobSettings {
                    diagnostics: true,
                    ..settings()
                })),
            );
            let (_, records) = observe_polish(&run, true);
            let f = HostedFixture::qwen();
            assert!(run.polish.set(f.polish.ready().unwrap()).is_ok());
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
            f.polish.mock_transport(Arc::new(move |_| {
                let pending = pending.lock().unwrap().take().unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let _ = pending.await;
                    Ok((reqwest::StatusCode::UNAUTHORIZED, vec![]))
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
                records.expect("hosted", "not_started", "skipped", "partial");
                continue;
            }
            if mode == "lookup" {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
            } else {
                wait_until(|| calls.load(Ordering::SeqCst) > 0).await;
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
                "hosted",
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
            if mode == "lookup" {
                release.send(()).unwrap();
            } else {
                assert!(answer.send(()).is_err());
            }
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(mode != "lookup"));
        }
    })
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
            ("error", "failed", "backend"),
            ("pending", "timeout", "none"),
            ("off_at_start", "", ""),
            ("off_during", "", ""),
            ("uninitialized", "", ""),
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
            let run = dictation(
                &jobs,
                provider,
                Arc::new(Mutex::new(FrozenJobSettings {
                    diagnostics: mode != "off_at_start",
                    ..settings()
                })),
            );
            let (runtime, records) = observe_polish(&run, mode != "uninitialized");
            if mode == "unprotected" {
                run.bind_replacements(Arc::new(
                    crate::services::dictation::replacements::Matcher::compile([("home", "Home")]),
                ));
            }
            let ready = Ready::new(move |_| {
                if mode == "off_during" {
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
                        "malformed" => return Ok(b"rawErrorSentinel".to_vec()),
                        "error" => return Err(()),
                        "pending" => return std::future::pending().await,
                        _ => text,
                    };
                    Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":json!({"dictation":edit}).to_string()}}]}).to_string().into_bytes())
                })
            });
            assert!(run.polish.set(ready).is_ok());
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
