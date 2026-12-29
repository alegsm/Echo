use super::super::{capture_event, execute, recover, TranscribeArtifactRequest};
use super::*;
use crate::audio::{
    tests::fixtures::{observe_capture, owner, FakeBackend, FakeInput},
    AudioCapturePolicy, DesktopAudioCapture, StopCapture,
};
use crate::commands::local_models::{stop_local_engine, FileArgs, StopProof};
use crate::commands::storage::settings::update_settings_with;
use crate::services::apple_speech::AppleSpeech;
use crate::services::{
    local_models::{LocalModels, ModelId},
    runtime::EchoRuntime,
    transcription_jobs::AttemptProof,
};
use crate::storage::{
    EchoStorage, SettingsPatch, TranscriptionSource, UsagePurpose, APPLE_MODEL, LOCAL_MODEL,
    LOCAL_MODEL_Q8,
};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tauri::{
    test::{mock_builder, mock_context, noop_assets, MockRuntime},
    Manager,
};

// The process supervisor admits one helper across all runtimes.
static HELPER: Mutex<()> = Mutex::new(());

fn q4_stop(idle_generation: u64) -> FileArgs<StopProof> {
    FileArgs(StopProof {
        model_id: ModelId::Q4,
        idle_generation,
    })
}

pub(super) struct Fixture {
    pub(super) app: tauri::App<MockRuntime>,
    pub(super) overlay: tauri::WebviewWindow<MockRuntime>,
    pub(super) capture: DesktopAudioCapture,
    pub(super) input: FakeInput,
    pub(super) models: Arc<LocalModels>,
    pub(super) partials: Arc<Mutex<Vec<PartialTranscriptEvent>>>,
    /// Told after each of them.
    published: Arc<tokio::sync::Notify>,
    pub(super) db: PathBuf,
}

impl Fixture {
    pub(super) fn new(root: &Path, helper: PathBuf, model: Option<&Path>) -> Self {
        let models = LocalModels::fixture(root.to_owned(), model, helper);
        let db = root.join("history.sqlite3");
        let storage = crate::storage::test_support::initialized(&db);
        storage
            .save_replacement_rules(
                0,
                &serde_json::json!([{"heardAs":"sample","write":"replaced","enabled":true}]),
            )
            .unwrap();
        let partials = Arc::new(Mutex::new(vec![]));
        let sink = partials.clone();
        let published = Arc::<tokio::sync::Notify>::default();
        let tells = published.clone();
        // No credential service is installed. Only the explicit fake can serve Hosted.
        let app = mock_builder()
            .manage(storage)
            .manage(models.clone())
            .manage(TranscriptionJobs::default())
            .manage(CaptureDictations::with_partial_publisher(Arc::new(
                move |e| {
                    sink.lock().unwrap().push(e);
                    tells.notify_one();
                },
            )))
            .manage(EchoRuntime::default())
            .manage(reqwest::Client::new())
            .build(mock_context(noop_assets()))
            .unwrap();
        let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
            .build()
            .unwrap();
        let handle = app.handle().clone();
        let (backend, input) = FakeBackend::continuous();
        let capture = observe_capture(
            backend.with_format(16_000, 1),
            AudioCapturePolicy {
                minimum_capture_duration: Duration::ZERO,
                minimum_sample_count: 0,
                ..Default::default()
            },
            Arc::new(move |event| {
                capture_event(&handle, &event);
                handle
                    .state::<EchoRuntime>()
                    .apply_capture_event(&event)
                    .unwrap();
            }),
        );
        capture.freeze_time();
        app.manage(capture.clone());
        Self {
            app,
            overlay,
            capture,
            input,
            models,
            partials,
            published,
            db,
        }
    }

    pub(super) fn select(&self, source: TranscriptionSource) {
        let storage = self.app.state::<EchoStorage>();
        storage
            .update_settings(
                storage.read_settings().unwrap().revision,
                SettingsPatch {
                    transcription_source: Some(source),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    pub(super) async fn record(
        &self,
        id: &str,
        samples: &[f32],
        automatic: bool,
    ) -> TranscribeArtifactRequest {
        self.record_with_source(id, samples, automatic, TranscriptionSource::Local)
            .await
    }

    async fn record_with_source(
        &self,
        id: &str,
        samples: &[f32],
        automatic: bool,
        source: TranscriptionSource,
    ) -> TranscribeArtifactRequest {
        self.select(source);
        let session = crate::commands::audio_capture::start_fixture_capture(&self.overlay, id)
            .await
            .unwrap();
        self.select(match source {
            TranscriptionSource::Hosted => TranscriptionSource::Local,
            TranscriptionSource::Local => TranscriptionSource::Hosted,
        });
        self.feed(session, samples, automatic).await
    }

    pub(super) fn guard_hosted(&self) {
        use crate::services::credentials::{tests::CountingStore, CredentialService};
        let credentials = CountingStore::default();
        self.app.manage(CredentialService::new(credentials.clone()));
        self.app.manage(credentials);
        let hosted = Arc::new(FakeProvider::default());
        self.app.manage(hosted.clone() as Arc<dyn SegmentProvider>);
        self.app.manage(hosted);
    }

    fn dashboard(&self) -> tauri::WebviewWindow<MockRuntime> {
        self.app.get_webview_window("dashboard").unwrap_or_else(|| {
            tauri::WebviewWindowBuilder::new(&self.app, "dashboard", Default::default())
                .build()
                .unwrap()
        })
    }

    async fn switch_parakeet(&self, model: &str) -> Result<(), String> {
        let current = self.app.state::<EchoStorage>().read_settings().unwrap();
        let consent =
            (current.settings.transcription_source == TranscriptionSource::Local).then(|| {
                serde_json::from_value(json!({
                    "revision":current.revision, "from":"local","to":"local","discardRetries":true,
                    "fromLocalModel":current.settings.local_model,"toLocalModel":model
                }))
                .unwrap()
            });
        update_settings_with(
            current.revision,
            serde_json::from_value(json!({"transcriptionSource":"local","localModel":model}))
                .unwrap(),
            consent,
            self.dashboard(),
            || true,
            |_, _| Ok(()),
        )
        .await
        .map(|_| ())
    }

    async fn record_selected(
        &self,
        id: &str,
        samples: &[f32],
        automatic: bool,
    ) -> TranscribeArtifactRequest {
        let session = crate::commands::audio_capture::start_fixture_capture(&self.overlay, id)
            .await
            .unwrap();
        self.feed(session, samples, automatic).await
    }

    async fn feed(
        &self,
        session: crate::audio::CaptureSessionMetadata,
        samples: &[f32],
        automatic: bool,
    ) -> TranscribeArtifactRequest {
        let id = session.intent_id.as_str();
        let before = self.capture.snapshot().unwrap().callback_count;
        for chunk in samples.chunks(320) {
            self.input.feed_samples(&self.capture, chunk);
        }
        assert_eq!(
            self.capture.snapshot().unwrap().callback_count - before,
            samples.len().div_ceil(320) as u64
        );
        if automatic {
            // A ten-minute synthetic jump must not age a snapshot lease
            // between the actor's lease and read commands.
            let entry = self
                .app
                .state::<CaptureDictations>()
                .entries
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .unwrap();
            let _read = entry.reads.lock().await;
            self.capture.advance_time(Duration::from_secs(600));
            assert_eq!(
                self.capture.snapshot().unwrap().phase,
                crate::audio::CapturePhase::Idle
            );
        }
        let meta = self
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: id.into(),
                session_id: session.session_id,
            })
            .unwrap();
        TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            intent_id: meta.intent_id,
            session_id: meta.session_id,
        }
    }

    pub(super) fn check(
        &self,
        req: &TranscribeArtifactRequest,
        result: &crate::commands::stt::TranscribeArtifactResult,
        cold: bool,
    ) {
        self.check_local(req, result, cold, LOCAL_MODEL, None);
    }

    fn check_local(
        &self,
        req: &TranscribeArtifactRequest,
        result: &crate::commands::stt::TranscribeArtifactResult,
        cold: bool,
        model: &str,
        locale: Option<&str>,
    ) {
        let record = &result.transcript;
        assert!(result.persistence.saved && !record.text.trim().is_empty());
        assert_eq!(record.provider_id, "local");
        assert_eq!(record.provider_model.as_deref(), Some(model));
        assert_eq!(record.language.as_deref(), locale);
        assert!(record.prompt.is_none() && record.timings.provider_ms.is_none());
        let jobs = self.app.state::<TranscriptionJobs>();
        let proof = AttemptProof {
            intent_id: req.intent_id.clone(),
            session_id: req.session_id.clone(),
            artifact_id: req.artifact_id.clone(),
            transcript_id: record.id.clone(),
        };
        let claim = || jobs.claim_delivery("overlay", &proof, &record.text, (true, true));
        assert!(claim().unwrap().live());
        assert!(claim().is_none());
        let reopened = crate::storage::test_support::initialized(&self.db);
        assert!(reopened
            .read_settings()
            .unwrap()
            .settings
            .provider_key_statuses
            .is_empty());
        assert!(reopened.get_transcript(&record.id).unwrap().unwrap().record == *record);
        let count: i64 = rusqlite::Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM transcript_stages WHERE transcript_id=?1 AND ms>0",
                [&record.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, if cold { 2 } else { 1 });
        jobs.complete_delivery("overlay", &req.intent_id).unwrap();
        assert_eq!(self.capture.snapshot().unwrap().artifact_count, 0);
    }
}

impl Fixture {
    async fn interrupt(&self, id: &str, audio: &[f32]) -> (TranscribeArtifactRequest, String) {
        let session = crate::commands::audio_capture::start_fixture_capture(&self.overlay, id)
            .await
            .unwrap();
        for chunk in audio.chunks(320) {
            self.input.feed_samples(&self.capture, chunk);
        }
        self.input
            .notify(&self.capture, [cpal::ErrorKind::DeviceNotAvailable]);
        let meta = self
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: id.into(),
                session_id: session.session_id,
            })
            .unwrap();
        assert!(meta.interrupted);
        let offer = self.app.state::<CaptureDictations>().offer(&meta).unwrap();
        assert!((1..=60000).contains(&offer.expires_in_ms));
        let request = TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            intent_id: meta.intent_id,
            session_id: meta.session_id,
        };
        (request, offer.token)
    }

    fn check_history_only(
        &self,
        req: &TranscribeArtifactRequest,
        result: &crate::commands::stt::TranscribeArtifactResult,
    ) {
        assert!(result.persistence.saved);
        assert_eq!(result.transcript.insertion_mode, "manual");
        let jobs = self.app.state::<TranscriptionJobs>();
        let proof = AttemptProof {
            intent_id: req.intent_id.clone(),
            session_id: req.session_id.clone(),
            artifact_id: req.artifact_id.clone(),
            transcript_id: result.transcript.id.clone(),
        };
        assert!(jobs
            .claim_delivery("overlay", &proof, &result.transcript.text, (true, true))
            .is_none());
        assert!(jobs
            .delivery_revision(
                "overlay",
                &req.session_id,
                &req.intent_id,
                &result.transcript.id
            )
            .is_err());
        let reopened = crate::storage::test_support::initialized(&self.db);
        assert_eq!(reopened.list_history(10, None).unwrap().total_count, 1);
        assert!(
            reopened
                .get_transcript(&result.transcript.id)
                .unwrap()
                .unwrap()
                .record
                == result.transcript
        );
        assert!(result.snapshot.snapshot.last_transcript.is_none());
        assert_eq!(self.capture.snapshot().unwrap().artifact_count, 0);
    }
}

