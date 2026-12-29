//! The app around a live dictation: a capture that the test feeds, a provider on loopback, saved
//! keys in memory, a temporary History and one delivery. Only the injected factory makes it live.
use super::super::{execute, TranscribeArtifactRequest};
use super::*;
use crate::audio::{
    tests::fixtures::{observe_capture, owner, FakeBackend, FakeInput},
    AudioCapturePolicy, CancelCapture, CaptureError, CaptureErrorCode, CaptureEvent, CapturePhase,
    DesktopAudioCapture, StopCapture,
};
use crate::commands::audio_capture::start_fixture_capture;
use crate::commands::stt::events::{overlay_live_publisher, overlay_partial_publisher};
use crate::commands::stt::{pipeline, TranscribeArtifactResult};
use crate::providers::live::fixtures::{BinaryFixture, JsonFixture};
use crate::providers::live::LiveAdapter;
use crate::services::apple_speech::AppleSpeech;
use crate::services::credentials::{tests::CountingStore, CredentialService};
use crate::services::dictation::fallback::Open;
use crate::services::dictation::live::tests::harness::{
    run, settle, tick, Listener as Provider, Peer, Protocol, Sent, WhileReading, CHUNK, PROTOCOLS,
};
use crate::services::dictation::live::{
    LiveFactory, LivePreviewEvent, LiveStart, LIVE_DRAIN_TIMEOUT,
};
use crate::services::dictation::ActiveJob;
use crate::services::local_models::LocalModels;
use crate::services::polish::Polish;
use crate::services::runtime::{Activity, EchoErrorCode, EchoRuntime, EchoState};
use crate::services::transcript_delivery::{deliver_authorized, DeliveryError, DeliveryPlatform};
use crate::services::transcription_jobs::{AttemptProof, MAX_ACTIVE_JOBS};
use crate::services::updater::{self, UpdaterService};
use crate::storage::{EchoStorage, HostedFallback, LocalModel};
use futures_util::{future::join, FutureExt};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, MockRuntime};
use tauri::{Listener, Manager};
use tokio::sync::{oneshot, watch};

pub(super) const HOSTED: ProviderId = ProviderId::DeepgramNova3;
pub(super) const KEY: &str = "invented-key-93ab";
pub(super) const SECOND: usize = 16_000;
/// How long the JSON protocol waits after the last audio before it asks for the final result.
pub(super) const QUIET: Duration = Duration::from_millis(500);

pub(super) type Outcome = Result<TranscribeArtifactResult, SttJobError>;

type Act = Box<dyn FnOnce() + Send>;

/// Runs in the capture event of this name.
type During = (&'static str, Box<dyn FnOnce(&CaptureEvent) + Send>);

/// Belongs to one adapter and counts it once that is dropped.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) struct Fixture {
    pub app: tauri::App<MockRuntime>,
    pub overlay: tauri::WebviewWindow<MockRuntime>,
    pub capture: DesktopAudioCapture,
    pub input: FakeInput,
    pub provider: Provider,
    pub protocol: Protocol,
    pub store: CountingStore,
    pub previews: Arc<Mutex<Vec<LivePreviewEvent>>>,
    /// Every text that the overlay window heard, as it came through the app.
    pub told: watch::Sender<Vec<Value>>,
    /// The answer the next recording waits for before anything is sent. Without one it dictates.
    pub gesture: Arc<Mutex<Option<oneshot::Receiver<bool>>>>,
    /// How often the factory was asked for a live session.
    asked: Arc<AtomicUsize>,
    /// How many of the adapters it gave have been dropped.
    dropped: Arc<AtomicUsize>,
    /// What a claim for each recording could name, as far as its events told. No text has the id.
    claims: Arc<Mutex<Vec<AttemptProof>>>,
    /// Runs once, after the next stop was announced and before its recording is complete.
    stopping: Arc<Mutex<Option<Act>>>,
    /// Runs once, on the thread of the capture and right after the app saw the event.
    during: Arc<Mutex<Option<During>>>,
    /// The state of every job event, with the intent it names.
    events: Arc<Mutex<Vec<(String, String)>>>,
    db: PathBuf,
    _root: tempfile::TempDir,
}

impl Fixture {
    pub fn new(protocol: Protocol) -> Self {
        Self::with(protocol, true, |_| {})
    }

    /// `prepare` adds to the app before its first recording. Only `live` gives it a factory.
    pub fn with(
        protocol: Protocol,
        live: bool,
        prepare: impl FnOnce(&tauri::App<MockRuntime>),
    ) -> Self {
        let limits = AudioCapturePolicy {
            minimum_capture_duration: Duration::ZERO,
            minimum_sample_count: 0,
            ..Default::default()
        };
        Self::within(limits, FakeBackend::continuous(), protocol, live, prepare)
    }

    /// `with` allows a recording of any length. Here the limits of the capture are given.
    pub fn within(
        limits: AudioCapturePolicy,
        (backend, input): (FakeBackend, FakeInput),
        protocol: Protocol,
        live: bool,
        prepare: impl FnOnce(&tauri::App<MockRuntime>),
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().canonicalize().unwrap();
        let db = folder.join("history.sqlite3");
        let storage = crate::storage::test_support::initialized(&db);
        storage
            .save_replacement_rules(
                0,
                &json!([{"heardAs":"muestra","write":"sustituto","enabled":true}]),
            )
            .unwrap();
        let store = CountingStore::default();
        let provider = Provider::bind();
        let previews = Arc::<Mutex<Vec<_>>>::default();
        let shown = previews.clone();
        let gesture = Arc::<Mutex<Option<oneshot::Receiver<bool>>>>::default();
        let (next, origin) = (gesture.clone(), provider.origin);
        let asked = Arc::<AtomicUsize>::default();
        let count = asked.clone();
        let dropped = Arc::<AtomicUsize>::default();
        let drops = dropped.clone();
        // A recorded upload would end at a closed port of this machine.
        let nowhere = reqwest::Proxy::all("http://127.0.0.1:9").unwrap();
        let app = mock_builder()
            .manage(storage)
            .manage(Arc::new(LocalModels::new(folder)))
            .manage(CredentialService::new(store.clone()))
            .manage(TranscriptionJobs::default())
            .manage(EchoRuntime::default())
            .manage(reqwest::Client::builder().proxy(nowhere).build().unwrap())
            .invoke_handler(tauri::generate_handler![
                crate::commands::audio_capture::confirm_live_dictation,
                crate::commands::apple_speech::get_apple_speech_status,
                crate::commands::credentials::provider_api_key_presence,
                crate::commands::local_models::get_local_engine_status,
                crate::commands::local_models::get_local_model_status,
                crate::commands::polish::get_polish_preferences,
                crate::commands::polish::get_polish_status,
                crate::commands::polish::preview_polish_prompt,
                crate::commands::provider_credentials::get_provider_credentials,
                crate::commands::storage::replacements::get_replacement_rules,
                crate::commands::stt::get_phrasebook_fit,
                crate::commands::update::get_update_status,
            ])
            .build(mock_context(noop_assets()))
            .unwrap();
        let to_overlay = overlay_live_publisher(app.handle().clone());
        app.manage(
            CaptureDictations::with_partial_publisher(overlay_partial_publisher(
                app.handle().clone(),
            ))
            .with_live_previews(Arc::new(move |event| {
                shown.lock().unwrap().push(event.clone());
                to_overlay(event);
            })),
        );
        if live {
            app.manage(LiveFactory::new(move |settings, _| {
                count.fetch_add(1, Ordering::Relaxed);
                assert_eq!(settings.provider_id, Some(HOSTED));
                let opened = None;
                let adapter: Box<dyn LiveAdapter> = match protocol {
                    Protocol::Binary => Box::new(BinaryFixture { origin, opened }),
                    _ => Box::new(JsonFixture { origin, opened }),
                };
                let held = Held(drops.clone());
                let act = move || {
                    let _ = &held;
                };
                let adapter = Box::new(WhileReading { adapter, act });
                let gesture = next.lock().unwrap().take();
                Some(LiveStart {
                    adapter,
                    confirmation: Box::pin(async {
                        match gesture {
                            Some(gesture) => gesture.await.unwrap_or(false),
                            None => true,
                        }
                    }),
                })
            }));
        }
        prepare(&app);
        let overlay = tauri::WebviewWindowBuilder::new(&app, "overlay", Default::default())
            .build()
            .unwrap();
        let told = watch::Sender::<Vec<_>>::default();
        let hears = told.clone();
        overlay.listen("echo-partial-transcript", move |event| {
            let event = serde_json::from_str(event.payload()).unwrap();
            hears.send_modify(|told| told.push(event));
        });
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
        let claims = Arc::<Mutex<Vec<_>>>::default();
        let stopping = Arc::<Mutex<Option<Act>>>::default();
        let (named, stops) = (claims.clone(), stopping.clone());
        let during = Arc::<Mutex<Option<During>>>::default();
        let held = during.clone();
        let capture = observe_capture(
            backend.with_format(16_000, 1),
            limits,
            Arc::new(move |event| {
                super::super::capture_event(&handle, &event);
                let own = |(outcome, _): &mut During| *outcome == event.outcome;
                let act = held.lock().unwrap().take_if(own);
                if let Some((_, act)) = act {
                    act(&event);
                }
                let runtime = handle.state::<EchoRuntime>();
                let _ = runtime.apply_capture_event(&event);
                match event.outcome {
                    "first_callback" | "segment_closed" => {
                        named.lock().unwrap().push(AttemptProof {
                            intent_id: event.intent_id.unwrap(),
                            session_id: event.session_id.unwrap(),
                            artifact_id: event.artifact_id.unwrap_or_default(),
                            transcript_id: "none".into(),
                        })
                    }
                    "stop_requested" => {
                        if let Some(act) = stops.lock().unwrap().take() {
                            act();
                        }
                    }
                    _ => {}
                }
            }),
        );
        capture.freeze_time();
        app.manage(capture.clone());
        let fixture = Self {
            app,
            overlay,
            capture,
            input,
            provider,
            protocol,
            store,
            previews,
            told,
            gesture,
            asked,
            dropped,
            claims,
            stopping,
            during,
            events,
            db,
            _root: root,
        };
        fixture.patch(json!({
            "transcriptionSource": "hosted", "providerId": HOSTED.as_str(),
        }));
        if live {
            // The injected adapter stands in for the one that this mode chooses.
            fixture.patch(json!({"deepgramMode": "live"}));
        }
        fixture.save_key(KEY);
        fixture.store.reset_calls();
        fixture
    }

