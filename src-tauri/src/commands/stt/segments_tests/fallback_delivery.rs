//! The app around a local fallback: a real request to a server on this machine, saved keys in
//! memory, a temporary History and one delivery. The local engine answers in this process.
use super::super::{execute, interrupted_action, recover, Loopback, TranscribeArtifactRequest};
use super::fallback::{chosen, Helper};
use super::*;
use crate::audio::{
    tests::fixtures::{observe_capture, owner, FakeBackend, FakeInput},
    AudioCapturePolicy, DesktopAudioCapture, StopCapture,
};
use crate::commands::stt::{InterruptionAction, TranscribeArtifactResult};
use crate::services::credentials::{tests::CountingStore, CredentialService};
use crate::services::dictation::fallback::{Failure, Open};
use crate::services::local_engine::FAKE_STAGES;
use crate::services::{
    local_models::LocalModels, runtime::EchoRuntime, transcription_jobs::AttemptProof,
};
use crate::storage::{EchoStorage, LOCAL_MODEL_Q8};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{Listener, Manager};

const HOSTED: ProviderId = ProviderId::OpenAiTranscribe;

#[derive(Clone)]
enum Reply {
    Http(u16, String),
    /// The headers announce this many bytes and none follow.
    Announce(usize),
    Close,
}

fn words(text: &str) -> Reply {
    Reply::Http(200, json!({"text": text}).to_string())
}

type Hook = Box<dyn FnOnce() + Send>;

/// The provider on loopback. It keeps the key of every request.
struct Server {
    origin: String,
    keys: Arc<Mutex<Vec<String>>>,
    reply: Arc<Mutex<Reply>>,
    before_reply: Arc<Mutex<Option<Hook>>>,
}

impl Server {
    fn start(reply: Reply) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Self {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            keys: Arc::default(),
            reply: Arc::new(Mutex::new(reply)),
            before_reply: Arc::default(),
        };
        let (keys, reply) = (server.keys.clone(), server.reply.clone());
        let before = server.before_reply.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                keys.lock().unwrap().push(read_key(&mut stream));
                if let Some(hook) = before.lock().unwrap().take() {
                    hook();
                }
                let (status, length, body) = match reply.lock().unwrap().clone() {
                    Reply::Http(status, body) => (status, body.len(), body),
                    Reply::Announce(length) => (200, length, String::new()),
                    Reply::Close => continue,
                };
                let head = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all((head + &body).as_bytes());
            }
        });
        server
    }

    fn keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().clone()
    }

    fn answer(&self, reply: Reply) {
        *self.reply.lock().unwrap() = reply;
    }
}

/// Reads one whole request and returns its bearer key.
fn read_key(stream: &mut std::net::TcpStream) -> String {
    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
    loop {
        let read = stream.read(&mut buffer).unwrap();
        assert_ne!(read, 0, "the client left before its request was complete");
        request.extend_from_slice(&buffer[..read]);
        let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8(request[..end].to_vec()).unwrap();
        let field = |name: &str| {
            let mut lines = head.lines().filter_map(|line| line.split_once(": "));
            lines
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.to_owned())
        };
        let length: usize = field("content-length").unwrap().parse().unwrap();
        if request.len() >= end + 4 + length {
            let key = field("authorization").unwrap();
            return key.strip_prefix("Bearer ").unwrap().into();
        }
    }
}

struct Fixture {
    app: tauri::App<MockRuntime>,
    overlay: tauri::WebviewWindow<MockRuntime>,
    capture: DesktopAudioCapture,
    input: FakeInput,
    server: Server,
    helper: Arc<Helper>,
    store: CountingStore,
    /// The state of every job event, with the intent it names.
    events: Arc<Mutex<Vec<(String, String)>>>,
    db: PathBuf,
    _root: tempfile::TempDir,
}