#[test]
fn interrupted_hosted_requires_consent_and_retires_unanswered_audio() {
    use crate::commands::stt::{segments::interrupted_action, InterruptionAction::*};
    use crate::services::runtime::Activity;
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), root.path().join("unused"), None);
        let app = fixture.app.handle();
        let provider = Arc::new(FakeProvider::default());
        app.manage(provider.clone() as Arc<dyn SegmentProvider>);
        let dictations = app.state::<CaptureDictations>();
        *dictations.test_deadlines.lock().unwrap() = Some(TestDeadlines::default());
        let runtime = app.state::<EchoRuntime>();
        let overlay = owner("overlay");
        for mode in ["discard", "expiry", "recover"] {
            let (req, token) = fixture.interrupt(mode, &[0.2; 16000]).await;
            assert_eq!(runtime.activity().unwrap(), Activity::Running);
            assert!(execute(app, &overlay, req.clone()).await.is_err());
            assert!(
                interrupted_action(app, &owner("dashboard"), req.clone(), &token, Recover)
                    .await
                    .is_err()
            );
            assert!(
                interrupted_action(app, &overlay, req.clone(), "stale", Discard)
                    .await
                    .is_err()
            );
            assert_eq!(provider.preflights.load(Ordering::SeqCst), 0);
            if mode == "expiry" {
                dictations.advance_deadlines(Duration::from_secs(60)).await;
            } else {
                let result = interrupted_action(
                    app,
                    &overlay,
                    req.clone(),
                    &token,
                    if mode == "discard" { Discard } else { Recover },
                )
                .await
                .unwrap();
                if mode == "recover" {
                    fixture.check_history_only(&req, &result.unwrap());
                    assert_eq!(provider.calls.lock().unwrap().len(), 1);
                } else {
                    assert!(result.is_none());
                }
            }
            assert!(interrupted_action(app, &overlay, req, &token, Recover)
                .await
                .is_err());
            wait_until(|| fixture.capture.snapshot().unwrap().artifact_count == 0).await;
            assert!(matches!(runtime.activity().unwrap(), Activity::Quiet(_)));
        }
    });
}

#[test]
fn interrupted_isolation_preserves_preview_and_submits_the_filtered_tail_once() {
    use crate::commands::stt::{segments::interrupted_action, InterruptionAction};
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), root.path().join("unused"), None);
        enable_isolation(&fixture);
        let app = fixture.app.handle();
        let provider = Arc::new(FakeProvider::default());
        app.manage(provider.clone() as Arc<dyn SegmentProvider>);
        let session = crate::commands::audio_capture::start_fixture_capture(
            &fixture.overlay,
            "interrupted-isolation",
        )
        .await
        .unwrap();
        let speech = (0..16_000).map(crate::audio::vowel).collect::<Vec<_>>();
        for chunk in speech.chunks(320).chain(vec![0.; 64_000].chunks(320)) {
            fixture.input.feed_samples(&fixture.capture, chunk);
        }
        wait_until(|| !fixture.partials.lock().unwrap().is_empty()).await;
        let sequence = fixture.partials.lock().unwrap()[0].job_sequence;
        for chunk in speech.chunks(320) {
            fixture.input.feed_samples(&fixture.capture, chunk);
        }
        fixture
            .input
            .notify(&fixture.capture, [cpal::ErrorKind::StreamInvalidated]);
        let meta = fixture
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: session.intent_id,
                session_id: session.session_id,
            })
            .unwrap();
        let offer = app.state::<CaptureDictations>().offer(&meta).unwrap();
        let req = TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            session_id: meta.session_id,
            intent_id: meta.intent_id,
        };
        let bundle = captured_bundle(&fixture, &req, true);
        assert_eq!(bundle.metadata.duration_ms, 6000);
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        let result = interrupted_action(
            app,
            &owner("overlay"),
            req.clone(),
            &offer.token,
            InterruptionAction::Recover,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.job_sequence, sequence);
        let sent = provider.protected_audio.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1] == *bundle.segments.last().unwrap().bytes.as_ref().unwrap());
        fixture.check_history_only(&req, &result);
    });
}

#[test]
fn interrupted_parakeet_yields_to_a_new_recording_then_resumes_the_same_run() {
    use crate::commands::stt::{segments::interrupted_action, InterruptionAction};
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, &words_by_length());
        let fixture = Fixture::new(root.path(), helper, None);
        fixture.select(TranscriptionSource::Local);
        let app = fixture.app.handle();
        let overlay = owner("overlay");
        let speech = [vec![0.2; 32000], vec![0.; 8000], vec![0.2; 16000]].concat();
        let (req, token) = fixture.interrupt("lost", &speech).await;
        let next = fixture.record_selected("next", &[0.2; 24000], false).await;
        let ordinary = execute(app, &overlay, next.clone()).await.unwrap();
        let result = interrupted_action(
            app,
            &overlay,
            req.clone(),
            &token,
            InterruptionAction::Recover,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.persistence.saved);
        // The pieces run in any order, but their words follow the speech.
        assert_eq!(ordinary.transcript.text, "replaced new");
        assert_eq!(result.transcript.text, "replaced one replaced two");
        assert!(app
            .state::<TranscriptionJobs>()
            .delivery_revision(
                "overlay",
                &req.session_id,
                &req.intent_id,
                &result.transcript.id
            )
            .is_err());
        assert_eq!(
            result.snapshot.snapshot.last_transcript.unwrap().id,
            ordinary.transcript.id
        );
        let reopened = crate::storage::test_support::initialized(&fixture.db);
        for saved in [&ordinary.transcript, &result.transcript] {
            assert!(reopened.get_transcript(&saved.id).unwrap().unwrap().record == *saved);
            assert_eq!(saved_usage(&fixture.db, &saved.id).0, "complete unknown");
        }
        // The interrupted recording counts each of its pieces once, and the recording made meanwhile
        // on the same helper has only its own.
        let run = |saved: &crate::storage::TranscriptRecord, samples| {
            let id = &saved.id;
            format!("{id} speech local {LOCAL_MODEL} local segment succeeded free submitted_samples_16khz {samples} measured")
        };
        assert_eq!(
            all_saved_attempts(&fixture.db),
            sorted([
                run(&ordinary.transcript, 24_000),
                run(&result.transcript, 40_000),
                run(&result.transcript, 16_000),
            ])
        );
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            2
        );
    });
}

#[test]
fn interrupted_local_retry_and_apple_persist_without_delivery() {
    use crate::commands::stt::{segments::interrupted_action, InterruptionAction};
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for apple in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let helper = root.path().join("fixture");
            let fixture = if apple {
                Fixture::synthetic_apple(root.path(), "ok")
            } else {
                script(
                    &helper,
                    r"printf 'EIPC\002\000\001\200\000\000\000\000'
read_frame
printf 'broken-frame'",
                );
                let fixture = Fixture::new(root.path(), helper.clone(), None);
                fixture.select(TranscriptionSource::Local);
                fixture
            };
            let app = fixture.app.handle();
            let overlay = owner("overlay");
            let (req, token) = fixture.interrupt("lost", &[0.2; 16000]).await;
            let outcome = interrupted_action(
                app,
                &overlay,
                req.clone(),
                &token,
                InterruptionAction::Recover,
            )
            .await;
            let result = if apple {
                let result = outcome.unwrap().unwrap();
                assert_eq!(result.transcript.language.as_deref(), Some("en-US"));
                result
            } else {
                let proof = outcome.unwrap_err().recovery.unwrap();
                script(&helper, SUCCESS);
                recover(app, &overlay, req.clone(), &proof.token, false)
                    .await
                    .unwrap()
                    .unwrap()
            };
            fixture.check_history_only(&req, &result);
            // The RUN that failed before the retry stays with the recording.
            let run = |outcome| {
                let model = if apple { APPLE_MODEL } else { LOCAL_MODEL };
                format!("{model} segment {outcome} 16000")
            };
            let mut runs = vec![run("succeeded")];
            if !apple {
                runs.insert(0, run("failed"));
            }
            assert_eq!(
                saved_usage(&fixture.db, &result.transcript.id),
                ("complete unknown".into(), runs)
            );
        }
    });
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.state::<CaptureDictations>().cancel_all();
        self.capture.shutdown();
        self.models.shutdown();
        if let Some(speech) = self.app.try_state::<AppleSpeech>() {
            speech.shutdown();
        }
        if std::thread::panicking() {
            return;
        }
        if let Some(hosted) = self.app.try_state::<Arc<FakeProvider>>() {
            assert!(hosted.calls.lock().unwrap().is_empty());
            assert_eq!(hosted.preflights.load(Ordering::SeqCst), 0);
            assert!(hosted.pair_calls.lock().unwrap().is_empty());
            assert!(hosted.whole_calls.lock().unwrap().is_empty());
            assert!(self
                .app
                .state::<crate::services::credentials::tests::CountingStore>()
                .calls()
                .is_empty());
        }
    }
}

/// The outcome and samples of every RUN noted so far.
fn runs(usage: &RecordingUsage) -> Vec<String> {
    let record = crate::storage::test_support::transcript("any", "2026-01-01T00:00:00Z");
    let attempts = usage.snapshot(&record, false, None).attempts;
    (attempts.iter())
        .map(|run| format!("{} {}", run.outcome, run.samples.unwrap()))
        .collect()
}

pub(super) fn script(path: &Path, body: &str) {
    let source = format!(
        r#"#!/bin/sh
read_frame() {{
    set -- $(/bin/dd bs=1 count=12 2>/dev/null | /usr/bin/od -An -tu4)
    [ "$#" -eq 3 ] || exit 0
    frame_op=$2
    frame_size=$3
    [ "$3" = 0 ] || /usr/bin/head -c "$3" >/dev/null || exit 1
}}
read_frame
{}
"#,
        body
    );
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

pub(super) const SUCCESS: &str = r#"
printf 'EIPC\002\000\001\200\000\000\000\000'
while read_frame; do
    if [ "$frame_op" = 196610 ]; then
        printf 'EIPC\002\000\004\200\000\000\000\000'
        continue
    fi
    printf 'EIPC\002\000\002\200\006\000\000\000sample'
done"#;

/// [`SUCCESS`] with words that tell which piece they answer: the 40,000 samples that open the
/// interrupted recording, the 16,000 that end it, or the 24,000 of the recording made meanwhile.
fn words_by_length() -> String {
    SUCCESS.replace(
        r"printf 'EIPC\002\000\002\200\006\000\000\000sample'",
        r#"case "$frame_size" in
        80000) words='sample one' ;;
        32000) words='sample two' ;;
        48000) words='sample new' ;;
        *) exit 1 ;;
    esac
    printf 'EIPC\002\000\002\200\012\000\000\000%s' "$words""#,
    )
}

/// Every attempt in the whole History with its entry and each of its quantities. Pieces of a
/// recording reach the engine in any order, so the rows come `sorted`, with every duplicate.
fn all_saved_attempts(db: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(db).unwrap();
    let mut query = db
        .prepare(
            "SELECT transcript_id||' '||stage||' '||provider||' '||model||' '||mode||' '||purpose
                    ||' '||outcome||' '||charge_state||' '||kind||' '||value||' '||source
             FROM transcript_usage_attempts
             LEFT JOIN transcript_usage_units USING(transcript_id,attempt_id)",
        )
        .unwrap();
    let rows = query.query_map([], |row| row.get(0)).unwrap();
    sorted(rows.map(Result::unwrap))
}