    pub fn patch(&self, patch: Value) {
        let storage = self.app.state::<EchoStorage>();
        let revision = storage.read_settings().unwrap().revision;
        storage
            .update_settings(revision, serde_json::from_value(patch).unwrap())
            .unwrap();
    }

    pub fn save_key(&self, key: &str) {
        self.app
            .state::<CredentialService>()
            .save(&self.app.state::<EchoStorage>(), HOSTED, key, |_| {})
            .unwrap();
    }

    /// Makes the next recording wait for the returned answer.
    pub fn hold_gesture(&self) -> oneshot::Sender<bool> {
        let (decide, decided) = oneshot::channel();
        *self.gesture.lock().unwrap() = Some(decided);
        decide
    }

    /// Stops the thread of the capture in its next `outcome` event, which the app has seen. `act`
    /// runs there first and its answer comes back. The thread goes on once the sender is dropped.
    pub fn hold_capture<T: Send + 'static>(
        &self,
        outcome: &'static str,
        act: impl FnOnce(&CaptureEvent) -> T + Send + 'static,
    ) -> (std::sync::mpsc::Receiver<T>, std::sync::mpsc::Sender<()>) {
        let (answer, answered) = std::sync::mpsc::channel();
        let (go_on, waits) = std::sync::mpsc::channel();
        let act = move |event: &CaptureEvent| {
            let _ = answer.send(act(event));
            let _ = waits.recv();
        };
        *self.during.lock().unwrap() = Some((outcome, Box::new(act)));
        (answered, go_on)
    }

    pub async fn start(&self, id: &str) -> Result<String, CaptureError> {
        let started = start_fixture_capture(&self.overlay, id).await;
        started.map(|session| session.session_id)
    }

    pub fn speak(&self, samples: usize) {
        for chunk in speech(samples).chunks(1_237) {
            self.input.feed_samples(&self.capture, chunk);
        }
    }

    /// Completes the upgrade of the next connection. The recorded audio follows at once.
    pub async fn connect(&self) -> Peer {
        self.provider.accept().await.complete(self.protocol).await
    }

    pub fn stop(&self, id: &str, session: &str) -> TranscribeArtifactRequest {
        let meta = self
            .capture
            .stop(StopCapture {
                owner: owner("overlay"),
                intent_id: id.into(),
                session_id: session.into(),
            })
            .unwrap();
        TranscribeArtifactRequest {
            artifact_id: meta.artifact_id,
            intent_id: meta.intent_id,
            session_id: meta.session_id,
        }
    }

    /// The renderer's release of a finished recording.
    pub fn release(&self, request: &TranscribeArtifactRequest) -> tokio::task::JoinHandle<Outcome> {
        let (app, request) = (self.app.handle().clone(), request.clone());
        tokio::spawn(async move { execute(&app, &owner("overlay"), request).await })
    }

    pub fn dictations(&self) -> tauri::State<'_, CaptureDictations> {
        self.app.state()
    }

    pub fn jobs(&self) -> tauri::State<'_, TranscriptionJobs> {
        self.app.state()
    }

    pub fn states(&self, id: &str) -> Vec<String> {
        let events = self.events.lock().unwrap();
        let own = events.iter().filter(|(intent, _)| intent == id);
        own.map(|(_, state)| state.clone()).collect()
    }

    pub fn history(&self) -> u64 {
        let reopened = crate::storage::test_support::initialized(&self.db);
        reopened.list_history(10, None).unwrap().total_count
    }

    /// The text of every preview so far.
    pub fn shown(&self) -> Vec<String> {
        let previews = self.previews.lock().unwrap();
        previews.iter().map(|event| event.text.clone()).collect()
    }

    /// Moves the clock until the overlay shows `text`, and past the pause after a preview.
    pub async fn shows(&self, text: &str) {
        while self.shown().last().is_none_or(|shown| shown != text) {
            next(Duration::from_millis(50)).await;
        }
        tick(Duration::from_millis(100)).await;
    }

    /// All texts that the overlay window has heard, once there are at least this many.
    pub async fn hears(&self, count: usize) -> Vec<Value> {
        let mut told = self.told.subscribe();
        let is_enough = |told: &Vec<Value>| told.len() >= count;
        told.wait_for(is_enough)
            .await
            .map(|told| told.clone())
            .unwrap()
    }

    pub fn key_status(&self) -> Option<String> {
        let settings = self.app.state::<EchoStorage>().read_settings().unwrap();
        let statuses = settings.settings.provider_key_statuses;
        statuses.get(HOSTED.account()).cloned()
    }

    pub fn proof(
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
    ) -> AttemptProof {
        AttemptProof {
            intent_id: request.intent_id.clone(),
            session_id: request.session_id.clone(),
            artifact_id: request.artifact_id.clone(),
            transcript_id: result.transcript.id.clone(),
        }
    }

    /// Requires complete usage of the speech of the entry `id`: `sent`, the one connection to a
    /// provider with its model, outcome, samples and reported milliseconds, if there was any, and
    /// `runs` of the local model after it. Returns the choices and the terms of that connection.
    pub fn check_usage(&self, id: &str, sent: Option<String>, runs: usize) -> Option<String> {
        let db = rusqlite::Connection::open(&self.db).unwrap();
        let count = |sql: &str| -> usize { db.query_row(sql, [id], |row| row.get(0)).unwrap() };
        let complete = "SELECT count(*) FROM transcript_usage
            WHERE transcript_id=?1 AND speech_coverage='complete'";
        assert_eq!(count(complete), 1, "the usage is not complete");
        let local = "SELECT count(*) FROM transcript_usage_attempts
            WHERE transcript_id=?1 AND stage='speech' AND provider='local' AND mode='local'
              AND purpose='fallback'";
        assert_eq!(count(local), runs, "RUNs of the local model");
        let all = "SELECT count(*) FROM transcript_usage_attempts
            WHERE transcript_id=?1 AND stage='speech'";
        assert_eq!(count(all), runs + usize::from(sent.is_some()));
        let sent = sent?;
        let unit = |kind| {
            format!(
                "(SELECT ifnull(value,'-') FROM transcript_usage_units AS u
                  WHERE u.transcript_id=a.transcript_id AND u.attempt_id=a.attempt_id
                  AND u.kind='{kind}')"
            )
        };
        let [samples, reported, open, terms] = [
            "submitted_samples_16khz",
            "reported_ms",
            "stream_elapsed_ms",
            "effective_terms",
        ]
        .map(unit);
        let sql = format!(
            "SELECT model||' '||outcome||' '||{samples}||' '||{reported}, {samples}>0, {open},
               printf('%s %s %s ', ifnull(multilingual,'-'), ifnull(training_opt_out,'-'),
                 ifnull(remove_fillers,'-'))||{terms}
             FROM transcript_usage_attempts AS a
             WHERE transcript_id=?1 AND stage='speech' AND mode='live' AND purpose='stream'
               AND charge_state='possible'"
        );
        let read = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(String, bool, bool, String)> {
            let open = row.get::<_, rusqlite::types::Value>(2)?;
            let open = matches!(open, rusqlite::types::Value::Integer(_));
            Ok((row.get(0)?, row.get(1)?, open, row.get(3)?))
        };
        let (saved, spoke, open, choices) = db.query_row(&sql, [id], read).unwrap();
        assert_eq!(saved, sent);
        assert!(open || !spoke, "audio left before the connection was open");
        Some(choices)
    }

    /// All the samples that the entry `id` says were sent.
    fn sent_samples(&self, id: &str) -> usize {
        let db = rusqlite::Connection::open(&self.db).unwrap();
        let sql = "SELECT sum(value) FROM transcript_usage_units
            WHERE transcript_id=?1 AND kind='submitted_samples_16khz'";
        db.query_row(sql, [id], |row| row.get(0)).unwrap()
    }

    /// One saved Hosted text that can be delivered once, and no audio left behind.
    pub fn check_saved(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        text: &str,
    ) {
        let record = &result.transcript;
        assert!(record.text == text, "the text is not the expected one");
        assert_eq!(record.provider_id, HOSTED.as_str());
        assert_eq!(record.provider_model.as_deref(), Some("nova-3-live"));
        assert_eq!((&record.fallback_from, &record.error_code), (&None, &None));
        assert!(record.duration_ms > 0 && result.persistence.saved);
        assert_eq!(self.history(), 1);
        // Both injected protocols fill up the last chunk and report nothing.
        let samples = self.sent_samples(&record.id);
        let spoken = record.duration_ms as usize * SECOND / 1_000;
        assert_eq!(samples % CHUNK, 0, "a chunk that is not full");
        assert!((spoken..=spoken + CHUNK).contains(&samples), "other audio");
        let sent = format!("nova-3-live succeeded {samples} -");
        self.check_usage(&record.id, Some(sent), 0);
        let proof = Self::proof(request, result);
        let claims = (0..3)
            .filter_map(|_| {
                self.jobs()
                    .claim_delivery("overlay", &proof, text, (true, true))
            })
            .count();
        assert_eq!(claims, 1);
        self.check_ended();
    }

    /// Neither audio nor a registered dictation is left.
    pub fn check_ended(&self) {
        assert_eq!(self.capture.snapshot().unwrap().artifact_count, 0);
        assert!(self.dictations().entries.lock().unwrap().is_empty());
        assert!(!self.provider.has_connection(), "a second socket opened");
    }

    /// A finished dictation whose text waits for its paste.
    pub async fn dictate(
        &self,
        id: &str,
        text: &str,
    ) -> (TranscribeArtifactRequest, TranscribeArtifactResult) {
        let session = self.start(id).await.unwrap();
        let mut peer = self.connect().await;
        self.speak(SECOND);
        let request = self.stop(id, &session);
        let release = self.release(&request);
        peer.audio(10).await;
        finish(&mut peer, 0, text).await;
        let result = release.await.unwrap().unwrap();
        (request, result)
    }

    /// No audio left this device for the recording so far, and no key was read for it.
    pub fn assert_untouched(&self) {
        assert!(self.store.calls().is_empty(), "a key was read");
        assert!(!self.provider.has_connection(), "a socket was opened");
        assert!(self.previews.lock().unwrap().is_empty());
    }
}

