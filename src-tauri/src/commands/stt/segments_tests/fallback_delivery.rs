//! The app around a local fallback: a real request to a server on this machine, saved keys in
//! memory, a temporary History and one delivery. The local engine answers in this process.
mod correction;
mod settings_change;
mod start_key;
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
    apple_speech::AppleSpeech,
    local_models::{LocalModels, ModelId},
    runtime::EchoRuntime,
    transcription_jobs::AttemptProof,
};
use crate::storage::{EchoStorage, HostedFallback, LocalModel, APPLE_MODEL, LOCAL_MODEL_Q8};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Weak;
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

/// What the provider learned from one request.
struct Received {
    key: String,
    /// The samples in its WAV file.
    samples: usize,
    /// How many of the terms of `numbered_terms` it names.
    terms: usize,
}

/// The provider on loopback.
struct Server {
    address: std::net::SocketAddr,
    received: Arc<Mutex<Vec<Received>>>,
    reply: Arc<Mutex<Reply>>,
    /// The answer to the next request, before `reply` answers again.
    next_reply: Arc<Mutex<Option<Reply>>>,
    before_reply: Arc<Mutex<Option<Hook>>>,
    /// The connection being served, or nothing once the server has stopped.
    serving: Arc<Mutex<Option<Weak<TcpStream>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(reply: Reply) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = Self {
            address: listener.local_addr().unwrap(),
            received: Arc::default(),
            reply: Arc::new(Mutex::new(reply)),
            next_reply: Arc::default(),
            before_reply: Arc::default(),
            serving: Arc::new(Mutex::new(Some(Weak::new()))),
            thread: None,
        };
        let (received, reply) = (server.received.clone(), server.reply.clone());
        let next_reply = server.next_reply.clone();
        let (before, serving) = (server.before_reply.clone(), server.serving.clone());
        server.thread = Some(std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = Arc::new(stream.unwrap());
                match &mut *serving.lock().unwrap() {
                    Some(current) => *current = Arc::downgrade(&stream),
                    None => return,
                }
                // A request dropped by the switch to the local model may arrive cut off.
                let Some(request) = read_request(&stream) else {
                    continue;
                };
                received.lock().unwrap().push(request);
                let hook = before.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
                let next = next_reply.lock().unwrap().take();
                let reply = next.unwrap_or_else(|| reply.lock().unwrap().clone());
                let (status, length, body) = match reply {
                    Reply::Http(status, body) => (status, body.len(), body),
                    Reply::Announce(length) => (200, length, String::new()),
                    Reply::Close => continue,
                };
                let head = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                let _ = (&*stream).write_all((head + &body).as_bytes());
            }
        }));
        server
    }

    fn each<T>(&self, read: impl Fn(&Received) -> T) -> Vec<T> {
        self.received.lock().unwrap().iter().map(read).collect()
    }

    fn keys(&self) -> Vec<String> {
        self.each(|request| request.key.clone())
    }

    fn samples(&self) -> Vec<usize> {
        self.each(|request| request.samples)
    }

    fn answer(&self, reply: Reply) {
        *self.reply.lock().unwrap() = reply;
    }

    fn answer_next(&self, reply: Reply) {
        *self.next_reply.lock().unwrap() = Some(reply);
    }

    fn before_reply(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_reply.lock().unwrap() = Some(Box::new(hook));
    }
}

// The listener goes with its thread, so no fixture leaves one behind.
impl Drop for Server {
    fn drop(&mut self) {
        let serving = self.serving.lock().unwrap().take();
        if let Some(open) = serving.and_then(|stream| stream.upgrade()) {
            let _ = open.shutdown(std::net::Shutdown::Both);
        }
        // Wakes a thread that waits for the next connection.
        let _ = TcpStream::connect(self.address);
        let ended = self.thread.take().unwrap().join();
        assert!(ended.is_ok() || std::thread::panicking(), "server failed");
    }
}

/// Terms for a Phrasebook that a request can be searched for.
fn numbered_terms(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{TERM}{n}")).collect()
}

const TERM: &str = "invented";

/// Reads one whole request with its form, or nothing if the client left first.
fn read_request(mut stream: &TcpStream) -> Option<Received> {
    let (mut request, mut buffer) = (Vec::new(), [0; 4096]);
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        if read == 0 {
            return None;
        }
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
            let (samples, terms) = read_form(&request[end + 4..]);
            return Some(Received {
                key: key.strip_prefix("Bearer ").unwrap().into(),
                samples,
                terms,
            });
        }
    }
}

/// The samples of the one WAV file in a form, and the terms in the fields around it.
fn read_form(form: &[u8]) -> (usize, usize) {
    let boundary = form.split(|byte| *byte == b'\r').next().unwrap();
    let start = form.windows(4).position(|w| w == b"RIFF").unwrap();
    let (before, wav) = form.split_at(start);
    let bytes = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    let after = &wav[44 + bytes..];
    assert!(after.starts_with(&[b"\r\n", boundary].concat()));
    let terms = |part| String::from_utf8_lossy(part).matches(TERM).count();
    (bytes / 2, terms(before) + terms(after))
}

struct Fixture {
    app: tauri::App<MockRuntime>,
    overlay: tauri::WebviewWindow<MockRuntime>,
    capture: DesktopAudioCapture,
    input: FakeInput,
    server: Server,
    helper: Arc<Helper>,
    models: Arc<LocalModels>,
    store: CountingStore,
    /// Every preview event, the ones without text included.
    partials: Arc<Mutex<Vec<PartialTranscriptEvent>>>,
    /// The state of every job event, with the intent it names.
    events: Arc<Mutex<Vec<(String, String)>>>,
    db: PathBuf,
    _root: tempfile::TempDir,
}

impl Fixture {
    fn new(reply: Reply) -> Self {
        Self::build(reply, None)
    }

    /// Opens the fallback the way the app does. Two tiny files stand in for the models, and
    /// `helpers` puts what should run them into the folder it is given.
    fn installed(choice: HostedFallback, helpers: impl FnOnce(&Path)) -> Self {
        let root = tempfile::tempdir().unwrap();
        helpers(&root.path().canonicalize().unwrap());
        let fixture = Self::build(Reply::Http(500, "{}".into()), Some(root));
        fixture.patch(json!({"hostedFallback": choice}));
        fixture
    }

