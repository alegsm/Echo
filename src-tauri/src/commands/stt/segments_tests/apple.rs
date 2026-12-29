use super::*;

impl Fixture {
    fn apple(root: &Path, helper: PathBuf) -> Self {
        let fixture = Self::new(root, root.join("no-parakeet"), None);
        fixture.guard_hosted();
        fixture.app.manage(AppleSpeech::fixture(helper, true));
        let storage = fixture.app.state::<EchoStorage>();
        storage.update_settings(0, serde_json::from_value(serde_json::json!({
            "transcriptionSource":"local", "localModel":"apple-speech", "appleSpeechLocale":"en-US",
            "language":"fr", "customPrompt":"Hosted only"
        })).unwrap()).unwrap();
        fixture
    }

    pub(super) fn synthetic_apple(root: &Path, mode: &str) -> Self {
        let helper = root.canonicalize().unwrap().join("echo-apple-speech");
        fs::write(&helper, include_bytes!("apple_fixture.py")).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("mode"), mode).unwrap();
        Self::apple(root, helper)
    }

    fn cancel_apple(&self, req: &TranscribeArtifactRequest) {
        self.app
            .state::<TranscriptionJobs>()
            .cancel("overlay", &req.session_id, &req.intent_id)
            .unwrap();
        self.app
            .state::<CaptureDictations>()
            .cancel_session(&req.intent_id, Some(&req.session_id));
    }

    async fn apple_capture(&self, samples: &[f32], synthetic: bool) {
        let app = self.app.handle();
        let storage = app.state::<EchoStorage>();
        assert!(app.state::<AppleSpeech>().installed("en-US"));
        let mut baseline = Vec::new();
        let mut counted = 0;
        for (intent, audio, automatic) in [
            ("short", samples.to_vec(), false),
            ("long", samples.repeat(5), false),
            ("automatic", samples.repeat(5), true),
        ] {
            self.partials.lock().unwrap().clear();
            let start = Instant::now();
            let req = self.record(intent, &audio, automatic).await;
            let result = execute(app, &owner("overlay"), req.clone()).await.unwrap();
            self.check_local(
                &req,
                &result,
                true,
                crate::storage::APPLE_MODEL,
                Some("en-US"),
            );
            let (coverage, runs) = saved_usage(&self.db, &result.transcript.id);
            assert_eq!(coverage, "complete unknown");
            if synthetic {
                // One attempt for each RUN the helper read, and none for OPEN or FINISH.
                let trace = fs::read_to_string(self.db.with_file_name("trace")).unwrap();
                let read = trace.lines().filter(|line| line.starts_with("2 ")).count();
                assert_eq!(runs.len(), read - counted);
                counted = read;
                if intent == "short" {
                    let run = |run| format!("{} {run}", crate::storage::APPLE_MODEL);
                    assert_eq!(
                        runs,
                        [
                            run("segment succeeded 177600"),
                            run("segment succeeded 46400"),
                            run("repair succeeded 224000"),
                        ]
                    );
                }
            }
            let long = intent != "short";
            assert_eq!(result.transcript.duration_ms > 60_000, long);
            let words: Vec<_> = result
                .transcript
                .text
                .split_whitespace()
                .map(|s| {
                    s.trim_matches(|c: char| !c.is_alphanumeric())
                        .to_lowercase()
                })
                .filter(|s| !s.is_empty())
                .collect();
            let count = words.len();
            let partials = self.partials.lock().unwrap();
            let preview: Vec<_> = partials.iter().filter(|p| !p.text.is_empty()).collect();
            assert!(!preview.is_empty());
            assert!(preview.windows(2).all(|w| w[0].ordinal <= w[1].ordinal));
            if synthetic {
                assert!(result.transcript.text.contains("replaced"));
                assert!(preview.iter().any(|p| p.text.contains("replaced")));
            }
            if long {
                assert!(preview.len() >= 2);
                if !synthetic {
                    // Repeated public speech must survive segment boundaries.
                    let n = baseline.len();
                    assert!((3 * n..=7 * n).contains(&count));
                    let span = 4.min(n / 2);
                    assert!(span > 0);
                    let head = &baseline[..span];
                    let tail = &baseline[n - span..];
                    let starts = words.windows(span).filter(|w| *w == head).count();
                    let ends = words.windows(span).filter(|w| *w == tail).count();
                    eprintln!("Repeated speech matching opening/closing phrases: {starts}/{ends}");
                    assert!(starts > 0 && ends > 0);
                }
            } else {
                baseline = words;
            }
            let (load,run):(f64,f64)=rusqlite::Connection::open(&self.db).unwrap().query_row(
                "SELECT MAX(CASE WHEN name='engineLoadMs' THEN ms END),MAX(CASE WHEN name='localTranscribeMs' THEN ms END) FROM transcript_stages WHERE transcript_id=?1",
                [&result.transcript.id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
            eprintln!(
                "Apple {intent} load_ms={load} run_ms={run} elapsed_ms={} stop_ms={} words={count} previews={}",
                start.elapsed().as_millis(),
                result.transcript.timings.stop_to_transcript_ms,
                preview.len()
            );
        }
        let speech = app.state::<AppleSpeech>();
        let silence = crate::services::local_engine::Engine::apple(speech.recognition("en-US"));
        let wav = crate::audio::encode_wav(&vec![0.; 7 * 16000], 16000, 1);
        assert!(silence
            .run(wav.into(), Arc::new(|| true))
            .await
            .unwrap()
            .is_empty());
        silence.finish().await.unwrap();
        let req = self.record("cancelled", samples, false).await;
        self.cancel_apple(&req);
        wait_until(|| self.capture.snapshot().unwrap().artifact_count == 0).await;
        assert_eq!(storage.list_history(10, None).unwrap().total_count, 3);
        assert_eq!(self.models.engine.status().state, "stopped");
        speech.shutdown();
    }
}

#[test]
#[ignore = "session-only installed en-US module and framed public PCM"]
fn installed_apple_public_capture() {
    let path = PathBuf::from(std::env::var_os("ECHO_TEST_APPLE_SPEECH").unwrap());
    assert!(path.is_absolute() && path.file_name().unwrap() == "echo-apple-speech");
    let root = tempfile::tempdir().unwrap();
    tauri::async_runtime::block_on(async {
        Fixture::apple(root.path(), path)
            .apple_capture(&public_pcm(), false)
            .await;
    });
}

#[test]
fn apple_capture_delivers_only_finished_attempts() {
    let root = tempfile::tempdir().unwrap();
    tauri::async_runtime::block_on(async {
        let fixture = Fixture::synthetic_apple(root.path(), "ok");
        fixture.apple_capture(&vec![0.2; 14 * 16000], true).await;
        let trace = fs::read_to_string(root.path().join("trace")).unwrap();
        assert_eq!(trace.lines().filter(|s| s.starts_with("3 ")).count(), 4);
        assert!(trace.lines().filter(|s| s.starts_with("1 ")).count() <= 5);
    });
}

#[test]
fn apple_retry_keeps_locale_replacements_and_audio_until_expiry() {
    let root = tempfile::tempdir().unwrap();
    tauri::async_runtime::block_on(async {
        let fixture = Fixture::synthetic_apple(root.path(), "bad-exit");
        let app = fixture.app.handle();
        let storage = app.state::<EchoStorage>();
        let overlay = owner("overlay");
        for (id, mode) in [
            ("retry", "bad-exit"),
            ("expiry", "malformed"),
            ("lost", "unavailable"),
            ("trailing", "trailing"),
        ] {
            fs::write(root.path().join("mode"), mode).unwrap();
            let req = fixture.record(id, &[0.2; 16000], false).await;
            let error = execute(app, &overlay, req.clone())
                .await
                .map(|_| ())
                .unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::LocalFailed);
            let proof = error.recovery.unwrap();
            assert!((1..=60000).contains(&proof.expires_in_ms));
            assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 1);
            if id == "retry" {
                assert_eq!(storage.list_history(10, None).unwrap().total_count, 0);
                storage
                    .save_replacement_rules(1, &serde_json::json!([]))
                    .unwrap();
                fs::write(root.path().join("mode"), "ok").unwrap();
                let result = recover(app, &overlay, req.clone(), &proof.token, false)
                    .await
                    .unwrap()
                    .unwrap();
                fixture.check_local(
                    &req,
                    &result,
                    true,
                    crate::storage::APPLE_MODEL,
                    Some("en-US"),
                );
                assert!(result.transcript.text.contains("replaced"));
                // The first helper answered its RUN and then failed to finish. Both RUNs count.
                let run = format!("{} segment succeeded 16000", crate::storage::APPLE_MODEL);
                assert_eq!(
                    saved_usage(&fixture.db, &result.transcript.id),
                    ("complete unknown".into(), vec![run; 2])
                );
            } else {
                fixture.capture.advance_time(Duration::from_secs(61));
                assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
            }
            assert!(recover(app, &overlay, req, &proof.token, false)
                .await
                .is_err());
            assert_eq!(storage.list_history(10, None).unwrap().total_count, 1);
        }
    });
}

