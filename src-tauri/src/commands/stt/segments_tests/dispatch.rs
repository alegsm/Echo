use super::*;

#[test]
fn interruption_holds_preflight_and_retries_until_consent_and_keeps_each_ordinal() {
    tauri::async_runtime::block_on(async {
        for cancel in [false, true] {
            let jobs = TranscriptionJobs::default();
            let admission = jobs.clone();
            let provider = Arc::new(FakeProvider {
                preflight_ms: Some(80),
                delay_ms: Some(0),
                ..Default::default()
            });
            let run = SegmentedDictation::new(
                request(),
                jobs,
                provider.clone(),
                Arc::new(move |r| admission.admit_initial(r.clone(), settings())),
            );
            run.submit(&audio(1, false, None)).unwrap();
            wait_until(|| provider.preflights.load(Ordering::SeqCst) == 1).await;
            let job = run.job().unwrap();
            run.interrupt();
            run.submit(&audio(2, true, None)).unwrap();
            wait_until(|| provider.preflights_finished.load(Ordering::SeqCst) == 1).await;
            assert!(provider.calls.lock().unwrap().is_empty());
            if cancel {
                run.cancel();
                assert!(run.release(&audio(2, true, None)).await.is_err());
                assert!(provider.calls.lock().unwrap().is_empty());
            } else {
                run.resume(None);
                let (completed, _) = run.release(&audio(2, true, None)).await.unwrap();
                assert_eq!(completed.job_sequence, job.job_sequence);
                assert_eq!(provider.calls.lock().unwrap().len(), 2);
            }
        }
    });
}

#[test]
fn interruption_frees_queued_capacity_and_defers_the_inflight_retry() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(jobs.provider_permit().await);
        }
        let (send, receive) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            release: Some(Arc::new(Mutex::new(receive))),
            delay_ms: Some(0),
            fail_once: Some(0),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        run.submit(&audio(1, false, None)).unwrap();
        wait_until(|| provider.calls.lock().unwrap().len() == 1).await;
        run.submit(&audio(2, false, None)).unwrap();
        run.interrupt();
        send.send(()).unwrap();
        let free = tokio::time::timeout(Duration::from_secs(2), jobs.provider_permit())
            .await
            .unwrap();
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        drop((held, free));
        run.resume(None);
        send.send(()).unwrap();
        send.send(()).unwrap();
        let (_, result) = run.release(&audio(2, true, None)).await.unwrap();
        assert!(!result.partial);
        assert_eq!(provider.calls.lock().unwrap().len(), 3);
    });
}

#[test]
fn quiet_segment_results_preserve_speech_and_ordered_nonempty_partials() {
    tauri::async_runtime::block_on(async {
        let silence = SttJobError::new(
            SttJobErrorCode::ProviderSilence,
            SttJobStage::Provider,
            true,
            "Fixture silence.",
        );
        let empty = SttJobError::new(
            SttJobErrorCode::ProviderEmptyTranscript,
            SttJobStage::Provider,
            true,
            "Fixture empty transcript.",
        );
        for (name, quiet_ordinal, outcome, initial_count, count, expected_ordinals) in [
            ("silent middle", 1, Err(silence.clone()), 2, 3, vec![0, 2]),
            ("silent first", 0, Err(silence.clone()), 1, 2, vec![1]),
            ("empty middle", 1, Err(empty), 2, 3, vec![0, 2]),
            (
                "whitespace middle",
                1,
                Ok(" \n\t ".to_string()),
                2,
                3,
                vec![0, 2],
            ),
            ("silent tail", 1, Err(silence), 1, 2, vec![0]),
        ] {
            let quiet_is_ok = outcome.is_ok();
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let provider = Arc::new(FakeProvider {
                outcomes: vec![(quiet_ordinal, outcome)],
                out_of_order: true,
                ..Default::default()
            });
            let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
            run.submit(&audio(initial_count, false, None)).unwrap();
            wait_until(|| provider.completed.load(Ordering::SeqCst) == usize::from(initial_count))
                .await;
            let (job, result) = run
                .release(&audio(count, true, None))
                .await
                .unwrap_or_else(|error| panic!("{name}: {error:?}"));
            let expected = expected_ordinals
                .iter()
                .map(|ordinal| format!("piece-{ordinal}"))
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(result.provider.transcript, expected, "{name}");
            assert!(provider.pair_calls.lock().unwrap().is_empty());
            assert!(provider.whole_calls.lock().unwrap().is_empty());
            assert_eq!(result.provider.provider_id, job.settings.provider_id);
            assert_eq!(
                result.provider.provider_model,
                hosted(&job.settings).model()
            );
            assert_eq!(
                provider.calls.lock().unwrap().len(),
                usize::from(count),
                "{name}"
            );
            let events = published.lock().unwrap();
            assert_eq!(
                events.iter().map(|event| event.ordinal).collect::<Vec<_>>(),
                expected_ordinals,
                "{name}"
            );
            assert!(events.iter().all(|event| !event.text.is_empty()), "{name}");
            let expected_ms: u128 = (0..count)
                .map(|ordinal| u128::from(120 - u64::from(ordinal) * 30))
                .sum();
            if quiet_is_ok {
                // Every piece reports its fixture time, so the sum is exact.
                assert_eq!(result.provider.provider_ms, expected_ms, "{name}");
            } else {
                // A failed quiet piece adds its wall-clock time (see `provider_ms` in
                // services/dictation.rs), so a loaded runner can push it past the
                // fixture delay. The slack allows one late piece; the exact case
                // above catches double counting.
                let max_ms = expected_ms + 200;
                assert!(
                    (expected_ms..=max_ms).contains(&result.provider.provider_ms),
                    "{name}: aggregate provider time must be {expected_ms}..={max_ms}, observed {}",
                    result.provider.provider_ms
                );
            }
        }
    });
}

#[test]
fn all_quiet_segment_results_fail_with_empty_audio_only_at_release() {
    tauri::async_runtime::block_on(async {
        for code in [
            Some(SttJobErrorCode::ProviderSilence),
            Some(SttJobErrorCode::ProviderEmptyTranscript),
            None,
        ] {
            let outcomes = (0..3)
                .map(|ordinal| {
                    let outcome = match code {
                        Some(code) => Err(SttJobError::new(
                            code,
                            SttJobStage::Provider,
                            true,
                            "Fixture quiet audio.",
                        )),
                        None => Ok(" \n\t ".to_string()),
                    };
                    (ordinal, outcome)
                })
                .collect();
            let provider = Arc::new(FakeProvider {
                outcomes,
                delay_ms: Some(1),
                ..Default::default()
            });
            let jobs = TranscriptionJobs::default();
            let published = Arc::new(Mutex::new(Vec::new()));
            let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
            run.submit(&audio(1, false, None)).unwrap();
            wait_until(|| provider.completed.load(Ordering::SeqCst) == 1).await;
            run.submit(&audio(2, false, None)).unwrap();
            wait_until(|| provider.completed.load(Ordering::SeqCst) == 2).await;
            let error = run.release(&audio(3, true, None)).await.unwrap_err();
            assert!(provider.pair_calls.lock().unwrap().is_empty());
            assert!(provider.whole_calls.lock().unwrap().is_empty());
            assert_eq!(error.code, SttJobErrorCode::InvalidAudio, "{code:?}");
            assert_eq!(error.stage, SttJobStage::Provider);
            assert!(error.retryable);
            assert_eq!(
                crate::commands::stt::errors::public_error(error.code),
                crate::services::runtime::EchoErrorCode::EmptyAudio
            );
            assert_eq!(provider.calls.lock().unwrap().len(), 3);
            assert!(published.lock().unwrap().is_empty());
        }
    });
}

