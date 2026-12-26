//! The app around the Nova-3 Live adapter that the app itself chooses for the frozen settings.
//! Only its address is one of this machine. The saved settings alone make a recording live.
use super::super::super::live_adapter;
use super::super::fallback::{chosen, Helper};
use super::*;
use crate::commands::storage::settings::update_settings_with;
use crate::commands::stt::settings::{freeze_settings, phrasebook_fit};
use crate::providers::live::{
    Frame, KeepAlive, LiveEvent, LiveProvider, LiveReport, Malformed, PeriodicCommit, StopActions,
    Tail,
};
use crate::providers::ProviderError;
use crate::services::dictation::live::tests::harness::{
    deepgram_results, deepgram_summary, PROVIDER_WORDS,
};
use crate::storage::{HostedMode, PersistedSettings, LOCAL_MODEL_Q8};
use reqwest::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, Message};

const SCRIBE: ProviderId = ProviderId::ElevenLabsScribeV3;
const DEEPGRAM: &str = "wss://api.deepgram.com";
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
    fn report(&self) -> Option<LiveReport> {
        self.adapter.report()
    }
}

/// The app of a Mac whose user chose Nova-3 Live, with the limits of the real capture. The fixture
/// has chosen Nova-3 and saved its key.
struct Nova3 {
    f: Fixture,
    helper: Arc<Helper>,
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
        let helper = Arc::new(Helper::default());
        let open = helper.open() as Open;
        let f = Fixture::within(
            AudioCapturePolicy::default(),
            FakeBackend::continuous(),
            Protocol::Deepgram,
            false,
            |app| {
                app.manage(open);
                prepare(app);
            },
        );
        let (next, origin) = (f.gesture.clone(), f.provider.origin);
        f.app.manage(LiveFactory::new(move |route, _| {
            let adapter = live_adapter(route)?;
            assert_eq!(adapter.origin(), DEEPGRAM);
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
        f.patch(json!({"deepgramMode": "live"}));
        if fallback {
            f.patch(json!({"hostedFallback": chosen()}));
        }
        Self { f, helper }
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

    fn check_live(&self, request: &TranscribeArtifactRequest, result: &TranscribeArtifactResult) {
        self.check_row(request, result, (HOSTED.as_str(), "nova-3-live", None));
        assert_eq!(self.helper.counts(), (0, 0, 0));
        assert_eq!(
            self.states(&request.intent_id),
            ["transcribing", "completed"]
        );
    }

    /// The local model got every sample of `spoken` once, in one run, and wrote the text.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        spoken: &[f32],
    ) {
        assert!(
            self.heard_locally() == pcm(spoken),
            "not the whole recording"
        );
        let (opened, _, finished) = self.helper.counts();
        assert_eq!((opened, finished), (1, 1));
        let failed = Some(HOSTED.as_str());
        self.check_row(request, result, ("local", LOCAL_MODEL_Q8, failed));
        assert_eq!(self.states("one"), LOCAL);
    }

    /// The error a dictation without a local model ends with, after which nothing is left.
    async fn check_failed(&self, outcome: Outcome, code: SttJobErrorCode, case: &str) {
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
            next(Duration::from_millis(50)).await;
        }
    }

    /// The recording ends by itself, and the renderer asks for it like for any other.
    async fn ends_by_itself(&self, session: &str) -> TranscribeArtifactRequest {
        while self.capture.snapshot().unwrap().phase != CapturePhase::Idle {
            next(Duration::from_millis(50)).await;
        }
        self.f.stop("one", session)
    }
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
    run(async {
        let f = Nova3::new(false);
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
        let mut heard = hear(&mut peer, 10 * SECOND - CHUNK).await;
        peer.interim(0, "todos").await;
        f.shows("todos").await;
        peer.interim(0, "todos o\u{ed}mos el muestra").await;
        f.shows("todos o\u{ed}mos el sustituto").await;
        // The word the user repeats after the pause stays.
        peer.committed(0, "todos o\u{ed}mos el muestra").await;
        peer.interim(1, "el").await;
        f.shows("todos o\u{ed}mos el sustituto el").await;
        f.say(rest);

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
        let entry = f.dictations().entries.lock().unwrap()["one"].clone();
        assert!(entry.run.polish.set(ready).is_ok());
        drop(entry);
        let request = f.stop("one", &session);
        let release = f.release(&request);
        heard.extend(hear(&mut peer, words.len() - heard.len()).await);
        assert!(heard == pcm(&words), "the provider heard something else");
        finish(&mut peer, 1, "el muestra").await;
        let result = release.await.unwrap().unwrap();
        assert!(result.transcript.text == EDIT, "not the corrected text");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        f.check_live(&request, &result);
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

// Keep: what the user chose when the key went down counts for the whole recording: the model, its
// mode, the language, the terms, the training choice and the fallback.
#[test]
fn the_settings_of_a_nova_3_live_recording_are_those_of_its_start() {
    for shares in [true, false] {
        run(async {
            let f = Nova3::new(false);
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
                "providerId": SCRIBE.as_str(), "scribeMode": "live", "hostedFallback": chosen(),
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
            f.check_live(&request, &result);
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
        run(async {
            let f = Nova3::new(true);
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
        });
    }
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
        for fallback in [false, true] {
            for (answer, code) in [
                (Answer::Words, None),
                (Answer::Nothing, Some(InvalidAudio)),
                (Answer::Open, Some(ProviderFailed)),
                (Answer::OpenThenClosed, Some(ProviderFailed)),
                (Answer::Overlap, Some(ProviderInvalidResponse)),
                (Answer::Fault, Some(ProviderFailed)),
                (Answer::Never, Some(ProviderTimeout)),
            ] {
                run(async {
                    let case = format!("{answer:?} after {samples}, fallback: {fallback}");
                    let f = Nova3::new(fallback);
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
                            tick(LIVE_DRAIN_TIMEOUT - Duration::from_millis(100)).await;
                            assert_eq!(f.states("one"), ["transcribing"], "{case}");
                            tick(Duration::from_millis(100)).await;
                        }
                    }
                    let outcome = release.await.unwrap();
                    assert!(stopped.elapsed() <= LIVE_DRAIN_TIMEOUT, "{case}");
                    let rest = peer.rest().await;
                    let ended = rest.iter().all(|sent| *sent == Sent::Close);
                    assert!(ended, "{case}: more than the end of the connection");
                    match code {
                        None => {
                            let result = outcome.unwrap();
                            assert_eq!(result.transcript.text, "una sustituto");
                            f.check_live(&request, &result);
                        }
                        Some(_) if fallback && answer != Answer::Nothing => {
                            f.check_local(&request, &outcome.unwrap(), &words);
                        }
                        Some(code) => f.check_failed(outcome, code, &case).await,
                    }
                    // A second upload in any form would read the key again.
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
        for fallback in [false, true] {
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
                    let result = f.release(&request).await.unwrap().unwrap();
                    f.check_local(&request, &result, &words);
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.release(&request).await.unwrap();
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
        for fallback in [false, true] {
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
                        hear(&mut peer, SECOND - CHUNK).await;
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
                    let result = f.release(&request).await.unwrap().unwrap();
                    f.check_local(&request, &result, &words);
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.release(&request).await.unwrap();
                    f.check_failed(outcome, code, case).await;
                }
                drop(held);
                let status = matches!(case, "401" | "403").then_some("invalid");
                assert_eq!(f.key_status().as_deref(), status, "{case}");
                tick(Duration::from_secs(20)).await;
                assert!(!f.provider.has_connection(), "{case} connected again");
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
            run(async {
                let f = Nova3::new(true);
                let session = f.start("one").await.unwrap();
                let mut peer = f.connect().await;
                f.say(&speech(SECOND));
                hear(&mut peer, SECOND - CHUNK).await;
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
                    let error = release.await.unwrap().unwrap_err();
                    assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{how:?}");
                }
                tick(Duration::from_secs(1)).await;
                assert_eq!((f.history(), f.shown()), (0, vec!["una".into()]), "{how:?}");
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
    run(async {
        let f = Nova3::new(true);
        let session = f.start("one").await.unwrap();
        let mut old = f.connect().await;
        f.say(&speech(SECOND));
        hear(&mut old, SECOND - CHUNK).await;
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
        let error = release.await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::JobCanceled);
        assert!(old.rest().await.iter().all(|sent| *sent == Sent::Close));

        let mut peer = f.connect().await;
        let words = speech(2 * SECOND);
        f.say(&words);
        let mut heard = hear(&mut peer, 2 * SECOND - CHUNK).await;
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
        assert_eq!(result.transcript.text, "otra");
        assert_eq!(f.shown(), ["una", "otra"]);
        f.check_live(&request, &result);
    });
}

// Keep: ten minutes, a pause of forty seconds in them, and the end the app sets itself. Deepgram
// hears every sample once and in order, and so does the local model when Deepgram never answers.
#[test]
fn the_longest_nova_3_dictation_is_complete_for_deepgram_and_the_local_model() {
    for answers in [true, false] {
        run(async {
            let f = Nova3::new(true);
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
                f.check_live(&request, &result);
            } else {
                tick(LIVE_DRAIN_TIMEOUT).await;
                let result = release.await.unwrap().unwrap();
                f.check_local(&request, &result, &words);
            }
        });
    }
}

// Keep: a repeat gesture records from its first press, and Deepgram never hears of it.
#[test]
fn a_repeat_gesture_opens_no_nova_3_session() {
    run(async {
        let f = Nova3::with(true, |app| {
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