#[test]
fn apple_cancel_reaps_delayed_open_run_and_finish() {
    tauri::async_runtime::block_on(async {
        for op in [1, 2, 3] {
            let root = tempfile::tempdir().unwrap();
            let fixture = Fixture::synthetic_apple(root.path(), &format!("hang-{op}"));
            let req = fixture.record("cancel", &[0.2; 16000], false).await;
            let app = fixture.app.handle().clone();
            let job = req.clone();
            let result =
                tauri::async_runtime::spawn(
                    async move { execute(&app, &owner("overlay"), job).await },
                );
            let trace = || fs::read_to_string(root.path().join("trace")).unwrap_or_default();
            wait_until(|| {
                trace()
                    .lines()
                    .any(|line| line.starts_with(&format!("{op} ")))
            })
            .await;
            let pid = trace().split_whitespace().nth(1).unwrap().parse().unwrap();
            fixture.cancel_apple(&req);
            assert!(result.await.unwrap().is_err());
            wait_until(|| fixture.capture.snapshot().unwrap().artifact_count == 0).await;
            fixture.app.state::<AppleSpeech>().shutdown();
            assert_eq!(
                // SAFETY: observe only the synthetic child owned by this test.
                unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
            assert_eq!(
                fixture
                    .app
                    .state::<EchoStorage>()
                    .list_history(10, None)
                    .unwrap()
                    .total_count,
                0
            );
        }
    });
}

// Keep: usage says how each RUN ended for the helper, whatever its recording does with the answer.
#[test]
fn apple_runs_are_noted_with_the_outcome_their_worker_saw() {
    use crate::services::local_engine::Engine;
    tauri::async_runtime::block_on(async {
        for (mode, outcome) in [
            ("ok", "succeeded"),
            ("silent", "succeeded"),
            ("malformed", "failed"),
            ("hang-2", "canceled"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let fixture = Fixture::synthetic_apple(root.path(), mode);
            let speech = fixture.app.state::<AppleSpeech>();
            assert!(speech.installed("en-US"));
            let engine = Arc::new(Engine::apple(speech.recognition("en-US")));
            let usage = RecordingUsage::default();
            let (client, sent) = (engine.clone(), usage.clone());
            let running = tauri::async_runtime::spawn(async move {
                let audio = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
                let live = Arc::new(|| true);
                let run = client.transcribe(audio.into(), live, sent, UsagePurpose::Segment);
                run.await
            });
            if mode == "hang-2" {
                let trace = || fs::read_to_string(root.path().join("trace")).unwrap_or_default();
                wait_until(|| trace().lines().any(|line| line.starts_with("2 "))).await;
                engine.stop();
            }
            let answered = running.await.unwrap().is_ok();
            assert_eq!(answered, outcome == "succeeded", "{mode}");
            wait_until(|| runs(&usage) == [format!("{outcome} 320")]).await;
        }
    });
}

#[test]
fn apple_changes_require_exact_consent_and_revoke_retries_only_on_commit() {
    use crate::commands::storage::settings::update_settings_with;
    use serde_json::json;
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::synthetic_apple(root.path(), "bad-exit");
        let app = fixture.app.handle();
        let dashboard =
            tauri::WebviewWindowBuilder::new(&fixture.app, "dashboard", Default::default())
                .build()
                .unwrap();
        let storage = app.state::<EchoStorage>();
        let engine = &fixture.models.engine;
        let req = fixture.record("revoke", &[0.2; 16000], false).await;
        let err = execute(app, &owner("overlay"), req.clone())
            .await
            .map(|_| ())
            .unwrap_err();
        let token = err.recovery.unwrap().token;
        fixture.select(TranscriptionSource::Local);
        let revision = || storage.read_settings().unwrap().revision;
        let change = |patch, consent, fail| {
            update_settings_with(
                revision(),
                serde_json::from_value(patch).unwrap(),
                serde_json::from_value(consent).unwrap(),
                dashboard.clone(),
                || true,
                move |_, _| {
                    if fail {
                        Err("publish_failed".into())
                    } else {
                        Ok(())
                    }
                },
            )
        };
        let consent = |from: Option<&str>, to: Option<&str>| {
            json!({
                "from":"local","to":"local","revision":revision(),
                "fromLocalModel":if from.is_some() { "apple-speech" } else { LOCAL_MODEL },
                "toLocalModel":if to.is_some() { "apple-speech" } else { LOCAL_MODEL },
                "fromAppleSpeechLocale":from,"toAppleSpeechLocale":to,"discardRetries":true
            })
        };
        change(
            json!({"appleSpeechLocale":"en-US","providerId":"deepgram-nova-3"}),
            json!(null),
            false,
        )
        .await
        .unwrap();
        let before = revision();
        let patch = json!({"appleSpeechLocale":"en-GB"});
        let correct = || consent(Some("en-US"), Some("en-GB"));
        for invalid in [
            json!(null),
            consent(None, Some("en-GB")),
            consent(Some("en-US"), None),
            consent(Some("en-US"), Some("en-us")),
        ] {
            assert_eq!(
                change(patch.clone(), invalid, false).await.unwrap_err(),
                "destination_confirmation_required"
            );
        }
        let held = engine.admit(None).unwrap();
        assert_eq!(
            change(patch.clone(), correct(), false).await.unwrap_err(),
            "dictation_busy"
        );
        drop(held);
        fs::write(root.path().join("mode"), "unavailable").unwrap();
        assert_eq!(
            change(patch.clone(), correct(), false).await.unwrap_err(),
            "apple_speech_unavailable"
        );
        fs::write(root.path().join("mode"), "ok").unwrap();
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        db.execute_batch("CREATE TRIGGER refuse BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert!(change(patch.clone(), correct(), false).await.is_err());
        db.execute_batch("DROP TRIGGER refuse").unwrap();
        assert_eq!(revision(), before);
        assert_eq!(engine.epoch(), 0);
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 1);
        assert_eq!(
            change(patch, correct(), true).await.unwrap_err(),
            "publish_failed"
        );
        assert_eq!(engine.epoch(), 1);
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
        assert!(recover(app, &owner("overlay"), req, &token, false)
            .await
            .is_err());
        change(
            json!({"localModel":LOCAL_MODEL}),
            consent(Some("en-GB"), None),
            false,
        )
        .await
        .unwrap();
        assert_eq!(engine.epoch(), 2);
        change(json!({"appleSpeechLocale":"en-US"}), json!(null), false)
            .await
            .unwrap();
        assert_eq!(engine.epoch(), 2);
        change(
            json!({"localModel":"apple-speech"}),
            consent(None, Some("en-US")),
            false,
        )
        .await
        .unwrap();
        assert_eq!(engine.epoch(), 3);
        let hosted = || json!({"from":"local","fromLocalModel":"apple-speech","to":"hosted","revision":revision(),"providerId":"deepgram-nova-3","keySaved":false,"discardRetries":true});
        let mut approval = hosted();
        assert!(change(
            json!({"transcriptionSource":"hosted"}),
            approval.clone(),
            false
        )
        .await
        .is_err());
        approval["fromAppleSpeechLocale"] = json!("en-US");
        change(json!({"transcriptionSource":"hosted"}), approval, false)
            .await
            .unwrap();
        assert_eq!(engine.epoch(), 4);
        change(
            json!({"providerId":"groq-whisper-turbo"}),
            json!(null),
            false,
        )
        .await
        .unwrap();
        assert_eq!(engine.epoch(), 5);
        change(json!({"transcriptionSource":"local"}), json!(null), false)
            .await
            .unwrap();
        assert_eq!(engine.epoch(), 6);
        use crate::commands::local_models::{
            get_local_model_status, remove_local_model, Confirmation, FileArgs, Target,
        };
        let model_id = ModelId::Q4;
        let dashboard_status =
            get_local_model_status(dashboard.clone(), FileArgs(Target { model_id }))
                .await
                .unwrap();
        let generation = serde_json::to_value(dashboard_status).unwrap()["status"]["generation"]
            .as_str()
            .unwrap()
            .to_owned();
        remove_local_model(
            dashboard.clone(),
            FileArgs(Confirmation {
                model_id,
                generation,
            }),
        )
        .await
        .unwrap();
        assert_eq!(engine.epoch(), 6);
        let mut to_q8 = consent(Some("en-US"), None);
        to_q8["toLocalModel"] = json!(LOCAL_MODEL_Q8);
        change(json!({"localModel":LOCAL_MODEL_Q8}), to_q8, false)
            .await
            .unwrap();
        assert_eq!(engine.epoch(), 7);
        let mut to_apple = consent(None, Some("en-US"));
        assert!(change(
            json!({"localModel":"apple-speech"}),
            to_apple.clone(),
            false
        )
        .await
        .is_err());
        to_apple["fromLocalModel"] = json!(LOCAL_MODEL_Q8);
        change(json!({"localModel":"apple-speech"}), to_apple, false)
            .await
            .unwrap();
        assert_eq!(engine.epoch(), 8);
    });
}