/// Everything the user says. It starts at 0.2 and is never silent.
pub(super) fn speech(samples: usize) -> Vec<f32> {
    let level = |i| 0.2 + 0.1 * (i as f32 * 0.031).sin();
    (0..samples).map(level).collect()
}

/// Lets the tasks of this runtime and the threads beside it go on until `done`.
pub(super) async fn until(mut done: impl FnMut() -> bool) {
    while !done() {
        next(Duration::ZERO).await;
    }
}

/// One turn for the tasks and the other threads, and `time` for the clock.
pub(super) async fn next(time: Duration) {
    tick(time).await;
    tokio::task::spawn_blocking(std::thread::yield_now)
        .await
        .unwrap();
}

/// Plays the end of the protocol. One of them asks for its last result only after a pause.
pub(super) async fn finish(peer: &mut Peer, span: usize, text: &str) {
    settle().await;
    tick(QUIET).await;
    peer.finish(span, text).await;
}

// Keep: until the key press is known to dictate, the recording stays on this device. Then the
// provider hears it from its first sample.
#[test]
fn a_live_recording_waits_for_its_gesture_and_then_loses_nothing() {
    for protocol in PROTOCOLS {
        run(async {
            let f = Fixture::new(protocol);
            let dictates = f.hold_gesture();
            f.start("one").await.unwrap();
            f.speak(SECOND);
            settle().await;
            f.assert_untouched();
            assert!(f.states("one").is_empty(), "a job was admitted");
            dictates.send(true).unwrap();
            let upgrade = f.provider.accept().await;
            assert_eq!(f.states("one"), ["transcribing"]);
            assert_eq!(f.store.calls(), ["construct", "read"]);
            assert!(upgrade.head.contains(KEY), "another key was sent");
            let mut peer = upgrade.complete(protocol).await;
            let heard = peer.audio(9).await;
            assert!((6_553..=6_554).contains(&heard[0]));
            assert!(!heard.contains(&0));
        });
    }
}

#[test]
fn a_gesture_that_does_not_dictate_drops_the_recording_unsent() {
    for case in ["repeat", "blocked", "canceled"] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let work = || f.dictations().idle_epoch(&f.jobs());
            let before = work();
            assert!(before.is_some());
            let dictates = f.hold_gesture();
            let session = f.start("one").await.unwrap();
            f.speak(SECOND);
            let cancel = |reason| CancelCapture {
                owner: owner("overlay"),
                intent_id: "one".into(),
                session_id: Some(session.clone()),
                reason,
            };
            match case {
                "repeat" => f
                    .capture
                    .cancel_recopy(cancel("recopy_gesture"), || {})
                    .unwrap(),
                "blocked" => {
                    dictates.send(false).unwrap();
                    settle().await;
                    f.capture.cancel(cancel("user_cancelled")).unwrap();
                }
                _ => f.capture.cancel(cancel("user_cancelled")).unwrap(),
            }
            // The reply follows the cancellation that this thread asked for first.
            assert_eq!(f.capture.snapshot().unwrap().artifact_count, 0);
            settle().await;
            f.assert_untouched();
            assert!(f.states("one").is_empty(), "{case}");
            assert_eq!(work(), before, "{case} counts as work");
        });
    }
}

// Keep: the order of the start is fixed, so a recording that waits for capacity holds no key.
#[test]
fn a_live_recording_reads_its_key_only_with_a_job_and_a_free_place() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let mut places = Vec::new();
        for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            places.push(f.jobs().provider_permit().await);
        }
        f.start("one").await.unwrap();
        f.speak(SECOND);
        until(|| f.states("one") == ["transcribing"]).await;
        settle().await;
        f.assert_untouched();
        places.pop();
        f.connect().await;
        assert_eq!(f.store.calls(), ["construct", "read"]);
    });
}

#[test]
fn a_live_recording_without_room_in_the_registry_is_never_sent() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let (dictations, jobs) = (f.dictations(), f.jobs());
        let provider = Arc::new(FakeProvider::default());
        for id in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
            let mut request = request();
            request.intent_id = format!("held-{id}");
            let start: crate::services::dictation::StartJob = Arc::new(|_| unreachable!());
            dictations
                .get_with(request, jobs.inner().clone(), provider.clone(), start)
                .unwrap();
        }
        let session = f.start("one").await.unwrap();
        f.speak(SECOND);
        // Room that comes later does not turn it into a recorded upload.
        dictations.cancel("held-0");
        let request = f.stop("one", &session);
        let error = f.release(&request).await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::TooManyJobs);
        f.assert_untouched();
        assert!(f.states("one").is_empty());
        assert_eq!(f.capture.snapshot().unwrap().artifact_count, 0);
    });
}

// Keep: the app manages no factory, so its recordings never become live.
#[test]
fn without_a_factory_a_recording_is_not_live() {
    run(async {
        let f = Fixture::with(Protocol::Json, false, |_| {});
        f.start("one").await.unwrap();
        f.speak(SECOND);
        settle().await;
        assert!(f.dictations().entries.lock().unwrap().is_empty());
        f.assert_untouched();
    });
}

