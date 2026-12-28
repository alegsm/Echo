//! The app around the Nova-3 Live adapter that the app itself chooses for the frozen settings.
//! Only its address is one of this machine. The saved settings alone make a recording live.
use super::super::super::{confirm_live, key_at_start, live_adapter, prepare_live, OnCredential};
use super::super::fallback::{chosen, Helper, RUNS_LOCALLY};
use super::super::live_confirmation::Slow;
use super::*;
use crate::commands::audio_capture::{start_undecided_capture, OnceFrozen};
use crate::commands::storage::settings::update_settings_with;
use crate::commands::stt::settings::{freeze_settings, freeze_settings_on, phrasebook_fit};
use crate::providers::live::{
    Frame, KeepAlive, LiveEvent, LiveProvider, LiveReport, Malformed, PeriodicCommit, StopActions,
    Tail,
};
use crate::providers::ProviderError;
use crate::services::dictation::hosted_wait::HOSTED_WARNING;
use crate::services::dictation::live::tests::harness::{
    deepgram_results, deepgram_summary, PROVIDER_WORDS,
};
use crate::storage::{HostedMode, HostedUsage, PersistedSettings, LOCAL_MODEL_Q8};
use reqwest::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, Message};

const SCRIBE: ProviderId = ProviderId::ElevenLabsScribeV3;
const DEEPGRAM: &str = "wss://api.deepgram.com";
const ELEVENLABS: &str = "wss://api.elevenlabs.io";
/// Another key than `KEY`, which the fixture saves for Deepgram.
const SCRIBE_KEY: &str = "invented-scribe-7e21";
const LOCAL: [&str; 4] = [
    "transcribing",
    "fallback_pending",
    "fallback_running",
    "completed",
];

/// The adapter the app chose, at an address of this machine.
struct Here {
    adapter: Box<dyn LiveAdapter>,
    origin: &'static str,
}

impl LiveAdapter for Here {
    fn provider(&self) -> LiveProvider {
        self.adapter.provider()
    }
    fn origin(&self) -> &'static str {
        self.origin
    }
    fn path_and_query(&self) -> String {
        self.adapter.path_and_query()
    }
    fn credential(&self, key: &str) -> Result<(HeaderName, HeaderValue), ProviderError> {
        self.adapter.credential(key)
    }
    fn audio(&self, samples: &[i16]) -> Frame {
        self.adapter.audio(samples)
    }
    fn tail(&self) -> Tail {
        self.adapter.tail()
    }
    fn audio_gap(&self) -> Option<Duration> {
        self.adapter.audio_gap()
    }
    fn decode(&mut self, message: &str, requested: bool) -> Result<Option<LiveEvent>, Malformed> {
        self.adapter.decode(message, requested)
    }
    fn keep_alive(&self) -> Option<KeepAlive> {
        self.adapter.keep_alive()
    }
    fn periodic_commit(&self) -> Option<PeriodicCommit> {
        self.adapter.periodic_commit()
    }
    fn stop(&self) -> StopActions {
        self.adapter.stop()
    }
    fn usage(&self) -> (&'static str, HostedUsage) {
        self.adapter.usage()
    }
    fn report(&self) -> Option<LiveReport> {
        self.adapter.report()
    }
}

/// The recorded requests that were about to leave: past the check of their key, whether that was
/// read or kept, and before the client that a recording with or without a local model sends with.
#[derive(Default)]
struct Recorded {
    count: AtomicUsize,
    sent: tokio::sync::Notify,
}

/// The app of a Mac whose user chose Nova-3 Live, with the limits of the real capture. The fixture
/// has chosen Nova-3 and saved its key.
struct Nova3 {
    f: Fixture,
    helper: Arc<Helper>,
    /// What the user chose. Only a test about both providers takes another one than Nova-3.
    model: ProviderId,
    recorded: Arc<Recorded>,
    /// Runs once, after a recording looked at its key and before it reads one.
    before_read: Arc<Mutex<Option<Act>>>,
}

impl std::ops::Deref for Nova3 {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.f
    }
}

impl Nova3 {
    fn new(fallback: bool) -> Self {
        Self::with(fallback, |_| {})
    }

    fn with(fallback: bool, prepare: impl FnOnce(&tauri::App<MockRuntime>)) -> Self {
        Self::choosing(HOSTED, fallback, prepare)
    }