#[test]
fn segment_error_retryability_preserves_queued_ordinals_under_shared_capacity() {
    tauri::async_runtime::block_on(async {
        for (code, retryable) in [
            (SttJobErrorCode::ProviderFailed, true),
            (SttJobErrorCode::ProviderTimeout, true),
            (SttJobErrorCode::ProviderCredentialRejected, false),
            (SttJobErrorCode::MissingProviderKey, false),
            (SttJobErrorCode::InvalidAudio, false),
            (SttJobErrorCode::ProviderInvalidResponse, true),
            (SttJobErrorCode::ProviderLowConfidence, true),
            (SttJobErrorCode::ProviderFailed, false),
        ] {
            let error =
                SttJobError::new(code, SttJobStage::Provider, retryable, "Fixture failure.");
            let provider = Arc::new(FakeProvider {
                outcomes: vec![(0, Err(error))],
                delay_ms: Some(1),
                ..Default::default()
            });
            let jobs = TranscriptionJobs::default();
            let mut held = Vec::new();
            for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS - 1 {
                held.push(jobs.provider_permit().await);
            }
            let published = Arc::new(Mutex::new(Vec::new()));
            let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
            run.submit(&audio(1, false, None)).unwrap();
            wait_until(|| !provider.calls.lock().unwrap().is_empty()).await;
            run.submit(&audio(6, false, None)).unwrap();
            let mut sealed = audio(7, true, None);
            sealed.metadata.duration_ms = 60_000;
            let (job, completion) = run.release(&sealed).await.unwrap();
            assert_eq!(
                completion.provider.transcript,
                "[Transcription gap] piece-1 piece-2 piece-3 piece-4 piece-5 piece-6"
            );
            assert!(completion.partial);
            assert_eq!(
                provider.calls.lock().unwrap().len(),
                7 + usize::from(retryable),
                "{code:?}"
            );
            assert_eq!(provider.peak_active.load(Ordering::SeqCst), 1);
            let statuses: Vec<_> = published
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| event.status)
                .collect();
            let mut expected = Vec::new();
            if retryable {
                expected.push(crate::services::dictation::PartialTranscriptStatus::Retrying);
            }
            expected.push(crate::services::dictation::PartialTranscriptStatus::Gap);
            assert_eq!(statuses, expected, "{code:?}");
            assert!(jobs.complete_success(&job).unwrap());
        }
    });
}

#[test]
fn short_dictation_dispatches_exactly_one_request_and_finalizes_once() {
    tauri::async_runtime::block_on(async {
        let provider = Arc::new(FakeProvider {
            wav_ordinals: true,
            ..Default::default()
        });
        let jobs = TranscriptionJobs::default();
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation(&jobs, provider.clone(), current.clone());
        current.lock().unwrap().prompt = Some("at release".into());
        let (job, result) = run.release(&release_audio(1_000, 1)).await.unwrap();
        assert_eq!(result.provider.transcript, "piece-0");
        assert!(provider.whole_calls.lock().unwrap().is_empty());
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        assert_eq!(job.settings.prompt.as_deref(), Some("at release"));
        assert_eq!(
            run.finish().await.unwrap_err().code,
            SttJobErrorCode::InvalidJob
        );
    });
}

#[test]
fn long_release_sends_only_tail_with_one_delay_and_stitches_out_of_order_results() {
    tauri::async_runtime::block_on(async {
        let (response, responses) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            delay_ms: Some(0),
            release: Some(Arc::new(Mutex::new(responses))),
            release_ordinals: Some(vec![2]),
            ..Default::default()
        });
        let jobs = TranscriptionJobs::default();
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        run.submit(&audio(2, false, None)).unwrap();
        wait_until(|| provider.completed.load(Ordering::SeqCst) == 2).await;
        let mut sealed = audio(3, true, None);
        sealed.metadata.duration_ms = 60_000;
        let releasing = run.clone();
        let release = tauri::async_runtime::spawn(async move { releasing.release(&sealed).await });
        wait_until(|| provider.calls.lock().unwrap().len() == 3).await;
        assert_eq!(provider.completed.load(Ordering::SeqCst), 2);
        assert!(
            !release.inner().is_finished(),
            "release must await the tail response"
        );
        response.send(()).unwrap();
        let (_, result) = release.await.unwrap().unwrap();
        assert!(provider.whole_calls.lock().unwrap().is_empty());
        assert_eq!(result.provider.transcript, "piece-0 piece-1 piece-2");
        assert_eq!(provider.calls.lock().unwrap().len(), 3);

        let provider = Arc::new(FakeProvider {
            out_of_order: true,
            ..Default::default()
        });
        let jobs = TranscriptionJobs::default();
        let run = dictation(&jobs, provider, Arc::new(Mutex::new(settings())));
        run.submit(&audio(4, true, Some(1))).unwrap();
        let (_, result) = run.finish().await.unwrap();
        assert_eq!(result.provider.transcript, "piece-0 piece-2 piece-3");
    });
}