#[test]
fn q8_retry_and_warm_captures_keep_frozen_provenance_through_delivery() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, "exit 1");
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let app = fixture.app.handle();
        let overlay = owner("overlay");
        let short = vec![0.2; 16000];
        // Every piece is longer than the one before it.
        let piece = |n: usize| [vec![0.2; 32000 + 320 * n], vec![0.; 8000]].concat();
        let long: Vec<f32> = (0..25).flat_map(piece).collect();
        fixture.guard_hosted();
        fixture.switch_parakeet(LOCAL_MODEL_Q8).await.unwrap();
        let req = fixture.record_selected("short", &short, false).await;
        let error = execute(app, &overlay, req.clone()).await.unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        let token = error.recovery.unwrap().token;
        let storage = app.state::<EchoStorage>();
        assert_eq!(storage.list_history(10, None).unwrap().total_count, 0);
        assert_eq!(fixture.models.engine.status().state, "failed");
        assert!(fixture.models.engine.status().model_id.is_none());
        assert!(fixture.partials.lock().unwrap().is_empty());
        // The helper writes down the operation and size of every frame it reads after OPEN.
        let trace = root.path().join("trace");
        let note = format!(
            "while read_frame; do\n    echo \"$frame_op $frame_size\" >> '{}'",
            trace.display()
        );
        script(&helper, &SUCCESS.replace("while read_frame; do", &note));

        // Stopping a different resident must not release the pending Q8 retry pin.
        use crate::services::local_models::{Action, Error};
        let engine = &fixture.models.engine;
        let spare =
            crate::services::local_engine::Engine::start(fixture.models.reserve(ModelId::Q4));
        spare.finish().await.unwrap();
        drop(spare);
        let dashboard = fixture.dashboard();
        stop_local_engine(dashboard, q4_stop(engine.status().idle_generation.unwrap()))
            .await
            .unwrap();
        let request = |action| {
            fixture
                .models
                .request(ModelId::Q8, action, Arc::new(|_| {}))
        };
        let status = serde_json::to_value(request(Action::Read).unwrap()).unwrap();
        let remove = || {
            request(Action::Remove(
                status["status"]["generation"].as_str().unwrap().into(),
            ))
        };
        assert_eq!(remove().unwrap_err(), Error::Busy);
        let result = recover(app, &overlay, req.clone(), &token, false)
            .await
            .unwrap()
            .unwrap();
        fixture.check_local(&req, &result, true, LOCAL_MODEL_Q8, None);
        // The first helper ended before it opened the model, so only the retry sent audio.
        assert_eq!(
            saved_usage(&fixture.db, &result.transcript.id),
            (
                "complete unknown".into(),
                vec![format!("{LOCAL_MODEL_Q8} segment succeeded 16000")]
            )
        );
        assert!(result.transcript.text.contains("replaced"));
        assert!(recover(app, &overlay, req, &token, false).await.is_err());
        for (id, audio, automatic) in [
            ("long", &long[..], false),
            ("automatic", &long[40_000..], true),
        ] {
            fixture.partials.lock().unwrap().clear();
            fs::remove_file(&trace).unwrap();
            let req = fixture.record_selected(id, audio, automatic).await;
            let result = execute(app, &overlay, req.clone()).await.unwrap();
            fixture.check_local(&req, &result, false, LOCAL_MODEL_Q8, None);
            // The entry has one attempt for each RUN of its own recording, in the order the helper
            // read them. A RUN holds only 16-bit samples, and RESET ends the recording.
            let trace = fs::read_to_string(&trace).unwrap();
            assert_ne!(trace.lines().next(), trace.lines().nth(1));
            let (sent, reset) = trace.trim_end().rsplit_once('\n').unwrap();
            assert_eq!(reset, "196610 0");
            let sent = sent.lines().map(|frame| {
                let bytes: usize = frame.strip_prefix("131074 ").unwrap().parse().unwrap();
                format!("{LOCAL_MODEL_Q8} segment succeeded {}", bytes / 2)
            });
            assert_eq!(
                saved_usage(&fixture.db, &result.transcript.id),
                ("complete unknown".into(), sent.collect())
            );
            assert!(result.transcript.duration_ms > 60000);
            assert!(result.transcript.text.contains("replaced"));
            let events = fixture.partials.lock().unwrap();
            assert!(events.len() >= 2);
            assert!(events.windows(2).all(|p| p[0].ordinal <= p[1].ordinal));
            assert!(events.iter().any(|p| p.text.contains("replaced")));
        }
        assert_eq!(storage.list_history(10, None).unwrap().total_count, 3);
        assert_eq!(remove().unwrap_err(), Error::Busy);
        engine.shutdown().unwrap();
        assert_eq!(engine.status().state, "stopped");
        assert!(engine.status().model_id.is_none());
        remove().unwrap();
    });
}

#[test]
fn local_capture_recovers_only_with_original_proof_and_route() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let app = fixture.app.handle();
        let overlay = owner("overlay");
        let samples = [vec![0.2; 32000], vec![0.; 8000]].concat().repeat(3);
        script(&helper, "printf 'broken-frame'");
        let req = fixture.record("recover", &samples, false).await;
        let error = execute(app, &overlay, req.clone())
            .await
            .map(|_| ())
            .expect_err("expected refusal");
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        let proof = error.recovery.unwrap();
        assert!(proof.expires_in_ms > 0 && proof.expires_in_ms <= 60000);
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 1);
        assert!(fixture.partials.lock().unwrap().is_empty());
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            0
        );
        assert!(execute(app, &overlay, req.clone()).await.is_err());
        assert!(
            recover(app, &owner("dashboard"), req.clone(), &proof.token, false)
                .await
                .is_err()
        );
        assert!(recover(app, &overlay, req.clone(), "foreign", true)
            .await
            .is_err());
        // Stop holds admission while collecting the helper. It must not consume the retry.
        let stopping = fixture.models.engine.transition().unwrap();
        let busy = recover(app, &overlay, req.clone(), &proof.token, false)
            .await
            .expect_err("retry must wait for Stop");
        assert_eq!(busy.code, SttJobErrorCode::ArtifactBusy);
        assert_eq!(busy.stage, SttJobStage::Local);
        assert!(busy.retryable);
        drop(stopping);
        app.state::<EchoStorage>()
            .save_replacement_rules(1, &serde_json::json!([]))
            .unwrap();
        script(&helper, SUCCESS);
        let result = recover(app, &overlay, req.clone(), &proof.token, false)
            .await
            .unwrap()
            .unwrap();
        fixture.check(&req, &result, true);
        assert!(result.transcript.text.contains("replaced"));
        assert!(fixture
            .partials
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.text.contains("replaced")));
        assert!(recover(app, &overlay, req.clone(), &proof.token, false)
            .await
            .is_err());
        script(&helper, "exit 1");
        let req = fixture.record("dismiss", &samples, true).await;
        let error = execute(app, &overlay, req.clone())
            .await
            .map(|_| ())
            .expect_err("expected refusal");
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        let token = error.recovery.unwrap().token;
        recover(app, &overlay, req.clone(), &token, true)
            .await
            .unwrap();
        assert!(recover(app, &overlay, req, &token, false).await.is_err());
        wait_until(|| fixture.capture.snapshot().unwrap().artifact_count == 0).await;

        // A reply followed by a corrupt RUN cannot commit partial text.
        script(
            &helper,
            r#"printf 'EIPC\002\000\001\200\000\000\000\000'
read_frame
printf 'EIPC\002\000\002\200\006\000\000\000sample'
read_frame
printf 'EIPC\002\000\002\200\001\000\001\000'"#,
        );
        let req = fixture.record("mid", &samples, false).await;
        let error = execute(app, &overlay, req.clone())
            .await
            .map(|_| ())
            .expect_err("expected refusal");
        let token = error.recovery.unwrap().token;
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            1
        );
        fixture.capture.advance_time(Duration::from_secs(61));
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
        assert!(recover(app, &overlay, req, &token, false).await.is_err());

        // Hold a cold OPEN while a second recording reaches a recoverable busy failure.
        script(&helper, "exec /bin/sleep 30");
        let held = fixture.record("waiting", &samples, false).await;
        let busy = fixture.record("busy", &samples, false).await;
        let error = execute(app, &overlay, busy.clone())
            .await
            .map(|_| ())
            .expect_err("expected busy");
        let token = error.recovery.unwrap().token;
        app.state::<CaptureDictations>().cancel_all();
        app.state::<TranscriptionJobs>()
            .cancel_owner("overlay")
            .unwrap();
        fixture.models.engine.unload(None).ok();
        assert!(execute(app, &overlay, held).await.is_err());
        assert!(recover(app, &overlay, busy, &token, false).await.is_err());
        wait_until(|| fixture.capture.snapshot().unwrap().artifact_count == 0).await;
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            1
        );

        // A refused transaction still supplies exactly one delivery authorization.
        script(&helper, SUCCESS);
        let req = fixture.record("unsaved", &samples, false).await;
        rusqlite::Connection::open(&fixture.db).unwrap().execute_batch(
            "CREATE TRIGGER fail_history BEFORE INSERT ON transcripts BEGIN SELECT RAISE(ABORT,'fixture'); END;"
        ).unwrap();
        let completed = execute(app, &overlay, req.clone()).await.unwrap();
        assert!(!completed.persistence.saved && !completed.transcript.text.is_empty());
        assert_eq!(
            saved_usage(&fixture.db, &completed.transcript.id),
            Default::default()
        );
        let proof = AttemptProof {
            intent_id: req.intent_id,
            session_id: req.session_id,
            artifact_id: req.artifact_id,
            transcript_id: completed.transcript.id,
        };
        let jobs = app.state::<TranscriptionJobs>();
        let claim =
            || jobs.claim_delivery("overlay", &proof, &completed.transcript.text, (true, true));
        assert!(claim().unwrap().live());
        assert!(claim().is_none());
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            1
        );
    });
}

#[test]
#[ignore = "requires the production helper, pinned Q4 model and framed public PCM fixture"]
fn installed_q4_public_capture() {
    let _exclusive = HELPER.lock().unwrap();
    let helper = PathBuf::from(std::env::var_os("ECHO_TEST_HELPER").expect("ECHO_TEST_HELPER"));
    let model = PathBuf::from(std::env::var_os("ECHO_TEST_Q4").expect("ECHO_TEST_Q4"));
    let pieces = public_pcm();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), helper, Some(&model));
        let mut first = None;
        for (intent, samples, auto) in [
            ("short", pieces.clone(), false),
            ("silence", vec![0.; 7 * 16000], false),
            ("different", pieces[7 * 16000..].to_vec(), false),
            ("long", pieces.repeat(5), false),
            ("automatic", pieces.repeat(5), true),
        ] {
            fixture.partials.lock().unwrap().clear();
            if intent == "silence" {
                // Capture rejects all-zero input before sealing. Exercise the
                // same warm worker directly to prove silence at the RUN boundary.
                let engine = crate::services::local_engine::Engine::start(
                    fixture.models.reserve(ModelId::Q4),
                );
                let audio = crate::audio::encode_wav(&samples, 16000, 1);
                let text = engine.run(audio.into(), Arc::new(|| true)).await.unwrap();
                assert!(text.is_empty());
                engine.finish().await.unwrap();
                assert!(engine.stages().load_ms.is_none());
                assert!(fixture.partials.lock().unwrap().is_empty());
                assert_eq!(fixture.models.engine.status().state, "idle");
                continue;
            }
            let req = fixture.record(intent, &samples, auto).await;
            let result = execute(fixture.app.handle(), &owner("overlay"), req.clone())
                .await
                .unwrap();
            assert_eq!(
                result.transcript.duration_ms >= 60000,
                samples.len() > 60 * 16000
            );
            if intent == "short" {
                first = Some(result.transcript.text.clone());
            } else if intent == "different" {
                assert!(first.as_ref() != Some(&result.transcript.text));
            }
            if intent != "different" {
                assert!(!fixture.partials.lock().unwrap().is_empty());
            }
            fixture.check(&req, &result, intent == "short");
        }
        let dashboard = fixture.dashboard();
        let generation = fixture.models.engine.status().idle_generation.unwrap();
        let start = Instant::now();
        let status = stop_local_engine(dashboard, q4_stop(generation))
            .await
            .unwrap();
        assert_eq!(status.state, "stopped");
        assert!(status.footprint_bytes.is_none());
        eprintln!("Q4 Stop through collection: {:?}", start.elapsed());

        let supervisor = &fixture.models.engine;
        for expiry in [true, false] {
            let engine =
                crate::services::local_engine::Engine::start(fixture.models.reserve(ModelId::Q4));
            let audio = crate::audio::encode_wav(&pieces, 16000, 1);
            assert!(!engine
                .run(audio.into(), Arc::new(|| true))
                .await
                .unwrap()
                .is_empty());
            engine.finish().await.unwrap();
            assert!(engine.stages().load_ms.is_some());
            drop(engine);
            let start = Instant::now();
            if expiry {
                supervisor.advance_time(Duration::from_secs(600));
                wait_until(|| supervisor.status().state == "stopped").await;
                eprintln!("Q4 idle expiry through collection: {:?}", start.elapsed());
            } else {
                supervisor.shutdown().unwrap();
                eprintln!("Q4 shutdown through collection: {:?}", start.elapsed());
            }
            assert_eq!(supervisor.status().state, "stopped");
            assert!(supervisor.status().footprint_bytes.is_none());
        }
    });
}