impl Fixture {
    fn new(reply: Reply) -> Self {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("history.sqlite3");
        let storage = crate::storage::test_support::initialized(&db);
        storage
            .save_replacement_rules(
                0,
                &json!([{"heardAs":"sample","write":"replaced","enabled":true}]),
            )
            .unwrap();
        let store = CountingStore::default();
        let server = Server::start(reply);
        let helper = Arc::new(Helper::default());
        *helper.words.lock().unwrap() = Some("we all heard sample");
        // Anything that does not go to the server above ends at a closed port of this machine.
        let nowhere = reqwest::Proxy::all("http://127.0.0.1:9").unwrap();
        let app = mock_builder()
            .manage(storage)
            .manage(Arc::new(LocalModels::new(root.path().into())))
            .manage(CredentialService::new(store.clone()))
            .manage(TranscriptionJobs::default())
            .manage(CaptureDictations::default())
            .manage(EchoRuntime::default())
            .manage(reqwest::Client::builder().proxy(nowhere).build().unwrap())
            .manage(Loopback {
                client: crate::providers::single_attempt_builder()
                    .https_only(false)
                    .build()
                    .unwrap(),
                origin: server.origin.clone(),
            })
            .manage(helper.open() as Open)
            .build(mock_context(noop_assets()))
            .unwrap();
        let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
            .build()
            .unwrap();
        let events = Arc::<Mutex<Vec<_>>>::default();
        let seen = events.clone();
        app.listen_any("echo-stt-job", move |event| {
            let event: Value = serde_json::from_str(event.payload()).unwrap();
            let field = |name: &str| event[name].as_str().unwrap().to_owned();
            seen.lock()
                .unwrap()
                .push((field("intentId"), field("state")));
        });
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
                super::super::capture_event(&handle, &event);
                let runtime = handle.state::<EchoRuntime>();
                runtime.apply_capture_event(&event).unwrap();
            }),
        );
        capture.freeze_time();
        app.manage(capture.clone());
        let fixture = Self {
            app,
            overlay,
            capture,
            input,
            server,
            helper,
            store,
            events,
            db,
            _root: root,
        };
        fixture.patch(json!({
            "transcriptionSource": "hosted", "providerId": HOSTED.as_str(),
            "hostedFallback": chosen(),
        }));
        fixture.save_key("synthetic-1");
        fixture.store.reset_calls();
        fixture
    }

    fn patch(&self, patch: Value) {
        let storage = self.app.state::<EchoStorage>();
        let revision = storage.read_settings().unwrap().revision;
        storage
            .update_settings(revision, serde_json::from_value(patch).unwrap())
            .unwrap();
    }

    fn save_key(&self, key: &str) {
        save_key(self.app.handle(), key);
    }

    fn key_status(&self) -> Option<String> {
        let settings = self.app.state::<EchoStorage>().read_settings().unwrap();
        let statuses = settings.settings.provider_key_statuses;
        statuses.get(HOSTED.account()).cloned()
    }

    async fn record(&self, id: &str) -> TranscribeArtifactRequest {
        let session = crate::commands::audio_capture::start_fixture_capture(&self.overlay, id)
            .await
            .unwrap();
        for chunk in [0.2; 16_000].chunks(320) {
            self.input.feed_samples(&self.capture, chunk);
        }
        self.stop(id, session.session_id)
    }

    fn stop(&self, id: &str, session_id: String) -> TranscribeArtifactRequest {
        let meta = self
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: id.into(),
                session_id,
            })
            .unwrap();
        TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            intent_id: meta.intent_id,
            session_id: meta.session_id,
        }
    }

    async fn dictate(
        &self,
        id: &str,
    ) -> (
        TranscribeArtifactRequest,
        Result<TranscribeArtifactResult, SttJobError>,
    ) {
        let request = self.record(id).await;
        let result = execute(self.app.handle(), &owner("overlay"), request.clone()).await;
        (request, result)
    }

    async fn retry(
        &self,
        request: &TranscribeArtifactRequest,
        token: &str,
        dismiss: bool,
    ) -> Result<Option<TranscribeArtifactResult>, SttJobError> {
        let app = self.app.handle();
        recover(app, &owner("overlay"), request.clone(), token, dismiss).await
    }

    fn states(&self, id: &str) -> Vec<String> {
        let events = self.events.lock().unwrap();
        let own = events.iter().filter(|(intent, _)| intent == id);
        own.map(|(_, state)| state.clone()).collect()
    }

    fn kept(&self) -> usize {
        self.capture.snapshot().unwrap().artifact_count
    }

    fn history(&self) -> u64 {
        let reopened = crate::storage::test_support::initialized(&self.db);
        reopened.list_history(10, None).unwrap().total_count
    }

    /// One local row that names both models, with its stage timings, and one delivery.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        text: &str,
    ) {
        let record = &result.transcript;
        assert_eq!(record.text, text);
        assert_eq!(record.provider_id, "local");
        assert_eq!(record.provider_model.as_deref(), Some(LOCAL_MODEL_Q8));
        assert_eq!(record.fallback_from.as_deref(), Some(HOSTED.as_str()));
        assert_eq!((&record.prompt, &record.language), (&None, &None));
        assert_eq!(record.error_code, None);
        assert!(result.persistence.saved);
        let reopened = crate::storage::test_support::initialized(&self.db);
        let saved = reopened.get_transcript(&record.id).unwrap().unwrap().record;
        assert!(saved == *record);
        let connection = rusqlite::Connection::open(&self.db).unwrap();
        let mut query = connection
            .prepare("SELECT ms FROM transcript_stages WHERE transcript_id=?1 ORDER BY ms")
            .unwrap();
        let stages: Vec<f64> = query
            .query_map([&record.id], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(stages, [FAKE_STAGES.run_ms, FAKE_STAGES.load_ms.unwrap()]);
        self.check_one_delivery(request, result);
    }

    fn check_one_delivery(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
    ) {
        let jobs = self.app.state::<TranscriptionJobs>();
        let proof = AttemptProof {
            intent_id: request.intent_id.clone(),
            session_id: request.session_id.clone(),
            artifact_id: request.artifact_id.clone(),
            transcript_id: result.transcript.id.clone(),
        };
        let text = &result.transcript.text;
        let claims = (0..3)
            .filter_map(|_| jobs.claim_delivery("overlay", &proof, text, (true, true)))
            .count();
        assert_eq!(claims, 1);
        jobs.complete_delivery("overlay", &request.intent_id)
            .unwrap();
        assert_eq!(self.kept(), 0);
    }
}