#[test]
fn hosted_models_upload_long_audio_once_with_frozen_settings() {
    use crate::commands::stt::settings::freeze_provider_settings;
    use crate::storage::{LanguageMode, PersistedSettings};
    use UploadKind::{Pair, Piece, Whole};

    // Failures name the model and duration only, never a prompt, term or transcript.
    fn same_recognition(left: &FrozenJobSettings, right: &FrozenJobSettings) -> [bool; 6] {
        [
            left.provider_id == right.provider_id,
            left.language_context == right.language_context,
            left.language == right.language,
            left.prompt == right.prompt,
            left.keyterms == right.keyterms,
            left.options == right.options,
        ]
    }
    let pcm = |wav: &[u8]| crate::audio::wav::pcm16_mono_data(wav).unwrap().to_vec();

    tauri::async_runtime::block_on(async {
        for model in [
            ProviderId::GroqWhisperTurbo,
            ProviderId::OpenAiTranscribe,
            ProviderId::ElevenLabsScribeV3,
            ProviderId::DeepgramNova3,
        ] {
            for duration in [59_999, 60_000] {
                let case = format!("{model:?} at {duration} ms");
                let short = duration < 60_000;
                let saved = PersistedSettings {
                    language_mode: if short {
                        LanguageMode::Dynamic
                    } else {
                        LanguageMode::Fixed
                    },
                    language: (!short).then(|| "es".into()),
                    favorite_languages: vec!["es".into(), "en".into()],
                    phrasebook_terms: vec!["Zorvex".into(), "Quillmar".into()],
                    custom_prompt: Some("Frozen fixture prompt.".into()),
                    scribe_keep_fillers: true,
                    deepgram_share_audio: true,
                    ..Default::default()
                };
                let frozen = freeze_provider_settings(&saved, model).unwrap();
                // Both of these models send a prompt, so the change is visible for all four.
                let next_model = if model == ProviderId::GroqWhisperTurbo {
                    ProviderId::OpenAiTranscribe
                } else {
                    ProviderId::GroqWhisperTurbo
                };
                let changed = freeze_provider_settings(
                    &PersistedSettings {
                        language_mode: if short {
                            LanguageMode::Fixed
                        } else {
                            LanguageMode::Dynamic
                        },
                        language: short.then(|| "fr".into()),
                        favorite_languages: vec!["fr".into(), "de".into()],
                        phrasebook_terms: vec!["Brandle".into()],
                        custom_prompt: Some("Later fixture prompt.".into()),
                        ..Default::default()
                    },
                    next_model,
                )
                .unwrap();
                assert_eq!(same_recognition(&frozen, &changed), [false; 6], "{case}");

                let mut bundle = release_audio(duration, 6);
                let pieces = Arc::make_mut(&mut bundle.segments);
                pieces[0].cut_kind = crate::audio::SegmentCutKind::Valley;
                for (ordinal, piece) in (0u8..).zip(pieces.iter_mut()) {
                    let samples = vec![0.1 * f32::from(ordinal + 1); 16 + usize::from(ordinal)];
                    let mut wav = crate::audio::encode_wav(&samples, 16_000, 1);
                    wav[44] = ordinal;
                    piece.bytes = Some(wav.into());
                }
                let source: Vec<_> = bundle
                    .segments
                    .iter()
                    .map(|piece| pcm(piece.bytes.as_ref().unwrap()))
                    .collect();
                let live = |count: usize| {
                    let mut prefix = bundle.clone();
                    prefix.is_complete = false;
                    prefix.metadata.duration_ms = count as u64 * 10_000;
                    prefix.segments = bundle.segments[..count].to_vec().into();
                    prefix
                };

                let provider = Arc::new(FakeProvider {
                    uploads: Some(Mutex::default()),
                    wav_ordinals: true,
                    delay_ms: Some(1),
                    fail: short.then_some(3),
                    pair_outcomes: vec![(0, Ok("early pair".into()))],
                    whole_outcome: Some(Ok("whole reply".into())),
                    ..Default::default()
                });
                let jobs = TranscriptionJobs::default();
                let current = Arc::new(Mutex::new(frozen.clone()));
                let run = dictation(&jobs, provider.clone(), current.clone());
                run.submit(&live(1)).unwrap();
                wait_until(|| provider.calls.lock().unwrap().len() == 1).await;
                *current.lock().unwrap() = changed;
                run.submit(&live(2)).unwrap();
                wait_until(|| provider.pair_completed.load(Ordering::SeqCst) == 1).await;
                let (_, result) = run.release(&bundle).await.unwrap();

                assert_eq!(
                    result.provider.transcript,
                    if short {
                        "whole reply"
                    } else {
                        "piece-0 piece-1 piece-2 piece-3 piece-4 piece-5"
                    },
                    "{case}"
                );
                let mut uploads = provider.uploads.as_ref().unwrap().lock().unwrap();
                uploads.sort_by_key(|upload| upload.kind);
                let kinds: Vec<_> = uploads.iter().map(|upload| upload.kind).collect();
                let expected = if short {
                    vec![
                        Piece(0),
                        Piece(1),
                        Piece(2),
                        Piece(3),
                        Piece(3),
                        Piece(4),
                        Piece(5),
                        Pair(0),
                        Whole,
                    ]
                } else {
                    vec![
                        Piece(0),
                        Piece(1),
                        Piece(2),
                        Piece(3),
                        Piece(4),
                        Piece(5),
                        Pair(0),
                    ]
                };
                assert_eq!(kinds, expected, "{case}");
                for upload in uploads.iter() {
                    let kind = upload.kind;
                    let sent = match kind {
                        Piece(ordinal) => source[usize::from(ordinal)].clone(),
                        Pair(left) => source[usize::from(left)..][..2].concat(),
                        Whole => source.concat(),
                    };
                    assert!(pcm(&upload.audio) == sent, "{case}: {kind:?} audio");
                    assert_eq!(
                        same_recognition(&upload.settings, &frozen),
                        [true; 6],
                        "{case}: {kind:?} settings"
                    );
                }
            }
        }
    });
}

#[test]
fn partial_events_publish_contiguous_segment_results_once_and_in_ordinal_order() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let run = dictation_with_publisher(
            &jobs,
            Arc::new(FakeProvider {
                out_of_order: true,
                ..Default::default()
            }),
            published.clone(),
        );
        run.submit(&audio(4, true, None)).unwrap();
        run.finish().await.unwrap();
        wait_until(|| published.lock().unwrap().len() == 4).await;
        assert_eq!(
            *published.lock().unwrap(),
            vec![
                PartialTranscriptEvent {
                    session_id: "session".into(),
                    job_sequence: 1,
                    changed_words: None,
                    corrections: None,
                    can_correct: Some(false),
                    status: None,
                    draft: None,
                    dictation_id: "intent".into(),
                    ordinal: 0,
                    text: "piece-0".into()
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
                    ordinal: 1,
                    text: "piece-1".into()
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
                    text: "piece-2".into()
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
                    ordinal: 3,
                    text: "piece-3".into()
                },
            ]
        );

        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let run =
            dictation_with_publisher(&jobs, Arc::new(FakeProvider::default()), published.clone());
        run.submit(&audio(3, true, Some(1))).unwrap();
        run.finish().await.unwrap();
        wait_until(|| !published.lock().unwrap().is_empty()).await;
        assert_eq!(
            *published.lock().unwrap(),
            vec![
                PartialTranscriptEvent {
                    session_id: "session".into(),
                    job_sequence: 1,
                    changed_words: None,
                    corrections: None,
                    can_correct: Some(false),
                    status: None,
                    draft: None,
                    dictation_id: "intent".into(),
                    ordinal: 0,
                    text: "piece-0".into()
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
                    text: "piece-2".into()
                }
            ]
        );
    });
}

#[test]
fn cancellation_suppresses_partials_while_failed_ordinals_keep_later_partials() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let mut held = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            held.push(jobs.provider_permit().await);
        }
        let run =
            dictation_with_publisher(&jobs, Arc::new(FakeProvider::default()), published.clone());
        run.submit(&audio(2, false, None)).unwrap();
        run.cancel();
        drop(held);
        assert_eq!(
            run.finish().await.unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        assert!(published.lock().unwrap().is_empty());

        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(FakeProvider {
            fail: Some(1),
            out_of_order: true,
            ..Default::default()
        });
        let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
        run.submit(&audio(3, true, None)).unwrap();
        let (_, result) = run.finish().await.unwrap();
        assert_eq!(
            result.provider.transcript,
            "piece-0 [Transcription gap] piece-2"
        );
        assert_eq!(provider.calls.lock().unwrap().len(), 4);
        let text = published
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.status.is_none())
            .map(|event| event.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(text, result.provider.transcript);
    });
}

#[test]
fn cancellation_suppresses_a_successful_inflight_partial_result() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let (release, released) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            delay_ms: Some(0),
            release: Some(Arc::new(Mutex::new(released))),
            ..Default::default()
        });
        let run = dictation_with_publisher(&jobs, provider.clone(), published.clone());
        run.submit(&audio(1, false, None)).unwrap();
        wait_until(|| provider.calls.lock().unwrap().len() == 1).await;
        assert_eq!(provider.completed.load(Ordering::SeqCst), 0);
        run.cancel();
        release.send(()).unwrap();
        assert_eq!(
            run.finish().await.unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        let pending = Arc::downgrade(&run);
        drop(run);
        wait_until(|| pending.upgrade().is_none()).await;
        assert_eq!(provider.completed.load(Ordering::SeqCst), 1);
        assert!(published.lock().unwrap().is_empty());
    });
}

#[test]
fn settings_freeze_at_first_dispatch_after_capacity_becomes_available() {
    tauri::async_runtime::block_on(async {
        let provider = Arc::new(FakeProvider::default());
        let jobs = TranscriptionJobs::default();
        let mut permits = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            permits.push(jobs.provider_permit().await);
        }
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation(&jobs, provider.clone(), current.clone());
        run.submit(&audio(1, false, None)).unwrap();
        current.lock().unwrap().prompt = Some("first dispatch".into());
        drop(permits.pop());
        wait_until(|| provider.calls.lock().unwrap().len() == 1).await;
        {
            let mut changed = current.lock().unwrap();
            changed.prompt = Some("later".into());
            changed.provider_id = Some(ProviderId::DeepgramNova3);
            changed.language = Some("es".into());
            changed.paste_after_transcription = false;
            changed.restore_clipboard = false;
        }
        drop(permits);
        run.submit(&audio(2, true, None)).unwrap();
        let (job, _) = run.finish().await.unwrap();
        assert!(job.settings.paste_after_transcription && job.settings.restore_clipboard);
        for (_, frozen) in provider.calls.lock().unwrap().iter() {
            assert_eq!(frozen.prompt.as_deref(), Some("first dispatch"));
            assert_eq!(frozen.provider_id, Some(ProviderId::GroqWhisperTurbo));
            assert_eq!(frozen.language.as_deref(), Some("en"));
        }
    });
}