impl Fixture {
    async fn hold_hosted(
        &self,
    ) -> (
        TranscribeArtifactRequest,
        Arc<FakeProvider>,
        std::sync::mpsc::Sender<()>,
        tauri::async_runtime::JoinHandle<
            Result<crate::commands::stt::TranscribeArtifactResult, SttJobError>,
        >,
    ) {
        let (release, wait) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            release: Some(Arc::new(Mutex::new(wait))),
            release_ordinals: Some(vec![crate::audio::encode_wav(&[0.25; 8000], 16000, 1)[44]]),
            delay_ms: Some(0),
            wav_ordinals: true,
            ..Default::default()
        });
        self.app
            .manage(provider.clone() as Arc<dyn SegmentProvider>);
        let hosted = self
            .record_with_source("hosted", &[0.25; 8000], false, TranscriptionSource::Hosted)
            .await;
        let handle = self.app.handle().clone();
        let request = hosted.clone();
        let task = tauri::async_runtime::spawn(async move {
            execute(&handle, &owner("overlay"), request).await
        });
        wait_until(|| provider.active.load(Ordering::SeqCst) == 1).await;
        (hosted, provider, release, task)
    }
}

#[test]
fn saturation_discards_only_the_refused_seal_and_releases_the_helper() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, SUCCESS);
        let fixture = Fixture::new(root.path(), helper, None);
        let app = fixture.app.handle();
        let overlay = owner("overlay");
        let model_refs = Arc::strong_count(&fixture.models);
        let (held, provider, release, task) = fixture.hold_hosted().await;
        // One leased job and five unclaimed seals fill the registry. Older
        // unleased audio is evicted independently from the four-entry cache.
        let mut pending = Vec::new();
        for i in 1..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            fixture.capture.advance_time(Duration::from_millis(1));
            pending.push(
                fixture
                    .record_with_source(
                        &format!("waiting-{i}"),
                        &[0.25; 8000],
                        false,
                        TranscriptionSource::Hosted,
                    )
                    .await,
            );
        }
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 4);
        let rejected = fixture.record("refused", &[0.2; 16000], false).await;
        assert!(fixture
            .capture
            .lease_artifact(overlay.clone(), rejected.artifact_id.clone())
            .is_err());
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 3);
        // Replaying stop after automatic completion still returns the identity,
        // so the overlay can obtain the admission error without leasing audio.
        let replay = StopCapture {
            owner: overlay.clone(),
            intent_id: rejected.intent_id.clone(),
            session_id: rejected.session_id.clone(),
        };
        assert_eq!(
            fixture.capture.stop(replay.clone()).unwrap().artifact_id,
            rejected.artifact_id
        );
        wait_until(|| Arc::strong_count(&fixture.models) == model_refs).await;
        let mut forged = rejected.clone();
        forged.session_id = held.session_id.clone();
        assert_eq!(
            execute(app, &overlay, forged).await.unwrap_err().code,
            SttJobErrorCode::InvalidJob
        );
        assert_eq!(
            execute(app, &owner("dashboard"), rejected.clone())
                .await
                .unwrap_err()
                .code,
            SttJobErrorCode::InvalidJob
        );
        // A different session reusing the held intent must lose only its own audio.
        let collision = fixture.record(&held.intent_id, &[0.2; 16000], false).await;
        assert_eq!(
            execute(app, &overlay, collision.clone())
                .await
                .unwrap_err()
                .code,
            SttJobErrorCode::InvalidJob
        );
        assert!(fixture
            .capture
            .lease_artifact(overlay.clone(), collision.artifact_id)
            .is_err());
        wait_until(|| Arc::strong_count(&fixture.models) == model_refs).await;
        app.state::<CaptureDictations>()
            .cancel_session(&held.intent_id, Some(&collision.session_id));
        assert_eq!(
            execute(app, &overlay, pending.remove(0))
                .await
                .unwrap_err()
                .code,
            SttJobErrorCode::ArtifactExpired
        );
        assert_eq!(
            execute(app, &overlay, rejected.clone())
                .await
                .unwrap_err()
                .code,
            SttJobErrorCode::TooManyJobs
        );
        let next = fixture.record("next", &[0.2; 16000], false).await;
        let local = execute(app, &overlay, next).await.unwrap();
        assert_eq!(local.transcript.provider_id, "local");
        release.send(()).unwrap();
        assert!(task.await.unwrap().unwrap().persistence.saved);
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        assert!(app
            .state::<CaptureDictations>()
            .lookup(&overlay, pending.last().unwrap(), None)
            .is_ok());
        fixture.capture.advance_time(Duration::from_secs(61));
        assert!(fixture.capture.stop(replay).is_err());
        assert_eq!(
            execute(app, &overlay, rejected).await.unwrap_err().code,
            SttJobErrorCode::InvalidJob
        );
    });
}

#[test]
fn overlapping_sources_finish_in_reverse_and_authorize_only_their_own_delivery() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        // Accept just one second of mono PCM. The Hosted capture is half as long.
        script(
            &helper,
            r#"
printf 'EIPC\002\000\001\200\000\000\000\000'
read_frame
[ "$frame_op" = 131074 ] && [ "$frame_size" = 32000 ] || exit 1
printf 'EIPC\002\000\002\200\006\000\000\000sample'
read_frame
[ "$frame_op" = 196610 ] || exit 1
printf 'EIPC\002\000\004\200\000\000\000\000'
read_frame
exit 1"#,
        );
        let fixture = Fixture::new(root.path(), helper, None);
        let app = fixture.app.handle();
        let (first, provider, release, task) = fixture.hold_hosted().await;
        let storage = app.state::<EchoStorage>();
        storage
            .update_settings(
                storage.read_settings().unwrap().revision,
                SettingsPatch {
                    restore_clipboard: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        let second = fixture.record("local", &[0.2; 16000], false).await;
        let local = execute(app, &owner("overlay"), second.clone())
            .await
            .unwrap();
        assert_eq!(provider.completed.load(Ordering::SeqCst), 0);
        assert_eq!(storage.list_history(10, None).unwrap().total_count, 1);
        assert!(local.transcript.text.contains("replaced"));
        assert!(storage
            .read_settings()
            .unwrap()
            .settings
            .provider_key_statuses
            .is_empty());
        release.send(()).unwrap();
        let hosted = task.await.unwrap().unwrap();
        assert!(hosted.job_sequence < local.job_sequence);
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1.local.is_none());
        assert!(calls[0].0 == crate::audio::encode_wav(&[0.25; 8000], 16000, 1)[44]);
        assert!(provider.pair_calls.lock().unwrap().is_empty());
        assert!(provider.whole_calls.lock().unwrap().is_empty());
        let jobs = app.state::<TranscriptionJobs>();
        let reopened = crate::storage::test_support::initialized(&fixture.db);
        assert_eq!(reopened.list_history(10, None).unwrap().total_count, 2);
        // The desktop queue tests cover ordering. Check each native claim here.
        for (req, result, other, id, restore) in [
            (&first, &hosted, &second, "groq-whisper-turbo", true),
            (&second, &local, &first, "local", false),
        ] {
            let record = &result.transcript;
            assert!(result.persistence.saved);
            assert!(reopened.get_transcript(&record.id).unwrap().unwrap().record == *record);
            assert_eq!(record.provider_id, id);
            assert_eq!(result.delivery.restore_clipboard, restore);
            let mut proof = AttemptProof {
                intent_id: req.intent_id.clone(),
                session_id: req.session_id.clone(),
                artifact_id: other.artifact_id.clone(),
                transcript_id: record.id.clone(),
            };
            let claim = |proof: &AttemptProof, restore| {
                jobs.claim_delivery("overlay", proof, &record.text, (true, restore))
            };
            assert!(claim(&proof, restore).is_none());
            proof.artifact_id = req.artifact_id.clone();
            assert!(claim(&proof, !restore).is_none());
            assert!(claim(&proof, restore).unwrap().live());
            assert!(claim(&proof, restore).is_none());
        }
    });
}

#[test]
fn abandoned_recordings_reset_before_reusing_the_same_helper() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let frames = root.path().join("frames");
        let log = format!("echo $$ $frame_op >> '{}'", frames.display());
        let body = SUCCESS.replace(
            "while read_frame; do",
            &format!("while read_frame; do\n{log}"),
        );
        script(&helper, &format!("{log}\n{body}"));
        let fixture = Fixture::new(root.path(), helper, None);
        let engine = &fixture.models.engine;
        let first = Engine::start(fixture.models.reserve(ModelId::Q4));
        wait_until(|| engine.status().state == "running").await;
        first.stop();
        wait_until(|| engine.status().state != "running").await;
        assert_eq!(engine.status().state, "idle");
        let previous = engine.status().idle_generation.unwrap();

        let second = Engine::start(fixture.models.reserve(ModelId::Q4));
        let audio = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
        second.run(audio.into(), Arc::new(|| true)).await.unwrap();
        drop(second);
        wait_until(|| engine.status().state != "running").await;
        assert!(engine.status().idle_generation.unwrap() > previous);

        let req = fixture.record("clean", &[0.2; 16000], false).await;
        let result = execute(fixture.app.handle(), &owner("overlay"), req.clone())
            .await
            .unwrap();
        fixture.check(&req, &result, false);
        let frames = fs::read_to_string(frames).unwrap();
        let pid = frames.split_whitespace().next().unwrap();
        // OPEN, FINISH, RUN, FINISH, RUN, FINISH, all on the original PID.
        assert_eq!(
            frames,
            format!("{pid} 65538\n{pid} 196610\n{pid} 131074\n{pid} 196610\n{pid} 131074\n{pid} 196610\n")
        );
    });
}

#[test]
fn cancelled_run_discards_its_reply_and_reuses_the_reset_helper() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let ready = root.path().join("running");
        let release = root.path().join("release");
        let opens = root.path().join("opens");
        let body = SUCCESS.replace(
            r"    printf 'EIPC\002\000\002\200",
            &format!(
                r"    if [ ! -f '{}' ]; then
        : > '{}'
        while [ ! -f '{}' ]; do /bin/sleep 0.01; done
        printf 'EIPC\002\000\002\200\003\000\000\000old'
        continue
    fi
    printf 'EIPC\002\000\002\200",
                ready.display(),
                ready.display(),
                release.display()
            ),
        );
        script(
            &helper,
            &format!("echo $$ >> '{}'\n{body}", opens.display()),
        );
        let fixture = Fixture::new(root.path(), helper, None);
        let engine = &fixture.models.engine;
        let attempt = Engine::start(fixture.models.reserve(ModelId::Q4));
        let client = attempt.clone();
        let usage = RecordingUsage::default();
        let sent = usage.clone();
        let pending = tauri::async_runtime::spawn(async move {
            let audio = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
            let live = Arc::new(|| true);
            let run = client.transcribe(audio.into(), live, sent, UsagePurpose::Segment);
            run.await
        });
        wait_until(|| ready.exists()).await;
        attempt.stop();
        fs::write(release, []).unwrap();
        assert_eq!(
            pending.await.unwrap().unwrap_err().code,
            crate::services::transcription_jobs::job_canceled().code
        );
        wait_until(|| engine.status().state != "running").await;
        assert_eq!(engine.status().state, "idle");
        let next = Engine::start(fixture.models.reserve(ModelId::Q4));
        let audio = crate::audio::encode_wav(&[0.3; 320], 16000, 1);
        assert_eq!(
            next.run(audio.into(), Arc::new(|| true)).await.unwrap(),
            "sample"
        );
        next.finish().await.unwrap();
        assert_eq!(fs::read_to_string(opens).unwrap().lines().count(), 1);
        // The helper answered the whole RUN. That nobody wanted the answer does not change it.
        assert_eq!(runs(&usage), ["succeeded 320"]);
    });
}