#[test]
fn apple_recording_ignores_stalled_inventory_and_silence_never_commits() {
    let root = tempfile::tempdir().unwrap();
    tauri::async_runtime::block_on(async {
        let fixture = Fixture::synthetic_apple(root.path(), "hang-4");
        let handle = fixture.app.handle().clone();
        let read = tauri::async_runtime::spawn_blocking(move || {
            handle
                .state::<AppleSpeech>()
                .read(&handle.state::<EchoStorage>())
        });
        wait_until(|| {
            fs::read_to_string(root.path().join("trace")).is_ok_and(|s| s.starts_with("4 "))
        })
        .await;
        let app = fixture.app.handle();
        // A passive catalog read must not preempt a fresh activation probe.
        let speech = app.state::<AppleSpeech>();
        assert!(speech.installed("en-GB"));
        assert!(!speech.installed("en-gb"));
        let req = fixture.record("record", &[0.2; 16000], false).await;
        let result = execute(app, &owner("overlay"), req.clone()).await.unwrap();
        fixture.check_local(
            &req,
            &result,
            true,
            crate::storage::APPLE_MODEL,
            Some("en-US"),
        );
        app.state::<AppleSpeech>().owner_gone();
        assert!(read.await.unwrap().is_err());
        fs::write(root.path().join("mode"), "silent").unwrap();
        let req = fixture.record("silence", &[0.2; 16000], false).await;
        let error = execute(app, &owner("overlay"), req)
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::InvalidAudio);
        assert!(error.recovery.is_none());
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            1
        );
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
    });
}

