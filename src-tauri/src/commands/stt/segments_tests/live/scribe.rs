//! The app around the real Scribe v3 Live adapter. Only its address is one of this machine. The
//! saved settings alone make a recording live, as in the app.
use super::super::super::scribe_live;
use super::super::fallback::{chosen, Helper, RUNS_LOCALLY};
use super::super::live_confirmation::Slow;
use super::*;
use crate::providers::live::scribe::MODEL;
use crate::services::dictation::hosted_wait::HOSTED_WARNING;
use crate::services::dictation::live::tests::harness::PROVIDER_WORDS;
use crate::storage::LOCAL_MODEL_Q8;

const SCRIBE: ProviderId = ProviderId::ElevenLabsScribeV3;
/// The fixture saves another key for Deepgram.
const SCRIBE_KEY: &str = "invented-scribe-5d10";
const LOCAL: [&str; 4] = [
    "transcribing",
    "fallback_pending",
    "fallback_running",
    "completed",
];

/// The app of a Mac whose user chose Live, with the limits of the real capture.
struct Scribe {
    f: Fixture,
    helper: Arc<Helper>,
}

impl std::ops::Deref for Scribe {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.f
    }
}

impl Scribe {
    fn new(fallback: bool) -> Self {
        Self::with(fallback, |_| {})
    }

    fn with(fallback: bool, prepare: impl FnOnce(&tauri::App<MockRuntime>)) -> Self {
        let helper = Arc::new(Helper::default());
        let open = helper.open() as Open;
        let f = Fixture::within(
            AudioCapturePolicy::default(),
            FakeBackend::continuous(),
            Protocol::Scribe,
            false,
            |app| {
                app.manage(open);
                prepare(app);
            },
        );
        let (next, origin) = (f.gesture.clone(), f.provider.origin);
        f.app.manage(LiveFactory::new(move |route, _| {
            let mut adapter = scribe_live(route)?;
            adapter.origin = origin;
            let gesture = next.lock().unwrap().take();
            Some(LiveStart {
                adapter: Box::new(adapter),
                confirmation: Box::pin(async {
                    match gesture {
                        Some(gesture) => gesture.await.unwrap_or(false),
                        None => true,
                    }
                }),
            })
        }));
        f.patch(json!({"providerId": SCRIBE.as_str(), "scribeMode": "live"}));
        if fallback {
            f.patch(json!({"hostedFallback": chosen()}));
        }
        let f = Self { f, helper };
        f.save_scribe_key(SCRIBE_KEY);
        f.store.reset_calls();
        f
    }

    fn save_scribe_key(&self, key: &str) {
        let storage = self.app.state::<EchoStorage>();
        let service = self.app.state::<CredentialService>();
        service.save(&storage, SCRIBE, key, |_| {}).unwrap();
    }

    fn scribe_status(&self) -> Option<String> {
        let settings = self.app.state::<EchoStorage>().read_settings().unwrap();
        let statuses = settings.settings.provider_key_statuses;
        statuses.get(SCRIBE.account()).cloned()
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

    /// Scribe got `samples` and wrote the text. Returns the choices and the terms it was sent.
    fn check_live(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        samples: usize,
    ) -> Option<String> {
        self.check_row(request, result, (SCRIBE.as_str(), "scribe_v3_live", None));
        assert_eq!(self.helper.counts(), (0, 0, 0));
        assert_eq!(self.states("one"), ["transcribing", "completed"]);
        let sent = format!("scribe_v3_live succeeded {samples} -");
        self.check_usage(&result.transcript.id, Some(sent), 0)
    }

    /// The local model got every sample of `spoken` once and wrote the text. `sent` is what became
    /// of the connection before it, if there was one: its outcome and the samples that left.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        spoken: &[f32],
        sent: Option<(&str, usize)>,
    ) {
        assert!(
            self.heard_locally() == pcm(spoken),
            "not the whole recording"
        );
        let failed = Some(SCRIBE.as_str());
        self.check_row(request, result, ("local", LOCAL_MODEL_Q8, failed));
        assert_eq!(self.states("one"), LOCAL);
        let sent = sent.map(|(outcome, samples)| format!("scribe_v3_live {outcome} {samples} -"));
        let runs = self.helper.counts().1;
        self.check_usage(&result.transcript.id, sent, runs);
    }