    fn build(reply: Reply, installed: Option<tempfile::TempDir>) -> Self {
        let real = installed.is_some();
        let root = installed.unwrap_or_else(|| tempfile::tempdir().unwrap());
        let folder = root.path().canonicalize().unwrap();
        let models = if real {
            LocalModels::fixture(folder.clone(), None, folder.join(PARAKEET_HELPER))
        } else {
            Arc::new(LocalModels::new(folder.clone()))
        };
        let db = folder.join("history.sqlite3");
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
        let partials = Arc::<Mutex<Vec<_>>>::default();
        let shown = partials.clone();
        // Anything that does not go to the server above ends at a closed port of this machine.
        let nowhere = reqwest::Proxy::all("http://127.0.0.1:9").unwrap();
        let app = mock_builder()
            .manage(storage)
            .manage(models.clone())
            .manage(AppleSpeech::fixture(folder.join(APPLE_HELPER), true))
            .manage(CredentialService::new(store.clone()))
            .manage(TranscriptionJobs::default())
            .manage(CaptureDictations::with_partial_publisher(Arc::new(
                move |event| shown.lock().unwrap().push(event),
            )))
            .manage(EchoRuntime::default())
            .manage(reqwest::Client::builder().proxy(nowhere).build().unwrap())
            .manage(Loopback {
                client: crate::providers::single_attempt_builder()
                    .https_only(false)
                    .build()
                    .unwrap(),
                origin: format!("http://{}", server.address),
            })
            .build(mock_context(noop_assets()))
            .unwrap();
        if !real {
            app.manage(helper.open() as Open);
        }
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
            models,
            store,
            partials,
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

    /// Groq transcribes from the next recording on.
    fn use_groq(&self) {
        let groq = ProviderId::GroqWhisperTurbo;
        self.patch(json!({"providerId": groq.as_str()}));
        let service = self.app.state::<CredentialService>();
        let storage = self.app.state::<EchoStorage>();
        service.save(&storage, groq, "synthetic-1", |_| {}).unwrap();
    }

    /// The app with a permitted hosted correction, whose key has another account than speech.
    fn allow_groq_correction(&self, hosted: &crate::services::polish::HostedFixture) {
        let storage = self.app.state::<EchoStorage>();
        storage
            .set_provider_key_saved("groq-whisper-turbo", true)
            .unwrap();
        let revision = storage.read_settings().unwrap().revision;
        let slot = crate::providers::keys::GroqSlot::Speech;
        storage.select_groq(revision, slot, None).unwrap();
        assert!(self.app.manage(hosted.polish.clone()));
    }

    fn key_status(&self) -> Option<String> {
        let settings = self.app.state::<EchoStorage>().read_settings().unwrap();
        let statuses = settings.settings.provider_key_statuses;
        statuses.get(HOSTED.account()).cloned()
    }

    async fn start(&self, id: &str) -> String {
        crate::commands::audio_capture::start_fixture_capture(&self.overlay, id)
            .await
            .unwrap()
            .session_id
    }

    fn feed(&self, samples: &[f32]) {
        for chunk in samples.chunks(320) {
            self.input.feed_samples(&self.capture, chunk);
        }
    }

    /// Two seconds of speech, and the pause that closes the piece while the recording goes on.
    fn speak(&self) {
        self.feed(&[0.2; 32_000]);
        self.feed(&[0.; 8_000]);
    }

    async fn record(&self, id: &str) -> TranscribeArtifactRequest {
        let session = self.start(id).await;
        self.feed(&[0.2; 16_000]);
        self.stop(id, session)
    }

    async fn execute(
        &self,
        request: &TranscribeArtifactRequest,
    ) -> Result<TranscribeArtifactResult, SttJobError> {
        execute(self.app.handle(), &owner("overlay"), request.clone()).await
    }

    fn entry(&self, id: &str) -> Arc<CaptureDictation> {
        entry(self.app.handle(), id)
    }

    /// The finished recording as the capture keeps it.
    fn sealed(&self, request: &TranscribeArtifactRequest) -> NativeAudioArtifact {
        let (overlay, id) = (owner("overlay"), request.artifact_id.clone());
        let lease = self
            .capture
            .lease_artifact(overlay.clone(), id.clone())
            .unwrap();
        let lease_id = lease.lease_id;
        let audio = self
            .capture
            .read_artifact(overlay.clone(), id.clone(), lease_id.clone())
            .unwrap();
        self.capture
            .release_artifact(crate::audio::ArtifactReleaseRequest {
                owner: overlay,
                artifact_id: id,
                lease_id,
                disposition: crate::audio::ArtifactReleaseDisposition::RetainUntilIdleExpiry,
            })
            .unwrap();
        audio
    }

    /// The samples of each piece with sound in the finished recording.
    fn piece_samples(&self, request: &TranscribeArtifactRequest) -> Vec<usize> {
        let kept = self.sealed(request);
        let pieces = kept
            .segments
            .iter()
            .filter_map(|piece| piece.bytes.as_ref());
        pieces.map(|wav| (wav.len() - 44) / 2).collect()
    }

    /// The text of the preview so far.
    fn preview(&self) -> Vec<String> {
        let partials = self.partials.lock().unwrap();
        let texts = partials.iter().map(|event| event.text.clone());
        texts.filter(|text| !text.is_empty()).collect()
    }

    /// Whether the switch to the local model has happened.
    fn pending(&self, id: &str) -> bool {
        self.states(id).contains(&"fallback_pending".into())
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

    /// The rows of RUNs that all succeeded, from what the helper was given after its first `skip`
    /// RUNs. It keeps whole WAV files, whose header is 44 bytes.
    fn heard_runs(&self, skip: usize) -> Vec<String> {
        let heard = self.helper.heard.lock().unwrap();
        let samples = heard[skip..].iter().map(|wav| (wav.len() - 44) / 2);
        samples
            .map(|samples| format!("{LOCAL_MODEL_Q8} fallback succeeded {samples}"))
            .collect()
    }

    /// The requests saved with the entry of `result`.
    fn requests(&self, result: &TranscribeArtifactResult) -> Vec<String> {
        saved_requests(&self.db, &result.transcript.id)
    }

    /// One local entry with its usage and one delivery.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        text: &str,
    ) {
        let (coverage, runs) = saved_usage(&self.db, &result.transcript.id);
        assert!(coverage.starts_with("complete "), "{coverage}");
        assert!(!runs.is_empty());
        let run = format!("{LOCAL_MODEL_Q8} fallback ");
        assert!(runs.iter().all(|saved| saved.starts_with(&run)), "{runs:?}");
        self.check_entry(request, result, text);
    }

    /// One local row that names both models, with its stage timings, and one delivery.
    fn check_entry(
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

fn entry(app: &tauri::AppHandle<MockRuntime>, id: &str) -> Arc<CaptureDictation> {
    let dictations = app.state::<CaptureDictations>();
    let entries = dictations.entries.lock().unwrap();
    entries.get(id).cloned().unwrap()
}

fn save_key(app: &tauri::AppHandle<MockRuntime>, key: &str) {
    app.state::<CredentialService>()
        .save(&app.state::<EchoStorage>(), HOSTED, key, |_| {})
        .unwrap();
}

/// The saved row of a request with the one second that `dictate` records.
fn request_of(outcome: &str) -> String {
    request_with(outcome, 16_000)
}

fn request_with(outcome: &str, samples: usize) -> String {
    format!("gpt-transcribe segment {outcome} {samples}")
}

/// The helper files a fixture looks for in its folder.
const PARAKEET_HELPER: &str = "echo-local-engine";
const APPLE_HELPER: &str = "echo-apple-speech";

fn write_helper(path: &Path, source: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, source).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A Parakeet helper that answers every piece with "sample".
const ANSWERS: &str = r#"#!/bin/sh
read_frame() {
    set -- $(/bin/dd bs=1 count=12 2>/dev/null | /usr/bin/od -An -tu4)
    [ "$#" -eq 3 ] || exit 0
    frame_op=$2
    [ "$3" = 0 ] || /usr/bin/head -c "$3" >/dev/null || exit 1
}
read_frame
printf 'EIPC\002\000\001\200\000\000\000\000'
while read_frame; do
    if [ "$frame_op" = 196610 ]; then
        printf 'EIPC\002\000\004\200\000\000\000\000'
        continue
    fi
    printf 'EIPC\002\000\002\200\006\000\000\000sample'
done
"#;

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
            assert_eq!(f.requests(&result), [request_of("failed")], "{case}");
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
                assert!(f.requests(&result).is_empty(), "{case}");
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
                assert_eq!(
                    saved_usage(&f.db, &result.transcript.id),
                    ("complete unknown".into(), vec![])
                );
                assert_eq!(f.requests(&result), [request_of("succeeded")]);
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
                // The save starts after the read has ended, so it lands while the request is on its
                // way. The read refuses a save that starts earlier. It holds the item's lock here,
                // and `resolve` waits for that lock.
                "read" => {
                    let app = f.app.handle().clone();
                    f.store.pause_after_read(move || {
                        std::thread::spawn(move || {
                            app.state::<CredentialService>()
                                .resolve(&app.state::<EchoStorage>(), HOSTED, |_| {})
                                .unwrap();
                            replace();
                        });
                    });
                }
                _ => f.server.before_reply(replace),
            }
            if case == "read" {
                let limit = Duration::from_secs(5);
                f.server
                    .before_reply(move || done.recv_timeout(limit).unwrap());
            }
            f.store.reset_calls();
            let (request, result) = f.dictate("first").await;
            let result = result.unwrap();
            f.check_local(&request, &result, "we all heard replaced");
            let keys = f.server.keys();
            // The provider's answer was readable, although nobody may use it any more.
            let sent = if case == "answer" { 1 } else { 0 };
            if case != "read" {
                assert_eq!(f.requests(&result), vec![request_of("succeeded"); sent]);
            } else {
                assert!(f.requests(&result).len() >= keys.len());
            }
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
        // Nothing was sent, and that is known.
        let (coverage, runs) = saved_usage(&f.db, &result.transcript.id);
        assert_eq!((coverage.as_str(), runs.len()), ("complete unknown", 0));
        assert!(f.requests(&result).is_empty());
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

// Keep: without a local fallback Echo sends a failed piece again, then the whole recording, and it
// sends two pieces together when their seam is in doubt. Each of these is a request of its own in
// the usage of the entry. Pairs and whole recordings end at a closed port here.
#[test]
fn every_retry_repair_and_whole_recording_is_saved_as_its_own_request() {
    tauri::async_runtime::block_on(async {
        let f = failing();
        f.patch(json!({"hostedFallback": null}));
        let (_, result) = f.dictate("first").await;
        let result = result.unwrap();
        assert_eq!(result.transcript.text, "[Transcription gap]");
        assert_eq!(f.server.samples(), [16_000; 2]);
        let whole = "gpt-transcribe whole failed 16000".to_owned();
        assert_eq!(
            f.requests(&result),
            sorted([request_of("failed"), request_of("failed"), whole])
        );
        let (coverage, _) = saved_usage(&f.db, &result.transcript.id);
        assert_eq!(coverage, "complete unknown");

        // Groq gave no confidence for the words at the seam.
        let f = Fixture::new(words("hosted sample"));
        f.patch(json!({"hostedFallback": null}));
        f.use_groq();
        let session = f.start("first").await;
        f.speak();
        f.feed(&[0.2; 16_000]);
        let request = f.stop("first", session);
        let kept = f.sealed(&request);
        let samples = |wav: &[u8]| (wav.len() - 44) / 2;
        let mut expected: Vec<_> = (kept.segments.iter())
            .filter_map(|piece| piece.bytes.as_ref())
            .map(|wav| format!("segment succeeded {}", samples(wav)))
            .collect();
        assert_eq!(expected.len(), 2);
        expected.push(format!(
            "repair failed {}",
            samples(&kept.pair_wav(0).unwrap())
        ));
        let result = f.execute(&request).await.unwrap();
        assert_eq!(result.transcript.text, "hosted replaced hosted replaced");
        let expected = expected
            .iter()
            .map(|row| format!("whisper-large-v3-turbo {row}"));
        assert_eq!(f.requests(&result), sorted(expected));
        let (coverage, runs) = saved_usage(&f.db, &result.transcript.id);
        assert_eq!((coverage.as_str(), runs.len()), ("complete unknown", 0));
        f.check_one_delivery(&request, &result);
    });
}

// Keep: a reply without a transcript is a failed request either way. Without a local fallback its
// piece counts as quiet and is not sent again, while a piece whose request failed is. With one, the
// local model hears the recording and nothing is sent twice. A hosted model is asked once to correct
// the text of all pieces, however many requests that text took.
#[test]
fn a_piece_is_sent_again_only_after_a_failure_and_without_a_local_fallback() {
    use crate::services::polish::HostedFixture;
    const HOSTED_TEXT: &str = "hosted replaced";
    const LOCAL_TEXT: &str = "we all heard replaced";
    const EDIT: &str = "Hosted replaced, hosted replaced.";
    tauri::async_runtime::block_on(async {
        let unreadable = Reply::Http(200, "{}".into());
        let failure = Reply::Http(500, "{}".into());
        for (case, fallback, reply, outcomes, text) in [
            (
                "quiet",
                None,
                &unreadable,
                &["failed"][..],
                vec![HOSTED_TEXT],
            ),
            (
                "sent again",
                None,
                &failure,
                &["failed", "succeeded"],
                vec![HOSTED_TEXT; 2],
            ),
            (
                "sent again, then corrected",
                None,
                &failure,
                &["failed", "succeeded"],
                vec![EDIT],
            ),
            (
                "unreadable, then local",
                Some(chosen()),
                &unreadable,
                &["failed"],
                vec![LOCAL_TEXT; 2],
            ),
            (
                "failed, then local",
                Some(chosen()),
                &failure,
                &["failed"],
                vec![LOCAL_TEXT; 2],
            ),
        ] {
            let f = Fixture::new(words("hosted sample"));
            let local = fallback.is_some();
            f.patch(json!({"hostedFallback": fallback}));
            let calls = Arc::new(AtomicUsize::new(0));
            let corrected = text == [EDIT];
            let hosted = corrected.then(HostedFixture::gpt);
            if let Some(hosted) = &hosted {
                hosted.reply("hosted replaced hosted replaced", EDIT, calls.clone());
                f.allow_groq_correction(hosted);
            }
            let session = f.start("first").await;
            f.speak();
            wait_until(|| f.preview() == [HOSTED_TEXT]).await;
            f.server.answer_next(reply.clone());
            f.feed(&[0.2; 16_000]);
            let request = f.stop("first", session);
            let [first, second] = f.piece_samples(&request)[..] else {
                panic!("{case}: two pieces");
            };
            assert_ne!(first, second);
            let result = f.execute(&request).await.unwrap();
            assert_eq!(result.transcript.text, text.join(" "), "{case}");
            let mut sent = vec![first];
            sent.extend(vec![second; outcomes.len()]);
            assert_eq!(f.server.samples(), sent, "{case}");
            let again = outcomes.iter().map(|outcome| request_with(outcome, second));
            let expected = std::iter::once(request_with("succeeded", first)).chain(again);
            assert_eq!(f.requests(&result), sorted(expected), "{case}");
            let (coverage, runs) = saved_usage(&f.db, &result.transcript.id);
            let (both, expected) = if corrected {
                let sent = "groq openai/gpt-oss-20b final final succeeded possible";
                ("complete attempted", vec!["attempted complete", sent])
            } else {
                ("complete unknown", vec!["unknown unmeasured"])
            };
            assert_eq!(coverage, both, "{case}");
            let saved = saved_corrections(&f.db, &result.transcript.id);
            assert_eq!(saved, expected, "{case}");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                usize::from(corrected),
                "{case}"
            );
            assert_eq!(runs, f.heard_runs(0), "{case}");
            assert_eq!(runs.len(), if local { 2 } else { 0 }, "{case}");
            let storage = f.app.state::<EchoStorage>();
            let entry = storage.get_transcript(&result.transcript.id).unwrap();
            assert!(entry.unwrap().record == result.transcript, "{case}");
            assert_eq!(f.history(), 1, "{case}");
            f.check_one_delivery(&request, &result);
        }
    });
}

// Keep: a request to Groq is saved with the number of Phrasebook terms that were in its prompt, not
// with the size of the Phrasebook.
#[test]
fn a_groq_request_is_saved_with_the_terms_that_its_prompt_carried() {
    tauri::async_runtime::block_on(async {
        for (custom, offered, fits) in [
            (Some("a ".repeat(300)), 100, 1..100),
            (None, 3, 3..4),
            (Some("Team notes".into()), 0, 0..1),
        ] {
            let f = Fixture::new(words("hosted sample"));
            f.use_groq();
            let terms = numbered_terms(offered);
            f.patch(json!({"customPrompt": custom, "phrasebookTerms": terms}));
            let (_, result) = f.dictate("first").await;
            let result = result.unwrap();
            assert_eq!(result.transcript.text, "hosted replaced");
            let carried = f.server.each(|request| request.terms);
            assert_eq!(carried.len(), 1);
            assert!(fits.contains(&carried[0]), "{offered}: {carried:?}");
            let db = rusqlite::Connection::open(&f.db).unwrap();
            let saved: usize = db
                .query_row(
                    "SELECT value FROM transcript_usage_units
                     WHERE transcript_id=?1 AND kind='effective_terms'",
                    [&result.transcript.id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!([saved], carried[..], "{offered}");
        }
    });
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
                    let result = result.unwrap();
                    f.check_local(&request, &result, "we all heard replaced");
                    assert_eq!(f.helper.counts(), (2, 2, 1));
                    let run = |outcome| format!("{LOCAL_MODEL_Q8} fallback {outcome} 16000");
                    assert_eq!(
                        saved_usage(&f.db, &result.transcript.id).1,
                        [run("failed"), run("succeeded")]
                    );
                    assert_eq!(f.requests(&result), [request_of("failed")]);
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

// Keep: an interrupted recording waits for the user. Recovering it sends the rest of it to the
// provider once, and a failure there may end with the local model, in History only. The entry keeps
// what was sent before the interruption, a corrected draft included, and no piece is sent twice.
#[test]
fn an_interrupted_recording_runs_locally_only_after_the_user_recovers_it() {
    tauri::async_runtime::block_on(async {
        for (sent_before, corrected) in [(0, false), (1, false), (1, true)] {
            let f = Fixture::new(words(if corrected { DRAFT } else { "hosted sample" }));
            let asked = Arc::default();
            if corrected {
                turn_on(&f.app, exclaiming(&asked));
            }
            let session_id = f.start("first").await;
            if sent_before == 1 {
                f.speak();
                if corrected {
                    wait_until(|| f.preview().last() == Some(&format!("{DRAFT}!"))).await;
                } else {
                    wait_until(|| f.preview() == ["hosted replaced"]).await;
                }
            }
            f.server.answer(Reply::Http(500, "{}".into()));
            f.feed(&[0.2; 16_000]);
            f.input
                .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
            let meta = f
                .capture
                .stop(StopCapture {
                    owner: owner("overlay"),
                    intent_id: "first".into(),
                    session_id,
                })
                .unwrap();
            let offer = f.app.state::<CaptureDictations>().offer(&meta).unwrap();
            let request = TranscribeArtifactRequest {
                artifact_id: meta.artifact_id,
                intent_id: meta.intent_id,
                session_id: meta.session_id,
            };
            let pieces = f.piece_samples(&request);
            assert_eq!(BTreeSet::from_iter(&pieces).len(), sent_before + 1);
            assert_eq!(f.server.samples(), pieces[..sent_before]);
            assert_eq!(f.helper.counts(), (0, 0, 0));
            let drafts: &[&str] = if corrected { &[DRAFT] } else { &[] };
            assert_eq!(*asked.lock().unwrap(), drafts);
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
            let text = vec!["we all heard replaced"; pieces.len()].join(" ");
            if corrected {
                assert_eq!(result.transcript.text, format!("{text}!"));
                assert_eq!(*asked.lock().unwrap(), [DRAFT, &text]);
                let saved = saved_corrections(&f.db, &result.transcript.id);
                assert_eq!(saved, draft_and_final());
            } else {
                assert_eq!(result.transcript.text, text);
            }
            assert_eq!(
                result.transcript.fallback_from.as_deref(),
                Some(HOSTED.as_str())
            );
            assert_eq!(f.server.samples(), pieces);
            assert_eq!(f.helper.counts(), (1, pieces.len(), 1));
            let (last, before) = pieces.split_last().unwrap();
            let before = before.iter().map(|piece| request_with("succeeded", *piece));
            let expected = before.chain([request_with("failed", *last)]);
            assert_eq!(f.requests(&result), sorted(expected));
            let runs = pieces
                .iter()
                .map(|piece| format!("{LOCAL_MODEL_Q8} fallback succeeded {piece}"));
            let runs = Vec::from_iter(runs);
            assert_eq!(f.heard_runs(0), runs);
            let correction = if corrected { "attempted" } else { "unknown" };
            assert_eq!(
                saved_usage(&f.db, &result.transcript.id),
                (format!("complete {correction}"), runs)
            );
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
        }
    });
}

// Keep: local text is corrected once like any other, after Replacements. A Hosted correction the
// user allowed still receives it, and one they ended since does not, even when they allowed the same
// model again. The entry keeps whether they had allowed drafts. If SQLite refuses the usage of
// such an entry, by undoing the statement or the whole transaction, only the usage is missing.
#[test]
fn local_text_passes_once_through_the_correction_that_is_still_allowed() {
    use crate::services::polish::{HostedFixture, HostedModel::Gpt, Ready};
    const EDIT: &str = "We all heard replaced.";
    const REPLACED: &str = "we all heard replaced";
    tauri::async_runtime::block_on(async {
        for case in [
            "local",
            "hosted",
            "live",
            "revoked",
            "used again",
            "ABORT",
            "ROLLBACK",
        ] {
            let f = failing();
            let db = rusqlite::Connection::open(&f.db).unwrap();
            let refused = matches!(case, "ABORT" | "ROLLBACK");
            if refused {
                // The rows of the entry and of its attempt are already written then.
                db.execute_batch(&format!(
                    "CREATE TRIGGER refuse BEFORE INSERT ON transcript_usage_units
                     BEGIN SELECT RAISE({case},'fixture'); END;"
                ))
                .unwrap();
            }
            // The correction key lives in another account than the failing speech key.
            f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
            let calls = Arc::new(AtomicUsize::new(0));
            let hosted = match case {
                "local" => None,
                "live" | "used again" => Some(HostedFixture::live(Gpt)),
                _ => Some(HostedFixture::gpt()),
            };
            if let Some(hosted) = &hosted {
                hosted.reply(REPLACED, EDIT, calls.clone());
                f.allow_groq_correction(hosted);
            }
            if case == "local" {
                let count = calls.clone();
                let ready = Ready::new(move |body| {
                    count.fetch_add(1, Ordering::SeqCst);
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(
                        body["messages"][1]["content"],
                        json!({"dictation": REPLACED}).to_string()
                    );
                    let content = json!({"dictation": EDIT}).to_string();
                    let reply = json!({"choices": [{"finish_reason": "stop", "message": {
                        "role": "assistant", "content": content}}]});
                    Box::pin(async move { Ok(reply.to_string().into_bytes()) })
                });
                turn_on(&f.app, ready);
            }
            let request = f.record("first").await;
            match (case, &hosted) {
                ("revoked", Some(hosted)) => hosted.switch(),
                ("used again", Some(hosted)) => drop(hosted.activate(Gpt)),
                _ => {}
            }
            let storage = f.app.state::<EchoStorage>();
            let before = storage.list_history(10, None).unwrap().revision;
            let result = f.execute(&request).await.unwrap();
            let (text, sent) = match case {
                "revoked" | "used again" => (REPLACED, 0),
                _ => (EDIT, 1),
            };
            let id = &result.transcript.id;
            if refused {
                for table in ["", "_attempts", "_units"] {
                    let count = format!("SELECT count(*) FROM transcript_usage{table}");
                    let rows: u64 = db.query_row(&count, [], |row| row.get(0)).unwrap();
                    assert_eq!(rows, 0, "{case}: transcript_usage{table}");
                }
                f.check_entry(&request, &result, text);
            } else {
                assert_eq!(saved_usage(&f.db, id).1, f.heard_runs(0), "{case}");
                assert_eq!(f.requests(&result), [request_of("failed")], "{case}");
                f.check_local(&request, &result, text);
                let expected = match case {
                    "local" => vec![
                        "attempted complete",
                        "local cleanup.fast final final succeeded free",
                    ],
                    "hosted" => vec![
                        "attempted complete",
                        "groq openai/gpt-oss-20b final final succeeded possible",
                    ],
                    "live" => vec![
                        "attempted complete",
                        "groq openai/gpt-oss-20b live final succeeded possible",
                    ],
                    _ => vec!["unknown unmeasured"],
                };
                assert_eq!(saved_corrections(&f.db, id), expected, "{case}");
            }
            let page = storage.list_history(10, None).unwrap();
            assert_eq!((page.revision, page.total_count), (before + 1, 1), "{case}");
            let original = (text == EDIT).then(|| (id.clone(), REPLACED.to_owned()));
            assert_eq!(page.originals, original.into_iter().collect(), "{case}");
            assert_eq!(calls.load(Ordering::SeqCst), sent, "{case}");
            // The model that the user allowed since stays in use.
            let used = hosted.is_none_or(|hosted| hosted.polish.ready().is_some());
            assert!(used, "{case}");
            assert_eq!(f.server.keys(), ["synthetic-1"], "{case}");
            assert_eq!(f.helper.counts(), (1, 1, 1), "{case}");
        }
    });
}

// Keep: History keeps the words a correction changed, and nothing else that leaves native code
// carries them. The log facade accepts one logger per process, so this runs in a child process.
#[test]
fn the_text_before_a_correction_reaches_the_dashboard_list_and_nothing_else() {
    use crate::services::polish::{HostedFixture, Ready};
    const CHILD: &str = "ECHO_TEST_ORIGINAL_TEXT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let status = crate::test_support::clear_child_environment(&mut command)
            .env(CHILD, "1")
            .args([
                "--exact",
                "commands::stt::segments::tests::fallback_delivery::the_text_before_a_correction_reaches_the_dashboard_list_and_nothing_else",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    struct Lines(Mutex<Vec<String>>);
    static LINES: Lines = Lines(Mutex::new(Vec::new()));
    impl log::Log for Lines {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
        fn flush(&self) {}
    }
    log::set_logger(&LINES).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    const SPOKEN: &str = "we heard quibble about sample today";
    const REPLACED: &str = "we heard quibble about replaced today";
    const EDIT: &str = "We heard about replaced today.";
    // Only the text before the correction holds this word.
    const MARKER: &str = "quibble";
    tauri::async_runtime::block_on(async {
        for (case, reply, saved, original) in [
            ("hosted speech", Some(EDIT), EDIT, Some(REPLACED)),
            ("local fallback", Some(EDIT), EDIT, Some(REPLACED)),
            ("hosted correction", Some(EDIT), EDIT, Some(REPLACED)),
            ("same text", Some(REPLACED), REPLACED, None),
            ("failed", None, REPLACED, None),
            ("off", None, REPLACED, None),
            ("refused by the database", Some(EDIT), EDIT, None),
        ] {
            let f = if case == "local fallback" {
                failing()
            } else {
                Fixture::new(words(SPOKEN))
            };
            *f.helper.words.lock().unwrap() = Some(SPOKEN);
            f.patch(json!({"debugLoggingEnabled": true}));
            let storage = f.app.state::<EchoStorage>();
            let settings = storage.read_settings().unwrap();
            let runtime = f.app.state::<EchoRuntime>();
            runtime
                .replace_persisted_settings(settings.revision, &settings.settings)
                .unwrap();
            let connection = rusqlite::Connection::open(&f.db).unwrap();
            if case == "refused by the database" {
                connection
                    .execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON transcript_originals BEGIN SELECT RAISE(ABORT,'fixture'); END;")
                    .unwrap();
            }
            let events = Arc::<Mutex<Vec<String>>>::default();
            for name in [
                "echo-desktop-state",
                "echo-stt-job",
                "echo-history-committed",
            ] {
                let events = events.clone();
                f.app.listen_any(name, move |event| {
                    events.lock().unwrap().push(event.payload().to_owned());
                });
            }

            let hosted = (case == "hosted correction").then(HostedFixture::gpt);
            if let Some(hosted) = &hosted {
                hosted.reply(REPLACED, EDIT, Arc::default());
                f.allow_groq_correction(hosted);
            } else if case != "off" {
                let ready = Ready::new(move |_| {
                    let reply = reply.map(|text| {
                        let content = json!({"dictation": text}).to_string();
                        let message = json!({"role": "assistant", "content": content});
                        let reply = json!({"choices": [
                            {"finish_reason": "stop", "message": message}
                        ]});
                        reply.to_string().into_bytes()
                    });
                    Box::pin(async move { reply.ok_or(()) })
                });
                turn_on(&f.app, ready);
            }
            let request = f.record("first").await;
            LINES.0.lock().unwrap().clear();
            events.lock().unwrap().clear();
            let result = f.execute(&request).await.unwrap();

            let id = result.transcript.id.as_str();
            let written = result.persistence.saved;
            assert_eq!(result.transcript.text, saved, "{case}");
            assert_eq!(written, case != "refused by the database", "{case}");
            let page = storage.list_history(10, None).unwrap();
            let mut page = serde_json::to_value(page).unwrap();
            assert_eq!(page["totalCount"], u64::from(written), "{case}");
            let listed = page.as_object_mut().unwrap().remove("originals");
            assert_eq!(listed, original.map(|text| json!({ id: text })), "{case}");
            let snapshot = serde_json::to_value(runtime.desktop_snapshot().unwrap()).unwrap();
            if !written {
                let warning = "history_write_failed";
                assert_eq!(result.persistence.error_code, Some(warning));
                assert_eq!(snapshot["snapshot"]["lastError"], warning);
            }

            // What the overlay may read of the entry on screen.
            let read = storage.get_transcript(id).unwrap();
            if saved == EDIT {
                for (carrier, text, holds_entry) in [
                    ("job result", json!(result).to_string(), true),
                    ("runtime state", snapshot.to_string(), true),
                    ("events", events.lock().unwrap().join("\n"), true),
                    ("overlay read", json!(read).to_string(), written),
                    ("rest of the page", page.to_string(), written),
                ] {
                    assert_eq!(text.contains(EDIT), holds_entry, "{case}: {carrier}");
                    assert!(!text.contains(MARKER), "{case}: {carrier}");
                }
                let lines = LINES.0.lock().unwrap().join("\n");
                assert!(lines.contains("outcome=accepted"), "{case}: {lines}");
                assert!(!lines.contains(MARKER), "{case}: log");
            }
            // The user still gets the final text once, saved or not.
            f.check_one_delivery(&request, &result);
        }
    });
}

// Keep: one OpenAI key can serve speech and GPT-6 Luna. When OpenAI refuses it for speech, the
// permission for correction ends before the local text is there, so the refused key is not sent
// again and the text stays on this computer. Another failure says nothing about the key.
#[test]
fn a_key_refused_for_speech_ends_its_correction_before_the_local_text() {
    use crate::providers::keys::KeyAddress::OpenAi;
    use crate::services::{
        credentials::polish::fixture_saved,
        polish::{Action, HostedModel, Polish},
    };
    const EDIT: &str = "We all heard replaced.";
    tauri::async_runtime::block_on(async {
        for (status, corrected) in [(401, false), (500, true)] {
            let f = failing();
            f.server.answer(Reply::Http(status, "{}".into()));
            f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
            // The service that transcribes also holds the permission, as in the app.
            let folder = f._root.path().to_owned();
            let polish = Polish::new(folder, f.models.engine.clone(), |_| {});
            let credentials = f.app.state::<CredentialService>();
            credentials.polish.bind(&polish);
            f.app.manage(polish.clone());
            let sent = Arc::<Mutex<Vec<_>>>::default();
            let log = sent.clone();
            polish.mock_transport(Arc::new(move |request| {
                let header = request.headers()["authorization"].to_str().unwrap();
                let body = request.body().unwrap().as_bytes().unwrap();
                let body: Value = serde_json::from_slice(body).unwrap();
                log.lock().unwrap().push((
                    request.url().host_str().unwrap().to_owned(),
                    header.strip_prefix("Bearer ").unwrap().to_owned(),
                    body["input"].as_str().unwrap().to_owned(),
                ));
                let reply = json!({
                    "object": "response", "status": "completed", "output": [{
                        "type": "message", "role": "assistant", "status": "completed",
                        "content": [{"type": "output_text",
                            "text": json!({"dictation": EDIT}).to_string()}]
                    }]
                });
                let reply = vec![reply.to_string().into_bytes().into()];
                Box::pin(async move { Ok((reqwest::StatusCode::OK, reply)) })
            }));
            let storage = f.app.state::<EchoStorage>();
            let row = fixture_saved(&credentials, &storage, &f.models.engine, OpenAi);
            let now = || json!(polish.request(Action::Read, "").unwrap());
            let generation = now()["generation"].as_str().unwrap().to_owned();
            polish
                .use_hosted(&credentials, &storage, HostedModel::Luna, &generation, row)
                .unwrap();

            // The local run waits, so the permission is seen before the correction looks at its key.
            let (resume, wait) = std::sync::mpsc::channel();
            *f.helper.hold.lock().unwrap() = Some(wait);
            let request = f.record("first").await;
            let (app, own) = (f.app.handle().clone(), request.clone());
            let run =
                tauri::async_runtime::spawn(
                    async move { execute(&app, &owner("overlay"), own).await },
                );
            wait_until(|| f.helper.counts().1 == 1).await;
            assert_eq!(polish.ready().is_some(), corrected, "{status}");
            resume.send(()).unwrap();
            let result = run.await.unwrap();
            let text = if corrected {
                EDIT
            } else {
                "we all heard replaced"
            };
            let result = result.unwrap();
            f.check_local(&request, &result, text);
            let expected = if corrected {
                vec![
                    "attempted complete",
                    "openai gpt-6-luna final final succeeded possible",
                ]
            } else {
                vec!["unknown unmeasured"]
            };
            let saved = saved_corrections(&f.db, &result.transcript.id);
            assert_eq!(saved, expected, "{status}");
            let key = f.server.keys();
            assert_eq!(key.len(), 1, "{status}");
            let input = json!({"dictation": "we all heard replaced"}).to_string();
            let expected = corrected.then(|| ("api.openai.com".into(), key[0].clone(), input));
            assert_eq!(*sent.lock().unwrap(), Vec::from_iter(expected), "{status}");
            assert_eq!(polish.ready().is_some(), corrected, "{status}");
            assert_eq!(now()["hosted"].is_null(), !corrected, "{status}");
            assert_eq!(f.key_status().as_deref() == Some("invalid"), !corrected);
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

// Keep: the key can change while the provider answers during the recording. The answer is not
// shown, the switch happens then and not at the release, and later pieces send nothing.
#[test]
fn an_answer_for_a_replaced_key_is_never_shown_and_ends_the_uploads_while_recording() {
    tauri::async_runtime::block_on(async {
        let f = Fixture::new(words("hosted sample"));
        let session = f.start("first").await;
        f.speak();
        wait_until(|| f.preview() == ["hosted replaced"]).await;
        let app = f.app.handle().clone();
        f.server.before_reply(move || save_key(&app, "synthetic-2"));
        f.store.reset_calls();
        f.speak();
        wait_until(|| f.pending("first")).await;
        f.store.reset_calls();
        f.speak();
        // The dictation has taken the third piece in when this returns.
        f.entry("first").snapshot(&f.capture).await;
        assert_eq!(f.preview(), ["hosted replaced"]);
        assert_eq!(f.server.keys(), ["synthetic-1", "synthetic-1"]);
        assert!(f.store.calls().is_empty());
        let request = f.stop("first", session);
        let result = f.execute(&request).await.unwrap();
        f.check_local(&request, &result, &["we all heard replaced"; 3].join(" "));
        assert_eq!(f.server.keys().len(), 2);
        assert!(f.store.calls().is_empty());
    });
}

// Keep: the preview of Hosted text runs in a task of its own. After the switch it may run for
// the first time while the local text is being corrected, and it must leave that alone.
#[test]
fn a_preview_task_that_runs_late_does_not_cancel_the_correction_of_the_local_text() {
    use crate::services::polish::Ready;
    const EDIT: &str = "We all heard replaced we all heard replaced.";
    tauri::async_runtime::block_on(async {
        let f = Fixture::new(words("one two three four five six seven eight nine ten"));
        let (go, hold) = tokio::sync::oneshot::channel();
        let go = Mutex::new(Some(go));
        let ready = Ready::new(move |_| {
            let go = go.lock().unwrap().take().expect("one correction");
            Box::pin(async move {
                let (running, ended) = tokio::sync::oneshot::channel::<()>();
                go.send(running).unwrap();
                assert!(ended.await.is_err());
                let content = json!({"dictation": EDIT}).to_string();
                let reply = json!({"choices": [{"finish_reason": "stop", "message": {
                    "role": "assistant", "content": content}}]});
                Ok(reply.to_string().into_bytes())
            })
        });
        let app = f.app.handle().clone();
        f.server.before_reply(move || {
            let run = &entry(&app, "first").run;
            *run.preview_hold.lock().unwrap() = Some(hold);
        });
        turn_on(&f.app, ready);
        let session = f.start("first").await;
        f.speak();
        // The preview task exists now and waits.
        wait_until(|| f.server.keys().len() == 1).await;
        let run = f.entry("first");
        wait_until(|| run.run.preview_hold.lock().unwrap().is_none()).await;
        f.server.answer(Reply::Http(500, "{}".into()));
        f.speak();
        wait_until(|| f.pending("first")).await;
        let request = f.stop("first", session);
        let result = f.execute(&request).await.unwrap();
        f.check_local(&request, &result, EDIT);
        assert_eq!(f.history(), 1);
        // The draft was too late to be sent, and the final text was sent once.
        assert_eq!(
            saved_corrections(&f.db, &result.transcript.id),
            local_corrections("cleanup.fast", &["final final succeeded"])
        );
    });
}

/// What the provider hears when its text is long enough for a correction.
const DRAFT: &str = "when we finish our work for the day we go to town.";

/// A local model that ends every text with an exclamation mark and notes in `asked` what it got.
fn exclaiming(asked: &Arc<Mutex<Vec<String>>>) -> Arc<Ready> {
    let seen = asked.clone();
    Ready::new(move |body| {
        let body: Value = serde_json::from_slice(&body).unwrap();
        let said = body["messages"][1]["content"].as_str().unwrap();
        let said: Value = serde_json::from_str(said).unwrap();
        let said = said["dictation"].as_str().unwrap().to_owned();
        let content = json!({"dictation": format!("{said}!")}).to_string();
        seen.lock().unwrap().push(said);
        let reply = json!({
            "choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": content}}],
            "usage": {"prompt_tokens": 90, "completion_tokens": 12}
        });
        Box::pin(async move { Ok(reply.to_string().into_bytes()) })
    })
}

/// What [`saved_corrections`] gives after [`exclaiming`] corrected one draft and the final text.
fn draft_and_final() -> Vec<String> {
    let mut expected = local_corrections(
        "cleanup.fast",
        &["live preview succeeded", "live final succeeded"],
    );
    // Both replies gave the same counts.
    let counted = ["input_tokens 90 reported", "output_tokens 12 reported"];
    expected.extend(
        counted
            .iter()
            .flat_map(|counted| [*counted; 2])
            .map(String::from),
    );
    expected
}

// Keep: a draft that was corrected before the provider failed belongs to the recording, also when
// the local model fails after it and only the retry gives the text. The retry corrects that text
// itself, and the entry names both requests beside every RUN.
#[test]
fn a_retry_saves_the_corrected_draft_beside_its_own_correction() {
    const LOCAL: &str = "we all heard replaced we all heard replaced";
    tauri::async_runtime::block_on(async {
        let f = Fixture::new(words(DRAFT));
        let asked = Arc::default();
        turn_on(&f.app, exclaiming(&asked));
        *f.helper.fail_run.lock().unwrap() = Some(0);
        let session = f.start("first").await;
        f.speak();
        wait_until(|| f.preview().last() == Some(&format!("{DRAFT}!"))).await;
        f.server.answer(Reply::Http(500, "{}".into()));
        f.speak();
        wait_until(|| f.pending("first")).await;
        let request = f.stop("first", session);
        let error = f.execute(&request).await.unwrap_err();
        assert_eq!(*asked.lock().unwrap(), [DRAFT]);
        let token = error.recovery.expect("a retry").token;
        let result = f.retry(&request, &token, false).await.unwrap().unwrap();
        f.check_local(&request, &result, &format!("{LOCAL}!"));
        assert_eq!(*asked.lock().unwrap(), [DRAFT, LOCAL]);
        let id = &result.transcript.id;
        assert_eq!(saved_corrections(&f.db, id), draft_and_final());
        let (known, runs) = saved_usage(&f.db, id);
        assert_eq!(known, "complete attempted");
        let run = |outcome| format!("{LOCAL_MODEL_Q8} fallback {outcome} 40000");
        assert_eq!(runs, [run("failed"), run("succeeded"), run("succeeded")]);
        assert_eq!(
            f.requests(&result),
            ["failed", "succeeded"].map(|outcome| request_with(outcome, 40_000))
        );
    });
}

// Keep: the draft of a provider that failed can still be on its way out when the local text is saved
// and delivered. Nothing waits for it. Its entry says so, and is completed when the draft is over,
// also when Echo could not finish the dictation after the save.
#[test]
fn a_draft_that_ends_after_the_delivery_completes_its_entry() {
    use crate::services::polish::Ready;
    /// Something that takes its time to go away.
    struct Slow(std::sync::mpsc::Receiver<()>);
    impl Drop for Slow {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }
    const LOCAL: &str = "we all heard replaced we all heard replaced";
    for broken in [false, true] {
        tauri::async_runtime::block_on(async {
            let f = Fixture::new(words(DRAFT));
            let (end, slow) = std::sync::mpsc::channel();
            let slow = Mutex::new(Some(Slow(slow)));
            let ready = Ready::new(move |_| {
                let slow = slow.lock().unwrap().take().expect("one request");
                Box::pin(async move {
                    let _slow = slow;
                    std::future::pending().await
                })
            });
            turn_on(&f.app, ready);
            let session = f.start("first").await;
            f.speak();
            let run = f.entry("first");
            wait_until(|| run.run.job().is_some()).await;
            let usage = run.run.job().unwrap().settings.usage;
            let any = crate::storage::test_support::transcript("any", "9998-01-01T00:00:00Z");
            wait_until(|| !usage.snapshot(&any, false, None).corrections.is_empty()).await;
            f.server.answer(Reply::Http(500, "{}".into()));
            f.speak();
            wait_until(|| f.pending("first")).await;
            let request = f.stop("first", session);
            if broken {
                f.app.state::<EchoRuntime>().poison_lock();
            }
            let result = f.execute(&request).await;
            let draft = |known: &str, outcome: &str| {
                vec![
                    format!("attempted {known}"),
                    format!("local cleanup.fast live preview {outcome} free"),
                ]
            };
            let db = rusqlite::Connection::open(&f.db).unwrap();
            let read = |sql| {
                db.query_row(sql, [], |row| row.get::<_, String>(0))
                    .unwrap()
            };
            let history = || {
                read(
                    "SELECT revision||' '||record_revision||' '||text||' '||updated_at
                      FROM history_meta,transcripts",
                )
            };
            let id = read("SELECT id FROM transcripts");
            assert_eq!(
                saved_corrections(&f.db, &id),
                draft("incomplete", "pending")
            );
            assert_eq!(result.is_err(), broken);
            if let Ok(result) = result {
                f.check_local(&request, &result, LOCAL);
            }
            let before = history();
            end.send(()).unwrap();
            let done = draft("complete", "canceled");
            wait_until(|| saved_corrections(&f.db, &id) == done).await;
            assert_eq!(history(), before);
        });
    }
}

/// A dictation whose key another request finds refused. Its status is saved either between the
/// look at the settings and the end of the read, or only after this dictation has ended.
async fn dictate_during_a_refusal(saved_first: bool) {
    use crate::commands::stt::settings::record_key_status;
    use crate::storage::KeyStatus;
    use std::sync::mpsc::{channel, Receiver, Sender};
    let f = Fixture::new(words("hosted sample"));
    let app = f.app.handle().clone();
    let key = f
        .app
        .state::<CredentialService>()
        .resolve(&f.app.state::<EchoStorage>(), HOSTED, |_| {})
        .unwrap();
    f.store.reset_calls();
    let refuse = move |hold: Option<(Sender<()>, Receiver<()>)>| {
        assert!(key.refuse(|refused| {
            if let Some((refusing, save)) = hold {
                refusing.send(()).unwrap();
                save.recv().unwrap();
            }
            assert!(record_key_status(&app, refused, KeyStatus::Invalid));
        }));
    };
    let unsaved = if saved_first {
        f.store.pause_after_read(move || refuse(None));
        None
    } else {
        let ((refusing, refused), (save, saved)) = (channel(), channel());
        let refusal = std::thread::spawn(move || refuse(Some((refusing, saved))));
        refused.recv().unwrap();
        Some((save, refusal))
    };
    let (request, result) = f.dictate("first").await;
    if let Some((save, refusal)) = unsaved {
        assert_eq!(f.key_status(), None);
        save.send(()).unwrap();
        refusal.join().unwrap();
    }
    assert!(f.server.keys().is_empty(), "a refused key was sent");
    let lookups = f.store.read_accounts().len();
    assert_eq!(lookups, usize::from(saved_first));
    f.check_local(&request, &result.unwrap(), "we all heard replaced");
    assert_eq!(f.key_status().as_deref(), Some("invalid"));
}

// Keep: another request can be refused while this recording looks its key up. The store still
// holds that key then, and nothing sends it again.
#[test]
fn a_refusal_saved_during_the_lookup_keeps_the_refused_key_from_being_sent() {
    tauri::async_runtime::block_on(dictate_during_a_refusal(true));
}

// Keep: a refusal counts from the moment it is known, not from the moment its status is saved.
#[test]
fn a_refusal_not_saved_yet_already_keeps_the_refused_key_from_being_sent() {
    tauri::async_runtime::block_on(dictate_during_a_refusal(false));
}

/// Three pieces of a recording whose key cannot be looked up. The store works again after the
/// first piece and holds a good key. Answers the key status after that piece.
async fn dictate_without_a_usable_key(
    fallback: Option<HostedFallback>,
    eligible: bool,
    break_store: &dyn Fn(&CountingStore),
) -> Option<String> {
    let f = Fixture::new(words("hosted sample"));
    let configured = fallback.is_some();
    f.patch(json!({"hostedFallback": fallback}));
    break_store(&f.store);
    let local = configured && eligible;
    let lookups = || f.store.read_accounts().len();
    let mut status = None;
    let session = f.start("first").await;
    for piece in 1..=3 {
        f.speak();
        wait_until(|| {
            if local {
                return f.pending("first");
            }
            // Every piece ends as a gap here. Text would come from a second lookup.
            let partials = f.partials.lock().unwrap();
            let ended: BTreeSet<_> = partials.iter().map(|event| event.ordinal).collect();
            ended.len() == piece
        })
        .await;
        if piece == 1 {
            status = f.key_status();
        }
        assert_eq!(lookups(), usize::from(piece == 1), "piece {piece}");
        f.store.deny_reads(false);
        f.save_key("synthetic-2");
        f.store.reset_calls();
    }
    let request = f.stop("first", session);
    let result = f.execute(&request).await.unwrap();
    assert!(f.server.keys().is_empty(), "a request was sent");
    if local {
        f.check_local(&request, &result, &["we all heard replaced"; 3].join(" "));
    } else {
        assert_eq!(result.transcript.fallback_from, None);
        assert_eq!(f.helper.counts(), (0, 0, 0));
        assert_eq!(f.states("first"), ["transcribing", "completed"]);
        let gaps = ["[Transcription gap]"; 3].join(" ");
        assert_eq!(result.transcript.text, gaps);
    }
    assert_eq!(lookups(), 0, "the store was asked again");
    status
}

// Keep: a store that cannot be read says nothing about the key, so the pieces stay gaps, with a
// fallback and without one. The first lookup of a recording is the only one.
#[test]
fn an_unreadable_store_is_asked_once_and_leaves_gaps() {
    tauri::async_runtime::block_on(async {
        for fallback in [None, Some(chosen())] {
            dictate_without_a_usable_key(fallback, false, &|store| store.deny_reads(true)).await;
        }
    });
}

// Keep: contents that cannot be a key are an invalid key, so the local model takes over without
// a request. No provider refused them, so the saved status says what it says without a fallback.
#[test]
fn a_saved_item_that_cannot_be_a_key_selects_the_local_model() {
    tauri::async_runtime::block_on(async {
        for contents in [" ".into(), "x".repeat(64 * 1024)] {
            let run = |fallback| {
                let contents = contents.clone();
                async move {
                    let store = |store: &CountingStore| store.overwrite_keys(&contents);
                    dictate_without_a_usable_key(fallback, true, &store).await
                }
            };
            let status = run(None).await;
            assert_ne!(status.as_deref(), Some("invalid"));
            assert!(run(Some(chosen())).await == status);
        }
    });
}

// Keep: a model file alone cannot transcribe. Without its helper another try would fail too.
#[test]
fn a_fallback_without_its_helper_is_unavailable_and_offers_no_retry() {
    tauri::async_runtime::block_on(async {
        let f = Fixture::installed(chosen(), |_| {});
        let (_, result) = f.dictate("first").await;
        let error = result.unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(error.fallback, Some(Failure::Unavailable));
        assert_eq!(error.recovery, None);
        assert_eq!((f.kept(), f.history()), (0, 0));
        assert_eq!(f.server.keys().len(), 1);
    });
}

// Keep: one helper serves the whole app. A fallback that finds it at work with another model
// has failed, and its one retry succeeds once the helper is free.
#[test]
fn a_busy_helper_fails_the_run_and_the_one_retry_uses_it_when_it_is_free() {
    use crate::services::local_engine::Engine;
    tauri::async_runtime::block_on(async {
        let f = Fixture::installed(chosen(), |folder| {
            let busy = b"#!/bin/sh\nexec /bin/sleep 30\n";
            write_helper(&folder.join(PARAKEET_HELPER), busy);
        });
        let other = Engine::start(f.models.reserve(ModelId::Q4));
        let occupied = |f: &Fixture| {
            let status = f.models.engine.status();
            (status.model_id, status.state) == (Some(ModelId::Q4), "loading")
        };
        assert!(occupied(&f));
        let (request, result) = f.dictate("first").await;
        assert!(occupied(&f), "the helper was free during the run");
        let error = result.unwrap_err();
        assert_eq!(error.fallback, Some(Failure::Failed));
        let token = error.recovery.expect("a retry").token;
        assert_eq!((f.kept(), f.history()), (1, 0));

        f.models.engine.unload(None).unwrap();
        drop(other);
        let helper = f.db.with_file_name(PARAKEET_HELPER);
        write_helper(&helper, ANSWERS.as_bytes());
        let result = f.retry(&request, &token, false).await.unwrap().unwrap();
        assert_eq!(result.transcript.text, "replaced");
        let model = result.transcript.provider_model.as_deref();
        assert_eq!(model, Some(LOCAL_MODEL_Q8));
        f.check_one_delivery(&request, &result);
        let replay = f.retry(&request, &token, false).await.unwrap_err();
        assert_eq!(replay.code, SttJobErrorCode::InvalidJob);
        assert_eq!((f.server.keys().len(), f.history()), (1, 1));
        f.models.shutdown();
    });
}

// Keep: Apple Speech installs one language at a time. A helper that works and has another
// language is not asked to transcribe.
#[test]
fn apple_speech_runs_only_with_the_chosen_language_installed() {
    tauri::async_runtime::block_on(async {
        for (locale, operations) in [("en-US", "5123"), ("fr-FR", "5")] {
            let choice = HostedFallback {
                model: LocalModel::AppleSpeech,
                locale: Some(locale.into()),
            };
            let f = Fixture::installed(choice, |folder| {
                let source = include_bytes!("apple_fixture.py");
                write_helper(&folder.join(APPLE_HELPER), source);
                std::fs::write(folder.join("mode"), "ok").unwrap();
            });
            let (request, result) = f.dictate("first").await;
            if locale == "en-US" {
                let result = result.unwrap();
                assert_eq!(result.transcript.text, "replaced segment 1");
                let model = result.transcript.provider_model.as_deref();
                assert_eq!(model, Some(APPLE_MODEL));
                assert_eq!(result.transcript.language.as_deref(), Some(locale));
                f.check_one_delivery(&request, &result);
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.fallback, Some(Failure::Unavailable));
                assert_eq!(error.recovery, None);
                assert_eq!((f.kept(), f.history()), (0, 0));
            }
            let trace = std::fs::read_to_string(f.db.with_file_name("trace")).unwrap();
            let asked: String = trace
                .lines()
                .filter_map(|line| line.chars().next())
                .collect();
            assert_eq!(asked, operations, "{locale}");
        }
    });
}

// Keep: ten minutes is the longest recording. Isolated sound with pauses is cut into pieces, the
// capture ends by itself, and the local model gets every piece that holds sound, in order. They
// are the kept pieces themselves, so the audio exists once. The entry counts each of them once and
// the next recording counts only its own. Isolating ten minutes of sound takes most of the ten
// seconds this test needs.
#[test]
fn a_ten_minute_recording_that_ends_by_itself_runs_locally_from_the_kept_pieces() {
    use crate::audio::{CapturePhase, SegmentCutKind};
    tauri::async_runtime::block_on(async {
        let f = Fixture::new(words("hosted sample"));
        f.patch(json!({"voiceIsolation": true}));
        let session = f.start("first").await;
        let sound: Vec<f32> = (0..19_200).map(crate::audio::vowel).collect();
        let (mut fed, mut middles) = (0, Vec::new());
        for round in 0.. {
            // Now and then nobody speaks for some seconds.
            let pause = if round % 60 == 30 { 76_800 } else { 12_800 };
            if fed + sound.len() + pause > 598 * 16_000 {
                break;
            }
            if round == 150 {
                // The provider has answered a piece before it starts to fail.
                wait_until(|| f.preview().contains(&"hosted replaced".into())).await;
                f.server.answer(Reply::Http(500, "{}".into()));
            }
            f.feed(&sound);
            f.feed(&vec![0.; pause]);
            middles.push(fed + sound.len() / 2);
            fed += sound.len() + pause;
        }
        wait_until(|| f.pending("first")).await;
        let entry = f.entry("first");
        {
            // The jump must not age a snapshot lease that is being read.
            let _read = entry.reads.lock().await;
            f.capture.advance_time(Duration::from_secs(600));
            let ended = f.capture.snapshot().unwrap();
            assert_eq!(ended.phase, CapturePhase::Idle);
            assert_eq!(ended.artifact_count, 1);
        }
        let request = f.stop("first", session);
        let kept = f.sealed(&request);

        assert!(kept.is_complete);
        let pieces = &kept.segments;
        assert!((250..=301).contains(&pieces.len()), "{}", pieces.len());
        assert!((0u32..)
            .zip(pieces.iter())
            .all(|(n, piece)| piece.ordinal == n));
        let (last, before) = pieces.split_last().unwrap();
        assert_eq!(last.cut_kind, SegmentCutKind::ReleaseTail);
        assert!(before
            .iter()
            .all(|piece| piece.cut_kind == SegmentCutKind::QuietWindow));
        // The pieces follow each other over the whole recording. Each holds its own part of the
        // sound, and a pause of some seconds leaves pieces that hold nothing.
        let covered: u64 = pieces.iter().map(|piece| piece.duration_ms).sum();
        assert_eq!(covered, kept.metadata.duration_ms);
        assert!(covered.abs_diff(fed as u64 / 16) < 1_000, "{covered}");
        let spoken: Vec<_> = pieces
            .iter()
            .filter_map(|piece| Some((piece.bytes.clone()?, piece.protected_samples.clone()?)))
            .collect();
        assert!(spoken.len() < pieces.len());
        assert!(spoken
            .windows(2)
            .all(|next| next[0].1.end <= next[1].1.start));
        assert!(spoken
            .iter()
            .all(|(wav, range)| wav.len() == 44 + 2 * range.len()));
        assert!(middles
            .iter()
            .all(|middle| spoken.iter().any(|(_, range)| range.contains(middle))));
        let bytes: usize = spoken.iter().map(|(wav, _)| wav.len()).sum();
        assert!(bytes <= 19_213_846, "{bytes}");
        assert_eq!(f.capture.snapshot().unwrap().artifact_bytes, bytes);

        let result = f.execute(&request).await.unwrap();
        assert_eq!(f.helper.counts(), (1, spoken.len(), 1));
        assert!(f.server.keys().len() < spoken.len());
        {
            let heard = f.helper.heard.lock().unwrap();
            let mut pairs = heard.iter().zip(&spoken);
            assert!(pairs.all(|(heard, (kept, _))| Arc::ptr_eq(heard, kept)));
        }
        assert_eq!(f.states("first"), FINISHED);
        let text = vec!["we all heard replaced"; spoken.len()].join(" ");
        f.check_local(&request, &result, &text);
        assert_eq!(f.history(), 1);
        let first = f.heard_runs(0);
        assert_eq!(saved_usage(&f.db, &result.transcript.id).1, first);
        // Every piece the provider got before it failed, and none after it.
        let sent = f.requests(&result);
        assert!((f.server.keys().len()..spoken.len()).contains(&sent.len()));
        assert!(sent.iter().any(|sent| sent.contains(" succeeded ")));
        assert!(sent.iter().any(|sent| sent.contains(" failed ")));

        // Three pieces of different lengths show the order.
        let session = f.start("second").await;
        for samples in [19_200, 28_800, 38_400] {
            f.feed(&Vec::from_iter((0..samples).map(crate::audio::vowel)));
            f.feed(&[0.; 12_800]);
        }
        let request = f.stop("second", session);
        let result = f.execute(&request).await.unwrap();
        f.check_local(&request, &result, &["we all heard replaced"; 3].join(" "));
        let second = f.heard_runs(first.len());
        assert_eq!(BTreeSet::from_iter(&second).len(), 3, "{second:?}");
        assert_eq!(saved_usage(&f.db, &result.transcript.id).1, second);
        assert!((1..=3).contains(&f.requests(&result).len()));
    });
}