#[test]
fn cancel_discards_queued_segments_and_inflight_completions() {
    tauri::async_runtime::block_on(async {
        let provider = Arc::new(FakeProvider::default());
        let jobs = TranscriptionJobs::default();
        let mut held = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS - 1 {
            held.push(jobs.provider_permit().await);
        }
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        run.submit(&audio(6, false, None)).unwrap();
        wait_until(|| provider.calls.lock().unwrap().len() == 1).await;
        run.cancel();
        assert_eq!(
            run.finish().await.unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        drop(held);
        wait_until(|| provider.completed.load(Ordering::SeqCst) == 1).await;
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        assert_eq!(
            run.submit(&audio(7, true, None)).unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
    });
}

#[test]
fn short_dictation_freezes_settings_at_release_even_when_capacity_is_exhausted() {
    tauri::async_runtime::block_on(async {
        let provider = Arc::new(FakeProvider::default());
        let jobs = TranscriptionJobs::default();
        let mut held = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            held.push(jobs.provider_permit().await);
        }
        let current = Arc::new(Mutex::new(settings()));
        let run = dictation(&jobs, provider, current.clone());
        let release_run = run.clone();
        let release = tauri::async_runtime::spawn(async move {
            release_run.release(&release_audio(2_000, 2)).await
        });
        wait_until(|| run.job().is_some()).await;
        current.lock().unwrap().prompt = Some("after release".into());
        drop(held);
        let (job, _) = release.await.unwrap().unwrap();
        assert_eq!(job.settings.prompt.as_deref(), Some("original"));
    });
}

#[test]
fn foreign_or_noncontiguous_bundles_are_rejected() {
    let jobs = TranscriptionJobs::default();
    let run = dictation(
        &jobs,
        Arc::new(FakeProvider::default()),
        Arc::new(Mutex::new(settings())),
    );
    let mut foreign = audio(1, false, None);
    foreign.metadata.session_id = "foreign".into();
    assert_eq!(
        run.submit(&foreign).unwrap_err().code,
        SttJobErrorCode::InvalidJob
    );
    let mut gap = audio(1, false, None);
    Arc::make_mut(&mut gap.segments)[0].ordinal = 1;
    assert_eq!(
        run.submit(&gap).unwrap_err().code,
        SttJobErrorCode::InvalidJob
    );
}

#[test]
fn cancellation_releases_queued_audio_without_waiting_for_inflight_capacity() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let mut held = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            held.push(jobs.provider_permit().await);
        }
        let provider = Arc::new(FakeProvider::default());
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        let bundle = audio(2, false, None);
        let queued = Arc::downgrade(bundle.segments[0].bytes.as_ref().unwrap());
        run.submit(&bundle).unwrap();
        drop(bundle);
        run.cancel();
        wait_until(|| queued.upgrade().is_none()).await;
        assert!(provider.calls.lock().unwrap().is_empty());
        drop(held);
    });
}

#[test]
fn cancellation_while_resolving_credentials_prevents_the_http_dispatch() {
    tauri::async_runtime::block_on(async {
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(FakeProvider {
            preflight_ms: Some(80),
            ..Default::default()
        });
        let run = dictation(&jobs, provider.clone(), Arc::new(Mutex::new(settings())));
        run.submit(&audio(1, false, None)).unwrap();
        wait_until(|| provider.preflights.load(Ordering::SeqCst) == 1).await;
        run.cancel();
        assert_eq!(
            run.finish().await.unwrap_err().code,
            SttJobErrorCode::JobCanceled
        );
        wait_until(|| provider.preflights_finished.load(Ordering::SeqCst) == 1).await;
        assert!(provider.calls.lock().unwrap().is_empty());
    });
}

fn ordinal_bundle(count: u32) -> NativeAudioArtifact {
    let mut bundle = audio(1, false, None);
    bundle.segments = (0..count)
        .map(|ordinal| AudioSegment {
            protected_samples: None,
            ordinal,
            duration_ms: 2_000,
            cut_kind: crate::audio::SegmentCutKind::QuietWindow,
            bytes: None,
        })
        .collect::<Vec<_>>()
        .into();
    bundle
}

// Merge: the ordinal boundary admits all 301 entries and rejects the next one.
#[test]
fn ten_minute_dictation_ordinal_boundary() {
    for (count, admitted) in [(301, true), (302, false)] {
        let jobs = TranscriptionJobs::default();
        let run = dictation(
            &jobs,
            Arc::new(FakeProvider::default()),
            Arc::new(Mutex::new(settings())),
        );
        let result = run.submit(&ordinal_bundle(count));
        if admitted {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code, SttJobErrorCode::InvalidJob);
        }
        run.cancel();
    }
}

/// The settings of a recording that starts now, bound to the key saved now.
fn started_with(
    service: &crate::services::credentials::CredentialService,
    storage: &crate::storage::EchoStorage,
) -> FrozenJobSettings {
    let current = storage.read_settings().unwrap().settings;
    FrozenJobSettings {
        saved_key: service.saved_key(&current, ProviderId::GroqWhisperTurbo),
        ..settings()
    }
}

struct CountingCredentialProvider {
    credential: crate::commands::stt::pipeline::DictationCredential,
    service: Arc<crate::services::credentials::CredentialService>,
    storage: Arc<crate::storage::EchoStorage>,
    fail_once: Option<u8>,
    fail_always: Option<u8>,
    reject_ordinal: Option<u8>,
    reject_strict: bool,
    segment_keys: Mutex<Vec<(u8, String)>>,
    pair_keys: Mutex<Vec<String>>,
    whole_keys: Mutex<Vec<String>>,
    pair_attempts: AtomicUsize,
}

impl CountingCredentialProvider {
    fn new(
        service: Arc<crate::services::credentials::CredentialService>,
        storage: Arc<crate::storage::EchoStorage>,
    ) -> Self {
        Self {
            credential: crate::commands::stt::pipeline::DictationCredential::default(),
            service,
            storage,
            fail_once: None,
            fail_always: None,
            reject_ordinal: None,
            reject_strict: false,
            segment_keys: Mutex::default(),
            pair_keys: Mutex::default(),
            whole_keys: Mutex::default(),
            pair_attempts: AtomicUsize::new(0),
        }
    }

    async fn fetch_key(
        &self,
        settings: FrozenJobSettings,
    ) -> Result<crate::services::credentials::polish::ResolvedKey, SttJobError> {
        use crate::commands::stt::settings::resolve_key_at_start_with;
        let service = Arc::clone(&self.service);
        let storage = Arc::clone(&self.storage);
        tauri::async_runtime::spawn_blocking(move || {
            resolve_key_at_start_with(&service, &storage, &settings, &|_| {})
        })
        .await
        .map_err(|_| crate::commands::stt::errors::credential_unavailable())?
    }
}