    /// The error a dictation without a local model ends with, after which nothing is left.
    fn check_failed(&self, outcome: Outcome, code: SttJobErrorCode, case: &str) {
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
        assert_eq!(self.history(), 0, "{case}");
        self.check_ended();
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
            other => panic!("expected audio, received {other:?}"),
        }
    }
    assert_eq!(heard.len(), samples);
    heard
}

/// Hears up to `until` samples in all, and answers each commit on the way. Returns their number.
async fn hear_and_answer(
    peer: &mut Peer,
    heard: &mut Vec<i16>,
    until: usize,
    before: usize,
) -> usize {
    let mut commits = 0;
    while heard.len() < until {
        match peer.next().await {
            Some(Sent::Audio(samples)) => heard.extend(samples),
            Some(Sent::Commit) => {
                peer.committed(before + commits, "una muestra").await;
                commits += 1;
            }
            other => panic!("expected audio, received {other:?}"),
        }
    }
    commits
}

/// What the address of an upgrade asks for. A failing test must not print it.
struct Query(Vec<(String, String)>);

impl Query {
    fn of(head: &str) -> Self {
        let path = head.split(' ').nth(1).unwrap();
        let url = reqwest::Url::parse(&format!("ws://localhost{path}")).unwrap();
        assert_eq!(url.path(), "/v1/speech-to-text/realtime");
        Self(url.query_pairs().into_owned().collect())
    }

    fn all(&self, name: &str) -> Vec<&str> {
        let named = self.0.iter().filter(|(key, _)| key == name);
        named.map(|(_, value)| value.as_str()).collect()
    }
}