    fn choosing(
        model: ProviderId,
        fallback: bool,
        prepare: impl FnOnce(&tauri::App<MockRuntime>),
    ) -> Self {
        let (protocol, address) = match model {
            SCRIBE => (Protocol::Scribe, ELEVENLABS),
            _ => (Protocol::Deepgram, DEEPGRAM),
        };
        let helper = Arc::new(Helper::default());
        let open = helper.open() as Open;
        let f = Fixture::within(
            AudioCapturePolicy::default(),
            FakeBackend::continuous(),
            protocol,
            false,
            |app| {
                app.manage(open);
                prepare(app);
            },
        );
        let (next, origin) = (f.gesture.clone(), f.provider.origin);
        f.app.manage(OnceFrozen::default());
        f.app.manage(LiveFactory::new(move |route, _| {
            let adapter = live_adapter(route)?;
            assert_eq!(adapter.origin(), address);
            let gesture = next.lock().unwrap().take();
            Some(LiveStart {
                adapter: Box::new(Here { adapter, origin }),
                confirmation: Box::pin(async {
                    match gesture {
                        Some(gesture) => gesture.await.unwrap_or(false),
                        None => true,
                    }
                }),
            })
        }));
        // A second request, as Regular would send it, would reach the same listener.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        f.app.manage(crate::commands::stt::segments::Loopback {
            client: crate::providers::single_attempt_builder()
                .https_only(false)
                .build()
                .unwrap(),
            origin: origin.replacen("ws", "http", 1),
        });
        let recorded = Arc::<Recorded>::default();
        let before_read = Arc::<Mutex<Option<Act>>>::default();
        let (counted, next) = (recorded.clone(), before_read.clone());
        f.app.manage(OnCredential(Box::new(move |credential| {
            let (counted, next) = (counted.clone(), next.clone());
            let count = move || {
                counted.count.fetch_add(1, Ordering::SeqCst);
                counted.sent.notify_one();
            };
            assert!(credential.before_request.set(Box::new(count)).is_ok());
            let act = move || {
                let act = next.lock().unwrap().take();
                if let Some(act) = act {
                    act();
                }
            };
            assert!(credential.found_open.set(Box::new(act)).is_ok());
        })));
        if model == SCRIBE {
            f.patch(json!({"providerId": SCRIBE.as_str(), "scribeMode": "live"}));
            save_key(&f, SCRIBE, SCRIBE_KEY);
            f.store.reset_calls();
        } else {
            f.patch(json!({"deepgramMode": "live"}));
        }
        if fallback {
            f.patch(json!({"hostedFallback": chosen()}));
        }
        Self {
            f,
            helper,
            model,
            recorded,
            before_read,
        }
    }

    /// Runs once, after the settings and the key of the next recording were frozen and before the
    /// app prepares it as a live one.
    fn once_frozen(&self, act: Act) {
        *self.app.state::<OnceFrozen>().0.lock().unwrap() = Some(act);
    }

    fn waits_to_freeze(&self) -> bool {
        self.app.state::<OnceFrozen>().0.lock().unwrap().is_some()
    }

    /// Regular never gets a part of a live recording, whatever became of it.
    fn assert_never_recorded(&self, case: &str) {
        let count = self.recorded.count.load(Ordering::SeqCst);
        assert_eq!(count, 0, "{case}: requests of Regular");
    }

    /// Waits for the end of a release. A request of Regular ends the wait, because it may be what
    /// the release waits for.
    async fn outcome(&self, release: tokio::task::JoinHandle<Outcome>, case: &str) -> Outcome {
        let sent = std::pin::pin!(self.recorded.sent.notified());
        let ended = futures_util::future::select(release, sent).await;
        self.assert_never_recorded(case);
        match ended {
            futures_util::future::Either::Left((outcome, _)) => outcome.unwrap(),
            futures_util::future::Either::Right(_) => unreachable!("a request was counted"),
        }
    }

    /// Saves the way the dashboard does. Only the app-wide publication is left out.
    async fn save(
        &self,
        dashboard: &tauri::WebviewWindow<MockRuntime>,
        patch: Value,
    ) -> Result<(), String> {
        let storage = self.app.state::<EchoStorage>();
        let revision = storage.read_settings().unwrap().revision;
        let patch = serde_json::from_value(patch).unwrap();
        let dashboard = dashboard.clone();
        let saved =
            update_settings_with(revision, patch, None, dashboard, || true, |_, _| Ok(())).await;
        saved.map(|_| ())
    }

    fn dashboard(&self) -> tauri::WebviewWindow<MockRuntime> {
        tauri::WebviewWindowBuilder::new(&self.app, "dashboard", Default::default())
            .build()
            .unwrap()
    }

    /// The user says these samples, and the clock of the capture moves with them.
    fn say(&self, samples: &[f32]) {
        for chunk in samples.chunks(1_237) {
            self.input.feed_samples(&self.capture, chunk);
        }
        let time = Duration::from_secs_f64(samples.len() as f64 / SECOND as f64);
        self.capture.advance_time(time);
    }

    fn heard_locally(&self) -> Vec<i16> {
        let heard = self.helper.heard.lock().unwrap();
        let pieces = heard.iter().map(|wav| {
            let data = crate::audio::wav::pcm16_mono_data(wav).unwrap();
            let pairs = data.chunks_exact(2);
            pairs.map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        });
        pieces.flatten().collect()
    }

    /// One row that names what wrote it, one delivery, and nothing left behind.
    fn check_row(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        (provider, model, failed): (&str, &str, Option<&str>),
    ) {
        let saved = self.app.state::<EchoStorage>();
        let saved = saved.get_transcript(&result.transcript.id).unwrap();
        let record = &saved.expect("a row in History").record;
        assert!(record.text == result.transcript.text, "another text");
        assert_eq!(record.provider_id, provider);
        assert_eq!(record.provider_model.as_deref(), Some(model));
        assert_eq!(record.fallback_from.as_deref(), failed);
        assert_eq!(record.error_code, None);
        assert_eq!(self.history(), 1);
        let proof = Fixture::proof(request, result);
        let claims = (0..3).filter_map(|_| {
            self.jobs()
                .claim_delivery("overlay", &proof, &record.text, (true, true))
        });
        assert_eq!(claims.count(), 1);
        self.check_ended();
    }

    /// Deepgram got `samples` and wrote the text. Returns the choices and the terms it was sent.
    fn check_live(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        samples: usize,
    ) -> Option<String> {
        self.assert_never_recorded("a live text");
        self.check_row(request, result, (HOSTED.as_str(), "nova-3-live", None));
        assert_eq!(self.helper.counts(), (0, 0, 0));
        assert_eq!(
            self.states(&request.intent_id),
            ["transcribing", "completed"]
        );
        let sent = format!("nova-3-live succeeded {samples} 1500");
        self.check_usage(&result.transcript.id, Some(sent), 0)
    }

    /// The local model got every sample of `spoken` once, in one run, and wrote the text. `sent` is
    /// what became of the connection before it, if there was one: its outcome, the samples that
    /// left and what the provider reported.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        spoken: &[f32],
        sent: Option<(&str, usize, &str)>,
    ) {
        assert!(
            self.heard_locally() == pcm(spoken),
            "not the whole recording"
        );
        let (opened, runs, finished) = self.helper.counts();
        assert_eq!((opened, finished), (1, 1));
        self.assert_never_recorded("a local text");
        let failed = Some(self.model.as_str());
        self.check_row(request, result, ("local", LOCAL_MODEL_Q8, failed));
        assert_eq!(self.states("one"), LOCAL);
        let model = if self.model == SCRIBE {
            "scribe_v3_live"
        } else {
            "nova-3-live"
        };
        let sent = sent
            .map(|(outcome, samples, reported)| format!("{model} {outcome} {samples} {reported}"));
        self.check_usage(&result.transcript.id, sent, runs);
    }

    /// The error a dictation without a local model ends with, after which nothing is left.
    async fn check_failed(&self, outcome: Outcome, code: SttJobErrorCode, case: &str) {
        self.assert_never_recorded(case);
        let Err(error) = outcome else {
            panic!("{case}: a text");
        };
        assert_eq!(error.code, code, "{case}");
        assert!(
            error.recovery.is_none() && error.fallback.is_none(),
            "{case}"
        );
        let told = format!("{error} {error:?} {}", json!(error));
        assert!(!told.contains(PROVIDER_WORDS), "the provider's own words");
        assert_eq!(self.states("one"), ["transcribing", "failed"], "{case}");
        assert_eq!(self.helper.counts(), (0, 0, 0), "{case}");
        // No text in History, and no delivery that waits.
        self.check_nothing_left().await;
    }

    /// Lets the clock run until the local model is to finish the recording.
    async fn switches(&self) {
        while self.states("one") != LOCAL[..2] {
            self.assert_never_recorded("before the local model");
            next(Duration::from_millis(50)).await;
        }
    }

    /// The recording ends by itself, and the renderer asks for it like for any other.
    async fn ends_by_itself(&self, session: &str) -> TranscribeArtifactRequest {
        while self.capture.snapshot().unwrap().phase != CapturePhase::Idle {
            self.assert_never_recorded("before the end");
            next(Duration::from_millis(50)).await;
        }
        self.f.stop("one", session)
    }
}

/// Why a dictation has no text. One that has a text after all must not print it.
fn failure(outcome: Outcome) -> SttJobErrorCode {
    let Err(error) = outcome else {
        panic!("a text instead of an error");
    };
    error.code
}

fn save_key(f: &Fixture, model: ProviderId, key: &str) {
    let service = f.app.state::<CredentialService>();
    let storage = f.app.state::<EchoStorage>();
    service.save(&storage, model, key, |_| {}).unwrap();
}

fn pcm(samples: &[f32]) -> Vec<i16> {
    let level = |sample: &f32| (sample * f32::from(i16::MAX)) as i16;
    samples.iter().map(level).collect()
}

/// The samples of the next audio messages, and what came instead of more of them.
async fn hear(peer: &mut Peer, samples: usize) -> Vec<i16> {
    let mut heard = Vec::new();
    while heard.len() < samples {
        match peer.next().await {
            Some(Sent::Audio(chunk)) => heard.extend(chunk),
            // A long session also asks whether the other end is there.
            Some(Sent::Ping) => peer.flush().await,
            other => panic!("expected audio, received {other:?}"),
        }
    }
    assert_eq!(heard.len(), samples);
    heard
}

/// The same while the user still speaks and all of it is already recorded. Echo then sends 100 ms
/// every 80 ms, so the clock moves by that much for each chunk after the first and by no more.
async fn hear_while_speaking(peer: &mut Peer, samples: usize) -> Vec<i16> {
    let mut heard = hear(peer, CHUNK).await;
    while heard.len() < samples {
        tick(Duration::from_millis(80)).await;
        heard.extend(hear(peer, CHUNK).await);
    }
    assert_eq!(heard.len(), samples);
    heard
}

fn closes(code: CloseCode) -> Message {
    let reason = PROVIDER_WORDS.into();
    Message::Close(Some(CloseFrame { code, reason }))
}

/// Everything the address of an upgrade asks for, in order. A failing test must not print it.
fn query(head: &str) -> Vec<(String, String)> {
    let path = head.split(' ').nth(1).unwrap();
    let url = reqwest::Url::parse(&format!("ws://localhost{path}")).unwrap();
    assert_eq!(url.path(), "/v1/listen");
    url.query_pairs().into_owned().collect()
}