impl SegmentProvider for CountingCredentialProvider {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let ordinal = audio[44];
            let provider = hosted(&settings);
            transcribe_segment_with(
                &self.credential,
                can_dispatch,
                || self.fetch_key(settings),
                |key| async move {
                    let first_attempt = {
                        let mut seen = self.segment_keys.lock().unwrap();
                        let first = !seen.iter().any(|(id, _)| *id == ordinal);
                        seen.push((ordinal, key.as_str().to_owned()));
                        first
                    };
                    if self.reject_ordinal == Some(ordinal) {
                        return Err(crate::providers::ProviderError::new(
                            crate::providers::ProviderErrorCode::CredentialRejected,
                            "Fixture key rejected.",
                        ));
                    }
                    if self.fail_always == Some(ordinal)
                        || (self.fail_once == Some(ordinal) && first_attempt)
                    {
                        return Err(crate::providers::ProviderError::new(
                            crate::providers::ProviderErrorCode::Timeout,
                            "Fixture timeout.",
                        ));
                    }
                    Ok(TranscriptionResult {
                        transcript: format!("piece-{ordinal}"),
                        provider_id: Some(provider),
                        provider_model: provider.model(),
                        provider_ms: 1,
                        edges: Some(confident_edges()),
                    })
                },
            )
            .await
        })
    }

    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        _audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let provider = hosted(&settings);
            crate::commands::stt::pipeline::transcribe_strict_wav_with(
                &self.credential,
                can_dispatch,
                || self.fetch_key(settings),
                |key| async move {
                    self.pair_keys.lock().unwrap().push(key.as_str().to_owned());
                    self.pair_attempts.fetch_add(1, Ordering::SeqCst);
                    if self.reject_strict {
                        return Err(crate::providers::ProviderError::new(
                            crate::providers::ProviderErrorCode::CredentialRejected,
                            "Fixture key rejected.",
                        ));
                    }
                    Ok(TranscriptionResult {
                        transcript: "repaired-pair".into(),
                        provider_id: Some(provider),
                        provider_model: provider.model(),
                        provider_ms: 1,
                        edges: Some(confident_edges()),
                    })
                },
            )
            .await
        })
    }

    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        _audio: NativeAudioArtifact,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + '_>> {
        Box::pin(async move {
            let provider = hosted(&settings);
            crate::commands::stt::pipeline::transcribe_strict_wav_with(
                &self.credential,
                can_dispatch,
                || self.fetch_key(settings),
                |key| async move {
                    self.whole_keys
                        .lock()
                        .unwrap()
                        .push(key.as_str().to_owned());
                    if self.reject_strict {
                        return Err(crate::providers::ProviderError::new(
                            crate::providers::ProviderErrorCode::CredentialRejected,
                            "Fixture key rejected.",
                        ));
                    }
                    Ok(TranscriptionResult {
                        transcript: "recovered-whole".into(),
                        provider_id: Some(provider),
                        provider_model: provider.model(),
                        provider_ms: 1,
                        edges: Some(confident_edges()),
                    })
                },
            )
            .await
        })
    }

    fn accepted_key(&self) -> Option<crate::services::credentials::polish::KeyRef> {
        self.credential.accepted()
    }

    fn has_sent(&self) -> bool {
        self.credential.has_sent()
    }
}

#[test]
fn dictation_reuses_one_credential_read_across_pieces_retry_repair_and_fallback() {
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::storage::test_support::{cleanup, initialized, test_database};

    tauri::async_runtime::block_on(async {
        let path = test_database("echo-dictation-cred-cache");
        let storage = Arc::new(initialized(&path));
        let store = CountingStore::default();
        let service = Arc::new(CredentialService::new(store.clone()));
        service
            .save(
                &storage,
                ProviderId::GroqWhisperTurbo,
                "synthetic-fixture-1",
                |_| {},
            )
            .unwrap();
        store.reset_calls();

        // Dictation 1: concurrent pieces, a retry, a pair repair and whole-audio fallback all share one read.
        let jobs = TranscriptionJobs::default();
        let provider = Arc::new(CountingCredentialProvider {
            fail_once: Some(1),
            fail_always: Some(2),
            ..CountingCredentialProvider::new(Arc::clone(&service), Arc::clone(&storage))
        });
        let registry = jobs.clone();
        let frozen = started_with(&service, &storage);
        let first = SegmentedDictation::new(
            request(),
            jobs.clone(),
            provider.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), frozen.clone())),
        );
        let mut recording = release_audio(10_000, 2);
        recording.is_complete = false;
        Arc::make_mut(&mut recording.segments)[0].cut_kind = crate::audio::SegmentCutKind::Valley;
        first.submit(&recording).unwrap();
        wait_until(|| provider.pair_attempts.load(Ordering::SeqCst) == 1).await;
        let mut sealed = release_audio(15_000, 3);
        Arc::make_mut(&mut sealed.segments)[0].cut_kind = crate::audio::SegmentCutKind::Valley;
        let (_, completion) = first.release(&sealed).await.unwrap();
        assert_eq!(completion.provider.transcript, "recovered-whole");
        assert_eq!(provider.segment_keys.lock().unwrap().len(), 5);
        assert_eq!(provider.pair_keys.lock().unwrap().len(), 1);
        assert_eq!(provider.whole_keys.lock().unwrap().len(), 1);
        assert!(provider
            .segment_keys
            .lock()
            .unwrap()
            .iter()
            .all(|(_, used)| used == "synthetic-fixture-1"));
        assert_eq!(*provider.pair_keys.lock().unwrap(), ["synthetic-fixture-1"]);
        assert_eq!(
            *provider.whole_keys.lock().unwrap(),
            ["synthetic-fixture-1"]
        );
        assert_eq!(store.calls(), ["construct", "read"]);

        // After a key is replaced in Settings, the dictation that started with it sends nothing
        // more. Its earlier speech stays, and neither a piece nor the whole-audio fallback reads
        // the key saved since.
        let third_provider = Arc::new(CountingCredentialProvider::new(
            Arc::clone(&service),
            Arc::clone(&storage),
        ));
        let registry = jobs.clone();
        let frozen = started_with(&service, &storage);
        let third = SegmentedDictation::new(
            JobRequest {
                intent_id: "intent-3".into(),
                ..request()
            },
            jobs.clone(),
            third_provider.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), frozen.clone())),
        );
        let mut first_piece = release_audio(2_000, 1);
        first_piece.is_complete = false;
        third.submit(&first_piece).unwrap();
        wait_until(|| third_provider.segment_keys.lock().unwrap().len() == 1).await;
        service
            .save(
                &storage,
                ProviderId::GroqWhisperTurbo,
                "synthetic-fixture-2",
                |_| {},
            )
            .unwrap();
        store.reset_calls();
        let (_, completion) = third.release(&release_audio(4_000, 2)).await.unwrap();
        assert_eq!(
            completion.provider.transcript,
            "piece-0 [Transcription gap]"
        );
        assert!(completion.partial && completion.credential_rejected);
        assert_eq!(
            third_provider
                .segment_keys
                .lock()
                .unwrap()
                .iter()
                .map(|(_, key)| key.as_str())
                .collect::<Vec<_>>(),
            ["synthetic-fixture-1"]
        );
        assert!(third_provider.whole_keys.lock().unwrap().is_empty());
        assert!(store.calls().is_empty());

        // Two requests entering an empty cell together coalesce into one read.
        let cell = Arc::new(crate::commands::stt::pipeline::DictationCredential::default());
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let fetches = Arc::new(AtomicUsize::new(0));
        let first_cell = Arc::clone(&cell);
        let first_fetches = Arc::clone(&fetches);
        let task_a = tauri::async_runtime::spawn(async move {
            first_cell
                .resolve_with(|| async move {
                    first_fetches.fetch_add(1, Ordering::SeqCst);
                    entered.send(()).unwrap();
                    tauri::async_runtime::spawn_blocking(move || release_rx.recv().unwrap())
                        .await
                        .unwrap();
                    Ok("synthetic-fixture-1".into())
                })
                .await
                .unwrap()
                .as_str()
                .to_owned()
        });
        entered_rx.recv().unwrap();
        let second_cell = Arc::clone(&cell);
        let second_fetches = Arc::clone(&fetches);
        let task_b = tauri::async_runtime::spawn(async move {
            second_cell
                .resolve_with(|| async move {
                    second_fetches.fetch_add(1, Ordering::SeqCst);
                    Ok("synthetic-fixture-2".into())
                })
                .await
                .unwrap()
                .as_str()
                .to_owned()
        });
        tauri::async_runtime::spawn_blocking(|| std::thread::sleep(Duration::from_millis(20)))
            .await
            .unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(task_a.await.unwrap(), "synthetic-fixture-1");
        assert_eq!(task_b.await.unwrap(), "synthetic-fixture-1");
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        drop(storage);
        cleanup(&path);
    });
}