fn save_key(app: &tauri::AppHandle<MockRuntime>, key: &str) {
    app.state::<CredentialService>()
        .save(&app.state::<EchoStorage>(), HOSTED, key, |_| {})
        .unwrap();
}

const FINISHED: [&str; 4] = [
    "transcribing",
    "fallback_pending",
    "fallback_running",
    "completed",
];

// Keep: whatever a provider answers instead of text, the recording is sent once, the key is read
// once, and one local transcript is saved and delivered. The next recording asks Hosted again,
// except that a refused key stays refused and is neither read nor sent.
#[test]
fn a_failed_answer_is_replaced_by_one_saved_and_delivered_local_transcript() {
    tauri::async_runtime::block_on(async {
        for (case, reply) in [
            ("401", Reply::Http(401, "{}".into())),
            ("403", Reply::Http(403, "{}".into())),
            ("402", Reply::Http(402, "{}".into())),
            ("429", Reply::Http(429, "{}".into())),
            ("500", Reply::Http(500, "{}".into())),
            ("no json", Reply::Http(200, "not json".into())),
            ("no transcript", Reply::Http(200, "{}".into())),
            (
                "no string",
                Reply::Http(200, json!({"text": 5}).to_string()),
            ),
            ("oversized", Reply::Announce(3 * 1024 * 1024)),
            ("cut off", Reply::Announce(64)),
            ("closed", Reply::Close),
        ] {
            let f = Fixture::new(reply);
            let (request, result) = f.dictate("first").await;
            let result = result.unwrap_or_else(|error| panic!("{case}: {error:?}"));
            assert_eq!(f.server.keys(), ["synthetic-1"], "{case}");
            assert_eq!(f.store.calls(), ["construct", "read"], "{case}");
            assert_eq!(f.helper.counts(), (1, 1, 1), "{case}");
            assert_eq!(f.states("first"), FINISHED, "{case}");
            f.check_local(&request, &result, "we all heard replaced");
            assert_eq!(f.history(), 1);

            f.server.answer(words("hosted sample"));
            f.store.reset_calls();
            let refused = matches!(case, "401" | "403");
            let status = refused.then_some("invalid");
            assert_eq!(f.key_status().as_deref(), status, "{case}");
            let (request, result) = f.dictate("second").await;
            let result = result.unwrap();
            if refused {
                f.check_local(&request, &result, "we all heard replaced");
                assert_eq!(f.server.keys().len(), 1);
                assert!(f.store.calls().is_empty(), "a refused key was read again");
                assert_eq!(f.key_status().as_deref(), Some("invalid"));
                f.save_key("synthetic-2");
                let (_, result) = f.dictate("third").await;
                assert_eq!(result.unwrap().transcript.text, "hosted replaced");
                assert_eq!(f.server.keys(), ["synthetic-1", "synthetic-2"]);
            } else {
                assert_eq!(result.transcript.text, "hosted replaced");
                assert_eq!(result.transcript.fallback_from, None);
                f.check_one_delivery(&request, &result);
                assert_eq!(f.states("second"), ["transcribing", "completed"]);
                assert_eq!(f.helper.counts(), (1, 1, 1));
            }
        }
    });
}