/// What a live request to Nova-3 asks for, with `chosen` as the part that depends on the settings.
fn asks<'a>(
    language: &'a str,
    chosen: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    let first = [
        ("model", "nova-3"),
        ("smart_format", "true"),
        ("language", language),
    ];
    let last = [
        ("encoding", "linear16"),
        ("sample_rate", "16000"),
        ("interim_results", "true"),
        ("endpointing", "100"),
    ];
    let all = first.into_iter().chain(chosen).chain(last);
    all.map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

// Keep: a live recording gets the adapter of its own model, whatever the mode of the other one is.
// A recording that is not live gets none.
#[test]
fn each_live_choice_gets_the_adapter_of_its_own_model() {
    use HostedMode::{Live, Regular};
    let folder = tempfile::tempdir().unwrap();
    let models = Arc::new(LocalModels::new(folder.path().into()));
    for provider in ProviderId::ALL {
        for (scribe_mode, deepgram_mode) in [
            (Regular, Regular),
            (Regular, Live),
            (Live, Regular),
            (Live, Live),
        ] {
            let settings = PersistedSettings {
                provider_id: provider.as_str().into(),
                scribe_mode,
                deepgram_mode,
                ..Default::default()
            };
            let route = freeze_settings(settings, &models, None).unwrap();
            let adapter = live_adapter(&route).map(|chosen| (chosen.provider(), chosen.origin()));
            let expected = match (provider, scribe_mode, deepgram_mode) {
                (SCRIBE, Live, _) => Some((LiveProvider::ScribeV3Live, "wss://api.elevenlabs.io")),
                (HOSTED, _, Live) => Some((LiveProvider::Nova3Live, DEEPGRAM)),
                _ => None,
            };
            assert_eq!(
                adapter, expected,
                "{provider:?} Scribe {scribe_mode:?} Nova-3 {deepgram_mode:?}"
            );
        }
    }
}

// Keep: the saved choice alone turns one recording into one live session with Deepgram, one
// corrected text in History that names the live model, and one paste.
#[test]
fn a_nova_3_live_dictation_is_shown_corrected_saved_and_delivered_once() {
    use crate::services::polish::Ready;
    const EDIT: &str = "Todos o\u{ed}mos el sustituto, el sustituto.";
    with_each_fallback(async |fallback| {
        let f = Nova3::new(fallback);
        // Each of the first terms costs 50 of the 500 tokens, and the last one 8.
        let mut terms: Vec<_> = (0..25)
            .map(|i| format!("Zorvex {i:02} {}", "x".repeat(39)))
            .collect();
        terms.push("Quellin".into());
        f.patch(json!({
            "languageMode": "dynamic", "favoriteLanguages": ["es", "en"], "phrasebookTerms": terms,
        }));
        let settings = f.app.state::<EchoStorage>().read_settings().unwrap();
        let fit = json!(phrasebook_fit(&settings.settings).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let ready = Ready::new(move |body| {
            count.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(&body).unwrap();
            let words = "todos o\u{ed}mos el sustituto el sustituto";
            let expected = json!({ "dictation": words }).to_string();
            assert!(body["messages"][1]["content"] == expected, "another text");
            let content = json!({ "dictation": EDIT }).to_string();
            let reply = json!({"choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": content}}]});
            Box::pin(async move { Ok(reply.to_string().into_bytes()) })
        });
        turn_on(&f.app, ready);
        let session = f.start("one").await.unwrap();
        let upgrade = f.provider.accept().await;

        let keys: Vec<_> = upgrade
            .head
            .lines()
            .filter(|line| line.contains(KEY))
            .collect();
        let header = format!("authorization: Token {KEY}");
        let is_header = keys.len() == 1 && keys[0].eq_ignore_ascii_case(&header);
        assert!(is_header, "the key is not in its header alone");
        let sent = &terms[16..];
        let chosen = [
            ("mip_opt_out", "true"),
            ("language_hint", "es"),
            ("language_hint", "en"),
        ];
        let chosen = chosen
            .into_iter()
            .chain(sent.iter().map(|term| ("keyterm", term.as_str())));
        assert!(
            query(&upgrade.head) == asks("multi", chosen),
            "another request"
        );
        assert_eq!((&fit["sent"], &fit["live"]), (&json!(10), &json!(true)));
        assert_eq!(f.states("one"), ["transcribing"]);

        let mut peer = upgrade.complete(Protocol::Deepgram).await;
        let words = speech(18 * SECOND + 777);
        let (first, rest) = words.split_at(10 * SECOND);
        f.say(first);
        let mut heard = hear_while_speaking(&mut peer, 10 * SECOND - CHUNK).await;
        peer.interim(0, "todos").await;
        f.shows("todos").await;
        peer.interim(0, "todos o\u{ed}mos el muestra").await;
        f.shows("todos o\u{ed}mos el sustituto").await;
        // The word the user repeats after the pause stays.
        peer.committed(0, "todos o\u{ed}mos el muestra").await;
        peer.interim(1, "el").await;
        f.shows("todos o\u{ed}mos el sustituto el").await;
        f.say(rest);

        let request = f.stop("one", &session);
        let release = f.release(&request);
        heard.extend(hear(&mut peer, words.len() - heard.len()).await);
        assert!(heard == pcm(&words), "the provider heard something else");
        finish(&mut peer, 1, "el muestra").await;
        let result = release.await.unwrap().unwrap();
        assert!(result.transcript.text == EDIT, "not the corrected text");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let choices = f.check_live(&request, &result, words.len());
        // Only the ten terms that fit were sent.
        assert_eq!(choices.as_deref(), Some("1 1 - 10"));
        assert_eq!(f.store.calls(), ["construct", "read"]);
        assert_eq!(f.key_status().as_deref(), Some("valid"));
        let ordinals: Vec<_> = f
            .previews
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.ordinal)
            .collect();
        assert!(ordinals.iter().copied().eq(0..ordinals.len() as u32));
        let last = f.app.state::<EchoRuntime>().desktop_snapshot().unwrap();
        let last = last.snapshot.last_transcript.unwrap();
        assert_eq!(last.provider_model.as_deref(), Some("nova-3-live"));
    });
}

#[test]
fn the_drafts_of_a_nova_3_dictation_are_corrected_in_the_overlay() {
    super::super::live_confirmation::check_live_drafts(|| Nova3::new(false));
}

// Keep: turning AI Correction on while a live recording runs does not reach that recording. It ends
// as one that never had a model.
#[test]
fn a_nova_3_live_recording_that_starts_with_correction_off_stays_uncorrected() {
    use crate::services::polish::HostedFixture;
    for spoken in [
        "todos o\u{ed}mos el muestra hoy",
        "todos o\u{ed}mos la casa hoy",
    ] {
        with_each_fallback(async |fallback| {
            let f = Nova3::new(fallback);
            f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
            let hosted = HostedFixture::gpt();
            hosted.polish.mock_transport(Arc::new(|_| panic!("sent")));
            hosted.off();
            assert!(f.app.manage(hosted.polish.clone()));
            let session = f.start("one").await.unwrap();
            hosted.switch();
            hosted.store.reset_calls();
            let mut peer = f.connect().await;
            f.say(&speech(SECOND));
            let request = f.stop("one", &session);
            let release = f.release(&request);
            hear(&mut peer, SECOND).await;
            finish(&mut peer, 0, spoken).await;
            let result = release.await.unwrap().unwrap();
            let text = spoken.replace("muestra", "sustituto");
            assert!(result.transcript.text == text, "another text");
            assert!(json!(result).get("correctionNotice").is_none());
            f.check_live(&request, &result, SECOND);
            assert!(hosted.store.calls().is_empty());
        });
    }
}