#[test]
fn cancellation_during_blocked_open_or_run_reaps_without_model_failure() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for block_run in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let helper = root.path().join("fixture");
            let pid = root.path().join("blocked");
            let ready = if block_run {
                r"printf 'EIPC\002\000\001\200\000\000\000\000'
read_frame"
            } else {
                ""
            };
            script(
                &helper,
                &format!("{ready}\necho $$ > '{}'\nexec /bin/sleep 30", pid.display()),
            );
            let fixture = Fixture::new(root.path(), helper, None);
            let engine = &fixture.models.engine;
            let attempt = Engine::start(fixture.models.reserve(ModelId::Q4));
            let client = attempt.clone();
            let usage = RecordingUsage::default();
            let sent = usage.clone();
            let pending = tauri::async_runtime::spawn(async move {
                let audio = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
                let live = Arc::new(|| true);
                let run = client.transcribe(audio.into(), live, sent, UsagePurpose::Segment);
                run.await
            });
            wait_until(|| fs::read_to_string(&pid).is_ok_and(|s| !s.is_empty())).await;
            let child = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
            attempt.stop();
            wait_until(|| matches!(engine.status().state, "failed" | "stopped")).await;
            assert_eq!(engine.status().state, "stopped");
            assert_eq!(
                pending.await.unwrap().unwrap_err().code,
                crate::services::transcription_jobs::job_canceled().code
            );
            let expected: &[&str] = if block_run { &["canceled 320"] } else { &[] };
            assert_eq!(runs(&usage), expected);
            assert_eq!(
                // SAFETY: inspect only this test's blocked helper after collection.
                unsafe { libc::waitpid(child, std::ptr::null_mut(), libc::WNOHANG) },
                -1
            );
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    });
}

#[test]
fn abandoned_recording_rejects_a_bad_reset() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let reset = root.path().join("reset");
        script(
            &helper,
            &SUCCESS.replace(
                r"printf 'EIPC\002\000\004\200",
                &format!(
                    r": > '{}'
        printf 'EIPC\002\000\002\200",
                    reset.display()
                ),
            ),
        );
        let fixture = Fixture::new(root.path(), helper, None);
        let engine = &fixture.models.engine;
        let attempt = Engine::start(fixture.models.reserve(ModelId::Q4));
        wait_until(|| engine.status().state == "running").await;
        drop(attempt);
        wait_until(|| engine.status().state != "running").await;
        assert!(reset.exists());
        assert_eq!(engine.status().state, "failed");
    });
}

#[test]
fn warm_recordings_share_one_open_and_keep_independent_stages() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let opens = root.path().join("opens");
        script(
            &helper,
            &format!("echo $$ >> '{}'\n{}", opens.display(), SUCCESS),
        );
        let fixture = Fixture::new(root.path(), helper, None);
        let engine = &fixture.models.engine;
        let dashboard = fixture.dashboard();
        let stop = |generation| stop_local_engine(dashboard.clone(), q4_stop(generation));
        let mut previous = None;
        for (index, id) in ["first", "second"].into_iter().enumerate() {
            let req = fixture.record(id, &[0.2; 16000], false).await;
            assert!(engine.transition().is_err());
            let result = execute(fixture.app.handle(), &owner("overlay"), req)
                .await
                .unwrap();
            let generation = engine.status().idle_generation.unwrap();
            assert!(stop(generation).await.is_err());
            fixture
                .app
                .state::<TranscriptionJobs>()
                .complete_delivery("overlay", id)
                .unwrap();
            if let Some(stale) = previous {
                assert!(stop(stale).await.is_err());
                engine.advance_time(Duration::from_secs(2));
                std::thread::sleep(Duration::from_millis(150));
                assert_eq!(engine.status().idle_generation, Some(generation));
            } else {
                engine.advance_time(Duration::from_secs(599));
            }
            previous = Some(generation);
            assert_eq!(fs::read_to_string(&opens).unwrap().lines().count(), 1);
            let db = rusqlite::Connection::open(&fixture.db).unwrap();
            assert_eq!(
                saved_usage(&fixture.db, &result.transcript.id).1,
                [format!("{LOCAL_MODEL} segment succeeded 16000")]
            );
            let stages: i64 = db
                .query_row(
                    "SELECT count(*) FROM transcript_stages WHERE transcript_id=?1 AND ms>0",
                    [&result.transcript.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stages, 2 - index as i64);
        }
        let pid: i32 = fs::read_to_string(&opens).unwrap().trim().parse().unwrap();
        let active = engine.admit(None).unwrap();
        engine.advance_time(Duration::from_secs(597));
        let crossed =
            crate::services::local_engine::Engine::start(fixture.models.reserve(ModelId::Q8));
        assert_eq!(
            crossed.finish().await.unwrap_err().code,
            SttJobErrorCode::LocalFailed
        );
        assert_eq!(engine.status().idle_generation, previous);
        assert_eq!(engine.status().model_id, Some(ModelId::Q4));
        engine.advance_time(Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(engine.status().idle_generation, previous);
        drop(active);
        wait_until(|| engine.status().state == "stopped").await;
        assert!(engine.status().footprint_bytes.is_none());
        assert!(engine.status().model_id.is_none());
        assert_eq!(
            // SAFETY: inspect only the controlled child's exit status.
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        let req = fixture.record("after-expiry", &[0.2; 16000], false).await;
        execute(fixture.app.handle(), &owner("overlay"), req)
            .await
            .unwrap();
        fixture
            .app
            .state::<TranscriptionJobs>()
            .complete_delivery("overlay", "after-expiry")
            .unwrap();
        let current = engine.status().idle_generation.unwrap();
        assert_eq!(stop(current).await.unwrap().state, "stopped");
        assert!(stop(current).await.is_err());
        assert_eq!(fs::read_to_string(&opens).unwrap().lines().count(), 2);
        assert!(root.path().join("models/small.gguf").exists());
    });
}

#[test]
fn switch_revokes_every_recovery_even_when_publication_fails() {
    let _exclusive = HELPER.lock().unwrap();
    for model_id in [ModelId::Q4, ModelId::Q8] {
        check_hosted_switch(model_id);
    }
}

fn check_hosted_switch(model_id: ModelId) {
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, "exit 1");
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let app = fixture.app.handle();
        let dashboard = fixture.dashboard();
        let storage = app.state::<EchoStorage>();
        fixture.guard_hosted();
        if model_id == ModelId::Q8 {
            storage
                .update_settings(
                    0,
                    serde_json::from_value(json!({"localModel":LOCAL_MODEL_Q8})).unwrap(),
                )
                .unwrap();
        }
        let mut errors = vec![];
        for id in ["one", "two"] {
            let req = fixture.record(id, &[0.2; 16000], false).await;
            let failure = execute(app, &owner("overlay"), req.clone())
                .await
                .unwrap_err();
            let recovery = failure.recovery.unwrap();
            assert_eq!(recovery.destination_epoch, 0);
            errors.push((req, recovery.token));
        }
        script(&helper, SUCCESS);
        let next = fixture.record("spare", &[0.2; 16000], false).await;
        execute(app, &owner("overlay"), next).await.unwrap();
        app.state::<TranscriptionJobs>()
            .complete_delivery("overlay", "spare")
            .unwrap();
        let generation = fixture.models.engine.status().idle_generation.unwrap();
        stop_local_engine(
            dashboard.clone(),
            FileArgs(StopProof {
                model_id,
                idle_generation: generation,
            }),
        )
        .await
        .unwrap();
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 2);
        fixture.select(TranscriptionSource::Local);
        let saved = storage.read_settings().unwrap();
        let revision = saved.revision;
        let change = |consent| {
            update_settings_with(
                revision,
                SettingsPatch {
                    transcription_source: Some(TranscriptionSource::Hosted),
                    ..Default::default()
                },
                consent,
                dashboard.clone(),
                || true,
                |_, _| Err("publish_failed".into()),
            )
        };
        let consent = |revision, key, discard| {
            Some(
                serde_json::from_value(json!({
                    "revision":revision, "from":"local", "to":"hosted",
                    "providerId":saved.settings.provider_id, "keySaved":key,
                    "discardRetries":discard, "fromLocalModel":model_id
                }))
                .unwrap(),
            )
        };
        for invalid in [
            None,
            consent(revision - 1, false, true),
            consent(revision, true, true),
            consent(revision, false, false),
        ] {
            assert!(change(invalid).await.is_err());
            assert_eq!(storage.read_settings().unwrap(), saved);
            assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 2);
        }
        let engine = &fixture.models.engine;
        let held = engine.admit(Some(0)).unwrap();
        assert_eq!(
            change(consent(revision, false, true)).await.unwrap_err(),
            "dictation_busy"
        );
        drop(held);
        assert_eq!(
            change(consent(revision, false, true)).await.unwrap_err(),
            "publish_failed"
        );
        assert_eq!(
            storage
                .read_settings()
                .unwrap()
                .settings
                .transcription_source,
            TranscriptionSource::Hosted
        );
        assert_eq!(engine.epoch(), 1);
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
        update_settings_with(
            revision + 1,
            SettingsPatch {
                transcription_source: Some(TranscriptionSource::Local),
                ..Default::default()
            },
            None,
            dashboard,
            || true,
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(engine.epoch(), 2);
        assert_eq!(
            storage
                .read_settings()
                .unwrap()
                .settings
                .selected_parakeet(),
            Some(model_id)
        );
        for (request, token) in errors {
            assert!(recover(app, &owner("overlay"), request, &token, false)
                .await
                .is_err());
        }
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
    });
}

#[test]
fn warm_q8_rechecks_the_helper_and_descriptor_before_run() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for change_helper in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let helper = root.path().join("fixture");
            let ran = root.path().join("ran");
            let body = SUCCESS.replace(
                "    if [",
                &format!(
                    r#"    if [ "$frame_op" = 131074 ]; then : > '{}'; fi
    if ["#,
                    ran.display()
                ),
            );
            script(&helper, &body);
            let fixture = Fixture::new(root.path(), helper.clone(), None);
            let first = Engine::start(fixture.models.reserve(ModelId::Q8));
            first.finish().await.unwrap();
            if change_helper {
                fs::rename(&helper, root.path().join("old")).unwrap();
                script(&helper, SUCCESS);
            } else {
                fs::write(root.path().join("models/small-q8.gguf"), b"bad!").unwrap();
            }
            let warm = first.restart();
            let audio = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
            assert_eq!(
                warm.run(audio.into(), Arc::new(|| true))
                    .await
                    .unwrap_err()
                    .code,
                SttJobErrorCode::LocalFailed
            );
            assert!(!ran.exists());
            let status = fixture.models.engine.status();
            assert_eq!(status.state, "failed");
            assert!(status.model_id.is_none() && status.footprint_bytes.is_none());
        }
    });
}