// Keep: the saved choice alone turns one recording into one live session of the real provider's
// protocol, one corrected text in History that names the live model, and one paste.
#[test]
fn a_scribe_live_dictation_is_shown_corrected_saved_and_delivered_once() {
    use crate::services::polish::Ready;
    const EDIT: &str = "Todos o\u{ed}mos el sustituto, el sustituto.";
    with_each_fallback(async |fallback| {
        let f = Scribe::new(fallback);
        let mut terms: Vec<_> = (0..25)
            .map(|i| format!("Zorvex {i:02} {}", "x".repeat(39)))
            .collect();
        terms.push("Quellin".into());
        f.patch(json!({
            "languageMode": "dynamic", "favoriteLanguages": ["es", "en"], "phrasebookTerms": terms,
        }));
        let settings = f.app.state::<EchoStorage>().read_settings().unwrap();
        let fit = crate::commands::stt::settings::phrasebook_fit(&settings.settings);
        let fit = json!(fit.unwrap());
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
            .filter(|line| line.contains(SCRIBE_KEY))
            .collect();
        assert!(keys == [format!("xi-api-key: {SCRIBE_KEY}")], "not one key");
        let query = Query::of(&upgrade.head);
        assert_eq!(query.all("model_id"), [MODEL]);
        assert_eq!(query.all("commit_strategy"), ["manual"]);
        assert_eq!(query.all("language_code"), ["es"]);
        assert_eq!(query.all("secondary_languages"), ["en"]);
        let sent = query.all("keyterms");
        assert!(sent == terms[5..], "other terms");
        assert_eq!((&fit["sent"], &fit["live"]), (&json!(21), &json!(true)));
        assert_eq!(f.states("one"), ["transcribing"]);

        let mut peer = upgrade.complete(Protocol::Scribe).await;
        let words = speech(26 * SECOND + 777);
        let (first, rest) = words.split_at(10 * SECOND);
        f.say(first);
        let mut heard = hear(&mut peer, 10 * SECOND - CHUNK).await;
        peer.interim(0, "todos").await;
        f.shows("todos").await;
        peer.interim(0, "todos o\u{ed}mos el muestra").await;
        f.shows("todos o\u{ed}mos el sustituto").await;
        // The word the user repeats after the first commit stays.
        let (second, rest) = rest.split_at(10 * SECOND);
        f.say(second);
        heard.extend(hear(&mut peer, 10 * SECOND).await);
        f.say(rest);
        heard.extend(hear(&mut peer, 5 * SECOND + CHUNK).await);
        peer.expect(Sent::Commit).await;
        peer.committed(0, "todos o\u{ed}mos el muestra").await;
        peer.interim(1, "el").await;
        f.shows("todos o\u{ed}mos el sustituto el").await;

        let request = f.stop("one", &session);
        let release = f.release(&request);
        heard.extend(hear(&mut peer, words.len() - heard.len()).await);
        assert!(heard == pcm(&words), "the provider heard something else");
        finish(&mut peer, 1, "el muestra").await;
        let result = release.await.unwrap().unwrap();
        assert!(result.transcript.text == EDIT, "not the corrected text");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // The drafts of a live session are shown as they came.
        assert_eq!(
            saved_corrections(&f.db, &result.transcript.id),
            local_corrections("cleanup.fast", &["final final succeeded"])
        );
        let choices = f.check_live(&request, &result, words.len());
        // Only the 21 terms that fit were sent.
        assert_eq!(choices.as_deref(), Some("1 - 1 21"));
        assert_eq!(f.store.calls(), ["construct", "read"]);
        assert_eq!(f.scribe_status().as_deref(), Some("valid"));
        assert_eq!(f.key_status(), None, "the status of another key changed");
        let ordinals: Vec<_> = f
            .previews
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.ordinal)
            .collect();
        assert!(ordinals.iter().copied().eq(0..ordinals.len() as u32));
        // The row outlives the app, and the last text names the live model too.
        let last = f.app.state::<EchoRuntime>().desktop_snapshot().unwrap();
        let last = last.snapshot.last_transcript.unwrap();
        assert_eq!(last.provider_model.as_deref(), Some("scribe_v3_live"));
    });
}

#[test]
fn the_drafts_of_a_scribe_dictation_are_corrected_in_the_overlay() {
    super::super::live_confirmation::check_live_drafts(|| Scribe::new(false));
}

// Keep: what the user chose when the key went down counts for the whole recording. The filler
// choice of regular Scribe v3 is sent in Live as well, and only while it is on.
#[test]
fn the_mode_and_the_filler_choice_of_a_recording_are_those_of_its_start() {
    for keep in [true, false] {
        with_each_fallback(async |fallback| {
            let f = Scribe::new(fallback);
            f.patch(json!({ "scribeKeepFillers": keep }));
            let dictates = f.hold_gesture();
            let session = f.start("one").await.unwrap();
            f.patch(json!({
                "scribeMode": "regular", "scribeKeepFillers": !keep, "providerId": HOSTED.as_str(),
            }));
            dictates.send(true).unwrap();
            let upgrade = f.provider.accept().await;
            let expected: &[&str] = if keep { &[] } else { &["true"] };
            let query = Query::of(&upgrade.head);
            assert_eq!(query.all("no_verbatim"), expected, "keep: {keep}");
            let mut peer = upgrade.complete(Protocol::Scribe).await;
            let words = speech(SECOND);
            f.say(&words);
            let request = f.stop("one", &session);
            let release = f.release(&request);
            hear(&mut peer, SECOND).await;
            finish(&mut peer, 0, "una").await;
            let result = release.await.unwrap().unwrap();
            let choices = f.check_live(&request, &result, SECOND);
            let expected = if keep { "0 - 0 0" } else { "0 - 1 0" };
            assert_eq!(choices.as_deref(), Some(expected));
        });
    }
}