// Keep: one recording ends as one saved text and one paste, in both ways to stop a provider. Its
// Replacements come from what the provider wrote, not from what the preview showed.
#[test]
fn a_live_dictation_is_shown_finished_saved_and_delivered_once() {
    for protocol in PROTOCOLS {
        run(async {
            let f = Fixture::new(protocol);
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            f.speak(2 * SECOND);
            let mut heard = peer.audio(19).await;
            peer.interim(0, "una").await;
            f.shows("una").await;
            peer.interim(0, "una muestra").await;
            f.shows("una sustituto").await;
            // Only the binary protocol settles words by itself.
            let settled = protocol == Protocol::Binary;
            if settled {
                peer.committed(0, "una muestra").await;
                peer.interim(1, "de").await;
            } else {
                peer.interim(0, "una muestra de").await;
            }
            f.shows("una sustituto de").await;
            f.speak(SECOND / 2);
            let request = f.stop("one", &session);
            let release = f.release(&request);
            until(|| {
                f.dictations().entries.lock().unwrap()["one"]
                    .released
                    .load(Ordering::Acquire)
            })
            .await;
            let twice = f.release(&request).await.unwrap().unwrap_err();
            assert_eq!(twice.code, SttJobErrorCode::InvalidJob);
            heard.extend(peer.audio(6).await);
            assert_eq!(heard.len(), 25 * CHUNK);
            assert!(!heard.contains(&0), "a part of the recording is missing");
            if settled {
                finish(&mut peer, 1, "de prueba").await;
            } else {
                finish(&mut peer, 0, "una muestra de prueba").await;
            }
            let result = release.await.unwrap().unwrap();
            f.check_saved(&request, &result, "una sustituto de prueba");
            assert_eq!(result.transcript.duration_ms, 2_500);
            assert_eq!(f.states("one"), ["transcribing", "completed"]);
            assert_eq!(f.store.calls(), ["construct", "read"]);
            assert_eq!(f.key_status().as_deref(), Some("valid"));
            let again = f.release(&request).await.unwrap().unwrap_err();
            assert_eq!(again.code, SttJobErrorCode::InvalidJob);
        });
    }
}

#[test]
fn previews_name_their_recording_and_the_words_replacements_changed() {
    run(async {
        let f = Fixture::new(Protocol::Binary);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        peer.interim(0, "").await;
        peer.interim(0, "una").await;
        f.shows("una").await;
        // Of revisions that come together only the newest is shown.
        for text in ["una", "una mues", "una muestra"] {
            peer.interim(0, text).await;
        }
        f.shows("una sustituto").await;
        peer.committed(0, "una mu\u{f1}eca").await;
        f.shows("una mu\u{f1}eca").await;
        let previews = f.previews.lock().unwrap().clone();
        let job = f.dictations().entries.lock().unwrap()["one"].run.job();
        let sequence = job.unwrap().job_sequence;
        for (preview, ordinal) in previews.iter().zip(0..) {
            assert!(preview.live);
            assert_eq!(preview.ordinal, ordinal);
            assert_eq!(preview.dictation_id, "one");
            assert_eq!(preview.session_id, session);
            assert_eq!(preview.job_sequence, sequence);
        }
        let changed: Vec<_> = previews.iter().map(|p| p.changed_words.clone()).collect();
        assert_eq!(changed.first(), Some(&vec![]));
        assert_eq!(changed.last(), Some(&vec![]));
        assert!(changed
            .iter()
            .any(|words| words.len() == 1 && words[0] == (4..13)));
        // The pause between two previews holds back what comes during it.
        let before = f.shown().len();
        peer.interim(1, "a").await;
        until(|| f.shown().len() == before + 1).await;
        peer.interim(1, "a b").await;
        settle().await;
        tick(Duration::from_millis(90)).await;
        assert_eq!(f.shown().len(), before + 1);
        tick(Duration::from_millis(10)).await;
        until(|| f.shown().len() == before + 2).await;
        // The stop freezes the preview.
        f.stop("one", &session);
        peer.interim(1, "a b c").await;
        tick(Duration::from_millis(300)).await;
        assert_eq!(f.shown().len(), before + 2);
    });
}

// Keep: a press that ends before the provider wrote or even accepted anything is a dictation
// like any other, and it is there within the time a stop may take.
#[test]
fn a_quick_stop_without_any_preview_is_transcribed_and_delivered() {
    for protocol in PROTOCOLS {
        for connected in [false, true] {
            run(async {
                let f = Fixture::new(protocol);
                let session = f.start("one").await.unwrap();
                let early = if connected {
                    Some(f.connect().await)
                } else {
                    None
                };
                f.speak(SECOND / 5 + 7);
                let started = tokio::time::Instant::now();
                let request = f.stop("one", &session);
                let release = f.release(&request);
                let mut peer = match early {
                    Some(peer) => peer,
                    None => f.connect().await,
                };
                // The last chunk of these protocols is filled with silence.
                let heard = peer.audio(3).await;
                let spoken = heard.iter().filter(|sample| **sample != 0).count();
                assert_eq!(spoken, SECOND / 5 + 7);
                finish(&mut peer, 0, "breve muestra").await;
                let result = release.await.unwrap().unwrap();
                assert!(started.elapsed() < LIVE_DRAIN_TIMEOUT);
                f.check_saved(&request, &result, "breve sustituto");
                assert!(f.shown().is_empty());
            });
        }
    }
}

// Keep: a correction sees the text after Replacements, once, and its answer is what is saved.
#[test]
fn ai_correction_receives_the_live_text_once_after_replacements() {
    use crate::services::polish::Ready;
    const EDIT: &str = "Todos o\u{ed}mos el sustituto.";
    run(async {
        let f = Fixture::new(Protocol::Json);
        f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let ready = Ready::new(move |body| {
            count.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(&body).unwrap();
            let expected = json!({"dictation": "todos o\u{ed}mos el sustituto"}).to_string();
            assert!(body["messages"][1]["content"] == expected, "another text");
            let content = json!({"dictation": EDIT}).to_string();
            let reply = json!({"choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": content}}]});
            Box::pin(async move { Ok(reply.to_string().into_bytes()) })
        });
        turn_on(&f.app, ready);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        let request = f.stop("one", &session);
        let release = f.release(&request);
        peer.audio(10).await;
        finish(&mut peer, 0, "todos o\u{ed}mos el muestra").await;
        let result = release.await.unwrap().unwrap();
        f.check_saved(&request, &result, EDIT);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            saved_corrections(&f.db, &result.transcript.id),
            local_corrections("cleanup.fast", &["final final succeeded"])
        );
    });
}

#[test]
fn a_recording_that_reaches_its_limit_ends_like_one_the_user_stops() {
    run(async {
        let f = Fixture::new(Protocol::Binary);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        f.capture.advance_time(Duration::from_secs(600));
        assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
        peer.audio(10).await;
        finish(&mut peer, 0, "una muestra").await;
        // The renderer asks for the text after the provider has already answered.
        let request = f.stop("one", &session);
        let result = f.release(&request).await.unwrap().unwrap();
        f.check_saved(&request, &result, "una sustituto");
    });
}

// Keep: words the provider had already settled are not a transcript. Without its last answer the
// dictation fails, and nothing of it is saved, pasted, kept or offered again.
#[test]
fn a_provider_that_does_not_finish_within_the_drain_fails_the_dictation() {
    for protocol in PROTOCOLS {
        run(async {
            let f = Fixture::new(protocol);
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            f.speak(SECOND);
            if protocol == Protocol::Binary {
                peer.committed(0, "una muestra").await;
            } else {
                peer.interim(0, "una muestra").await;
            }
            f.shows("una sustituto").await;
            let request = f.stop("one", &session);
            let release = f.release(&request);
            peer.audio(10).await;
            tick(QUIET).await;
            peer.expect(peer.last_request()).await;
            let nearly = LIVE_DRAIN_TIMEOUT - QUIET - Duration::from_millis(100);
            assert_eq!(peer.attend(nearly).await, []);
            assert_eq!(f.states("one"), ["transcribing"]);
            tick(Duration::from_millis(100)).await;
            let error = release.await.unwrap().unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::ProviderTimeout);
            assert!(!error.retryable && error.recovery.is_none() && error.fallback.is_none());
            assert_eq!(f.states("one"), ["transcribing", "failed"]);
            assert_eq!(f.history(), 0);
            f.check_ended();
            assert!(!peer.rest().await.contains(&Sent::Commit));
        });
    }
}