// Keep: from the last look at the permission until the whole RUN is written, nobody can tell whether
// it will count. An entry that is saved meanwhile must not call its speech complete, whichever engine
// is at work. A RUN that was refused or only partly written leaves nothing behind.
#[test]
fn speech_is_incomplete_while_a_worker_may_be_writing_a_run() {
    use crate::services::local_engine::{Call, Engine};
    use crate::storage::UsageCoverage::{self, *};
    /// The number of RUNs and what an entry could say that is saved now.
    fn known(usage: &RecordingUsage, model: &str) -> (usize, UsageCoverage) {
        let mut record = crate::storage::test_support::transcript("any", "2026-01-01T00:00:00Z");
        record.provider_id = "local".into();
        record.provider_model = Some(model.into());
        let noted = usage.snapshot(&record, false, None);
        (noted.attempts.len(), noted.speech)
    }
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for (kind, case) in ["fake", "parakeet", "apple"]
            .into_iter()
            .flat_map(|kind| [(kind, "whole"), (kind, "refused")])
            .chain([("parakeet", "partial")])
        {
            let root = tempfile::tempdir().unwrap();
            let fixture = if kind == "apple" {
                Fixture::synthetic_apple(root.path(), "ok")
            } else {
                let helper = root.path().join("fixture");
                let stuck = r"printf 'EIPC\002\000\001\200\000\000\000\000'
exec /bin/sleep 30";
                script(&helper, if case == "partial" { stuck } else { SUCCESS });
                Fixture::new(root.path(), helper, None)
            };
            let engine = match kind {
                "apple" => {
                    let speech = fixture.app.state::<AppleSpeech>();
                    assert!(speech.installed("en-US"));
                    Engine::apple(speech.recognition("en-US"))
                }
                "parakeet" => Engine::start(fixture.models.reserve(ModelId::Q4)),
                _ => Engine::fake(
                    LOCAL_MODEL,
                    Arc::new(|call| match call {
                        Call::Run(_) => Some("sample".into()),
                        Call::Finish => Some(String::new()),
                    }),
                ),
            };
            let model = engine.model();
            let usage = RecordingUsage::default();
            // An earlier RUN explains the text, so only the next one is in question.
            drop((usage.sending()).sent(model, UsagePurpose::Segment, &[0; 640]));
            let seen = Arc::<Mutex<Vec<_>>>::default();
            let live = {
                let (seen, usage) = (seen.clone(), usage.clone());
                Arc::new(move || {
                    let mut seen = seen.lock().unwrap();
                    seen.push(known(&usage, model));
                    // The first look is the caller's, before the worker has the RUN.
                    seen.len() == 1 || case != "refused"
                })
            };
            let samples = if case == "partial" { 900_000 } else { 320 };
            let audio = crate::audio::encode_wav(&vec![0.2; samples], 16000, 1);
            let (client, sent) = (engine.clone(), usage.clone());
            let running = tauri::async_runtime::spawn(async move {
                let run = client.transcribe(audio.into(), live, sent, UsagePurpose::Segment);
                run.await.is_ok()
            });
            if case == "partial" {
                wait_until(|| seen.lock().unwrap().len() == 2).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(known(&usage, model), (1, Incomplete));
                engine.stop();
            }
            let answered = running.await.unwrap();
            assert_eq!(answered, case == "whole", "{kind} {case}");
            wait_until(|| known(&usage, model).1 == Complete).await;
            let runs = if answered { 2 } else { 1 };
            assert_eq!(known(&usage, model).0, runs, "{kind} {case}");
            let seen = seen.lock().unwrap();
            assert_eq!(seen[..2], [(1, Complete), (1, Incomplete)], "{kind} {case}");
            assert!(seen[2..].iter().all(|known| *known == (2, Complete)));
        }
    });
}

#[test]
fn failed_run_releases_the_q4_slot_before_notifying_the_caller() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, &SUCCESS.replace(r"\002\200\006", r"\004\200\006"));
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let attempt = Engine::start(fixture.models.reserve(ModelId::Q4));
        let wav = crate::audio::encode_wav(&[0.2; 320], 16000, 1);
        let usage = RecordingUsage::default();
        let run = |engine: Arc<Engine>| {
            let (audio, usage) = (wav.clone().into(), usage.clone());
            async move {
                let live = Arc::new(|| true);
                let run = engine.transcribe(audio, live, usage, UsagePurpose::Segment);
                run.await
            }
        };
        let error = run(attempt.clone()).await.unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(fixture.models.engine.status().state, "failed");

        script(&helper, SUCCESS);
        let retry = attempt.restart();
        assert_eq!(run(retry.clone()).await.unwrap(), "sample");
        assert_eq!(runs(&usage), ["failed 320", "succeeded 320"]);
        retry.finish().await.unwrap();
        assert_eq!(fixture.models.engine.status().state, "idle");
    });
}

#[test]
fn failed_finish_releases_the_q4_slot_before_notifying_the_caller() {
    use crate::services::local_engine::Engine;
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, &SUCCESS.replace(r"\004\200", r"\002\200"));
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let attempt = Engine::start(fixture.models.reserve(ModelId::Q4));
        assert_eq!(
            attempt.finish().await.unwrap_err().code,
            SttJobErrorCode::LocalFailed
        );
        assert_eq!(fixture.models.engine.status().state, "failed");

        script(&helper, SUCCESS);
        let retry = attempt.restart();
        retry.finish().await.unwrap();
        assert_eq!(fixture.models.engine.status().state, "idle");
    });
}

#[test]
fn failed_reset_and_stalled_close_never_authorize_stale_results() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        let app = fixture.app.handle();
        let engine = &fixture.models.engine;
        script(&helper, &SUCCESS.replace(r"\004\200", r"\002\200"));
        let req = fixture.record("reset", &[0.2; 16000], false).await;
        let error = execute(app, &owner("overlay"), req.clone())
            .await
            .unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(
            app.state::<EchoStorage>()
                .list_history(10, None)
                .unwrap()
                .total_count,
            0
        );
        let token = error.recovery.unwrap().token;
        let pid = root.path().join("pid");
        let barrier = root.path().join("ready");
        let release = root.path().join("release");
        script(&helper, &format!("echo $$ > '{}'\n{}",pid.display(),SUCCESS.replace(
            "while read_frame; do",
            &format!("while read_frame; do\n: > '{}'\nwhile [ ! -f '{}' ]; do /bin/sleep 0.02; done",barrier.display(), release.display())
        )).replace("continue", "exec /bin/sleep 10"));
        let handle = app.clone();
        let retry = tauri::async_runtime::spawn(async move {
            recover(&handle, &owner("overlay"), req, &token, false).await
        });
        wait_until(|| barrier.exists()).await;
        assert!(engine.transition().is_err());
        fs::write(release, b"").unwrap();
        let result = retry.await.unwrap().unwrap().unwrap();
        assert!(result.transcript.text.contains("replaced"));
        // The first helper answered its RUN and then failed to finish. Both RUNs count.
        assert_eq!(
            saved_usage(&fixture.db, &result.transcript.id),
            (
                "complete unknown".into(),
                vec![format!("{LOCAL_MODEL} segment succeeded 16000"); 2]
            )
        );
        let jobs = app.state::<TranscriptionJobs>();
        assert!(engine.transition().is_err());
        jobs.complete_delivery("overlay", "reset").unwrap();
        let generation = engine.status().idle_generation.unwrap();
        let transition = engine.transition().unwrap();
        assert!(engine.unload(Some((ModelId::Q4, generation))).is_err());
        assert_eq!(engine.status().state, "failed");
        let child: i32 = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
        assert_eq!(
            // SAFETY: the test observes only its controlled helper.
            unsafe { libc::waitpid(child, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        drop(transition);
        script(&helper, SUCCESS);
        let next = fixture.record("clean", &[0.2; 16000], false).await;
        execute(app, &owner("overlay"), next).await.unwrap();
        crate::app_setup::shutdown_application(app);
        assert_eq!(engine.status().state, "stopped");
        assert!(engine.admit(None).is_err());
    });
}

fn public_pcm() -> Vec<f32> {
    let framed =
        fs::read(std::env::var_os("ECHO_TEST_PCM").expect("ECHO_TEST_PCM")).expect("public PCM");
    let mut pieces = vec![];
    let mut bytes = &framed[..];
    while bytes.len() >= 4 && pieces.len() < 2 * 7 * 16000 {
        let n = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let data = &bytes[4..4 + n];
        if n == 7 * 32000 {
            pieces.extend(
                data.chunks_exact(2)
                    .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.),
            );
        }
        bytes = &bytes[4 + n..];
    }
    assert_eq!(pieces.len(), 2 * 7 * 16000);
    pieces
}

#[test]
fn q8_switch_preserves_retries_until_commit_even_on_failed_close() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        script(&helper, "exit 1");
        let fixture = Fixture::new(root.path(), helper.clone(), None);
        fixture.guard_hosted();
        let app = fixture.app.handle();
        let storage = app.state::<EchoStorage>();
        let engine = &fixture.models.engine;
        fixture.switch_parakeet(LOCAL_MODEL_Q8).await.unwrap();
        let mut failures = vec![];
        let q8 = root.path().join("models/small-q8.gguf");
        fs::rename(&q8, root.path().join("absent")).unwrap();
        for id in ["absent", "corrupt", "failed"] {
            if id == "corrupt" {
                fs::write(&q8, b"bad!").unwrap();
            }
            if id == "failed" {
                fs::write(&q8, b"wxyz").unwrap();
            }
            let req = fixture.record_selected(id, &[0.2; 16000], false).await;
            let error = execute(app, &owner("overlay"), req.clone())
                .await
                .unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::LocalFailed);
            let proof = error.recovery.unwrap();
            assert_eq!(proof.destination_epoch, 1);
            failures.push((req, proof.token));
        }
        assert_eq!(storage.list_history(10, None).unwrap().total_count, 0);
        // Unrelated edits can still commit when the selected model is unavailable.
        fs::write(&q8, b"bad!").unwrap();
        update_settings_with(
            1,
            serde_json::from_value(json!({"providerId":"deepgram-nova-3","language":"fr"}))
                .unwrap(),
            None,
            fixture.dashboard(),
            || false,
            |_, _| Ok(()),
        )
        .await
        .unwrap();
        let before = storage.read_settings().unwrap();
        assert_eq!(before.settings.selected_parakeet(), Some(ModelId::Q8));
        let change = |consent, available| {
            update_settings_with(
                before.revision,
                serde_json::from_value(json!({"localModel":LOCAL_MODEL})).unwrap(),
                serde_json::from_value(consent).unwrap(),
                fixture.dashboard(),
                available,
                |_, _| Ok(()),
            )
        };
        let approval = json!({"revision":before.revision,"from":"local","to":"local","discardRetries":true,
            "fromLocalModel":LOCAL_MODEL_Q8,"toLocalModel":LOCAL_MODEL});
        for (field, value) in [
            ("revision", json!(1)),
            ("fromLocalModel", json!(LOCAL_MODEL)),
            ("toLocalModel", json!(LOCAL_MODEL_Q8)),
            ("toLocalModel", json!(null)),
            ("from", json!("hosted")),
            ("to", json!("hosted")),
            ("providerId", json!("deepgram-nova-3")),
            ("keySaved", json!(false)),
            ("fromAppleSpeechLocale", json!("en-US")),
            ("toAppleSpeechLocale", json!("en-US")),
            ("discardRetries", json!(false)),
        ] {
            let mut invalid = approval.clone();
            invalid[field] = value;
            assert_eq!(
                change(invalid, || true).await.unwrap_err(),
                "destination_confirmation_required"
            );
        }
        assert_eq!(
            change(json!(null), || true).await.unwrap_err(),
            "destination_confirmation_required"
        );
        assert_eq!(
            change(approval.clone(), || false).await.unwrap_err(),
            "local_unavailable"
        );
        let q4 = root.path().join("models/small.gguf");
        fs::write(&q4, b"bad").unwrap();
        assert_eq!(
            change(approval.clone(), || true).await.unwrap_err(),
            "local_unavailable"
        );
        fs::write(&q4, b"abc").unwrap();
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        db.execute_batch("CREATE TRIGGER refuse BEFORE UPDATE ON settings BEGIN SELECT RAISE(ABORT,'fixture'); END;").unwrap();
        assert_eq!(
            change(approval.clone(), || true).await.unwrap_err(),
            "storage database operation failed"
        );
        db.execute_batch("DROP TRIGGER refuse").unwrap();
        fs::write(&q8, b"wxyz").unwrap();
        script(&helper, &SUCCESS.replace("continue", "exec /bin/sleep 10"));
        let spare = fixture
            .record_selected("resident", &[0.2; 16000], false)
            .await;
        assert_eq!(
            change(approval.clone(), || true).await.unwrap_err(),
            "dictation_busy"
        );
        execute(app, &owner("overlay"), spare).await.unwrap();
        app.state::<TranscriptionJobs>()
            .complete_delivery("overlay", "resident")
            .unwrap();
        assert_eq!(engine.status().model_id, Some(ModelId::Q8));
        assert_eq!(storage.read_settings().unwrap(), before);
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 3);
        assert_eq!(engine.epoch(), 1);
        assert_eq!(
            change(approval.clone(), || true).await.unwrap_err(),
            "engine_shutdown_failed"
        );
        assert_eq!(engine.epoch(), 2);
        assert!(engine.admit(Some(1)).is_err());
        assert!(engine.status().model_id.is_none());
        assert_eq!(engine.status().state, "failed");
        assert_eq!(
            crate::storage::test_support::initialized(&fixture.db)
                .read_settings()
                .unwrap()
                .settings
                .selected_parakeet(),
            Some(ModelId::Q4)
        );
        assert_eq!(fixture.capture.snapshot().unwrap().artifact_count, 0);
        assert!(change(approval, || true).await.is_err());
        for (req, token) in failures {
            assert!(recover(app, &owner("overlay"), req, &token, false)
                .await
                .is_err());
        }
        script(&helper, SUCCESS);
        let req = fixture
            .record_selected("clean-q4", &[0.2; 16000], false)
            .await;
        let result = execute(app, &owner("overlay"), req.clone()).await.unwrap();
        fixture.check(&req, &result, true);
    });
}