#[test]
fn voice_isolation_local_retries_reuse_the_original_filtered_audio_and_route() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for apple in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let helper = root.path().join("fixture");
            let fixture = if apple {
                Fixture::synthetic_apple(root.path(), "malformed")
            } else {
                script(&helper, "exit 1");
                let fixture = Fixture::new(root.path(), helper.clone(), None);
                fixture.guard_hosted();
                fixture
            };
            enable_isolation(&fixture);
            let app = fixture.app.handle();
            let overlay = owner("overlay");
            let samples = (0..16_000).map(crate::audio::vowel).collect::<Vec<_>>();
            let req = fixture.record("isolated-retry", &samples, false).await;
            let original = captured_bundle(&fixture, &req, true).whole_wav();
            assert_ne!(&*original, crate::audio::encode_wav(&samples, 16_000, 1));
            let failure = execute(app, &overlay, req.clone()).await.unwrap_err();
            assert_eq!(failure.code, SttJobErrorCode::LocalFailed);
            let proof = failure.recovery.unwrap();
            assert!(Arc::ptr_eq(
                &original,
                &captured_bundle(&fixture, &req, true).whole_wav()
            ));
            if apple {
                fs::write(root.path().join("mode"), "ok").unwrap();
            } else {
                script(&helper, SUCCESS);
            }
            let result = recover(app, &overlay, req.clone(), &proof.token, false)
                .await
                .unwrap()
                .unwrap();
            if apple {
                fixture.check_local(
                    &req,
                    &result,
                    true,
                    crate::storage::APPLE_MODEL,
                    Some("en-US"),
                );
            } else {
                fixture.check(&req, &result, true);
            }
            assert!(recover(app, &overlay, req, &proof.token, false)
                .await
                .is_err());
        }
    });
}