#[test]
fn a_failed_or_rejected_credential_is_never_read_again_and_cancellation_gates_hold() {
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::storage::test_support::{cleanup, initialized, test_database};

    tauri::async_runtime::block_on(async {
        let path = test_database("echo-dictation-cred-retry");
        let storage = Arc::new(initialized(&path));
        let store = CountingStore::default();
        let service = Arc::new(CredentialService::new(store.clone()));
        service
            .save(
                &storage,
                ProviderId::GroqWhisperTurbo,
                "synthetic-fixture-1",
                |_| {},
            )
            .unwrap();

        // A denied first read is the only one. The store works again before the release, and the
        // dictation still ends with gaps and not with a missing key.
        store.deny_reads(true);
        store.reset_calls();
        let jobs = TranscriptionJobs::default();
        let published = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CountingCredentialProvider::new(
            Arc::clone(&service),
            Arc::clone(&storage),
        ));
        let registry = jobs.clone();
        let frozen = started_with(&service, &storage);
        let events = Arc::clone(&published);
        let run = SegmentedDictation::new_with_publisher(
            request(),
            jobs.clone(),
            provider.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), frozen.clone())),
            Arc::new(move |event| events.lock().unwrap().push(event)),
        );
        let mut piece_0 = release_audio(2_000, 1);
        piece_0.is_complete = false;
        run.submit(&piece_0).unwrap();
        wait_until(|| {
            published.lock().unwrap().iter().any(|event| {
                event.status == Some(crate::services::dictation::PartialTranscriptStatus::Gap)
            })
        })
        .await;
        assert!(provider.segment_keys.lock().unwrap().is_empty());
        assert_eq!(store.calls(), ["construct", "read"]);

        store.deny_reads(false);
        let (_, completion) = run.release(&release_audio(4_000, 2)).await.unwrap();
        let gaps = "[Transcription gap] [Transcription gap]";
        assert_eq!(completion.provider.transcript, gaps);
        assert!(completion.partial && !completion.credential_rejected);
        assert!(provider.segment_keys.lock().unwrap().is_empty());
        assert!(provider.whole_keys.lock().unwrap().is_empty());
        assert_eq!(store.calls(), ["construct", "read"]);

        // A key the provider rejects is dropped, and the dictation reads no other.
        store.reset_calls();
        let published = Arc::new(Mutex::new(Vec::new()));
        let rejecting = Arc::new(CountingCredentialProvider {
            reject_ordinal: Some(0),
            ..CountingCredentialProvider::new(Arc::clone(&service), Arc::clone(&storage))
        });
        let registry = jobs.clone();
        let frozen = started_with(&service, &storage);
        let events = Arc::clone(&published);
        let run = SegmentedDictation::new_with_publisher(
            JobRequest {
                intent_id: "intent-reject".into(),
                ..request()
            },
            jobs,
            rejecting.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), frozen.clone())),
            Arc::new(move |event| events.lock().unwrap().push(event)),
        );
        run.submit(&piece_0).unwrap();
        wait_until(|| {
            published.lock().unwrap().iter().any(|event| {
                event.status == Some(crate::services::dictation::PartialTranscriptStatus::Gap)
            })
        })
        .await;
        assert_eq!(store.calls(), ["construct", "read"]);
        service
            .save(
                &storage,
                ProviderId::GroqWhisperTurbo,
                "synthetic-fixture-2",
                |_| {},
            )
            .unwrap();
        store.reset_calls();
        let (_, completion) = run.release(&release_audio(4_000, 2)).await.unwrap();
        assert_eq!(completion.provider.transcript, gaps);
        assert!(completion.partial && completion.credential_rejected);
        assert_eq!(
            rejecting
                .segment_keys
                .lock()
                .unwrap()
                .iter()
                .map(|(_, key)| key.as_str())
                .collect::<Vec<_>>(),
            ["synthetic-fixture-1"]
        );
        assert!(rejecting.whole_keys.lock().unwrap().is_empty());
        assert!(store.calls().is_empty());

        // Strict WAV rejection also closes the cell, and cancellation gates block dispatch.
        let cell = crate::commands::stt::pipeline::DictationCredential::default();
        let resolves = Arc::new(AtomicUsize::new(0));
        let sends = Arc::new(AtomicUsize::new(0));
        let allow: crate::services::dictation::DispatchGate = Arc::new(|| true);
        let deny: crate::services::dictation::DispatchGate = Arc::new(|| false);

        // Pre-resolve gate in transcribe_strict_wav_with prevents both resolve and send.
        let r = Arc::clone(&resolves);
        let s = Arc::clone(&sends);
        let err = crate::commands::stt::pipeline::transcribe_strict_wav_with(
            &cell,
            deny.clone(),
            || async move {
                r.fetch_add(1, Ordering::SeqCst);
                Ok("synthetic-fixture-1".into())
            },
            |_| async move {
                s.fetch_add(1, Ordering::SeqCst);
                unreachable!()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, SttJobErrorCode::JobCanceled);
        assert_eq!(resolves.load(Ordering::SeqCst), 0);
        assert_eq!(sends.load(Ordering::SeqCst), 0);

        // Post-resolve gate in both transcribe_segment_with and transcribe_strict_wav_with blocks send.
        for strict in [false, true] {
            let cell = crate::commands::stt::pipeline::DictationCredential::default();
            let open = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let gate_open = Arc::clone(&open);
            let gate: crate::services::dictation::DispatchGate =
                Arc::new(move || gate_open.load(Ordering::SeqCst));
            let sends = Arc::new(AtomicUsize::new(0));
            let s = Arc::clone(&sends);
            let flip = Arc::clone(&open);
            let err = if strict {
                crate::commands::stt::pipeline::transcribe_strict_wav_with(
                    &cell,
                    gate,
                    || async move {
                        flip.store(false, Ordering::SeqCst);
                        Ok("synthetic-fixture-1".into())
                    },
                    |_| async move {
                        s.fetch_add(1, Ordering::SeqCst);
                        unreachable!()
                    },
                )
                .await
                .unwrap_err()
            } else {
                transcribe_segment_with(
                    &cell,
                    gate,
                    || async move {
                        flip.store(false, Ordering::SeqCst);
                        Ok("synthetic-fixture-1".into())
                    },
                    |_| async move {
                        s.fetch_add(1, Ordering::SeqCst);
                        unreachable!()
                    },
                )
                .await
                .unwrap_err()
            };
            assert_eq!(err.code, SttJobErrorCode::JobCanceled);
            assert_eq!(sends.load(Ordering::SeqCst), 0);
        }

        // After a strict WAV rejection the next call neither resolves nor sends.
        let r1 = Arc::clone(&resolves);
        let err = crate::commands::stt::pipeline::transcribe_strict_wav_with(
            &cell,
            allow.clone(),
            || async move {
                r1.fetch_add(1, Ordering::SeqCst);
                Ok("synthetic-fixture-1".into())
            },
            |_| async move {
                Err(crate::providers::ProviderError::new(
                    crate::providers::ProviderErrorCode::CredentialRejected,
                    "Fixture key rejected.",
                ))
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, SttJobErrorCode::ProviderCredentialRejected);
        let (r2, s2) = (Arc::clone(&resolves), Arc::clone(&sends));
        let err = crate::commands::stt::pipeline::transcribe_strict_wav_with(
            &cell,
            allow,
            || async move {
                r2.fetch_add(1, Ordering::SeqCst);
                Ok("synthetic-fixture-2".into())
            },
            |_| async move {
                s2.fetch_add(1, Ordering::SeqCst);
                unreachable!()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, SttJobErrorCode::MissingProviderKey);
        assert_eq!(resolves.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 0);

        drop(storage);
        cleanup(&path);
    });
}