// Keep: what the user chose when the key went down counts for the whole recording: the model, its
// mode, the language, the terms, the training choice and the fallback.
#[test]
fn the_settings_of_a_nova_3_live_recording_are_those_of_its_start() {
    for shares in [true, false] {
        with_each_fallback(async |fallback| {
            let f = Nova3::new(fallback);
            f.patch(json!({
                "deepgramShareAudio": shares, "languageMode": "fixed", "language": "es",
                "phrasebookTerms": ["Quellin"],
            }));
            let dictates = f.hold_gesture();
            let session = f.start("one").await.unwrap();
            // The dashboard cannot change the mode now. A row that changes anyway has no effect.
            let dashboard = f.dashboard();
            let refused = f.save(&dashboard, json!({"deepgramMode": "regular"})).await;
            assert_eq!(refused.unwrap_err(), "dictation_busy");
            f.patch(json!({
                "deepgramMode": "regular", "deepgramShareAudio": !shares,
                "languageMode": "fixed", "language": "en", "phrasebookTerms": ["Zorvex"],
                "providerId": SCRIBE.as_str(), "scribeMode": "live",
                "hostedFallback": (!fallback).then(chosen),
            }));
            dictates.send(true).unwrap();
            let upgrade = f.provider.accept().await;
            let opts_out = (!shares).then_some(("mip_opt_out", "true"));
            let chosen = opts_out.into_iter().chain([("keyterm", "Quellin")]);
            let expected = asks("es", chosen);
            assert!(query(&upgrade.head) == expected, "shares: {shares}");
            let mut peer = upgrade.complete(Protocol::Deepgram).await;
            let words = speech(SECOND);
            f.say(&words);
            f.patch(json!({"transcriptionSource": "local"}));
            let request = f.stop("one", &session);
            let release = f.release(&request);
            hear(&mut peer, SECOND).await;
            finish(&mut peer, 0, "una").await;
            let result = release.await.unwrap().unwrap();
            let choices = f.check_live(&request, &result, SECOND);
            let expected = if shares { "0 0 - 1" } else { "0 1 - 1" };
            assert_eq!(choices.as_deref(), Some(expected));
        });
    }
}

// Keep: only Hosted with Nova-3 in Live opens a socket to Deepgram. A stored Live waits behind
// every other choice, and choosing it during a recording changes only the next one.
#[test]
fn no_other_selection_opens_a_socket_to_deepgram() {
    for patch in [
        json!({"deepgramMode": "regular"}),
        json!({"deepgramMode": "regular", "scribeMode": "live"}),
        json!({"providerId": "groq-whisper-turbo"}),
        json!({"providerId": "openai-gpt-4o-mini-transcribe"}),
        json!({"providerId": SCRIBE.as_str()}),
        json!({"transcriptionSource": "local"}),
    ] {
        with_each_fallback(async |fallback| {
            let f = Nova3::new(fallback);
            f.patch(patch.clone());
            f.start("one").await.unwrap();
            f.patch(json!({
                "transcriptionSource": "hosted", "providerId": HOSTED.as_str(),
                "deepgramMode": "live",
            }));
            f.say(&speech(SECOND));
            settle().await;
            assert!(f.dictations().entries.lock().unwrap().is_empty(), "{patch}");
            tick(Duration::from_secs(1)).await;
            f.assert_untouched();
            assert_eq!(f.helper.counts(), (0, 0, 0), "{patch}");
        });
    }
}

/// Both live providers, each at an address of its own, and a saved key for each.
struct Both {
    f: Fixture,
    scribe: Provider,
}

impl Both {
    fn new() -> Self {
        let f = Fixture::with(Protocol::Deepgram, false, |_| {});
        let scribe = Provider::bind();
        let (to_scribe, to_deepgram) = (scribe.origin, f.provider.origin);
        f.app.manage(LiveFactory::new(move |route, _| {
            let adapter = live_adapter(route)?;
            let origin = match adapter.origin() {
                ELEVENLABS => to_scribe,
                DEEPGRAM => to_deepgram,
                other => panic!("an unknown address: {other}"),
            };
            Some(LiveStart {
                adapter: Box::new(Here { adapter, origin }),
                confirmation: Box::pin(async { true }),
            })
        }));
        save_key(&f, SCRIBE, SCRIBE_KEY);
        f.store.reset_calls();
        Self { f, scribe }
    }

    /// Records one second on `os` with the saved settings, the way `start_capture_with` goes on
    /// once it has read them, and confirms the key press if the recording waits for that.
    async fn records_on(&self, os: &str) {
        let f = &self.f;
        let app = f.app.handle();
        let settings = f.app.state::<EchoStorage>().read_settings().unwrap();
        let saved_key = key_at_start(app, &settings.settings);
        let models = f.app.state::<Arc<LocalModels>>();
        let route = freeze_settings_on(os, settings.settings, &models, None).unwrap();
        let intent = crate::audio::CaptureIntent {
            intent_id: "one".into(),
            purpose: CapturePurpose::PushToTalk,
        };
        let mut reservation = f.capture.reserve(owner("overlay"), intent).unwrap();
        reservation.route = Some(Arc::new(route));
        reservation.live = prepare_live(app, &reservation, saved_key);
        let waits = reservation.live.is_some();
        let capture = f.capture.clone();
        let begun = tokio::task::spawn_blocking(move || capture.begin(reservation));
        let session = begun.await.unwrap().unwrap().session_id;
        f.speak(SECOND);
        settle().await;
        f.assert_untouched();
        if waits {
            confirm_live(app, "one", &session).unwrap();
        }
    }

    /// The connections that Scribe and Deepgram got within a second, and then the accounts whose
    /// keys were read. A provider that is `awaited` has any time for its first one.
    async fn asked(&self, awaited: bool) -> ([usize; 2], Vec<String>) {
        let mut opened = [0; 2];
        let mut turns = 0;
        while turns < 20 || (awaited && opened == [0; 2]) {
            next(Duration::from_millis(50)).await;
            for (count, provider) in opened.iter_mut().zip([&self.scribe, &self.f.provider]) {
                while provider.has_connection() {
                    *count += 1;
                }
            }
            turns += 1;
        }
        (opened, self.f.store.read_accounts())
    }
}