// Keep: where speech goes and whether text may be corrected are separate choices. A user who
// allowed Hosted correction keeps it when only the speech destination changes.
#[test]
fn changing_where_speech_goes_leaves_a_valid_hosted_correction_usable() {
    use crate::commands::stt::segments::AppKeyMetadata;
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    use crate::services::polish::{Action, Dispatch, HostedModel, Polish};
    const TEXT: &str = "we heard the the sample";
    const EDIT: &str = "we heard the sample";
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::synthetic_apple(root.path(), "ok");
    let app = fixture.app.handle();
    let storage = app.state::<EchoStorage>();
    let service = app.state::<crate::services::credentials::CredentialService>();
    let polish = Polish::new(root.path().into(), fixture.models.engine.clone(), |_| {});
    service.polish.bind(&polish);
    let engine = &fixture.models.engine;
    let generation = fixture_saved(&service, &storage, engine, KeyAddress::GroqSpeech);
    let status = polish.request(Action::Read, "").unwrap();
    polish
        .use_hosted(
            &service,
            &storage,
            HostedModel::Gpt,
            &status.generation,
            generation,
        )
        .unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    polish.mock_transport(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        let content = json!({"dictation": EDIT}).to_string();
        let reply = json!({"choices": [{"finish_reason": "stop", "message": {
            "role": "assistant", "content": content}}]});
        Box::pin(async move { Ok((reqwest::StatusCode::OK, vec![reply.to_string().into()])) })
    }));
    let mut corrections = 0;
    let mut correct = |change: &str| {
        let ready = polish
            .ready()
            .unwrap_or_else(|| panic!("{change} ended correction"));
        let job = Dispatch {
            markers: Some(Arc::new(AppKeyMetadata(app.clone()))),
            ..Dispatch::fixture()
        };
        let edit = ready.correct_for(TEXT, vec![], Some("en"), job);
        assert!(tauri::async_runtime::block_on(edit).is_some(), "{change}");
        corrections += 1;
        assert_eq!(sent.load(Ordering::SeqCst), corrections, "{change}");
    };
    correct("nothing");
    let consent = |to: &str, model: Option<&str>, locales: [Option<&str>; 2]| {
        let current = storage.read_settings().unwrap();
        json!({
            "revision": current.revision, "from": "local", "to": to, "discardRetries": true,
            "fromLocalModel": current.settings.local_model, "toLocalModel": model,
            "fromAppleSpeechLocale": locales[0], "toAppleSpeechLocale": locales[1],
        })
    };
    let mut to_hosted = consent("hosted", None, [Some("en-GB"), None]);
    to_hosted["providerId"] = json!("groq-whisper-turbo");
    to_hosted["keySaved"] = json!(true);
    // Each change goes through the command the dashboard uses, with a new destination epoch.
    let steps: [(&str, serde_json::Value, serde_json::Value); 6] = [
        (
            "Apple Speech language",
            json!({"appleSpeechLocale": "en-GB"}),
            consent(
                "local",
                Some("apple-speech"),
                [Some("en-US"), Some("en-GB")],
            ),
        ),
        (
            "speech source",
            json!({"transcriptionSource": "hosted"}),
            to_hosted,
        ),
        (
            "Hosted model",
            json!({"providerId": "deepgram-nova-3"}),
            json!(null),
        ),
        (
            "source again",
            json!({"transcriptionSource": "local"}),
            json!(null),
        ),
        (
            "Local model",
            json!({"localModel": LOCAL_MODEL}),
            consent("local", Some(LOCAL_MODEL), [Some("en-GB"), None]),
        ),
        (
            "Parakeet size",
            json!({"localModel": LOCAL_MODEL_Q8}),
            consent("local", Some(LOCAL_MODEL_Q8), [None, None]),
        ),
    ];
    for (epoch, (change, patch, mut consent)) in (1..).zip(steps) {
        let current = storage.read_settings().unwrap();
        if let Some(consent) = consent.as_object_mut() {
            consent.insert("revision".into(), json!(current.revision));
            let model = json!(current.settings.local_model);
            consent.insert("fromLocalModel".into(), model);
        }
        let update = update_settings_with(
            current.revision,
            serde_json::from_value(patch).unwrap(),
            serde_json::from_value(consent).unwrap(),
            fixture.dashboard(),
            || true,
            |_, _| Ok(()),
        );
        tauri::async_runtime::block_on(update).unwrap();
        assert_eq!(engine.epoch(), epoch, "{change}");
        correct(change);
    }
    // The fixture expects Local recordings never to read a key. Only corrections did here.
    let store = app.state::<crate::services::credentials::tests::CountingStore>();
    store.reset_calls();
}