// Keep: a missing key is known from saved settings, so nothing is read or sent for it. A key
// that changes at any point of the request fails it, and the new key is not used mid-run.
#[test]
fn a_missing_or_changed_key_finishes_locally_and_the_new_key_never_carries_the_recording() {
    tauri::async_runtime::block_on(async {
        for case in ["missing", "gone from the store", "read", "answer"] {
            let f = Fixture::new(words("hosted sample"));
            let app = f.app.handle().clone();
            let (changed, done) = std::sync::mpsc::channel();
            let replace = move || {
                save_key(&app, "synthetic-2");
                let _ = changed.send(());
            };
            match case {
                "missing" => {
                    let service = f.app.state::<CredentialService>();
                    let storage = f.app.state::<EchoStorage>();
                    service.remove(&storage, HOSTED, |_| {}).unwrap();
                }
                "gone from the store" => f.store.forget_keys(),
                // The save waits for the read to end, so it lands while the request is on its way.
                "read" => f.store.pause_after_read(move || {
                    std::thread::spawn(replace);
                }),
                _ => *f.server.before_reply.lock().unwrap() = Some(Box::new(replace)),
            }
            if case == "read" {
                *f.server.before_reply.lock().unwrap() = Some(Box::new(move || {
                    done.recv().unwrap();
                }));
            }
            f.store.reset_calls();
            let (request, result) = f.dictate("first").await;
            f.check_local(&request, &result.unwrap(), "we all heard replaced");
            let keys = f.server.keys();
            match case {
                "missing" => assert_eq!((keys.len(), f.store.calls().len()), (0, 0)),
                "gone from the store" => {
                    assert_eq!(keys.len(), 0);
                    assert_eq!(f.store.calls(), ["construct", "read"]);
                }
                "read" => assert!(keys.is_empty() || keys == ["synthetic-1"], "{keys:?}"),
                _ => assert_eq!(keys, ["synthetic-1"]),
            }
            assert_eq!(f.states("first"), FINISHED, "{case}");
            assert_ne!(f.key_status().as_deref(), Some("valid"));
        }
    });
}

// Keep: a store that cannot be read and a recording without speech are not provider failures.
#[test]
fn an_unreadable_store_and_an_empty_answer_start_no_local_run() {
    tauri::async_runtime::block_on(async {
        let f = Fixture::new(words("hosted sample"));
        f.store.deny_reads(true);
        let (_, result) = f.dictate("denied").await;
        let result = result.unwrap();
        assert_eq!(result.transcript.text, "[Transcription gap]");
        assert_eq!(result.transcript.fallback_from, None);
        assert_eq!((f.server.keys().len(), f.helper.counts()), (0, (0, 0, 0)));
        assert_eq!(f.states("denied"), ["transcribing", "completed"]);

        let f = Fixture::new(words("  "));
        let (_, result) = f.dictate("quiet").await;
        assert_eq!(result.unwrap_err().code, SttJobErrorCode::InvalidAudio);
        assert_eq!((f.server.keys().len(), f.helper.counts()), (1, (0, 0, 0)));
        assert_eq!(f.states("quiet"), ["transcribing", "failed"]);
        assert_eq!((f.kept(), f.history()), (0, 0));
    });
}

fn failing() -> Fixture {
    Fixture::new(Reply::Http(500, "{}".into()))
}

// Keep: a missing model ends the dictation. Another try would find it missing again.
#[test]
fn a_missing_model_ends_with_its_reason_and_no_retry() {
    tauri::async_runtime::block_on(async {
        let f = failing();
        f.helper.missing.store(true, Ordering::SeqCst);
        let (_, result) = f.dictate("first").await;
        let error = result.unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(error.fallback, Some(Failure::Unavailable));
        assert_eq!(error.recovery, None);
        assert_eq!(
            serde_json::to_value(&error).unwrap()["fallback"],
            "unavailable"
        );
        assert_eq!((f.kept(), f.history()), (0, 0));
        assert_eq!(f.states("first").last().unwrap(), "failed");
    });
}