// Keep: a provider that hears nothing in the recording says so, and that is not a failure of it.
#[test]
fn a_recording_without_words_ends_like_a_silent_one() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        let request = f.stop("one", &session);
        let release = f.release(&request);
        peer.audio(10).await;
        finish(&mut peer, 0, "").await;
        let error = release.await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::InvalidAudio);
        assert_eq!(f.history(), 0);
        assert_eq!(f.key_status(), None);
        f.check_ended();
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum End {
    User,
    /// The overlay window goes away.
    Overlay,
    Quit,
    /// The user starts the next recording.
    Next,
}

impl Fixture {
    pub async fn end(&self, how: End, session: &str) {
        match how {
            End::User => {
                self.jobs().cancel("overlay", session, "one").unwrap();
                self.dictations().cancel_session("one", Some(session));
            }
            End::Overlay => {
                let _ = self.jobs().cancel_owner("overlay");
                self.dictations().cancel_all();
                let _ = self.capture.cleanup_owner(owner("overlay"));
            }
            End::Quit => crate::app_setup::shutdown_application(self.app.handle()),
            End::Next => {
                self.start("two").await.unwrap();
            }
        }
    }
}

// Keep: once a dictation is canceled, the provider hears no more of it, and whatever it still
// answers is neither shown, saved nor pasted.
#[test]
fn a_canceled_live_dictation_leaves_nothing_behind() {
    for how in [End::User, End::Overlay, End::Quit] {
        run(async {
            let f = Fixture::new(Protocol::Binary);
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            f.speak(SECOND);
            peer.audio(9).await;
            peer.interim(0, "una").await;
            f.shows("una").await;
            f.end(how, &session).await;
            if how == End::User {
                f.speak(SECOND);
                let request = f.stop("one", &session);
                let error = f.release(&request).await.unwrap().unwrap_err();
                assert_ne!(error.code, SttJobErrorCode::ProviderFailed);
            }
            peer.feed(tokio_tungstenite::tungstenite::Message::text("{}"))
                .await;
            assert!(peer.rest().await.iter().all(|sent| *sent == Sent::Close));
            tick(Duration::from_secs(1)).await;
            assert_eq!(f.shown(), ["una"], "{how:?}");
            assert_eq!(f.history(), 0);
            until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
            if how != End::Quit {
                until(|| f.capture.snapshot().unwrap().artifact_count == 0).await;
            }
            assert!(!f.provider.has_connection(), "a second socket opened");
        });
    }
}

#[test]
fn an_end_during_the_drain_saves_nothing_and_ends_the_release() {
    for protocol in PROTOCOLS {
        for how in [End::User, End::Overlay, End::Quit, End::Next] {
            run(async {
                let f = Fixture::new(protocol);
                let session = f.start("one").await.unwrap();
                let mut peer = f.connect().await;
                f.speak(SECOND);
                let request = f.stop("one", &session);
                let release = f.release(&request);
                peer.audio(10).await;
                tick(QUIET).await;
                peer.expect(peer.last_request()).await;
                f.end(how, &session).await;
                // The answer arrives in the same moment.
                peer.finalized(0, "una muestra").await;
                let error = release.await.unwrap().unwrap_err();
                assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{how:?}");
                assert!(error.recovery.is_none());
                assert_eq!(f.history(), 0);
                assert!(f.shown().is_empty());
                assert_eq!(f.states("one"), ["transcribing", "canceled"]);
                if how == End::Next {
                    f.speak(SECOND);
                    let session = f.capture.snapshot().unwrap().session_id.unwrap();
                    let mut peer = f.connect().await;
                    let request = f.stop("two", &session);
                    let release = f.release(&request);
                    peer.audio(10).await;
                    finish(&mut peer, 0, "otra").await;
                    let result = release.await.unwrap().unwrap();
                    f.check_saved(&request, &result, "otra");
                }
            });
        }
    }
}

/// What the late paste would have done to the user's document.
#[derive(Clone, Default)]
struct Desk(Arc<Mutex<Vec<String>>>);

impl Desk {
    fn log(&self, call: &str) {
        self.0.lock().unwrap().push(call.into());
    }
}

impl DeliveryPlatform for Desk {
    fn snapshot(&self) -> Result<String, ()> {
        self.log("snapshot");
        Ok("before".into())
    }
    fn publish_protected(&self, text: &str) -> Result<u64, ()> {
        self.log(&format!("publish {text}"));
        Ok(1)
    }
    fn paste(&self) -> Result<(), ()> {
        self.log("paste");
        Ok(())
    }
    fn restore_if_owned(&self, _: &str, _: &str, _: u64) -> Result<(), ()> {
        self.log("restore");
        Ok(())
    }
}

/// Delivers the text the way the app does and answers what that did, with the text on the clipboard.
/// `ended` happens while the paste waits for the clipboard.
pub(super) async fn deliver(
    claim: crate::services::transcription_jobs::DeliveryClaim,
    text: String,
    ended: impl Future<Output = ()>,
) -> (Result<bool, DeliveryError>, Vec<String>) {
    let (waits, waiting) = oneshot::channel();
    let (go, going) = std::sync::mpsc::channel::<()>();
    let (desk, waits) = (Desk::default(), Mutex::new(Some(waits)));
    let platform = desk.clone();
    let delivery = tokio::task::spawn_blocking(move || {
        let sleep = |time| {
            if time == Duration::from_millis(250) {
                waits.lock().unwrap().take().unwrap().send(()).unwrap();
                going.recv().unwrap();
            }
        };
        deliver_authorized(|| claim.live(), &platform, sleep, &text, true, true)
            .map(|outcome| outcome == crate::services::transcript_delivery::DeliveryOutcome::Pasted)
    });
    waiting.await.unwrap();
    ended.await;
    go.send(()).unwrap();
    let outcome = delivery.await.unwrap();
    let calls = desk.0.lock().unwrap().clone();
    (outcome, calls)
}

// Keep: this is the guard against a late paste. The text of an older live dictation must not
// land in the document while the user already dictates the next one, not even when its paste has
// been claimed and waits for the clipboard.
#[test]
fn a_late_paste_of_an_older_live_dictation_never_happens() {
    for how in [None, Some(End::Next), Some(End::Overlay)] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let (request, result) = f.dictate("one", "una muestra").await;
            let text = result.transcript.text.clone();
            let proof = Fixture::proof(&request, &result);
            let claim = f
                .jobs()
                .claim_delivery("overlay", &proof, &text, (true, true))
                .expect("a finished dictation can be delivered");
            let publish = format!("publish {text}");
            let (outcome, calls) = deliver(claim, text, async {
                if let Some(how) = how {
                    f.end(how, &request.session_id).await;
                }
            })
            .await;
            if how.is_some() {
                assert_eq!(outcome, Err(DeliveryError::InsertionFailed), "{how:?}");
                assert_eq!(calls, ["snapshot", &publish, "restore"], "{how:?}");
            } else {
                assert_eq!(outcome, Ok(true));
                assert_eq!(calls, ["snapshot", &publish, "paste", "restore"]);
            }
        });
    }
}

#[test]
fn a_newer_recording_withdraws_a_live_delivery_that_still_waits() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let (request, result) = f.dictate("one", "una muestra").await;
        // A recorded dictation that finished before keeps its delivery.
        let mut recorded = super::request();
        recorded.intent_id = "recorded".into();
        let job = f
            .jobs()
            .admit_initial(recorded.clone(), settings())
            .unwrap();
        f.jobs().authorize_delivery(&job, "transcript", 1).unwrap();
        let revision = |request: &JobRequest, id: &str| {
            f.jobs()
                .delivery_revision("overlay", &request.session_id, &request.intent_id, id)
        };
        assert!(revision(&recorded, "transcript").is_ok());
        f.start("two").await.unwrap();
        let proof = Fixture::proof(&request, &result);
        assert!(f
            .jobs()
            .claim_delivery("overlay", &proof, &result.transcript.text, (true, true))
            .is_none());
        assert!(revision(&recorded, "transcript").is_ok());
        assert_eq!(f.history(), 1, "its text stays in History");
    });
}

// Keep: the older dictation gives its provider up at once, whether or not that still answers.
#[test]
fn a_newer_recording_ends_an_older_live_dictation_at_once() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        let request = f.stop("one", &session);
        let release = f.release(&request);
        peer.audio(10).await;
        f.start("two").await.unwrap();
        // Neither an answer nor the clock helps.
        let error = release.await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::JobCanceled);
        assert_eq!(f.states("one"), ["transcribing", "canceled"]);
        assert!(peer.rest().await.iter().all(|sent| *sent == Sent::Close));
    });
}