// Exercise the same native selection, capture, reset and delivery loop with
// synthetic fixtures in CI and with both pinned files in the opt-in run.
async fn parakeet_round_trip(fixture: &Fixture, samples: &[f32]) {
    let engine = &fixture.models.engine;
    let app = fixture.app.handle();
    fixture.guard_hosted();
    let mut last_idle = None;
    for (index, (model, id)) in [
        (LOCAL_MODEL, ModelId::Q4),
        (LOCAL_MODEL_Q8, ModelId::Q8),
        (LOCAL_MODEL, ModelId::Q4),
    ]
    .into_iter()
    .enumerate()
    {
        let start = Instant::now();
        fixture.switch_parakeet(model).await.unwrap();
        let elapsed = start.elapsed();
        assert_eq!(engine.epoch(), index as u64 + 1);
        let stopped = engine.status();
        assert_eq!(stopped.state, "stopped");
        assert!(stopped.model_id.is_none() && stopped.footprint_bytes.is_none());
        let reopened = crate::storage::test_support::initialized(&fixture.db);
        assert_eq!(
            reopened
                .read_settings()
                .unwrap()
                .settings
                .selected_parakeet(),
            Some(id)
        );
        eprintln!("{model} selection including verification and collection: {elapsed:?}");
        for (run, kind) in ["short", "long", "automatic"].into_iter().enumerate() {
            let intent = format!("variant-{index}-{kind}");
            let audio = if run == 0 {
                samples.to_vec()
            } else {
                samples.repeat(5)
            };
            fixture.partials.lock().unwrap().clear();
            let start = Instant::now();
            let req = fixture
                .record_selected(&intent, &audio, kind == "automatic")
                .await;
            let result = execute(app, &owner("overlay"), req.clone()).await.unwrap();
            fixture.check_local(&req, &result, run == 0, model, None);
            assert_eq!(result.transcript.duration_ms >= 60_000, run != 0);
            let status = engine.status();
            assert_eq!(status.model_id, Some(id));
            assert_eq!(status.state, "idle");
            let generation = status.idle_generation.unwrap();
            if let Some(old) = last_idle {
                assert!(stop_local_engine(
                    fixture.dashboard(),
                    FileArgs(StopProof {
                        model_id: id,
                        idle_generation: old
                    })
                )
                .await
                .is_err());
                assert_eq!(engine.status().idle_generation, Some(generation));
            }
            last_idle = Some(generation);
            let previews = fixture.partials.lock().unwrap();
            assert!(previews.len() >= if run == 0 { 1 } else { 2 });
            assert!(previews.windows(2).all(|p| p[0].ordinal <= p[1].ordinal));
            let (load,run_ms):(Option<f64>,f64)=rusqlite::Connection::open(&fixture.db).unwrap().query_row(
                "SELECT MAX(CASE WHEN name='engineLoadMs' THEN ms END),MAX(CASE WHEN name='localTranscribeMs' THEN ms END) FROM transcript_stages WHERE transcript_id=?1",
                [&result.transcript.id],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!(load.is_some(), run == 0);
            eprintln!("{model} {kind} load_ms={load:?} run_ms={run_ms} stop_ms={} elapsed_ms={} footprint_bytes={:?} previews={}",
                result.transcript.timings.stop_to_transcript_ms,start.elapsed().as_millis(),status.footprint_bytes,previews.len());
        }
    }
    let start = Instant::now();
    let stopped = stop_local_engine(fixture.dashboard(), q4_stop(last_idle.unwrap()))
        .await
        .unwrap();
    assert_eq!(stopped.state, "stopped");
    assert!(stopped.model_id.is_none() && stopped.footprint_bytes.is_none());
    assert_eq!(engine.epoch(), 3);
    eprintln!("Final Stop through collection: {:?}", start.elapsed());
    let reopened = crate::storage::test_support::initialized(&fixture.db);
    assert_eq!(
        reopened
            .read_settings()
            .unwrap()
            .settings
            .selected_parakeet(),
        Some(ModelId::Q4)
    );
    assert_eq!(reopened.list_history(10, None).unwrap().total_count, 9);
}

#[test]
fn native_q4_q8_q4_switch_collects_before_reuse() {
    let _exclusive = HELPER.lock().unwrap();
    let root = tempfile::tempdir().unwrap();
    let helper = root.path().join("fixture");
    let trace = root.path().join("trace");
    let script_body = format!(
        "echo open >> '{0}'\n{1}",
        trace.display(),
        SUCCESS.replace(
            "        continue",
            &format!(
                "        echo reset >> '{}'\n        continue",
                trace.display()
            )
        )
    );
    script(&helper, &script_body);
    let fixture = Fixture::new(root.path(), helper, None);
    let samples = [vec![0.2; 32000], vec![0.; 8000]].concat().repeat(6);
    tauri::async_runtime::block_on(parakeet_round_trip(&fixture, &samples));
    assert_eq!(
        fs::read_to_string(trace).unwrap(),
        "open\nreset\nreset\nreset\n".repeat(3)
    );
}

#[test]
#[ignore = "requires the production helper, pinned Q4 and Q8 models and framed public PCM fixture"]
fn installed_q4_q8_public_capture() {
    let _exclusive = HELPER.lock().unwrap();
    let helper = PathBuf::from(std::env::var_os("ECHO_TEST_HELPER").expect("ECHO_TEST_HELPER"));
    let q4 = PathBuf::from(std::env::var_os("ECHO_TEST_Q4").expect("ECHO_TEST_Q4"));
    let q8 = PathBuf::from(std::env::var_os("ECHO_TEST_Q8").expect("ECHO_TEST_Q8"));
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(root.path(), helper, Some(&q4));
    let status = fixture
        .models
        .request(
            ModelId::Q8,
            crate::services::local_models::Action::Read,
            Arc::new(|_| {}),
        )
        .unwrap();
    let catalog = serde_json::to_value(status).unwrap();
    fs::copy(
        q8,
        root.path()
            .join("models")
            .join(catalog["catalog"]["filename"].as_str().unwrap()),
    )
    .unwrap();
    tauri::async_runtime::block_on(parakeet_round_trip(&fixture, &public_pcm()));
}

#[path = "apple.rs"]
mod apple;

#[test]
fn polish_recovery_retains_the_original_handle_through_history_and_delivery() {
    use crate::services::polish::{HostedFixture, HostedModel::Gpt, Ready};
    // On Low a hosted reply must keep the text that the Replacement wrote.
    const OUTPUT: &str = " \t🎧 we heard the sample, Mañana\nSur_42\u{2028}¡Ana!\u{2029} \r\n";
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        for mode in [
            "local",
            "framing",
            "short",
            "hosted",
            "live",
            "revoked",
            "used again",
            "inactive",
            "invalid",
        ] {
            let root = tempfile::tempdir().unwrap();
            let helper = root.path().join("fixture");
            script(&helper, "exit 1");
            let fixture = Fixture::new(root.path(), helper.clone(), None);
            let app = fixture.app.handle();
            let records = crate::services::polish::Records::default();
            app.manage(records.clone());
            let storage = app.state::<EchoStorage>();
            storage
                .update_settings(
                    0,
                    SettingsPatch {
                        debug_logging_enabled: Some(true),
                        language_mode: Some(crate::storage::LanguageMode::Dynamic),
                        favorite_languages: Some(vec!["es".into(), "en".into()]),
                        ..Default::default()
                    },
                )
                .unwrap();
            let saved = storage.read_settings().unwrap();
            app.state::<EchoRuntime>()
                .replace_persisted_settings(saved.revision, &saved.settings)
                .unwrap();
            // Two words are too few for a correction.
            let heard = match mode {
                "short" => "the sample",
                _ => "we heard the sample",
            };
            app.state::<EchoStorage>()
                .save_replacement_rules(
                    1,
                    &json!([{"heardAs":"sample","write":heard,"enabled":true}]),
                )
                .unwrap();
            let hosted = match mode {
                "hosted" | "revoked" | "invalid" => Some(HostedFixture::gpt()),
                "live" | "used again" => Some(HostedFixture::live(Gpt)),
                _ => None,
            };
            let calls = Arc::new(AtomicUsize::new(0));
            if let Some(f) = &hosted {
                f.reply("we heard the sample", OUTPUT, calls.clone());
                // The app keeps its own settings, so they name the item the fixture uses.
                let groq = "groq-whisper-turbo";
                storage.set_provider_key_saved(groq, true).unwrap();
                let revision = storage.read_settings().unwrap().revision;
                storage
                    .select_groq(revision, crate::providers::keys::GroqSlot::Speech, None)
                    .unwrap();
                app.manage(f.polish.clone());
            }
            if mode == "local" {
                storage
                    .save_polish_preferences(crate::storage::PolishPreferences {
                        revision: 0,
                        strength: crate::storage::Strength::Custom,
                        custom: Some("private-sentinel".into()),
                    })
                    .unwrap();
            }
            if mode == "invalid" {
                storage
                    .lock()
                    .unwrap()
                    .execute(
                        "UPDATE polish_preferences SET strength='custom',custom=NULL",
                        [],
                    )
                    .unwrap();
            }
            let overlay = owner("overlay");
            if matches!(mode, "local" | "framing" | "short") {
                let count = calls.clone();
                let ready = Ready::new(move |body| {
                    count.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        std::str::from_utf8(&body)
                            .unwrap()
                            .contains("private-sentinel"),
                        mode == "local"
                    );
                    assert!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()
                        ["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("mid-sentence"));
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["messages"][1]
                            ["content"],
                        json!({"dictation":"we heard the sample"}).to_string()
                    );
                    Box::pin(async move {
                        let edit = if mode == "framing" {
                            "vamos hoy.'} --> } {dictation= Yeah, sure."
                        } else {
                            OUTPUT
                        };
                        Ok(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":json!({"dictation":edit}).to_string()}}]}).to_string().into_bytes())
                    })
                });
                turn_on(app, ready);
            }
            let req = fixture
                .record("polish-recovery", &vec![0.2; 16000], false)
                .await;
            let error = execute(app, &overlay, req.clone()).await.unwrap_err();
            let token = error.recovery.unwrap().token;
            if mode == "local" {
                storage
                    .save_polish_preferences(crate::storage::PolishPreferences {
                        revision: 1,
                        strength: crate::storage::Strength::Medium,
                        custom: None,
                    })
                    .unwrap();
            }
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            match (mode, &hosted) {
                ("revoked", Some(hosted)) => hosted.switch(),
                // The same model and key. The recording must not borrow the new permission.
                ("used again", Some(hosted)) => drop(hosted.activate(Gpt)),
                _ => {}
            }
            let saved = storage.read_settings().unwrap();
            update_settings_with(
                saved.revision,
                serde_json::from_value(json!({"language":"fr"})).unwrap(),
                None,
                fixture.dashboard(),
                || false,
                |_, _| Ok(()),
            )
            .await
            .unwrap();
            script(&helper, SUCCESS);
            let result = recover(app, &overlay, req.clone(), &token, false)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                result.transcript.text,
                if matches!(
                    mode,
                    "revoked" | "used again" | "inactive" | "framing" | "invalid" | "short"
                ) {
                    heard
                } else {
                    OUTPUT
                }
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                usize::from(matches!(mode, "local" | "hosted" | "live" | "framing"))
            );
            match mode {
                "inactive" | "invalid" => {
                    records.expect("none", "not_started", "skipped", "inactive")
                }
                "short" => records.expect("onivo", "not_started", "skipped", "too_short"),
                "revoked" | "used again" => {
                    records.expect("hosted", "not_started", "revoked", "none");
                    assert!(hosted.unwrap().polish.ready().is_some());
                }
                "framing" => {
                    records.expect("onivo", "transport_invoked", "failed", "response_framing")
                }
                "local" => records.expect("onivo", "transport_invoked", "accepted", "none"),
                _ => records.expect("hosted", "transport_invoked", "accepted", "none"),
            }
            assert!(!json!(result.transcript)
                .to_string()
                .contains("private-sentinel"));
            // The recovery saves what the recording knew at its start and the one request it made.
            let expected = match mode {
                "hosted" => vec![
                    "attempted complete",
                    "groq openai/gpt-oss-20b final final succeeded possible",
                ],
                // No draft was sent. What the user allowed says how the final text is noted.
                "live" => vec![
                    "attempted complete",
                    "groq openai/gpt-oss-20b live final succeeded possible",
                ],
                "invalid" | "short" => vec!["skipped complete"],
                "local" => vec![
                    "attempted complete",
                    "local cleanup.fast final final succeeded free",
                ],
                "framing" => vec![
                    "attempted complete",
                    "local cleanup.fast final final failed free",
                ],
                _ => vec!["unknown unmeasured"],
            };
            let saved = saved_corrections(&fixture.db, &result.transcript.id);
            assert_eq!(saved, expected, "{mode}");
            fixture.check(&req, &result, true);
            assert_eq!(
                app.state::<EchoStorage>()
                    .list_history(10, None)
                    .unwrap()
                    .total_count,
                1
            );
        }
    })
}