// Keep: when AI Correction is the first to meet a key another program replaced, the dashboard is
// told its status changed. The correction runs outside a command, so it publishes through the app.
#[test]
fn a_replaced_key_met_by_a_correction_tells_the_dashboard_it_is_unchecked() {
    use crate::commands::stt::segments::AppKeyMetadata;
    use crate::providers::keys::KeyAddress;
    use crate::services::credentials::polish::fixture_saved;
    use crate::services::credentials::AccountStore;
    use crate::services::polish::{Action, Dispatch, HostedModel, Polish};
    use crate::storage::KeyStatus;
    use tauri::Listener;
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::synthetic_apple(root.path(), "ok");
    let app = fixture.app.handle();
    let storage = app.state::<EchoStorage>();
    let service = app.state::<crate::services::credentials::CredentialService>();
    let polish = Polish::new(root.path().into(), fixture.models.engine.clone(), |_| {});
    service.polish.bind(&polish);
    let engine = &fixture.models.engine;
    let generation = fixture_saved(&service, &storage, engine, KeyAddress::GroqSpeech);
    let status = polish.request(Action::Read, "").unwrap();
    polish
        .use_hosted(
            &service,
            &storage,
            HostedModel::Gpt,
            &status.generation,
            generation,
        )
        .unwrap();
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    polish.mock_transport(Arc::new(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok((reqwest::StatusCode::FORBIDDEN, vec![])) })
    }));
    let id = ProviderId::GroqWhisperTurbo;
    let key = service.resolve(&storage, id, |_| {}).unwrap();
    service
        .record_status(&storage, key.reference(), KeyStatus::Valid, |_| {})
        .unwrap();
    let speech_status = || {
        let settings = storage.read_settings().unwrap().settings;
        settings.provider_key_statuses[id.account()].clone()
    };
    assert_eq!(speech_status(), "valid");
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = events.clone();
    app.listen("echo-settings-committed", move |event| {
        seen.lock().unwrap().push(event.payload().to_owned());
    });
    let store = app.state::<crate::services::credentials::tests::CountingStore>();
    store
        .write_item("app.echostt.desktop", id.account(), "outside")
        .unwrap();
    // Held here as well. A pass that runs out of time drops its job, and a read that finishes
    // after that saves nothing. A pass that ran out of time before the read is tried again.
    let markers: crate::services::credentials::polish::Markers =
        Arc::new(AppKeyMetadata(app.clone()));
    for _ in 0..20 {
        let Some(ready) = polish.ready() else { break };
        let job = Dispatch {
            markers: Some(markers.clone()),
            ..Dispatch::fixture()
        };
        let edit = ready.correct_for("we heard the the sample", vec![], Some("en"), job);
        assert!(tauri::async_runtime::block_on(edit).is_none());
    }
    assert!(polish.ready().is_none());
    assert_eq!(sent.load(Ordering::SeqCst), 0);
    // The reader saves and publishes after the pass has stopped waiting for it.
    let until = Instant::now() + Duration::from_secs(3);
    while events.lock().unwrap().is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(speech_status(), "unchecked");
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    let revision = storage.read_settings().unwrap().revision;
    let event: serde_json::Value = serde_json::from_str(&events[0]).unwrap();
    assert_eq!(event["revision"], json!(revision));
    assert_eq!(event["changedFields"], json!(["providerKeyStatuses"]));
    store.reset_calls();
}