// Keep: a live dictation that fails has nothing to paste, to retry or to recover, and the
// recording ends with it. The provider never hears it a second time.
#[test]
fn every_failure_ends_the_capture_with_an_error_and_no_second_attempt() {
    use SttJobErrorCode::*;
    for (case, code) in [
        ("refused", ProviderCredentialRejected),
        ("failed", ProviderFailed),
        ("closed", ProviderFailed),
        ("key changed", MissingProviderKey),
        ("unreadable", ProviderInvalidResponse),
        ("overflow", ProviderFailed),
        ("lost audio", InvalidAudio),
    ] {
        run(async {
            let f = Fixture::new(Protocol::Json);
            let session = f.start("one").await.unwrap();
            f.speak(SECOND);
            let upgrade = f.provider.accept().await;
            let mut held = None;
            if case == "overflow" {
                // The provider does not answer the upgrade while the user goes on speaking.
                f.speak(13 * SECOND);
            } else {
                let mut peer = upgrade.complete(Protocol::Json).await;
                peer.audio(9).await;
                peer.interim(0, "una muestra").await;
                f.shows("una sustituto").await;
                match case {
                    "refused" => peer.failure("fixture_refused").await,
                    "failed" => peer.failure("fixture_failed").await,
                    "unreadable" => peer.say(json!({"no": "type"})).await,
                    "key changed" => f.save_key("invented-key-other"),
                    "lost audio" => f.input.feed_samples(&f.capture, &vec![0.2; 12 * SECOND]),
                    _ => {}
                }
                held = Some(peer).filter(|_| case != "closed");
            }
            f.store.reset_calls();
            // The recording stops by itself.
            while f.capture.snapshot().unwrap().phase != CapturePhase::Idle {
                next(Duration::from_millis(50)).await;
            }
            if let Some(mut peer) = held {
                assert!(!peer.rest().await.contains(&Sent::Commit), "{case}");
            }
            let shown = f.shown().len();
            let stop = f.capture.stop(StopCapture {
                owner: owner("overlay"),
                intent_id: "one".into(),
                session_id: session.clone(),
            });
            let meta = stop.unwrap();
            assert!(f.dictations().offer(&meta).is_none(), "{case}");
            let request = TranscribeArtifactRequest {
                artifact_id: meta.artifact_id,
                intent_id: meta.intent_id,
                session_id: meta.session_id,
            };
            let error = f.release(&request).await.unwrap().unwrap_err();
            assert_eq!(error.code, code, "{case}");
            assert!(!error.retryable && error.recovery.is_none() && error.fallback.is_none());
            assert_eq!(f.states("one"), ["transcribing", "failed"], "{case}");
            assert_eq!((f.history(), f.shown().len()), (0, shown), "{case}");
            assert!(f.store.calls().is_empty(), "{case} read the key again");
            let status = (case == "refused").then_some("invalid");
            assert_eq!(f.key_status().as_deref(), status, "{case}");
            f.check_ended();
        });
    }
}

// Keep: a microphone that goes away ends a live dictation. Its audio is not kept, so nothing may
// offer to recover it.
#[test]
fn an_interrupted_live_recording_is_canceled_without_a_recovery() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        peer.audio(9).await;
        f.input
            .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
        assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
        assert!(peer.rest().await.iter().all(|sent| *sent == Sent::Close));
        let stop = StopCapture {
            owner: owner("overlay"),
            intent_id: "one".into(),
            session_id: session,
        };
        assert!(f.capture.stop(stop).is_err());
        assert_eq!(f.history(), 0);
        f.check_ended();
    });
}

/// Where a capture ends with an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Connected,
    Upgrading,
    /// The job waits for a free place, so there is no key and no socket.
    Waiting,
    /// The provider has failed and the local model is to finish the recording.
    Switched,
    /// The provider has failed and there is no local model.
    Failed,
    /// The renderer cancels a recording that has just ended with its error.
    CanceledAfter,
    /// The user cancels instead of stopping.
    Canceled,
    /// The same, when a recorded one would have closed its first piece.
    CanceledLater,
    /// The audio kept for the local model reaches its limit.
    TooLarge,
}

/// Another recording ends without a text.
fn fail(app: &tauri::AppHandle<MockRuntime>, job: &ActiveJob) {
    let (code, stage) = (SttJobErrorCode::ProviderFailed, SttJobStage::Provider);
    let error = SttJobError::new(code, stage, false, "Fixture failed.");
    let jobs = app.state::<TranscriptionJobs>();
    pipeline::finish_failure::<()>(app, &jobs, job, error).unwrap_err();
}

/// The limits of the app, or a small one for the audio it keeps.
fn limits(place: Place) -> AudioCapturePolicy {
    let limits = AudioCapturePolicy::default();
    AudioCapturePolicy {
        maximum_artifact_bytes: match place {
            Place::TooLarge => 100_000,
            _ => limits.maximum_artifact_bytes,
        },
        ..limits
    }
}

impl Fixture {
    /// The state, the error and whether something runs.
    pub(super) fn status(&self) -> (EchoState, Option<EchoErrorCode>, bool) {
        let runtime = self.app.state::<EchoRuntime>();
        let now = runtime.desktop_snapshot().unwrap().snapshot;
        let busy = runtime.activity().unwrap() == Activity::Running;
        (now.state, now.last_error, busy)
    }

    /// Another recording whose text is still on its way.
    pub(super) fn older_job(&self, id: &str) -> ActiveJob {
        let mut request = request();
        request.intent_id = id.into();
        request.artifact_intent_id = id.into();
        let job = self.jobs().admit_initial(request, settings()).unwrap();
        pipeline::emit_started(self.app.handle(), &job).unwrap();
        job
    }

    /// Speaks until the first piece is closed, which only a recorded dictation announces. It
    /// closes the piece in the pause, and a live one when the user goes on.
    fn speak_a_piece(&self) {
        self.speak(2 * SECOND);
        self.input
            .feed_samples(&self.capture, &vec![0.0; SECOND * 3 / 4]);
        self.speak(SECOND / 5);
    }

    /// Whether nobody holds a provider permit.
    fn all_places_free(&self) -> bool {
        let place = |_| self.jobs().inner().provider_permit().now_or_never();
        let places: Option<Vec<_>> = (0..MAX_ACTIVE_JOBS).map(place).collect();
        places.is_some()
    }

    /// Speaks for longer than the limit of `Place::TooLarge` allows.
    fn speak_too_much(&self) {
        while self.capture.snapshot().unwrap().phase == CapturePhase::Recording {
            self.speak(2 * SECOND);
            self.input
                .feed_samples(&self.capture, &vec![0.0; SECOND * 3 / 4]);
        }
    }

    fn stop_too_early(&self, session: &str) -> CaptureErrorCode {
        self.capture.advance_time(Duration::from_millis(299));
        let stop = StopCapture {
            owner: owner("overlay"),
            intent_id: "one".into(),
            session_id: session.into(),
        };
        self.capture.stop(stop).unwrap_err().code
    }

    /// Claims a delivery and pastes with the claim, like the app does.
    fn check_not_pasted(&self, proof: &AttemptProof) {
        let claim = self
            .jobs()
            .claim_delivery("overlay", proof, "", (true, true));
        let desk = Desk::default();
        let outcome =
            claim.map(|claim| deliver_authorized(|| claim.live(), &desk, |_| {}, "", true, true));
        let calls = desk.0.lock().unwrap();
        assert!(calls.is_empty(), "it was delivered: {calls:?}");
        assert!(outcome.is_none(), "its delivery was claimed");
    }

    /// No dictation, no audio, no job, no delivery that waits and no place in use. History is
    /// empty, and the delivery of each recording that reached its first callback is refused and
    /// pastes nothing.
    async fn check_nothing_left(&self) {
        self.check_ended();
        assert_eq!(self.history(), 0);
        until(|| self.dictations().idle_epoch(&self.jobs()).is_some()).await;
        for proof in &*self.claims.lock().unwrap() {
            self.check_not_pasted(proof);
        }
        assert!(self.all_places_free(), "a provider permit is still held");
    }
}