// Keep: the provider refused the key AI Correction may also use, so the permission ends with the
// answer. It must not last until the recording is saved, because recovery runs before that.
#[test]
fn a_rejected_segment_repair_or_fallback_revokes_correction_before_it_returns() {
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::storage::test_support::initialized;

    let mut still_allowed = Vec::new();
    for request in ["segment", "repair", "fallback"] {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(initialized(&dir.path().join("db")));
        let service = Arc::new(CredentialService::new(CountingStore::default()));
        let gate = crate::services::local_engine::Supervisor::default();
        let row = || {
            let snapshot = serde_json::to_value(service.polish.snapshot().unwrap()).unwrap();
            let entries = snapshot["entries"].as_array().unwrap().clone();
            let row = entries.into_iter().find(|row| row["provider"] == "groq");
            row.unwrap()
        };
        fixture_saved(&service, &storage, &gate, KeyAddress::GroqSpeech);
        assert_eq!(row()["presence"], "saved");
        let provider = CountingCredentialProvider {
            reject_ordinal: Some(7),
            reject_strict: true,
            ..CountingCredentialProvider::new(Arc::clone(&service), Arc::clone(&storage))
        };
        let live: crate::services::dictation::DispatchGate = Arc::new(|| true);
        let frozen = started_with(&service, &storage);
        let error = tauri::async_runtime::block_on(async {
            match request {
                "segment" => provider.transcribe(frozen, vec![7; 45].into(), live).await,
                "repair" => {
                    provider
                        .transcribe_pair(frozen, vec![7; 45].into(), live)
                        .await
                }
                _ => {
                    let audio = release_audio(4_000, 2);
                    provider.transcribe_whole(frozen, audio, live).await
                }
            }
        })
        .unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::ProviderCredentialRejected);
        if row()["presence"] != "unknown" {
            still_allowed.push(request);
        }
    }
    assert!(still_allowed.is_empty(), "{still_allowed:?}");
}

// Keep: "valid" is written when the recording is saved, long after the requests. Only the key
// that produced the whole result may be shown as valid, and only while it is still saved.
#[test]
fn a_recording_proves_only_the_key_that_recovered_all_of_it() {
    use crate::commands::stt::persistence::proved_key;
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::storage::{test_support::initialized, KeyStatus};

    let groq = ProviderId::GroqWhisperTurbo;
    for (case, failed, rejected, fallback_rejected, replaced) in [
        ("accepted", None, None, false, false),
        ("recovered", Some(1), None, false, false),
        ("partial", Some(1), None, true, false),
        ("rejected", None, Some(1), false, false),
        ("replaced", None, None, false, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(initialized(&dir.path().join("db")));
        let service = Arc::new(CredentialService::new(CountingStore::default()));
        service.save(&storage, groq, "synthetic-1", |_| {}).unwrap();
        let provider = Arc::new(CountingCredentialProvider {
            fail_always: failed,
            reject_ordinal: rejected,
            reject_strict: fallback_rejected,
            ..CountingCredentialProvider::new(Arc::clone(&service), Arc::clone(&storage))
        });
        let sending = provider.clone();
        let jobs = TranscriptionJobs::default();
        let registry = jobs.clone();
        let frozen = started_with(&service, &storage);
        let run = SegmentedDictation::new(
            request(),
            jobs,
            provider,
            Arc::new(move |request| registry.admit_initial(request.clone(), frozen.clone())),
        );
        // The second piece follows the answer to the first, so a rejection leaves its speech.
        let mut first = release_audio(2_000, 1);
        first.is_complete = false;
        run.submit(&first).unwrap();
        let (_, completion) = tauri::async_runtime::block_on(async {
            wait_until(|| sending.credential.accepted().is_some()).await;
            run.release(&release_audio(4_000, 2)).await
        })
        .unwrap();
        assert!(completion.has_speech, "{case}");
        let key = proved_key(&completion);
        assert_eq!(
            key.is_some(),
            !matches!(case, "partial" | "rejected"),
            "{case}"
        );
        if replaced {
            service.save(&storage, groq, "synthetic-2", |_| {}).unwrap();
        }
        let Some(key) = key else { continue };
        let recorded = service.record_status(&storage, key, KeyStatus::Valid, |_| {});
        assert_eq!(recorded, Ok(!replaced), "{case}");
        let statuses = storage
            .read_settings()
            .unwrap()
            .settings
            .provider_key_statuses;
        let valid = statuses
            .get(groq.account())
            .is_some_and(|status| status == "valid");
        assert_eq!(valid, !replaced, "{case}");
    }
}

// Keep: a request can outlive its key. Its refusal belongs to the old key, so it may not end a
// permission the user gave for the new one or show the new key as rejected.
#[test]
fn a_late_refusal_leaves_the_key_saved_since_and_its_permission_alone() {
    use crate::commands::stt::pipeline::{transcribe_strict_wav_with, DictationCredential};
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    use crate::services::credentials::{tests::CountingStore, CredentialService};
    use crate::storage::test_support::initialized;

    for segment in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let storage = initialized(&dir.path().join("db"));
        let service = CredentialService::new(CountingStore::default());
        let gate = crate::services::local_engine::Supervisor::default();
        let groq = ProviderId::GroqWhisperTurbo;
        service
            .save(&storage, groq, "synthetic-old", |_| {})
            .unwrap();
        let cell = DictationCredential::recording(|_| panic!("a late refusal was recorded"));
        let resolve = || async { Ok(service.resolve(&storage, groq, |_| {}).unwrap()) };
        let send = |key: Arc<crate::services::credentials::polish::ResolvedKey>| {
            assert_eq!(key.as_str(), "synthetic-old");
            async {
                fixture_saved(&service, &storage, &gate, KeyAddress::GroqSpeech);
                Err(crate::providers::ProviderError::new(
                    crate::providers::ProviderErrorCode::CredentialRejected,
                    "Fixture key rejected.",
                ))
            }
        };
        let live: crate::services::dictation::DispatchGate = Arc::new(|| true);
        let error = tauri::async_runtime::block_on(async {
            if segment {
                transcribe_segment_with(&cell, live, resolve, send).await
            } else {
                transcribe_strict_wav_with(&cell, live, resolve, send).await
            }
        })
        .unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::ProviderCredentialRejected);
        let snapshot = serde_json::to_value(service.polish.snapshot().unwrap()).unwrap();
        let entries = snapshot["entries"].as_array().unwrap();
        let row = entries.iter().find(|row| row["provider"] == "groq");
        assert_eq!(row.unwrap()["presence"], "saved");
        assert_eq!(cell.accepted(), None);
    }
}