// Keep: one failed local run keeps the audio for one retry of at most a minute. The retry sends
// nothing to the provider, and nothing is left after it, whichever way it ends.
#[test]
fn a_failed_run_offers_one_retry_and_nothing_after_it() {
    tauri::async_runtime::block_on(async {
        for case in ["success", "failure", "missing", "dismiss", "expiry", "quit"] {
            let f = failing();
            let dictations = f.app.state::<CaptureDictations>();
            *dictations.test_deadlines.lock().unwrap() = Some(TestDeadlines::default());
            *f.helper.fail_run.lock().unwrap() = Some(0);
            let (request, result) = f.dictate("first").await;
            let error = result.unwrap_err();
            assert_eq!(error.fallback, Some(Failure::Failed));
            let offer = error.recovery.clone().expect("a retry");
            let public = serde_json::to_value(&error).unwrap();
            assert_eq!(public["recovery"]["fallback"], true);
            assert!((1..=60_000).contains(&offer.expires_in_ms));
            assert_eq!((f.kept(), f.history()), (1, 0));
            assert_eq!(f.helper.counts(), (1, 1, 0));
            f.store.reset_calls();
            match case {
                "success" => {
                    let result = f.retry(&request, &offer.token, false).await.unwrap();
                    f.check_local(&request, &result.unwrap(), "we all heard replaced");
                    assert_eq!(f.helper.counts(), (2, 2, 1));
                }
                "failure" | "missing" => {
                    let reason = if case == "missing" {
                        f.helper.missing.store(true, Ordering::SeqCst);
                        Failure::Unavailable
                    } else {
                        *f.helper.fail_run.lock().unwrap() = Some(1);
                        Failure::Failed
                    };
                    let error = f.retry(&request, &offer.token, false).await.unwrap_err();
                    assert_eq!(error.code, SttJobErrorCode::LocalFailed);
                    assert_eq!((error.fallback, error.recovery), (Some(reason), None));
                }
                "dismiss" => {
                    let result = f.retry(&request, &offer.token, true).await.unwrap();
                    assert!(result.is_none());
                }
                "expiry" => dictations.advance_deadlines(Duration::from_secs(60)).await,
                _ => assert!(dictations.cancel_all().is_empty()),
            }
            let counts = f.helper.counts();
            let replay = f.retry(&request, &offer.token, false).await.unwrap_err();
            assert_eq!(replay.code, SttJobErrorCode::InvalidJob, "{case}");
            assert_eq!(f.helper.counts(), counts, "{case}");
            wait_until(|| f.kept() == 0).await;
            assert_eq!(f.server.keys().len(), 1, "{case} sent the recording again");
            assert!(f.store.calls().is_empty(), "{case} read the key again");
            assert_eq!(f.history(), u64::from(case == "success"));
        }
    });
}

// Keep: canceling and quitting reach a local run that has replaced a provider.
#[test]
fn canceling_or_quitting_during_the_local_run_saves_and_keeps_nothing() {
    tauri::async_runtime::block_on(async {
        for quit in [false, true] {
            let f = failing();
            let (go, hold) = std::sync::mpsc::channel::<()>();
            *f.helper.hold.lock().unwrap() = Some(hold);
            let request = f.record("first").await;
            let app = f.app.handle().clone();
            let running = tauri::async_runtime::spawn(async move {
                execute(&app, &owner("overlay"), request).await
            });
            wait_until(|| f.helper.counts().1 == 1).await;
            let dictations = f.app.state::<CaptureDictations>();
            if quit {
                assert_eq!(dictations.cancel_all().len(), 1);
            } else {
                assert!(dictations.cancel_session("first", None).is_some());
            }
            let error = running.await.unwrap().unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::JobCanceled);
            drop(go);
            wait_until(|| f.kept() == 0).await;
            assert_eq!((f.history(), f.helper.counts()), (0, (1, 1, 0)));
        }
    });
}