/// Ends a recording at `place` with an error and checks that nothing of it is left. What the user
/// sees does not depend on whether the recording was `live`.
fn ends_with_an_error(live: bool, place: Place, overlaps: bool) {
    let case = format!("{place:?}, live: {live}, overlaps: {overlaps}");
    run(async {
        let opens = Arc::<AtomicUsize>::default();
        let count = opens.clone();
        let open: Open = Arc::new(move |_, _| {
            count.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { None })
        });
        let microphone = FakeBackend::continuous();
        let f = Fixture::within(limits(place), microphone, Protocol::Json, live, |app| {
            app.manage(open);
        });
        if place != Place::Failed {
            let model = LocalModel::ParakeetQ8;
            f.patch(json!({"hostedFallback": HostedFallback { model, locale: None }}));
        }
        if matches!(place, Place::Switched | Place::Failed) {
            let keys = f.app.state::<CredentialService>();
            keys.remove(&f.app.state::<EchoStorage>(), HOSTED, |_| {})
                .unwrap();
        }
        let mut places = Vec::new();
        if place == Place::Waiting {
            for _ in 0..MAX_ACTIVE_JOBS {
                places.push(f.jobs().provider_permit().await);
            }
        }
        let older = overlaps.then(|| f.older_job("older"));
        let session = f.start("one").await.unwrap();
        f.speak(SECOND / 5);
        let reported: &[_] = match place {
            _ if !live => &[],
            Place::Switched => &["transcribing", "fallback_pending"],
            _ => &["transcribing"],
        };
        until(|| f.states("one") == reported).await;
        let (mut peer, mut upgrade) = (None, None);
        if live {
            match place {
                Place::Waiting | Place::Switched => {}
                // It took its permit in the step that reported the job, and gives it back in the
                // step that settles the failure.
                Place::Failed => until(|| f.all_places_free()).await,
                Place::Upgrading => upgrade = Some(f.provider.accept().await),
                _ => peer = Some(f.connect().await),
            }
        }
        if place == Place::CanceledLater {
            f.speak_a_piece();
        }
        let cancel = || {
            f.capture
                .cancel(CancelCapture {
                    owner: owner("overlay"),
                    intent_id: "one".into(),
                    session_id: Some(session.clone()),
                    reason: "user_cancelled",
                })
                .unwrap();
            // The reply follows the cancellation that this thread asked for first.
            f.capture.snapshot().unwrap().last_error.unwrap()
        };
        let error = match place {
            Place::Canceled | Place::CanceledLater => cancel(),
            Place::TooLarge => {
                f.speak_too_much();
                f.capture.snapshot().unwrap().last_error.unwrap()
            }
            _ => f.stop_too_early(&session),
        };
        let expected = match place {
            Place::Canceled | Place::CanceledLater => CaptureErrorCode::CaptureCancelled,
            Place::TooLarge => CaptureErrorCode::ArtifactSizeLimit,
            _ => CaptureErrorCode::RecordingTooShort,
        };
        assert_eq!(error, expected, "{case}");
        if place == Place::CanceledAfter {
            cancel();
            let job = f.jobs().cancel("overlay", &session, "one").unwrap();
            let again = f.dictations().cancel_session("one", Some(&session));
            assert!(again.is_none(), "{case}: retired twice");
            if let Some(job) = job {
                f.app.state::<EchoRuntime>().job_cancelled(job).unwrap();
            }
        }
        let failed = (EchoState::Error, Some(EchoErrorCode::CaptureFailed), false);
        let waits = (EchoState::Transcribing, None, true);
        let now = if overlaps { waits } else { failed };
        assert_eq!(f.status(), now, "{case}");
        // What the recording waited for comes too late.
        places.clear();
        if let Some(mut peer) = peer {
            assert!(!peer.rest().await.contains(&Sent::Commit), "{case}");
        }
        if let Some(mut upgrade) = upgrade {
            upgrade.closed().await;
        }
        // A session drops its adapter in the same step as the audio it still had and its key.
        until(|| f.dropped.load(Ordering::Relaxed) == f.asked.load(Ordering::Relaxed)).await;
        // The run keeps the key it read and, with its job, the reservation of the recording. The
        // user can choose another destination only when every reservation is gone.
        let models = f.app.state::<Arc<LocalModels>>();
        until(|| models.engine.transition().is_ok()).await;
        tick(LIVE_DRAIN_TIMEOUT).await;
        assert_eq!(f.status(), now, "{case}");
        if let Some(job) = older {
            // The older recording still decides what the user sees.
            fail(f.app.handle(), &job);
            let failed = (EchoState::Error, Some(EchoErrorCode::ProviderFailed), false);
            assert_eq!(f.status(), failed, "{case}");
        }
        f.check_nothing_left().await;
        assert_eq!(f.states("one"), reported, "{case}");
        assert_eq!(f.asked.load(Ordering::Relaxed), usize::from(live), "{case}");
        assert_eq!(opens.load(Ordering::Relaxed), 0, "{case} ran locally");
    });
}

// Keep: a capture error is no failure of the provider. Whatever the recording waits for by then,
// the user sees what a recorded one shows, and an older recording keeps its outcome.
#[test]
fn a_live_recording_that_ends_with_a_capture_error_leaves_nothing_behind() {
    use Place::*;
    for place in [
        Connected,
        Upgrading,
        Waiting,
        Switched,
        Failed,
        CanceledAfter,
        Canceled,
        TooLarge,
    ] {
        ends_with_an_error(true, place, false);
    }
    // A recorded one differs in the last place, and that is accepted: a canceled
    // recording is no failure of the older one. The recorded one has a test of its own below.
    for place in [Connected, Switched, CanceledAfter, Canceled, CanceledLater] {
        ends_with_an_error(true, place, true);
    }
}

#[test]
fn a_recorded_one_that_is_too_short_or_canceled_shows_the_same() {
    for overlaps in [false, true] {
        for place in [Place::Connected, Place::Canceled] {
            ends_with_an_error(false, place, overlaps);
        }
    }
}

// This stays as it is: with its first piece a recorded one takes over what the
// user sees, so its cancellation shows although an older recording still runs. A live one takes
// over only when it is complete.
#[test]
fn a_recorded_one_canceled_after_its_first_piece_shows_that_despite_an_older_one() {
    run(async {
        let provider = Arc::new(FakeProvider {
            delay_ms: Some(0),
            ..Default::default()
        });
        let (limits, microphone) = (AudioCapturePolicy::default(), FakeBackend::continuous());
        let f = Fixture::within(limits, microphone, Protocol::Json, false, |app| {
            app.manage(provider as Arc<dyn SegmentProvider>);
        });
        let older = f.older_job("older");
        let session = f.start("one").await.unwrap();
        f.speak_a_piece();
        until(|| f.states("one") == ["transcribing"]).await;
        let cancel = CancelCapture {
            owner: owner("overlay"),
            intent_id: "one".into(),
            session_id: Some(session),
            reason: "user_cancelled",
        };
        f.capture.cancel(cancel).unwrap();
        // The reply follows the cancellation that this thread asked for first.
        let error = f.capture.snapshot().unwrap().last_error;
        assert_eq!(error, Some(CaptureErrorCode::CaptureCancelled));
        let shown = Some(EchoErrorCode::CaptureFailed);
        assert_eq!(f.status(), (EchoState::Transcribing, shown, true));
        fail(f.app.handle(), &older);
        assert_eq!(f.status(), (EchoState::Error, shown, false));
        f.check_nothing_left().await;
    });
}

// A known defect that is older than live dictation, to be fixed by a change of its own: the job
// of this recording is never retired. This test only pins that live dictation did not touch it.
#[test]
fn a_recorded_one_that_is_too_large_stays_busy_a_known_defect() {
    run(async {
        let provider = Arc::new(FakeProvider {
            delay_ms: Some(0),
            ..Default::default()
        });
        let (limits, microphone) = (limits(Place::TooLarge), FakeBackend::continuous());
        let f = Fixture::within(limits, microphone, Protocol::Json, false, |app| {
            app.manage(provider as Arc<dyn SegmentProvider>);
        });
        f.start("one").await.unwrap();
        f.speak(2 * SECOND);
        f.input.feed_samples(&f.capture, &vec![0.0; SECOND / 2]);
        until(|| f.states("one") == ["transcribing"]).await;
        f.speak_too_much();
        let error = f.capture.snapshot().unwrap().last_error;
        assert_eq!(error, Some(CaptureErrorCode::ArtifactSizeLimit));
        let stuck = (
            EchoState::Transcribing,
            Some(EchoErrorCode::CaptureFailed),
            true,
        );
        assert_eq!(f.status(), stuck);
        f.check_nothing_left().await;
        assert_eq!(f.status(), stuck);
    });
}