// Keep: of every system, source, model and mode, only Live of the chosen model on a Mac opens a
// socket and reads a key: one socket to that provider and one read of its key. The system is the
// one that the settings are frozen for, so each of them is asked here, whatever runs the test.
#[test]
fn only_live_of_the_chosen_model_on_a_mac_opens_a_socket_or_reads_a_key() {
    let mut wrong = Vec::new();
    let mut lives = 0;
    for os in ["macos", "windows", "linux"] {
        for source in ["hosted", "local"] {
            for model in ProviderId::ALL {
                for (scribe, deepgram) in [
                    ("regular", "regular"),
                    ("regular", "live"),
                    ("live", "regular"),
                    ("live", "live"),
                ] {
                    run(async {
                        let both = Both::new();
                        both.f.patch(json!({
                            "transcriptionSource": source, "providerId": model.as_str(),
                            "scribeMode": scribe, "deepgramMode": deepgram,
                        }));
                        let sockets = match (os, source, model) {
                            ("macos", "hosted", SCRIBE) if scribe == "live" => [1, 0],
                            ("macos", "hosted", HOSTED) if deepgram == "live" => [0, 1],
                            _ => [0, 0],
                        };
                        let live = sockets != [0, 0];
                        lives += usize::from(live);
                        both.records_on(os).await;
                        let asked = both.asked(live).await;
                        let keys = Vec::from_iter(live.then(|| model.account().to_owned()));
                        if asked != (sockets, keys) {
                            wrong.push(format!(
                                "{os} {source} {model:?} Scribe {scribe} Nova-3 {deepgram}: \
                                 {asked:?}"
                            ));
                        }
                    });
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "[Scribe, Nova-3] and key reads: {wrong:#?}"
    );
    // Each of the two choices, with either mode of the other model.
    assert_eq!(lives, 4);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Words,
    Nothing,
    /// Words on show that Deepgram never settles.
    Open,
    OpenThenClosed,
    /// A settled stretch that reaches back into another one.
    Overlap,
    Fault,
    Never,
}

// Keep: one short word and one second are dictations like any other. Deepgram hears exactly what
// was said. Silence is an answer, so it never starts the local model; every other end does.
#[test]
fn a_nova_3_dictation_ends_as_deepgram_answers_its_stop() {
    use SttJobErrorCode::*;
    for samples in [SECOND * 35 / 100, SECOND] {
        for fallback in FALLBACKS {
            for (answer, code) in [
                (Answer::Words, None),
                (Answer::Nothing, Some(InvalidAudio)),
                (Answer::Open, Some(ProviderFailed)),
                (Answer::OpenThenClosed, Some(ProviderFailed)),
                (Answer::Overlap, Some(ProviderInvalidResponse)),
                (Answer::Fault, Some(ProviderFailed)),
                (Answer::Never, Some(ProviderTimeout)),
            ] {
                if fallback && !RUNS_LOCALLY && !matches!(answer, Answer::Words | Answer::Nothing) {
                    // The local model finishes this one.
                    continue;
                }
                run(async {
                    let case = format!("{answer:?} after {samples}, fallback: {fallback}");
                    let f = Nova3::new(fallback);
                    let slow = Slow::of(&f.overlay);
                    let session = f.start("one").await.unwrap();
                    let words = speech(samples);
                    f.say(&words);
                    let stopped = tokio::time::Instant::now();
                    let request = f.stop("one", &session);
                    let release = f.release(&request);
                    let mut peer = f.connect().await;
                    let heard = hear(&mut peer, samples).await;
                    assert!(heard == pcm(&words), "{case}: other samples");
                    peer.expect(Sent::CloseStream).await;
                    let own = ("one", &*session);
                    let told = [json!({ "speech": "deepgram" }), json!({})];
                    match answer {
                        Answer::Words => {
                            peer.committed(0, "una muestra").await;
                            peer.say(deepgram_summary()).await;
                        }
                        Answer::Nothing => peer.say(deepgram_summary()).await,
                        Answer::Open => {
                            peer.interim(0, "una muestra").await;
                            peer.say(deepgram_summary()).await;
                        }
                        Answer::OpenThenClosed => {
                            peer.interim(0, "una muestra").await;
                            peer.send(closes(CloseCode::Normal)).await;
                        }
                        Answer::Overlap => {
                            peer.committed(0, "una muestra").await;
                            peer.say(deepgram_results(0.5, 1.0, "muestra", true)).await;
                        }
                        Answer::Fault => peer.send(closes(CloseCode::Error)).await,
                        Answer::Never => {
                            peer.committed(0, "una muestra").await;
                            assert_eq!(peer.attend(HOSTED_WARNING).await, [], "{case}");
                            // Another thread tells it. A wait that ends first would never show.
                            slow.check(own, &told[..1], &case).await;
                            let rest = LIVE_DRAIN_TIMEOUT - HOSTED_WARNING;
                            let nearly = rest - Duration::from_millis(100);
                            assert_eq!(peer.attend(nearly).await, [], "{case}");
                            assert_eq!(f.states("one"), ["transcribing"], "{case}");
                            tick(Duration::from_millis(100)).await;
                        }
                    }
                    let outcome = f.outcome(release, &case).await;
                    assert!(stopped.elapsed() <= LIVE_DRAIN_TIMEOUT, "{case}");
                    let told = if answer == Answer::Never {
                        &told[..]
                    } else {
                        &[]
                    };
                    slow.check(own, told, &case).await;
                    let rest = peer.rest().await;
                    let ended = rest.iter().all(|sent| *sent == Sent::Close);
                    assert!(ended, "{case}: more than the end of the connection");
                    match code {
                        None => {
                            let result = outcome.unwrap();
                            let text = &result.transcript.text;
                            assert!(text == "una sustituto", "{case}: another text");
                            f.check_live(&request, &result, samples);
                        }
                        Some(_) if fallback && answer != Answer::Nothing => {
                            // A summary tells its duration although words are still open.
                            let sent = match answer {
                                Answer::Open => ("failed", samples, "1500"),
                                Answer::Never => ("timeout", samples, "-"),
                                _ => ("failed", samples, "-"),
                            };
                            f.check_local(&request, &outcome.unwrap(), &words, Some(sent));
                        }
                        Some(code) => f.check_failed(outcome, code, &case).await,
                    }
                    f.assert_never_recorded(&case);
                    assert_eq!(f.store.calls(), ["construct", "read"], "{case}");
                    assert!(!f.provider.has_connection(), "{case} connected again");
                });
            }
        }
    }
}

// Keep: a key that is missing, or that Deepgram is known to refuse, opens no socket and is not
// read, with a local model or without one.
#[test]
fn a_deepgram_key_that_cannot_work_opens_no_socket() {
    use SttJobErrorCode::{MissingProviderKey, ProviderCredentialRejected};
    for (case, code) in [
        ("missing", MissingProviderKey),
        ("refused", ProviderCredentialRejected),
    ] {
        for fallback in FALLBACKS {
            if fallback && !RUNS_LOCALLY {
                // The local model finishes this one.
                continue;
            }
            run(async {
                let f = Nova3::new(fallback);
                let service = f.app.state::<CredentialService>();
                let storage = f.app.state::<EchoStorage>();
                if case == "missing" {
                    service.remove(&storage, HOSTED, |_| {}).unwrap();
                } else {
                    let key = service.resolve(&storage, HOSTED, |_| {}).unwrap();
                    let invalid = crate::storage::KeyStatus::Invalid;
                    let app = f.app.handle();
                    let record = crate::commands::stt::settings::record_key_status;
                    assert!(record(app, key.reference(), invalid));
                }
                f.store.reset_calls();
                let session = f.start("one").await.unwrap();
                let words = speech(SECOND);
                f.say(&words);
                if fallback {
                    f.switches().await;
                    let request = f.stop("one", &session);
                    let result = f.outcome(f.release(&request), case).await.unwrap();
                    f.check_local(&request, &result, &words, None);
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.outcome(f.release(&request), case).await;
                    f.check_failed(outcome, code, case).await;
                }
                f.assert_untouched();
            });
        }
    }
}

// Keep: whatever ends the connection while the user speaks, the dictation ends once and Deepgram
// is never asked again. The local model gets the recording from its first sample, and only while
// all of it is there. Only a refused key says anything about the key.
#[test]
fn a_nova_3_session_that_breaks_never_asks_deepgram_again() {
    use SttJobErrorCode::*;
    for (case, code) in [
        ("error", ProviderFailed),
        ("closed", ProviderFailed),
        ("closed normally", ProviderFailed),
        ("overlap", ProviderInvalidResponse),
        ("unreadable", ProviderInvalidResponse),
        ("key replaced", MissingProviderKey),
        ("no upgrade", ProviderTimeout),
        ("401", ProviderCredentialRejected),
        ("403", ProviderCredentialRejected),
        ("400", ProviderFailed),
        ("402", ProviderFailed),
        ("429", ProviderFailed),
        ("503", ProviderFailed),
        ("overflow", ProviderFailed),
        ("lost audio", InvalidAudio),
    ] {
        for fallback in FALLBACKS {
            if fallback && !RUNS_LOCALLY && case != "lost audio" {
                // The local model finishes this one.
                continue;
            }
            run(async {
                let f = Nova3::new(fallback);
                let session = f.start("one").await.unwrap();
                let mut words = speech(SECOND);
                f.say(&words);
                let mut upgrade = f.provider.accept().await;
                let mut held = None;
                match case {
                    "no upgrade" => held = Some(upgrade),
                    "overflow" => {
                        // Deepgram does not answer while the user goes on speaking.
                        let more = speech(13 * SECOND);
                        f.say(&more);
                        words.extend(more);
                        held = Some(upgrade);
                    }
                    status if status.parse::<u16>().is_ok() => {
                        let answer = format!(
                            "HTTP/1.1 {status} {PROVIDER_WORDS}\r\nContent-Length: 0\r\n\r\n"
                        );
                        upgrade.answer(&answer).await;
                    }
                    _ => {
                        let mut peer = upgrade.complete(Protocol::Deepgram).await;
                        hear_while_speaking(&mut peer, SECOND - CHUNK).await;
                        peer.interim(0, "una muestra").await;
                        f.shows("una sustituto").await;
                        match case {
                            "error" => {
                                peer.failure("InternalError").await;
                                peer.send(closes(CloseCode::Error)).await;
                            }
                            "closed normally" => peer.send(closes(CloseCode::Normal)).await,
                            "overlap" => {
                                peer.committed(0, "una muestra").await;
                                peer.say(deepgram_results(0.5, 1.0, "muestra", true)).await;
                            }
                            "unreadable" => peer.say(json!({"no": "type"})).await,
                            "key replaced" => {
                                assert_eq!(f.store.calls(), ["construct", "read"]);
                                f.save_key("invented-key-other");
                                // The save itself reads the item back.
                                f.store.reset_calls();
                            }
                            "lost audio" => {
                                let burst = vec![0.2; 12 * SECOND];
                                f.input.feed_samples(&f.capture, &burst);
                            }
                            _ => {}
                        }
                        if case != "closed" {
                            let mut rest = peer.rest().now_or_never();
                            while rest.is_none() {
                                next(Duration::from_millis(50)).await;
                                rest = peer.rest().now_or_never();
                            }
                            let asks = rest.unwrap().contains(&Sent::CloseStream);
                            assert!(!asks, "{case}");
                        }
                        // Text that settles is told again.
                        let shown = f.shown();
                        assert!(shown.iter().all(|text| text == "una sustituto"), "{case}");
                    }
                }
                if fallback && case != "lost audio" {
                    f.switches().await;
                    // The user goes on, and Deepgram hears no more of it.
                    let more = speech(SECOND / 2 + 77);
                    f.say(&more);
                    words.extend(more);
                    let request = f.stop("one", &session);
                    let result = f.outcome(f.release(&request), case).await.unwrap();
                    let sent = match case {
                        "no upgrade" => ("timeout", 0, "-"),
                        "overflow" => ("failed", 0, "-"),
                        status if status.parse::<u16>().is_ok() => ("failed", 0, "-"),
                        _ => ("failed", SECOND - CHUNK, "-"),
                    };
                    f.check_local(&request, &result, &words, Some(sent));
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.outcome(f.release(&request), case).await;
                    f.check_failed(outcome, code, case).await;
                }
                drop(held);
                let status = matches!(case, "401" | "403").then_some("invalid");
                assert_eq!(f.key_status().as_deref(), status, "{case}");
                tick(Duration::from_secs(20)).await;
                assert!(!f.provider.has_connection(), "{case} connected again");
                // One with the kept key would not read the key again.
                f.assert_never_recorded(case);
                let calls = f.store.calls();
                let reads = calls.iter().filter(|call| **call == "read").count();
                let expected = usize::from(case != "key replaced");
                assert_eq!(reads, expected, "{case} read the key again");
            });
        }
    }
}

// Keep: a dictation nobody wants any more is neither sent on, saved, pasted nor handed to the
// local model, however far it was.
#[test]
fn an_ended_nova_3_dictation_leaves_nothing_behind() {
    for how in [End::User, End::Overlay, End::Quit] {
        for stopped in [false, true] {
            with_each_fallback(async |fallback| {
                let f = Nova3::new(fallback);
                let session = f.start("one").await.unwrap();
                let mut peer = f.connect().await;
                f.say(&speech(SECOND));
                hear_while_speaking(&mut peer, SECOND - CHUNK).await;
                peer.interim(0, "una").await;
                f.shows("una").await;
                let release = stopped.then(|| f.release(&f.stop("one", &session)));
                settle().await;
                f.end(how, &session).await;
                let late = deepgram_results(0.0, 1.0, "una muestra", true);
                peer.feed(Message::text(late.to_string())).await;
                peer.feed(Message::text(deepgram_summary().to_string()))
                    .await;
                peer.rest().await;
                if let Some(release) = release {
                    let code = failure(release.await.unwrap());
                    assert_eq!(code, SttJobErrorCode::JobCanceled, "{how:?}");
                }
                tick(Duration::from_secs(1)).await;
                f.assert_never_recorded("an ended dictation");
                assert_eq!(f.history(), 0, "{how:?}");
                assert!(f.shown() == ["una"], "{how:?}: other previews");
                assert_eq!(f.helper.counts(), (0, 0, 0), "{how:?}");
                assert!(!f.states("one").contains(&"completed".into()));
                assert!(!f.provider.has_connection(), "{how:?} connected again");
                for proof in &*f.claims.lock().unwrap() {
                    f.check_not_pasted(proof);
                }
            });
        }
    }
}

// Keep: a dictation that starts right after a stop is the only one that is shown and pasted, even
// when Deepgram answers the older one in that moment.
#[test]
fn a_nova_3_dictation_right_after_a_stop_shows_and_pastes_nothing_stale() {
    with_each_fallback(async |fallback| {
        let f = Nova3::new(fallback);
        let session = f.start("one").await.unwrap();
        let mut old = f.connect().await;
        f.say(&speech(SECOND));
        hear_while_speaking(&mut old, SECOND - CHUNK).await;
        old.interim(0, "una").await;
        f.shows("una").await;
        let release = f.release(&f.stop("one", &session));
        hear(&mut old, CHUNK).await;
        old.expect(Sent::CloseStream).await;
        let session = f.start("two").await.unwrap();
        for late in [
            deepgram_results(0.0, 1.0, "una muestra", true),
            deepgram_summary(),
        ] {
            old.feed(Message::text(late.to_string())).await;
        }
        let code = failure(f.outcome(release, "the older dictation").await);
        assert_eq!(code, SttJobErrorCode::JobCanceled);
        assert!(old.rest().await.iter().all(|sent| *sent == Sent::Close));

        let mut peer = f.connect().await;
        let words = speech(2 * SECOND);
        f.say(&words);
        let mut heard = hear_while_speaking(&mut peer, 2 * SECOND - CHUNK).await;
        peer.interim(0, "otra").await;
        f.shows("otra").await;
        {
            let claims = f.claims.lock().unwrap();
            let older: Vec<_> = claims
                .iter()
                .filter(|proof| proof.intent_id == "one")
                .collect();
            assert!(!older.is_empty());
            for proof in older {
                f.check_not_pasted(proof);
            }
        }
        let request = f.stop("two", &session);
        let release = f.release(&request);
        heard.extend(hear(&mut peer, CHUNK).await);
        assert!(heard == pcm(&words), "it heard the older dictation");
        finish(&mut peer, 0, "otra").await;
        let result = release.await.unwrap().unwrap();
        assert!(result.transcript.text == "otra", "another text");
        assert!(f.shown() == ["una", "otra"], "other previews");
        f.check_live(&request, &result, words.len());
    });
}

// Keep: ten minutes, a pause of forty seconds in them, and the end the app sets itself. Deepgram
// hears every sample once and in order, and so does the local model when Deepgram never answers.
#[test]
fn the_longest_nova_3_dictation_is_complete_for_deepgram_and_the_local_model() {
    for (answers, fallback) in [(true, false), (true, true), (false, true)] {
        if !answers && !RUNS_LOCALLY {
            // The local model finishes the recording that is never answered.
            continue;
        }
        run(async {
            let f = Nova3::new(fallback);
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            let mut words = speech(600 * SECOND);
            words[100 * SECOND..140 * SECOND].fill(0.0);
            let mut heard = Vec::new();
            let mut spans = Vec::new();
            for (at, second) in words.chunks(SECOND).enumerate() {
                for chunk in second.chunks(1_237) {
                    f.input.feed_samples(&f.capture, chunk);
                }
                tick(Duration::from_secs(1)).await;
                // The last chunk may still wait for its end.
                let until = (at + 1) * SECOND - CHUNK;
                heard.extend(hear(&mut peer, until - heard.len()).await);
                if at % 10 == 9 && !(100..140).contains(&at) {
                    let text = format!("tramo {at}");
                    peer.committed(at - 1, &text).await;
                    spans.push(text);
                }
            }
            f.capture.advance_time(Duration::from_secs(600));
            assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
            // The renderer's stop comes after the app's own, and twice.
            let request = f.stop("one", &session);
            assert_eq!(f.stop("one", &session).artifact_id, request.artifact_id);
            let release = f.release(&request);
            heard.extend(hear(&mut peer, CHUNK).await);
            assert!(heard == pcm(&words), "the provider heard something else");
            peer.expect(Sent::CloseStream).await;
            if answers {
                peer.committed(599, "fin").await;
                peer.say(deepgram_summary()).await;
                spans.push("fin".into());
                let result = release.await.unwrap().unwrap();
                assert_eq!(result.transcript.duration_ms, 600_000);
                assert!(result.transcript.text == spans.join(" "), "another text");
                f.check_live(&request, &result, words.len());
            } else {
                assert_eq!(peer.attend(LIVE_DRAIN_TIMEOUT).await, []);
                let result = f.outcome(release, "no answer").await.unwrap();
                let sent = Some(("timeout", words.len(), "-"));
                f.check_local(&request, &result, &words, sent);
            }
        });
    }
}

// Keep: the capture limit counts from the first moment of the recording. A microphone that opens slowly
// brings neither the warning nor the end of the wait forward, for both providers alike.
#[test]
fn a_slow_microphone_takes_nothing_from_the_provider() {
    use tokio::time::Instant;
    const SLOW: Duration = Duration::from_secs(2);
    const MOMENT: Duration = Duration::from_millis(1);
    for (model, company) in [(SCRIBE, "elevenlabs"), (HOSTED, "deepgram")] {
        for stops in [false, true] {
            run(async {
                let case = format!("{company}, the user stops: {stops}");
                let f = Nova3::choosing(model, false, |_| {});
                let slow = Slow::of(&f.overlay);
                let (opening, open) = f.hold_capture("opening", |_| ());
                let opens = async {
                    until(|| opening.try_recv().is_ok()).await;
                    tick(SLOW).await;
                    drop(open);
                };
                let (session, ()) = join(f.start("one"), opens).await;
                let session = session.unwrap();
                let started = Instant::now();
                f.say(&speech(SECOND));
                let mut peer = f.connect().await;
                // The last chunk waits for the end of the recording.
                hear_while_speaking(&mut peer, SECOND - CHUNK).await;
                let mut ended = started + Duration::from_secs(1);
                if !stops {
                    ended = started + Duration::from_secs(600);
                    let heard = peer.attend(ended - Instant::now()).await;
                    assert!(heard.iter().all(|sent| *sent == Sent::KeepAlive), "{case}");
                    f.capture.advance_time(Duration::from_secs(599));
                    assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
                } else {
                    tick(ended - Instant::now()).await;
                }
                let request = f.stop("one", &session);
                let release = f.release(&request);
                hear(&mut peer, CHUNK).await;
                settle().await;
                if model == SCRIBE {
                    tick(QUIET).await;
                }
                let asked = loop {
                    match peer.next().await {
                        Some(Sent::Ping) => peer.flush().await,
                        asked => break asked,
                    }
                };
                assert_eq!(asked, Some(peer.last_request()), "{case}");
                // Nothing is said until the tenth second, and nothing is over until the thirtieth.
                let own = ("one", &*session);
                let warned = [json!({ "speech": company }), json!({})];
                for (at, told) in [
                    (HOSTED_WARNING - MOMENT, 0),
                    (HOSTED_WARNING, 1),
                    (LIVE_DRAIN_TIMEOUT - MOMENT, 1),
                ] {
                    assert_eq!(peer.attend(ended + at - Instant::now()).await, [], "{case}");
                    slow.check(own, &warned[..told], &case).await;
                    assert_eq!(f.states("one"), ["transcribing"], "{case}");
                }
                tick(MOMENT).await;
                let outcome = f.outcome(release, &case).await;
                assert_eq!(Instant::now(), ended + LIVE_DRAIN_TIMEOUT, "{case}");
                f.check_failed(outcome, SttJobErrorCode::ProviderTimeout, &case)
                    .await;
                slow.check(own, &warned, &case).await;
            });
        }
    }
}

// Keep: a repeat gesture records from its first press, and Deepgram never hears of it.
#[test]
fn a_repeat_gesture_opens_no_nova_3_session() {
    with_each_fallback(async |fallback| {
        let f = Nova3::with(fallback, |app| {
            app.manage(crate::services::repeat_paste::RepeatPaste::default());
        });
        let session = f.press("one").await;
        f.say(&speech(SECOND / 2));
        tick(Duration::from_millis(500)).await;
        f.assert_withheld("one").await;
        f.retire("one", &session).unwrap();
        f.confirm("one", &session).await.unwrap_err();
        tick(Duration::from_secs(20)).await;
        f.assert_withheld("one").await;
        // The next press dictates, and only its confirmation opens the connection.
        let session = f.press("two").await;
        f.say(&speech(SECOND / 2));
        f.assert_withheld("two").await;
        f.confirm("two", &session).await.unwrap();
        f.connect().await;
        f.end(End::Overlay, &session).await;
        assert_eq!(f.history(), 0);
        assert_eq!(f.helper.counts(), (0, 0, 0));
    });
}

// Keep: opening the app and its settings while Live is saved, saving the mode, and checking the
// key are no dictation. Only Check key reads the key, for its one recorded request.
#[test]
fn a_saved_nova_3_live_choice_opens_no_socket_and_reads_no_key_by_itself() {
    run(async {
        let folder = tempfile::tempdir().unwrap();
        let f = Nova3::with(true, |app| {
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
        // Startup hands the saved row to the runtime.
        let saved = f.app.state::<EchoStorage>().read_settings().unwrap();
        let runtime = f.app.state::<EchoRuntime>();
        let shown = runtime.replace_persisted_settings(saved.revision, &saved.settings);
        assert_eq!(json!(shown.unwrap())["snapshot"]["live"], true);
        let dashboard = f.dashboard();
        for (command, body, _) in screens() {
            invoke(&dashboard, command, body).await;
            settle().await;
            f.assert_untouched();
        }
        for patch in [
            json!({"deepgramMode": "regular"}),
            json!({"deepgramMode": "live"}),
            json!({"providerId": "groq-whisper-turbo"}),
            json!({"providerId": HOSTED.as_str()}),
        ] {
            f.save(&dashboard, patch).await.unwrap();
            settle().await;
            f.assert_untouched();
        }
        let sent = Arc::<AtomicUsize>::default();
        let count = sent.clone();
        let request = serde_json::from_value(json!({"providerId": HOSTED.as_str()})).unwrap();
        let app = f.app.handle().clone();
        let check = crate::commands::stt::probe::probe_with(request, app, |provider, _, _| {
            assert_eq!(provider, HOSTED);
            count.fetch_add(1, Ordering::Relaxed);
            async move {
                Ok(TranscriptionResult {
                    transcript: "una".into(),
                    provider_id: Some(provider),
                    provider_model: provider.model(),
                    provider_ms: 1,
                    edges: None,
                })
            }
        });
        let answer = json!(check.await.unwrap());
        assert_eq!(answer["providerModel"], "nova-3");
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert_eq!(f.store.calls(), ["construct", "read"]);
        settle().await;
        assert!(!f.provider.has_connection(), "Check key opened a socket");
        assert!(f.events.lock().unwrap().is_empty(), "a job was admitted");
    });
}

/// When the saved key changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// After Echo froze the settings and the key of the recording, before it prepares it as a
    /// live one and the microphone opens.
    Starting,
    /// While the recording waits for its confirmation.
    Waiting,
    /// After the recording was confirmed and its key was compared, before the store is read.
    Reading,
}

/// What happens to the saved key after a live recording froze it and before it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyChange {
    /// No key was saved. The dashboard finds the one that is there.
    Found,
    /// No key was saved. The user saves the first one.
    First,
    Replaced,
    /// The same key is removed and saved again.
    Restored,
    /// The provider refuses it in another request.
    Refused,
    /// Another program replaces it. Echo saved the old one, so its next read shows the change.
    Outside,
}

impl KeyChange {
    fn starts_without_a_key(self) -> bool {
        matches!(self, Self::Found | Self::First)
    }

    fn happen(self, app: &tauri::AppHandle<MockRuntime>, store: &CountingStore, model: ProviderId) {
        use crate::services::credentials::FindOutcome;
        const OTHER: &str = "invented-key-other";
        let service = app.state::<CredentialService>();
        let storage = app.state::<EchoStorage>();
        let save = |key| service.save(&storage, model, key, |_| {}).unwrap();
        match self {
            Self::Found => {
                let found = service.find(&storage, model, |_| {}).unwrap();
                assert_eq!(found, FindOutcome::Found);
            }
            Self::First | Self::Replaced => save(OTHER),
            Self::Restored => {
                service.remove(&storage, model, |_| {}).unwrap();
                save(if model == SCRIBE { SCRIBE_KEY } else { KEY });
            }
            Self::Refused => {
                let key = service.resolve(&storage, model, |_| {}).unwrap();
                let invalid = crate::storage::KeyStatus::Invalid;
                let record = crate::commands::stt::settings::record_key_status;
                assert!(key.refuse(|key| assert!(record(app, key, invalid))));
            }
            Self::Outside => store.overwrite_keys(OTHER),
        }
    }
}

// Keep: a live recording is not sent with a key that Echo has found, saved or replaced since the
// settings and the key of that recording were frozen. Such a key belongs to the next one.
#[test]
fn a_key_that_changes_before_a_live_recording_is_sent_never_carries_it() {
    use KeyChange::*;
    use Moment::*;
    let before_the_read = [Found, First, Replaced, Restored, Refused, Outside]
        .into_iter()
        .flat_map(|change| [(change, Starting), (change, Waiting)]);
    let changes: Vec<_> = before_the_read.chain([(Replaced, Reading)]).collect();
    let mut wrong = Vec::new();
    for model in [HOSTED, SCRIBE] {
        for fallback in FALLBACKS {
            if fallback && !RUNS_LOCALLY {
                // The local model finishes all of these.
                continue;
            }
            for &(change, moment) in &changes {
                run(async {
                    let case = format!("{model:?} {change:?} {moment:?}, fallback: {fallback}");
                    let f = Nova3::choosing(model, fallback, |_| {});
                    if change.starts_without_a_key() {
                        let storage = f.app.state::<EchoStorage>();
                        storage
                            .set_provider_key_saved(model.account(), false)
                            .unwrap();
                    }
                    if change == First {
                        f.store.forget_keys();
                    }
                    let (app, store) = (f.app.handle().clone(), f.store.clone());
                    let mut act: Option<Act> = Some(Box::new(move || {
                        change.happen(&app, &store, model);
                        store.reset_calls();
                    }));
                    if moment == Starting {
                        f.once_frozen(act.take().unwrap());
                    }
                    let session = f.press("one").await;
                    assert!(!f.waits_to_freeze(), "{case}");
                    let mut words = speech(SECOND);
                    f.say(&words);
                    settle().await;
                    f.assert_untouched();
                    if moment == Reading {
                        *f.before_read.lock().unwrap() = act.take();
                    }
                    if let Some(act) = act {
                        act();
                    }
                    f.confirm("one", &session).await.unwrap();
                    for _ in 0..20 {
                        next(Duration::from_millis(50)).await;
                    }
                    if f.provider.has_connection() {
                        wrong.push(format!("{case}: a socket opened"));
                        return;
                    }
                    let outcome = if fallback {
                        f.switches().await;
                        let more = speech(SECOND / 2);
                        f.say(&more);
                        words.extend(more);
                        let request = f.stop("one", &session);
                        let outcome = f.outcome(f.release(&request), &case).await;
                        f.check_local(&request, &outcome.unwrap(), &words, None);
                        None
                    } else {
                        let request = f.ends_by_itself(&session).await;
                        Some(f.outcome(f.release(&request), &case).await)
                    };
                    if let Some(outcome) = outcome {
                        let code = SttJobErrorCode::MissingProviderKey;
                        if let Some(error) = outcome.as_ref().err().filter(|e| e.code != code) {
                            wrong.push(format!("{case}: {:?}", error.code));
                            return;
                        }
                        f.check_failed(outcome, code, &case).await;
                    }
                    let reads = f.store.calls().iter().filter(|c| **c == "read").count();
                    assert_eq!(
                        reads,
                        usize::from(moment == Reading || change == Outside),
                        "{case}: key reads"
                    );
                    assert!(f.before_read.lock().unwrap().is_none(), "{case}");
                    let status = (change == Refused).then_some("invalid");
                    let saved = f.app.state::<EchoStorage>().read_settings().unwrap();
                    let saved = saved.settings.provider_key_statuses;
                    let saved = saved.get(model.account()).map(String::as_str);
                    assert_eq!(saved, status, "{case}");
                });
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Makes every read of the saved settings fail, or work again.
fn settings_readable(db: &std::path::Path, readable: bool) {
    let (from, to) = match readable {
        true => ("unreadable", "settings"),
        false => ("settings", "unreadable"),
    };
    let rename = format!("ALTER TABLE {from} RENAME TO {to}");
    let connection = rusqlite::Connection::open(db).unwrap();
    connection.execute_batch(&rename).unwrap();
}

// Keep: a live recording knows its key from the one read of the settings that chose its route. If
// that read fails, nothing starts. Settings that cannot be read right after it cost no key.
#[test]
fn a_live_recording_takes_its_key_from_the_settings_that_chose_it() {
    for model in [HOSTED, SCRIBE] {
        run(async {
            let f = Nova3::choosing(model, false, |_| {});
            let failed = start_undecided_capture(&f.overlay, "none", async |_, _| {
                settings_readable(&f.db, false);
                Ok(())
            });
            let error = failed.await.unwrap_err();
            assert_eq!(error.code, CaptureErrorCode::CoordinatorUnavailable);
            assert_eq!(error.stage, "settings");
            assert!(!f.capture.has_reservation(), "the microphone stays taken");
            f.assert_untouched();
            settings_readable(&f.db, true);

            let db = f.db.clone();
            f.once_frozen(Box::new(move || settings_readable(&db, false)));
            let session = f.press("one").await;
            assert!(!f.waits_to_freeze(), "{model:?}");
            settings_readable(&f.db, true);
            f.say(&speech(SECOND));
            settle().await;
            f.assert_untouched();
            f.confirm("one", &session).await.unwrap();
            // The socket opens last, however long another thread takes to read the key.
            let _upgrade = f.provider.accept().await;
            assert_eq!(f.states("one"), ["transcribing"], "{model:?}");
            assert_eq!(f.store.read_accounts(), [model.account()]);
            f.end(End::Overlay, &session).await;
        });
    }
}