// Keep: only Hosted with Scribe v3 in Live opens a live socket. A stored Live waits behind every
// other choice, and choosing Live during a recording changes only the next one.
#[test]
fn no_other_selection_opens_a_live_socket() {
    for patch in [
        json!({"scribeMode": "regular"}),
        json!({"providerId": "groq-whisper-turbo"}),
        json!({"providerId": "openai-gpt-4o-mini-transcribe"}),
        json!({"providerId": "deepgram-nova-3"}),
        json!({"transcriptionSource": "local"}),
    ] {
        with_each_fallback(async |fallback| {
            let f = Scribe::new(fallback);
            f.patch(patch.clone());
            f.start("one").await.unwrap();
            f.patch(json!({
                "transcriptionSource": "hosted", "providerId": SCRIBE.as_str(), "scribeMode": "live",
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Words,
    Nothing,
    TooLittle,
    Never,
}

// Keep: one short word and one second are dictations like any other. Scribe hears exactly what
// was said. Silence is an answer, so it never starts the local model; every other end does.
#[test]
fn a_short_scribe_dictation_ends_as_the_provider_answers_it() {
    for samples in [SECOND * 35 / 100, SECOND] {
        for fallback in FALLBACKS {
            for answer in [
                Answer::Words,
                Answer::Nothing,
                Answer::TooLittle,
                Answer::Never,
            ] {
                if fallback && !RUNS_LOCALLY && !matches!(answer, Answer::Words | Answer::Nothing) {
                    // The local model finishes this one.
                    continue;
                }
                run(async {
                    let case = format!("{answer:?} after {samples}, fallback: {fallback}");
                    let f = Scribe::new(fallback);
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
                    settle().await;
                    tick(QUIET).await;
                    peer.expect(Sent::Commit).await;
                    let own = ("one", &*session);
                    let told = [json!({ "speech": "elevenlabs" }), json!({})];
                    match answer {
                        Answer::Words => peer.finalized(0, "una muestra").await,
                        Answer::Nothing => peer.finalized(0, "").await,
                        Answer::TooLittle => peer.failure("insufficient_audio_activity").await,
                        Answer::Never => {
                            let heard = peer.attend(HOSTED_WARNING - QUIET).await;
                            assert_eq!(heard, [], "{case}");
                            // Another thread tells it. A wait that ends first would never show.
                            slow.check(own, &told[..1], &case).await;
                            let rest = LIVE_DRAIN_TIMEOUT - HOSTED_WARNING;
                            let nearly = rest - Duration::from_millis(100);
                            assert_eq!(peer.attend(nearly).await, [], "{case}");
                            assert_eq!(f.states("one"), ["transcribing"], "{case}");
                            tick(Duration::from_millis(100)).await;
                        }
                    }
                    let outcome = release.await.unwrap();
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
                    match answer {
                        Answer::Words => {
                            let result = outcome.unwrap();
                            let text = &result.transcript.text;
                            assert!(text == "una sustituto", "{case}: another text");
                            f.check_live(&request, &result, samples);
                        }
                        Answer::Nothing => {
                            f.check_failed(outcome, SttJobErrorCode::InvalidAudio, &case);
                            assert_eq!(f.helper.counts(), (0, 0, 0), "{case}");
                        }
                        _ if fallback => {
                            let outcomes = match answer {
                                Answer::Never => "timeout",
                                _ => "failed",
                            };
                            let sent = Some((outcomes, samples));
                            f.check_local(&request, &outcome.unwrap(), &words, sent);
                        }
                        Answer::TooLittle => {
                            f.check_failed(outcome, SttJobErrorCode::ProviderFailed, &case);
                        }
                        Answer::Never => {
                            f.check_failed(outcome, SttJobErrorCode::ProviderTimeout, &case);
                        }
                    }
                    assert_eq!(f.store.calls(), ["construct", "read"], "{case}");
                });
            }
        }
    }
}

#[test]
fn a_scribe_recording_under_the_native_minimum_is_never_pasted() {
    with_each_fallback(async |fallback| {
        let f = Scribe::new(fallback);
        let session = f.start("one").await.unwrap();
        let peer = f.connect().await;
        f.speak(SECOND * 29 / 100);
        assert_eq!(
            f.stop_too_early(&session),
            CaptureErrorCode::RecordingTooShort
        );
        drop(peer);
        f.check_nothing_left().await;
        assert_eq!(f.helper.counts(), (0, 0, 0));
    });
}

// Keep: whatever error ElevenLabs documents, the dictation ends once. The local model finishes it
// from the first sample where there is one. Only `auth_error` says anything about the key.
#[test]
fn each_documented_error_of_scribe_ends_the_dictation_or_moves_it_to_the_local_model() {
    use SttJobErrorCode::{ProviderCredentialRejected, ProviderFailed};
    for (name, code) in [
        ("error", ProviderFailed),
        ("auth_error", ProviderCredentialRejected),
        ("quota_exceeded", ProviderFailed),
        ("commit_throttled", ProviderFailed),
        ("unaccepted_terms", ProviderFailed),
        ("rate_limited", ProviderFailed),
        ("queue_overflow", ProviderFailed),
        ("resource_exhausted", ProviderFailed),
        ("session_time_limit_exceeded", ProviderFailed),
        ("input_error", ProviderFailed),
        ("invalid_request", ProviderFailed),
        ("chunk_size_exceeded", ProviderFailed),
        ("insufficient_audio_activity", ProviderFailed),
        ("transcriber_error", ProviderFailed),
    ] {
        for fallback in FALLBACKS {
            if fallback && !RUNS_LOCALLY {
                // The local model finishes this one.
                continue;
            }
            run(async {
                let f = Scribe::new(fallback);
                let session = f.start("one").await.unwrap();
                let mut peer = f.connect().await;
                let words = speech(2 * SECOND + 77);
                let (before, after) = words.split_at(SECOND);
                f.say(before);
                hear(&mut peer, SECOND - CHUNK).await;
                peer.interim(0, "una muestra").await;
                f.shows("una sustituto").await;
                peer.failure(name).await;
                if fallback {
                    f.switches().await;
                    // The user goes on, and Scribe hears no more of it.
                    f.say(after);
                    let request = f.stop("one", &session);
                    let result = f.release(&request).await.unwrap().unwrap();
                    let sent = Some(("failed", SECOND - CHUNK));
                    f.check_local(&request, &result, &words, sent);
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.release(&request).await.unwrap();
                    f.check_failed(outcome, code, name);
                }
                assert!(!peer.rest().await.contains(&Sent::Commit), "{name}");
                assert_eq!(f.shown(), ["una sustituto"], "{name}");
                assert_eq!(f.store.calls(), ["construct", "read"], "{name}");
                let status = (name == "auth_error").then_some("invalid");
                assert_eq!(f.scribe_status().as_deref(), status, "{name}");
                assert_eq!(f.key_status(), None, "the status of another key changed");
            });
        }
    }
}

// Keep: a key that is missing, or that ElevenLabs is known to refuse, opens no socket and is not
// read, with a local model or without one.
#[test]
fn a_scribe_key_that_cannot_work_opens_no_socket() {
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
                let f = Scribe::new(fallback);
                let service = f.app.state::<CredentialService>();
                let storage = f.app.state::<EchoStorage>();
                if case == "missing" {
                    service.remove(&storage, SCRIBE, |_| {}).unwrap();
                } else {
                    let key = service.resolve(&storage, SCRIBE, |_| {}).unwrap();
                    let invalid = crate::storage::KeyStatus::Invalid;
                    let app = f.app.handle();
                    let settings = crate::commands::stt::settings::record_key_status;
                    assert!(settings(app, key.reference(), invalid));
                }
                f.store.reset_calls();
                let session = f.start("one").await.unwrap();
                let words = speech(SECOND);
                f.say(&words);
                if fallback {
                    f.switches().await;
                    let request = f.stop("one", &session);
                    let result = f.release(&request).await.unwrap().unwrap();
                    f.check_local(&request, &result, &words, None);
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.release(&request).await.unwrap();
                    f.check_failed(outcome, code, case);
                }
                f.assert_untouched();
            });
        }
    }
}

// Keep: every other end of the connection. The local model gets the recording only while all of
// it is there, and the key the user saved meanwhile keeps its own status.
#[test]
fn a_scribe_session_that_breaks_never_asks_the_provider_again() {
    use SttJobErrorCode::*;
    for (case, code) in [
        ("key replaced", MissingProviderKey),
        ("no upgrade", ProviderTimeout),
        ("not upgraded", ProviderFailed),
        ("refused upgrade", ProviderCredentialRejected),
        ("closed", ProviderFailed),
        ("unreadable", ProviderInvalidResponse),
        ("overflow", ProviderFailed),
        ("lost audio", InvalidAudio),
    ] {
        for fallback in FALLBACKS {
            if fallback && !RUNS_LOCALLY && case != "lost audio" {
                // The local model finishes this one.
                continue;
            }
            run(async {
                let f = Scribe::new(fallback);
                let session = f.start("one").await.unwrap();
                let mut words = speech(SECOND);
                f.say(&words);
                let mut upgrade = f.provider.accept().await;
                let mut held = None;
                match case {
                    "no upgrade" => held = Some(upgrade),
                    "overflow" => {
                        // Scribe does not answer while the user goes on speaking.
                        let more = speech(13 * SECOND);
                        f.say(&more);
                        words.extend(more);
                        held = Some(upgrade);
                    }
                    "not upgraded" | "refused upgrade" => {
                        let status = if case == "not upgraded" { 503 } else { 401 };
                        let answer = format!(
                            "HTTP/1.1 {status} {PROVIDER_WORDS}\r\nContent-Length: 0\r\n\r\n"
                        );
                        upgrade.answer(&answer).await;
                    }
                    _ => {
                        let mut peer = upgrade.complete(Protocol::Scribe).await;
                        hear(&mut peer, SECOND - CHUNK).await;
                        match case {
                            "key replaced" => f.save_scribe_key("invented-scribe-other"),
                            "unreadable" => peer.say(json!({"no": "type"})).await,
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
                            let commits = rest.unwrap().contains(&Sent::Commit);
                            assert!(!commits, "{case}");
                        }
                    }
                }
                if fallback && case != "lost audio" {
                    f.switches().await;
                    let request = f.stop("one", &session);
                    let result = f.release(&request).await.unwrap().unwrap();
                    let sent = match case {
                        "no upgrade" => ("timeout", 0),
                        "overflow" | "not upgraded" | "refused upgrade" => ("failed", 0),
                        _ => ("failed", SECOND - CHUNK),
                    };
                    f.check_local(&request, &result, &words, Some(sent));
                } else {
                    let request = f.ends_by_itself(&session).await;
                    let outcome = f.release(&request).await.unwrap();
                    f.check_failed(outcome, code, case);
                    assert_eq!(f.helper.counts(), (0, 0, 0), "{case}");
                }
                drop(held);
                let status = (case == "refused upgrade").then_some("invalid");
                assert_eq!(f.scribe_status().as_deref(), status, "{case}");
                tick(Duration::from_secs(20)).await;
                assert!(!f.provider.has_connection(), "{case} connected again");
            });
        }
    }
}

// Keep: a dictation nobody wants any more is neither sent on, saved, pasted nor handed to the
// local model, however far it was.
#[test]
fn an_ended_scribe_dictation_leaves_nothing_behind() {
    for how in [End::User, End::Overlay, End::Quit, End::Next] {
        for stopped in [false, true] {
            if how == End::Next && !stopped {
                // One recording holds the microphone until it ends.
                continue;
            }
            with_each_fallback(async |fallback| {
                let f = Scribe::new(fallback);
                let session = f.start("one").await.unwrap();
                let mut peer = f.connect().await;
                f.say(&speech(SECOND));
                hear(&mut peer, SECOND - CHUNK).await;
                peer.interim(0, "una").await;
                f.shows("una").await;
                let release = stopped.then(|| f.release(&f.stop("one", &session)));
                settle().await;
                f.end(how, &session).await;
                peer.feed(tokio_tungstenite::tungstenite::Message::text("{}"))
                    .await;
                assert!(!peer.rest().await.contains(&Sent::Commit), "{how:?}");
                if let Some(release) = release {
                    let Err(error) = release.await.unwrap() else {
                        panic!("{how:?}: a text instead of an error");
                    };
                    assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{how:?}");
                }
                tick(Duration::from_secs(1)).await;
                assert_eq!(f.history(), 0, "{how:?}");
                assert!(f.shown() == ["una"], "{how:?}: other previews");
                assert_eq!(f.helper.counts(), (0, 0, 0), "{how:?}");
                assert!(!f.states("one").contains(&"completed".into()));
                if how != End::Next {
                    assert!(!f.provider.has_connection(), "{how:?} connected again");
                }
            });
        }
    }
}

// Keep: a microphone that goes away ends the live dictation with that reason. Its words are not
// complete, so the local model does not get them either.
#[test]
fn a_scribe_dictation_whose_microphone_goes_away_is_canceled() {
    with_each_fallback(async |fallback| {
        let f = Scribe::new(fallback);
        f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.say(&speech(SECOND));
        hear(&mut peer, SECOND - CHUNK).await;
        f.input
            .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
        assert!(!peer.rest().await.contains(&Sent::Commit));
        let (_, error, busy) = f.status();
        assert_eq!(error, Some(EchoErrorCode::MicrophoneUnavailable));
        assert!(!busy);
        f.check_nothing_left().await;
        assert_eq!(f.helper.counts(), (0, 0, 0));
    });
}

// Keep: a failed local run offers one retry. It uses the kept audio, never the provider. Both runs
// need the fake local engine, which exists only on Apple silicon.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn the_retry_of_a_scribe_dictation_is_local() {
    use crate::commands::stt::segments::recover;
    run(async {
        let f = Scribe::new(true);
        *f.helper.fail_run.lock().unwrap() = Some(0);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        let words = speech(SECOND);
        f.say(&words);
        peer.failure("rate_limited").await;
        f.switches().await;
        let request = f.stop("one", &session);
        let error = f.release(&request).await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        let offer = error.recovery.expect("a retry");
        f.helper.heard.lock().unwrap().clear();
        *f.helper.fail_run.lock().unwrap() = None;
        let app = f.app.handle();
        let retried = recover(app, &owner("overlay"), request.clone(), &offer.token, false).await;
        let result = retried.unwrap().unwrap();
        assert!(f.heard_locally() == pcm(&words), "not the whole recording");
        let failed = Some(SCRIBE.as_str());
        f.check_row(&request, &result, ("local", LOCAL_MODEL_Q8, failed));
        // The one connection stays with the entry, next to the RUN that failed and its retry.
        let saved = saved_requests(&f.db, &result.transcript.id);
        assert_eq!(saved.len(), 1);
        assert!(saved[0].starts_with("scribe_v3_live stream failed "));
        let run = |outcome| format!("{LOCAL_MODEL_Q8} fallback {outcome} {SECOND}");
        let (coverage, runs) = saved_usage(&f.db, &result.transcript.id);
        assert_eq!(coverage, "complete unknown");
        assert_eq!(runs, [run("failed"), run("succeeded")]);
        assert_eq!(f.store.calls(), ["construct", "read"]);
    });
}

// Keep: ten minutes, a pause of forty seconds in them, and the end the app sets itself. Scribe
// hears every sample once and in order, and so does the local model when Scribe never answers.
#[test]
fn the_longest_scribe_dictation_is_complete_for_the_provider_and_the_local_model() {
    for (answers, fallback) in [(true, false), (true, true), (false, true)] {
        if !answers && !RUNS_LOCALLY {
            // The local model finishes the recording that is never answered.
            continue;
        }
        run(async {
            let f = Scribe::new(fallback);
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            let mut words = speech(600 * SECOND);
            words[100 * SECOND..140 * SECOND].fill(0.0);
            let mut heard = Vec::new();
            let mut commits = 0;
            for (at, second) in words.chunks(SECOND).enumerate() {
                for chunk in second.chunks(1_237) {
                    f.input.feed_samples(&f.capture, chunk);
                }
                settle().await;
                // The last chunk may still wait for its end.
                let until = (at + 1) * SECOND - CHUNK;
                commits += hear_and_answer(&mut peer, &mut heard, until, commits).await;
            }
            f.capture.advance_time(Duration::from_secs(600));
            assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
            commits += hear_and_answer(&mut peer, &mut heard, words.len(), commits).await;
            assert!(heard == pcm(&words), "the provider heard something else");
            // One after every 25 seconds. The last of those comes right before the final one.
            assert_eq!(commits, 23);
            // The renderer's stop comes after the app's own, and twice.
            let request = f.stop("one", &session);
            assert_eq!(f.stop("one", &session).artifact_id, request.artifact_id);
            let release = f.release(&request);
            settle().await;
            tick(QUIET).await;
            peer.expect(Sent::Commit).await;
            if answers {
                peer.committed(commits, "fin").await;
                peer.expect(Sent::Commit).await;
                peer.committed(commits + 1, "").await;
                let result = release.await.unwrap().unwrap();
                assert_eq!(result.transcript.duration_ms, 600_000);
                f.check_live(&request, &result, words.len());
            } else {
                assert_eq!(peer.attend(LIVE_DRAIN_TIMEOUT).await, []);
                let result = release.await.unwrap().unwrap();
                let sent = Some(("timeout", words.len()));
                f.check_local(&request, &result, &words, sent);
            }
        });
    }
}

// Keep: a repeat gesture records from its first press, and Scribe never hears of it.
#[test]
fn a_repeat_gesture_opens_no_scribe_session() {
    with_each_fallback(async |fallback| {
        let f = Scribe::with(fallback, |app| {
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
fn a_saved_live_choice_opens_no_socket_and_reads_no_key_by_itself() {
    run(async {
        let folder = tempfile::tempdir().unwrap();
        let f = Scribe::with(true, |app| {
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
        let dashboard = tauri::WebviewWindowBuilder::new(&f.app, "dashboard", Default::default())
            .build()
            .unwrap();
        for (command, body, _) in screens() {
            invoke(&dashboard, command, body).await;
            settle().await;
            f.assert_untouched();
        }
        for patch in [
            json!({"scribeMode": "regular"}),
            json!({"scribeMode": "live"}),
            json!({"providerId": "groq-whisper-turbo"}),
            json!({"providerId": SCRIBE.as_str()}),
        ] {
            f.patch(patch);
            settle().await;
            f.assert_untouched();
        }
        let sent = Arc::<AtomicUsize>::default();
        let count = sent.clone();
        let request = serde_json::from_value(json!({"providerId": SCRIBE.as_str()})).unwrap();
        let app = f.app.handle().clone();
        let check = crate::commands::stt::probe::probe_with(request, app, |provider, _, _| {
            assert_eq!(provider, SCRIBE);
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
        assert_eq!(answer["providerModel"], "scribe_v3");
        assert_eq!(sent.load(Ordering::Relaxed), 1);
        assert_eq!(f.store.calls(), ["construct", "read"]);
        settle().await;
        assert!(!f.provider.has_connection(), "Check key opened a socket");
        assert!(f.events.lock().unwrap().is_empty(), "a job was admitted");
    });
}