// Keep: an interrupted recording waits for the user. Recovering it sends it to the provider
// once, and a failure there may end with the local model, in History only.
#[test]
fn an_interrupted_recording_runs_locally_only_after_the_user_recovers_it() {
    tauri::async_runtime::block_on(async {
        let f = failing();
        let window = &f.overlay;
        let session = crate::commands::audio_capture::start_fixture_capture(window, "first")
            .await
            .unwrap();
        for chunk in [0.2; 16_000].chunks(320) {
            f.input.feed_samples(&f.capture, chunk);
        }
        f.input
            .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
        let meta = f
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: "first".into(),
                session_id: session.session_id,
            })
            .unwrap();
        let offer = f.app.state::<CaptureDictations>().offer(&meta).unwrap();
        assert_eq!((f.server.keys().len(), f.helper.counts()), (0, (0, 0, 0)));
        let request = TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            intent_id: meta.intent_id,
            session_id: meta.session_id,
        };
        let result = interrupted_action(
            f.app.handle(),
            &owner("overlay"),
            request.clone(),
            &offer.token,
            InterruptionAction::Recover,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.transcript.text, "we all heard replaced");
        assert_eq!(
            result.transcript.fallback_from.as_deref(),
            Some(HOSTED.as_str())
        );
        assert_eq!((f.server.keys().len(), f.helper.counts()), (1, (1, 1, 1)));
        let jobs = f.app.state::<TranscriptionJobs>();
        let proof = AttemptProof {
            intent_id: request.intent_id,
            session_id: request.session_id,
            artifact_id: request.artifact_id,
            transcript_id: result.transcript.id.clone(),
        };
        let text = &result.transcript.text;
        assert!(jobs
            .claim_delivery("overlay", &proof, text, (true, true))
            .is_none());
        assert_eq!((f.kept(), f.history()), (0, 1));
    });
}

// Keep: local text is corrected once like any other, after Replacements. A Hosted correction the
// user allowed still receives it, and one they ended since does not.
#[test]
fn local_text_passes_once_through_the_correction_that_is_still_allowed() {
    use crate::services::polish::{HostedFixture, Ready};
    const EDIT: &str = "We all heard replaced.";
    tauri::async_runtime::block_on(async {
        for case in ["local", "hosted", "revoked"] {
            let f = failing();
            // The correction key lives in another account than the failing speech key.
            f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
            let calls = Arc::new(AtomicUsize::new(0));
            let hosted = (case != "local").then(HostedFixture::gpt);
            if let Some(hosted) = &hosted {
                hosted.reply("we all heard replaced", EDIT, calls.clone());
                let storage = f.app.state::<EchoStorage>();
                let groq = "groq-whisper-turbo";
                storage.set_provider_key_saved(groq, true).unwrap();
                let revision = storage.read_settings().unwrap().revision;
                let slot = crate::providers::keys::GroqSlot::Speech;
                storage.select_groq(revision, slot, None).unwrap();
                f.app.manage(hosted.polish.clone());
            }
            let request = f.record("first").await;
            let app = f.app.handle();
            if case == "local" {
                let count = calls.clone();
                let ready = Ready::new(move |body| {
                    count.fetch_add(1, Ordering::SeqCst);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        body["messages"][1]["content"],
                        json!({"dictation": "we all heard replaced"}).to_string()
                    );
                    let content = json!({"dictation": EDIT}).to_string();
                    let reply = json!({"choices": [{"finish_reason": "stop", "message": {
                        "role": "assistant", "content": content}}]});
                    Box::pin(async move { Ok(reply.to_string().into_bytes()) })
                });
                let entries = app.state::<CaptureDictations>();
                let entry = entries.lookup(&owner("overlay"), &request, None).unwrap();
                assert!(entry.run.polish.set(ready).is_ok());
            }
            if case == "revoked" {
                hosted.as_ref().unwrap().switch();
            }
            let result = execute(app, &owner("overlay"), request.clone())
                .await
                .unwrap();
            let (text, sent) = match case {
                "revoked" => ("we all heard replaced", 0),
                _ => (EDIT, 1),
            };
            f.check_local(&request, &result, text);
            assert_eq!(calls.load(Ordering::SeqCst), sent, "{case}");
        }
    });
}