// Seed a pre-existing opt-in without opening a second settings writer.
fn enable_isolation(fixture: &Fixture) {
    rusqlite::Connection::open(&fixture.db)
        .unwrap()
        .execute(
            "UPDATE settings SET value_json=json_set(value_json,'$.voiceIsolation',json('true'))",
            [],
        )
        .unwrap();
}

fn captured_bundle(
    fixture: &Fixture,
    req: &TranscribeArtifactRequest,
    isolated: bool,
) -> NativeAudioArtifact {
    let overlay = owner("overlay");
    let lease = fixture
        .capture
        .lease_artifact(overlay.clone(), req.artifact_id.clone())
        .unwrap();
    assert_eq!(lease.route.as_ref().unwrap().voice_isolation, isolated);
    let audio = fixture
        .capture
        .read_artifact(
            overlay.clone(),
            req.artifact_id.clone(),
            lease.lease_id.clone(),
        )
        .unwrap();
    fixture
        .capture
        .release_artifact(crate::audio::ArtifactReleaseRequest {
            owner: overlay,
            artifact_id: req.artifact_id.clone(),
            lease_id: lease.lease_id,
            disposition: crate::audio::ArtifactReleaseDisposition::RetainUntilIdleExpiry,
        })
        .unwrap();
    audio
}

#[test]
fn voice_isolation_live_and_automatic_release_share_the_sealed_pieces() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), root.path().join("unused"), None);
        let save = |window, revision, on: bool| {
            update_settings_with(
                revision,
                serde_json::from_value(json!({"voiceIsolation":on})).unwrap(),
                None,
                window,
                || panic!("destination probe"),
                |window, update| {
                    window
                        .state::<EchoRuntime>()
                        .replace_persisted_settings(
                            update.current.revision,
                            &update.current.settings,
                        )
                        .unwrap();
                    Ok(())
                },
            )
        };
        assert_eq!(
            save(fixture.overlay.clone(), 0, true).await.unwrap_err(),
            "window_not_authorized"
        );
        save(fixture.dashboard(), 0, true).await.unwrap();
        let provider = Arc::new(FakeProvider {
            delay_ms: Some(1),
            ..Default::default()
        });
        fixture
            .app
            .manage(provider.clone() as Arc<dyn SegmentProvider>);
        let runtime = fixture.app.state::<EchoRuntime>();
        let session =
            crate::commands::audio_capture::start_fixture_capture(&fixture.overlay, "protected")
                .await
                .unwrap();
        assert!(
            runtime
                .desktop_snapshot()
                .unwrap()
                .snapshot
                .voice_isolation_active
        );
        let off = save(fixture.dashboard(), 1, false).await.unwrap();
        assert!(!off.current.settings.voice_isolation);
        assert_eq!(fixture.models.engine.epoch(), 0);
        assert!(
            runtime
                .desktop_snapshot()
                .unwrap()
                .snapshot
                .voice_isolation_active
        );
        let speech = (0..16_000).map(crate::audio::vowel).collect::<Vec<_>>();
        for chunk in speech.chunks(320).chain(vec![0.; 64_000].chunks(320)) {
            fixture.input.feed_samples(&fixture.capture, chunk);
        }
        wait_until(|| !fixture.partials.lock().unwrap().is_empty()).await;
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
        let req = fixture.feed(session, &speech, true).await;
        assert!(
            !runtime
                .desktop_snapshot()
                .unwrap()
                .snapshot
                .voice_isolation_active
        );
        let overlay = owner("overlay");
        let audio = captured_bundle(&fixture, &req, true);
        assert_eq!(audio.metadata.duration_ms, 6000);
        assert_eq!(audio.segments.len(), 3);
        assert!(audio.segments[1].bytes.is_none());
        assert!(audio.pair_wav(0).is_none() && audio.pair_wav(1).is_none());
        let first = audio.segments[0].bytes.as_ref().unwrap();
        let last = audio.segments[2].bytes.as_ref().unwrap();
        let raw = crate::audio::encode_wav(&speech, 16_000, 1);
        assert_ne!(&first[44..1068], &raw[44..1068]);
        let whole = audio.whole_wav();
        let gap = &whole[first.len()..whole.len() - (last.len() - 44)];
        assert!(gap.len() > 2 * 32_000 && gap.iter().all(|&v| v == 0));
        execute(fixture.app.handle(), &overlay, req).await.unwrap();
        {
            let received = provider.protected_audio.lock().unwrap();
            assert_eq!(received.len(), 2);
            assert!(Arc::ptr_eq(&received[0], first));
            assert!(Arc::ptr_eq(&received[1], last));
        }
        let next = fixture
            .record_selected("after-disable", &speech, false)
            .await;
        assert_eq!(&*captured_bundle(&fixture, &next, false).whole_wav(), raw);
        execute(fixture.app.handle(), &overlay, next).await.unwrap();
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(!calls[2].1.voice_isolation);
    });
}

#[test]
fn voice_isolation_fails_closed_before_preview_during_dispatch_and_at_drain() {
    let _exclusive = HELPER.lock().unwrap();
    tauri::async_runtime::block_on(async {
        use crate::audio::CaptureErrorCode::{LowSignal, VoiceIsolationUnavailable};
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), root.path().join("unused"), None);
        enable_isolation(&fixture);
        let (release, wait) = std::sync::mpsc::channel();
        let provider = Arc::new(FakeProvider {
            release: Some(Arc::new(Mutex::new(wait))),
            delay_ms: Some(0),
            ..Default::default()
        });
        fixture
            .app
            .manage(provider.clone() as Arc<dyn SegmentProvider>);
        for id in ["early", "drain", "inflight", "silence"] {
            let session =
                crate::commands::audio_capture::start_fixture_capture(&fixture.overlay, id)
                    .await
                    .unwrap();
            let stop = StopCapture {
                owner: owner("overlay"),
                intent_id: id.into(),
                session_id: session.session_id,
            };
            if id == "early" {
                fixture.capture.lose_processor();
            }
            let samples = if matches!(id, "inflight" | "drain") {
                (0..16000).map(crate::audio::vowel).collect()
            } else {
                vec![0.; 16000]
            };
            for chunk in samples
                .chunks(320)
                .chain(vec![0.; if id == "drain" { 0 } else { 24000 }].chunks(320))
            {
                fixture.input.feed_samples(&fixture.capture, chunk);
                if id == "early" {
                    break;
                }
            }
            if id == "inflight" {
                wait_until(|| provider.active.load(Ordering::SeqCst) == 1).await;
                fixture.capture.lose_processor();
                fixture.input.feed_samples(&fixture.capture, &[0.2; 320]);
                release.send(()).unwrap();
                wait_until(|| provider.completed.load(Ordering::SeqCst) == 1).await;
                assert_eq!(provider.background_accepted.load(Ordering::SeqCst), 0);
            } else if id == "drain" {
                fixture.capture.lose_processor();
                assert_eq!(
                    fixture.capture.stop(stop).unwrap_err().code,
                    VoiceIsolationUnavailable
                );
            } else if id == "silence" {
                assert_eq!(fixture.capture.stop(stop).unwrap_err().code, LowSignal);
            }
            let snapshot = fixture.capture.snapshot().unwrap();
            assert_eq!(snapshot.phase, crate::audio::CapturePhase::Idle);
            assert_eq!(snapshot.artifact_count, 0);
            assert_eq!(
                snapshot.last_error,
                Some(if id == "silence" {
                    LowSignal
                } else {
                    VoiceIsolationUnavailable
                })
            );
            assert!(fixture
                .app
                .state::<CaptureDictations>()
                .entries
                .lock()
                .unwrap()
                .is_empty());
            let state = fixture
                .app
                .state::<EchoRuntime>()
                .desktop_snapshot()
                .unwrap();
            assert_eq!(
                state.snapshot.state,
                crate::services::runtime::EchoState::Error
            );
            assert!(fixture.partials.lock().unwrap().is_empty());
        }
        assert_eq!(provider.calls.lock().unwrap().len(), 1);
    });
}

// Keep: a local speech model makes drafts for a hosted correction as a hosted one does. It still
// hears every piece once. The final text is that of the draft, so the entry has no other request.
#[test]
fn a_local_recording_in_pieces_gives_its_drafts_to_the_hosted_correction() {
    use super::live_confirmation::take_drafts;
    use crate::services::dictation::live::tests::harness::{run, tick};
    use crate::services::polish::{HostedFixture, HostedModel, HostedReply};
    let _exclusive = HELPER.lock().unwrap();
    run(async {
        const TEXT: &str = "we will visit the old replaced near the river on monday morning";
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("fixture");
        let says = TEXT.replace("replaced", "sample");
        let frame = format!("\\{:03o}\\000\\000\\000{says}", says.len());
        script(
            &helper,
            &SUCCESS.replace("\\006\\000\\000\\000sample", &frame),
        );
        let fixture = Fixture::new(root.path(), helper, None);
        let hosted = HostedFixture::live(HostedModel::Gpt);
        let mut drafts = take_drafts(&fixture.app, &hosted);
        let sent = Arc::<Mutex<Vec<String>>>::default();
        let log = sent.clone();
        hosted.answer_with(move |text| {
            log.lock().unwrap().push(text.clone());
            async move { HostedReply::Edit(format!("Well, {text}")) }
        });
        fixture.select(TranscriptionSource::Local);
        // The key press is confirmed on this thread, whose clock stands still.
        let session =
            crate::commands::audio_capture::start_fixture_capture(&fixture.overlay, "one")
                .await
                .unwrap();
        assert!(session.live_confirmation_required);
        let piece = [vec![0.2; 32_000], vec![0.; 8_000]].concat();
        for chunk in piece.chunks(320) {
            fixture.input.feed_samples(&fixture.capture, chunk);
        }
        fixture.published.notified().await;
        assert_eq!(fixture.partials.lock().unwrap().len(), 1);
        tick(Duration::from_millis(4_999)).await;
        assert!(hosted.store.read_accounts().is_empty());
        tick(Duration::from_millis(1)).await;
        let edit = format!("Well, {TEXT}");
        let draft = drafts.recv().await.unwrap();
        assert_eq!(draft, ("one".into(), Some(edit.clone())));

        let request = fixture.feed(session, &[], false).await;
        let result = execute(fixture.app.handle(), &owner("overlay"), request.clone())
            .await
            .unwrap();
        assert_eq!(result.transcript.text, edit);
        assert_eq!(*sent.lock().unwrap(), [TEXT]);
        assert!(drafts.try_recv().is_err(), "a late draft");
        let id = &result.transcript.id;
        let (_, runs) = saved_usage(&fixture.db, id);
        assert_eq!(runs.len(), 1, "a piece was heard twice");
        check_drafted(&fixture.db, id, &["preview"], Some(TEXT));
        fixture.check(&request, &result, true);
    });
}