// Keep: before the first callback there is no dictation yet, only a start that waits for one.
#[test]
fn a_live_recording_canceled_before_its_first_callback_leaves_nothing_behind() {
    run(async {
        let (microphone, opening, open, _) = FakeBackend::blocked();
        let input = FakeBackend::continuous().1;
        let limits = AudioCapturePolicy::default();
        let f = Fixture::within(limits, (microphone, input), Protocol::Json, true, |_| {});
        let cancel = async {
            until(|| opening.try_recv().is_ok()).await;
            assert!(f.dictations().live_start().is_some());
            let cancel = CancelCapture {
                owner: owner("overlay"),
                intent_id: "one".into(),
                session_id: None,
                reason: "user_cancelled",
            };
            f.capture.cancel(cancel).unwrap();
            open.send(()).unwrap();
        };
        let (started, ()) = join(f.start("one"), cancel).await;
        assert_eq!(
            started.unwrap_err().code,
            CaptureErrorCode::CaptureCancelled
        );
        assert!(f.dictations().live_start().is_none());
        let failed = (EchoState::Error, Some(EchoErrorCode::CaptureFailed), false);
        assert_eq!(f.status(), failed);
        f.assert_untouched();
        f.check_nothing_left().await;
        assert!(f.states("one").is_empty());
        assert_eq!(f.asked.load(Ordering::Relaxed), 1);
    });
}

// Keep: until a recording is complete, the last text is that of an older one, and then its own,
// although the jobs of older ones may start and end later.
#[test]
fn an_older_text_that_arrives_during_a_live_recording_is_the_last_one_until_that_ends() {
    run(async {
        let f = Fixture::new(Protocol::Json);
        let last = || {
            let runtime = f.app.state::<EchoRuntime>();
            let now = runtime.desktop_snapshot().unwrap().snapshot;
            now.last_transcript.map(|last| last.id)
        };
        let other = Fixture::new(Protocol::Json);
        let mut text = other.dictate("older", "una").await.1.transcript;
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        let mut arrives = |job: ActiveJob, id: &str| {
            text.id = id.into();
            assert!(f.jobs().complete_success(&job).unwrap());
            let runtime = f.app.state::<EchoRuntime>();
            let text = text.clone();
            runtime.job_completed(job.job_sequence, text, None).unwrap();
        };
        arrives(f.older_job("older"), "older");
        assert_eq!(last().as_deref(), Some("older"));
        let late = f.older_job("late");
        assert_eq!(f.status(), (EchoState::Recording, None, true));
        let request = f.stop("one", &session);
        assert_eq!(f.status(), (EchoState::Transcribing, None, true));
        let release = f.release(&request);
        peer.audio(10).await;
        finish(&mut peer, 0, "otra").await;
        let result = release.await.unwrap().unwrap();
        assert_eq!(last().as_ref(), Some(&result.transcript.id));
        arrives(late, "late");
        assert_eq!(last(), Some(result.transcript.id));
        assert_eq!(f.status(), (EchoState::Done, None, false));
    });
}

// Keep: while a live recording is transcribed, no alert of an older one is shown. A recorded one
// clears it when its job starts, and a live one, whose job already runs, when it is complete.
#[test]
fn an_older_failure_during_the_stop_is_no_alert_of_the_recording_that_is_transcribed() {
    for live in [true, false] {
        run(async {
            let f = Fixture::with(Protocol::Json, live, |_| {});
            // The job of either recording starts and then waits.
            let mut places = Vec::new();
            for _ in 0..MAX_ACTIVE_JOBS {
                places.push(f.jobs().provider_permit().await);
            }
            let older = f.older_job("older");
            let session = f.start("one").await.unwrap();
            f.speak(SECOND);
            if live {
                until(|| f.states("one") == ["transcribing"]).await;
            }
            let app = f.app.handle().clone();
            *f.stopping.lock().unwrap() = Some(Box::new(move || fail(&app, &older)));
            let request = f.stop("one", &session);
            if !live {
                let failed = (EchoState::Error, Some(EchoErrorCode::ProviderFailed), false);
                assert_eq!(f.status(), failed, "its job has not started");
                f.release(&request);
                until(|| f.states("one") == ["transcribing"]).await;
            }
            let waits = (EchoState::Transcribing, None, true);
            assert_eq!(f.status(), waits, "live: {live}");
        });
    }
}

/// What startup, Settings, Transcription and AI Correction ask for, with an answer that shows the
/// command ran. Their other commands take the window of the real app and cannot run here.
fn screens() -> Vec<(&'static str, Value, &'static str)> {
    let model = |id| json!({ "modelId": id });
    let prompt = json!({
        "modelId": "haiku", "strength": "low", "custom": null,
        "transcriptionSource": "hosted", "localModel": "parakeet-v3-q8-0",
        "languageMode": "fixed", "language": "es", "favoriteLanguages": ["en", "es"],
        "appleSpeechLocale": null,
    });
    vec![
        ("provider_api_key_presence", json!({}), HOSTED.as_str()),
        ("get_update_status", json!({}), "status"),
        ("get_phrasebook_fit", json!({}), ""),
        ("get_replacement_rules", json!({}), "revision"),
        ("get_local_engine_status", json!({}), ""),
        (
            "get_local_model_status",
            model("parakeet-v3-q4-k-m"),
            "catalog",
        ),
        (
            "get_local_model_status",
            model("parakeet-v3-q8-0"),
            "catalog",
        ),
        ("get_apple_speech_status", json!({}), "availability"),
        ("get_provider_credentials", json!({}), "entries"),
        ("get_polish_status", json!({}), "generation"),
        ("get_polish_preferences", json!({}), "strength"),
        ("preview_polish_prompt", prompt, "system"),
    ]
}

/// Calls `command` like the dashboard does.
async fn invoke(window: &tauri::WebviewWindow<MockRuntime>, command: &str, body: Value) -> Value {
    let request = tauri::webview::InvokeRequest {
        cmd: command.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        }
        .parse()
        .unwrap(),
        body: tauri::ipc::InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: tauri::test::INVOKE_KEY.into(),
    };
    let window = window.clone();
    let answer = tokio::task::spawn_blocking(move || get_ipc_response(&window, request));
    match answer.await.unwrap() {
        Ok(answer) => answer.deserialize().unwrap(),
        Err(error) => panic!("{command}: {error}"),
    }
}

// Keep: opening the app, its settings and its key list is no dictation, whatever is selected.
#[test]
fn opening_the_settings_of_a_live_selection_opens_no_socket_and_reads_no_key() {
    // A permit that is taken shows only while none is free, and a live session goes on to its key
    // and its socket only while one is.
    for busy in [true, false] {
        run(async {
            let folder = tempfile::tempdir().unwrap();
            let f = Fixture::with(Protocol::Json, true, |app| {
                let models = app.state::<Arc<LocalModels>>();
                let polish = Polish::new(folder.path().into(), models.engine.clone(), |_| {});
                app.state::<CredentialService>().polish.bind(&polish);
                app.manage(polish);
                app.manage(UpdaterService::<updater::ProductionPending>::new(|_| {}));
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                app.manage(AppleSpeech::fixture(folder.path().join("absent"), false));
                #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                app.manage(AppleSpeech::default());
            });
            let mut places = Vec::new();
            for _ in 0..MAX_ACTIVE_JOBS {
                places.push(f.jobs().provider_permit().await);
            }
            if !busy {
                places.clear();
            }
            let dashboard =
                tauri::WebviewWindowBuilder::new(&f.app, "dashboard", Default::default())
                    .build()
                    .unwrap();
            for (command, body, field) in screens() {
                let answer = invoke(&dashboard, command, body).await;
                assert!(field.is_empty() || answer.get(field).is_some(), "{command}");
                settle().await;
                assert_eq!(f.asked.load(Ordering::Relaxed), 0, "{command} went live");
                f.assert_untouched();
            }
            f.patch(json!({"debugLoggingEnabled": true}));
            settle().await;
            assert_eq!(f.asked.load(Ordering::Relaxed), 0);
            f.assert_untouched();
            // Each key press of a repeat gesture records, and waits to know what it means.
            let _undecided = f.hold_gesture();
            let session = f.start("one").await.unwrap();
            assert_eq!(f.asked.load(Ordering::Relaxed), 1);
            f.speak(SECOND);
            let repeat = CancelCapture {
                owner: owner("overlay"),
                intent_id: "one".into(),
                session_id: Some(session),
                reason: "recopy_gesture",
            };
            f.capture.cancel_recopy(repeat, || {}).unwrap();
            settle().await;
            assert_eq!(f.asked.load(Ordering::Relaxed), 1, "it asked once more");
            f.assert_untouched();
            assert!(f.events.lock().unwrap().is_empty(), "a job was admitted");
            // Whoever waited for a permit is first in line for these.
            places.clear();
            for _ in 0..MAX_ACTIVE_JOBS {
                let place = f.jobs().inner().provider_permit().now_or_never();
                places.push(place.expect("a provider permit was taken"));
            }
        });
    }
}

mod deepgram;
mod scribe;
