use super::super::{capture_event, execute, recover, TranscribeArtifactRequest};
use super::*;
use crate::audio::{
    tests::fixtures::{observe_capture, owner, FakeBackend, FakeInput},
    AudioCapturePolicy, DesktopAudioCapture, StopCapture,
};
use crate::services::{
    local_models::LocalModels, runtime::EchoRuntime, transcription_jobs::AttemptProof,
};
use crate::storage::{EchoStorage, SettingsPatch, TranscriptionSource, LOCAL_MODEL};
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

struct Fixture {
    app: tauri::App<MockRuntime>,
    overlay: tauri::WebviewWindow<MockRuntime>,
    capture: DesktopAudioCapture,
    input: FakeInput,
    models: Arc<LocalModels>,
    partials: Arc<Mutex<Vec<PartialTranscriptEvent>>>,
    db: PathBuf,
}

impl Fixture {
    fn new(root: &Path, helper: PathBuf, model: Option<&Path>) -> Self {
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
        // No credential service is installed. Only the explicit fake can serve Hosted.
        let app = mock_builder()
            .manage(storage)
            .manage(models.clone())
            .manage(TranscriptionJobs::default())
            .manage(CaptureDictations::with_partial_publisher(Arc::new(
                move |e| sink.lock().unwrap().push(e),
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
            db,
        }
    }

    fn select(&self, source: TranscriptionSource) {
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

    async fn record(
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

    fn check(
        &self,
        req: &TranscribeArtifactRequest,
        result: &crate::commands::stt::TranscribeArtifactResult,
    ) {
        let record = &result.transcript;
        assert!(result.persistence.saved && !record.text.trim().is_empty());
        assert_eq!(record.provider_id, "local");
        assert_eq!(record.provider_model.as_deref(), Some(LOCAL_MODEL));
        assert!(
            record.language.is_none()
                && record.prompt.is_none()
                && record.timings.provider_ms.is_none()
        );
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
        assert_eq!(count, 2);
        assert_eq!(self.capture.snapshot().unwrap().artifact_count, 0);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.state::<CaptureDictations>().cancel_all();
        self.capture.shutdown();
    }
}

fn script(path: &Path, body: &str) {
    let source = format!(
        r#"#!/bin/sh
read_frame() {{
    set -- $(/bin/dd bs=1 count=12 2>/dev/null | /usr/bin/od -An -tu4)
    [ "$#" -eq 3 ] || exit 0
    frame_op=$2
    frame_size=$3
    /usr/bin/head -c "$3" >/dev/null || exit 1
}}
read_frame
{}
"#,
        body
    );
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

const SUCCESS: &str = r#"
printf 'EIPC\001\000\001\200\000\000\000\000'
while read_frame; do
    printf 'EIPC\001\000\002\200\006\000\000\000sample'
done"#;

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
        app.state::<EchoStorage>()
            .save_replacement_rules(1, &serde_json::json!([]))
            .unwrap();
        script(&helper, SUCCESS);
        let result = recover(app, &overlay, req.clone(), &proof.token, false)
            .await
            .unwrap()
            .unwrap();
        fixture.check(&req, &result);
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
            r#"printf 'EIPC\001\000\001\200\000\000\000\000'
read_frame
printf 'EIPC\001\000\002\200\006\000\000\000sample'
read_frame
printf 'EIPC\001\000\002\200\001\000\001\000'"#,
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
        crate::services::local_engine::shutdown();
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
    tauri::async_runtime::block_on(async {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path(), helper, Some(&model));
        for (intent, repeats, auto) in [
            ("short", 1, false),
            ("long", 5, false),
            ("automatic", 5, true),
        ] {
            fixture.partials.lock().unwrap().clear();
            let req = fixture.record(intent, &pieces.repeat(repeats), auto).await;
            let result = execute(fixture.app.handle(), &owner("overlay"), req.clone())
                .await
                .unwrap();
            assert_eq!(result.transcript.duration_ms >= 60000, repeats > 1);
            assert!(!fixture.partials.lock().unwrap().is_empty());
            fixture.check(&req, &result);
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
printf 'EIPC\001\000\001\200\000\000\000\000'
read_frame
[ "$frame_op" = 131073 ] && [ "$frame_size" = 32000 ] || exit 1
printf 'EIPC\001\000\002\200\006\000\000\000sample'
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