// Keep: a dictation keeps its key in memory, so it must notice when that key stops being the
// saved one. Nothing spoken after that may reach the account of the old key.
#[test]
fn a_key_changed_between_two_requests_never_carries_the_second() {
    use crate::providers::{ProviderError, ProviderErrorCode};
    use crate::services::credentials::{tests::CountingStore, CredentialService, CredentialStore};
    use crate::storage::test_support::initialized;

    let groq = ProviderId::GroqWhisperTurbo;
    let live: crate::services::dictation::DispatchGate = Arc::new(|| true);
    let mut sent_anyway = Vec::new();
    for request in ["segment", "repair", "fallback"] {
        for change in ["replaced", "removed", "rotated", "refused elsewhere"] {
            let dir = tempfile::tempdir().unwrap();
            let storage = Arc::new(initialized(&dir.path().join("db")));
            let store = CountingStore::default();
            let service = Arc::new(CredentialService::new(store.clone()));
            let provider = || CountingCredentialProvider::new(service.clone(), storage.clone());
            let send = |provider: &CountingCredentialProvider, frozen: &FrozenJobSettings| {
                let frozen = frozen.clone();
                tauri::async_runtime::block_on(async {
                    let audio: Arc<[u8]> = vec![7; 45].into();
                    match request {
                        "segment" => provider.transcribe(frozen, audio, live.clone()).await,
                        "repair" => provider.transcribe_pair(frozen, audio, live.clone()).await,
                        _ => {
                            let audio = release_audio(4_000, 2);
                            provider.transcribe_whole(frozen, audio, live.clone()).await
                        }
                    }
                })
            };
            let keys = |provider: &CountingCredentialProvider| {
                let segments = provider.segment_keys.lock().unwrap();
                let mut keys: Vec<_> = segments.iter().map(|(_, key)| key.clone()).collect();
                keys.extend(provider.pair_keys.lock().unwrap().iter().cloned());
                keys.extend(provider.whole_keys.lock().unwrap().iter().cloned());
                keys
            };
            // A recording that started without a saved key uses none that is saved later.
            let without = started_with(&service, &storage);
            service.save(&storage, groq, "synthetic-1", |_| {}).unwrap();
            store.reset_calls();
            let missing = send(&provider(), &without).unwrap_err();
            assert_eq!(missing.code, SttJobErrorCode::MissingProviderKey);
            assert!(store.calls().is_empty());

            let frozen = started_with(&service, &storage);
            // This one starts now and needs the key for the first time after the change.
            let waiting = provider();
            let dictation = provider();
            send(&dictation, &frozen).unwrap();
            assert_eq!(keys(&dictation), ["synthetic-1"]);
            match change {
                "replaced" => service.save(&storage, groq, "synthetic-2", |_| {}).unwrap(),
                "removed" => {
                    service.remove(&storage, groq, |_| {}).unwrap();
                }
                "rotated" => {
                    let service_id = "app.echostt.desktop";
                    store.write(service_id, groq, "synthetic-2").unwrap();
                    service.resolve(&storage, groq, |_| {}).unwrap();
                }
                _ => {
                    let checked = service.resolve(&storage, groq, |_| {}).unwrap();
                    assert!(checked.refuse(|_| {}));
                }
            }
            store.reset_calls();
            for sender in [&dictation, &dictation, &waiting, &waiting] {
                if send(sender, &frozen) != Err(missing.clone()) {
                    sent_anyway.push((request, change));
                }
            }
            assert_eq!(keys(&dictation), ["synthetic-1"]);
            assert!(keys(&waiting).is_empty() && !waiting.credential.has_sent());
            assert!(store.calls().is_empty(), "{request} {change}");
            // The next recording may use what is saved now.
            let next = provider();
            let answer = send(&next, &started_with(&service, &storage));
            if change == "removed" {
                assert_eq!(answer, Err(missing));
            } else {
                answer.unwrap();
                let saved = if change == "refused elsewhere" {
                    "synthetic-1"
                } else {
                    "synthetic-2"
                };
                assert_eq!(keys(&next), [saved]);
            }
        }

        // The key can also change after it was read and before the first request leaves, in the
        // last moment too.
        for last in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let storage = initialized(&dir.path().join("db"));
            let service = CredentialService::new(CountingStore::default());
            service.save(&storage, groq, "synthetic-1", |_| {}).unwrap();
            let resolve = || async {
                let key = service.resolve(&storage, groq, |_| {}).unwrap();
                if !last {
                    service.save(&storage, groq, "synthetic-2", |_| {}).unwrap();
                }
                Ok(key)
            };
            let sends = AtomicUsize::new(0);
            // A real request, which a mistake would send to a closed port of this machine.
            let frozen = settings();
            let client = reqwest::Client::new();
            let audio = crate::audio::encode_wav(&[0.1; 320], 16_000, 1).into();
            let wav = crate::commands::stt::pipeline::build_wav_request(audio, &frozen);
            let send = |_| {
                if last {
                    service.save(&storage, groq, "synthetic-2", |_| {}).unwrap();
                }
                async {
                    sends.fetch_add(1, Ordering::SeqCst);
                    let measured = (&frozen.usage, crate::storage::UsagePurpose::Segment);
                    let nowhere = "http://127.0.0.1:9";
                    let _ =
                        crate::providers::send_once(&client, groq, &wav, "key", nowhere, measured)
                            .await;
                    Err(ProviderError::new(ProviderErrorCode::Timeout, "Fixture."))
                }
            };
            let cell = crate::commands::stt::pipeline::DictationCredential::default();
            let result = tauri::async_runtime::block_on(async {
                if request == "segment" {
                    transcribe_segment_with(&cell, live.clone(), resolve, send).await
                } else {
                    use crate::commands::stt::pipeline::transcribe_strict_wav_with;
                    transcribe_strict_wav_with(&cell, live.clone(), resolve, send).await
                }
            });
            if sends.load(Ordering::SeqCst) != 0 {
                sent_anyway.push((request, "replaced after the read"));
            } else {
                let code = result.unwrap_err().code;
                assert_eq!(code, SttJobErrorCode::MissingProviderKey);
                assert!(!cell.has_sent());
                let record = crate::storage::test_support::transcript("id", "2026-01-01T00:00:00Z");
                let noted = frozen.usage.snapshot(&record, false, None);
                assert!(noted.attempts.is_empty());
            }
        }
    }
    assert!(sent_anyway.is_empty(), "{sent_anyway:?}");
}

// Keep: recording a refusal waits for the settings database. Another piece of the dictation can
// ask for the key meanwhile, and it must not get the one the provider has just refused.
#[test]
fn a_refused_key_is_gone_before_the_refusal_is_recorded() {
    use crate::commands::stt::pipeline::{transcribe_strict_wav_with, DictationCredential};

    let shared = Arc::new(std::sync::OnceLock::<Arc<DictationCredential>>::new());
    let taken = Arc::new(Mutex::new(None));
    let (dictation, seen) = (shared.clone(), taken.clone());
    let cell = Arc::new(DictationCredential::recording(move |_| {
        let cell = dictation.get().unwrap().clone();
        let piece = std::thread::spawn(move || {
            let read = cell.resolve_with(|| async { panic!("the piece read another key") });
            tauri::async_runtime::block_on(read).unwrap_err().code
        });
        *seen.lock().unwrap() = Some(piece.join().unwrap());
    }));
    assert!(shared.set(cell.clone()).is_ok());
    let error = tauri::async_runtime::block_on(transcribe_strict_wav_with(
        &cell,
        Arc::new(|| true),
        || async { Ok("synthetic-refused".into()) },
        |_| async {
            Err(crate::providers::ProviderError::new(
                crate::providers::ProviderErrorCode::CredentialRejected,
                "Fixture key rejected.",
            ))
        },
    ))
    .unwrap_err();
    assert_eq!(error.code, SttJobErrorCode::ProviderCredentialRejected);
    assert_eq!(
        *taken.lock().unwrap(),
        Some(SttJobErrorCode::MissingProviderKey)
    );
}