// Keep: with Debug log on, each automatic attempt leaves one line of closed words, and a retry
// leaves none. The log facade accepts one logger per process, so this runs in a child process.
#[test]
fn one_automatic_attempt_leaves_one_closed_record_only_with_debug_log_on() {
    const CHILD: &str = "ECHO_TEST_FALLBACK_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let status = crate::test_support::clear_child_environment(&mut command)
            .env(CHILD, "1")
            .args([
                "--exact",
                "commands::stt::segments::tests::fallback_delivery::one_automatic_attempt_leaves_one_closed_record_only_with_debug_log_on",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    struct Records(Mutex<Vec<String>>);
    static RECORDS: Records = Records(Mutex::new(Vec::new()));
    impl log::Log for Records {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
        fn flush(&self) {}
    }
    log::set_logger(&RECORDS).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    let taken = || std::mem::take(&mut *RECORDS.0.lock().unwrap());
    tauri::async_runtime::block_on(async {
        for (case, reply, trigger, outcome) in [
            ("off", 500, "", ""),
            ("completed", 500, "request_failed", "completed"),
            ("silent", 401, "key_rejected", "no_speech"),
            ("missing", 429, "request_failed", "unavailable"),
            ("failed", 403, "key_rejected", "failed"),
            ("unreadable", 200, "invalid_response", "completed"),
        ] {
            let f = Fixture::new(Reply::Http(reply, "private provider body".into()));
            f.patch(json!({"debugLoggingEnabled": case != "off"}));
            match case {
                "silent" => f.helper.quiet.store(true, Ordering::SeqCst),
                "missing" => f.helper.missing.store(true, Ordering::SeqCst),
                "failed" => *f.helper.fail_run.lock().unwrap() = Some(0),
                _ => {}
            }
            taken();
            let (request, result) = f.dictate("first").await;
            if case == "failed" {
                let token = result.unwrap_err().recovery.unwrap().token;
                f.retry(&request, &token, false).await.unwrap();
            }
            let expected = (case != "off").then(|| {
                format!(
                    "hosted_fallback mode=regular hosted={} local={LOCAL_MODEL_Q8} trigger={trigger} outcome={outcome}",
                    HOSTED.as_str()
                )
            });
            let mut lines = taken();
            lines.retain(|line| line.contains("fallback"));
            assert_eq!(lines, Vec::from_iter(expected), "{case}");
        }
    });
}

// Keep: a long local run outlives the first lease of its audio. The lease is renewed until the
// text is there, and the audio is gone afterwards.
#[test]
fn the_audio_lease_is_renewed_through_a_long_local_run_and_released_after_it() {
    tauri::async_runtime::block_on(async {
        let f = failing();
        let (go, hold) = std::sync::mpsc::channel::<()>();
        *f.helper.hold.lock().unwrap() = Some(hold);
        let request = f.record("first").await;
        let entry = f
            .app
            .state::<CaptureDictations>()
            .lookup(&owner("overlay"), &request, None)
            .unwrap();
        let overlay = owner("overlay");
        let mut bundle =
            crate::commands::stt::pipeline::read_bundle(&f.capture, &overlay, &entry.request, true)
                .await
                .unwrap();
        entry.bind(&bundle);
        let (audio, first) = (bundle.audio.clone(), bundle.lease_id.clone());
        let (capture, helper) = (f.capture.clone(), f.helper.clone());
        let (id, reader) = (request.artifact_id.clone(), overlay.clone());
        let lease = first.clone();
        let slow = tauri::async_runtime::spawn(async move {
            wait_until(|| helper.counts().1 == 1).await;
            wait_until(|| {
                capture
                    .read_artifact(reader.clone(), id.clone(), lease.clone())
                    .is_err()
            })
            .await;
            go.send(()).unwrap();
        });
        let completion = entry.run.release(&audio);
        let interval = Duration::from_millis(20);
        let result = maintain_lease(
            completion,
            &f.capture,
            &overlay,
            &entry.request,
            &mut bundle,
            interval,
        )
        .await;
        let (job, done) = result.unwrap();
        slow.await.unwrap();
        assert_ne!(bundle.lease_id, first);
        let jobs = f.app.state::<TranscriptionJobs>();
        let done = crate::commands::stt::pipeline::finish_provider_work(
            &f.capture,
            &overlay,
            &jobs,
            &job,
            bundle,
            Ok(done),
        )
        .await
        .unwrap();
        assert_eq!(
            done.provider.provider.transcript, "we all heard replaced",
            "the kept audio was not transcribed locally"
        );
        assert_eq!(f.kept(), 0);
    });
}
