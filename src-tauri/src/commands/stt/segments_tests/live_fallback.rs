//! A live dictation that finishes with the chosen local model after its provider failed. The
//! provider is on loopback and the local engine answers in this process.
use super::super::{recover, TranscribeArtifactRequest};
use super::fallback::{chosen, Helper};
use super::live::{finish, next, speech, until, End, Fixture, Outcome, HOSTED, KEY, QUIET, SECOND};
use super::live_confirmation::end_unconfirmed;
use super::*;
use crate::audio::{tests::fixtures::owner, CapturePhase, StopCapture};
use crate::commands::stt::TranscribeArtifactResult;
use crate::providers::live::transport::UPGRADE_TIMEOUT;
use crate::services::credentials::CredentialService;
use crate::services::dictation::fallback::{Failure, Open};
use crate::services::dictation::live::tests::harness::{
    run, settle, tick, Peer, Protocol, Sent, CHUNK, PROTOCOLS,
};
use crate::services::dictation::live::LIVE_DRAIN_TIMEOUT;
use crate::storage::{EchoStorage, LOCAL_MODEL_Q8};
use serde_json::json;
use tauri::Manager;

const FINISHED: [&str; 4] = [
    "transcribing",
    "fallback_pending",
    "fallback_running",
    "completed",
];

/// A live recording with a local model for the failures of its provider.
struct Local {
    f: Fixture,
    helper: Arc<Helper>,
}

impl std::ops::Deref for Local {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.f
    }
}

impl Local {
    fn new(protocol: Protocol) -> Self {
        let helper = Arc::new(Helper::default());
        let open = helper.open() as Open;
        let f = Fixture::with(protocol, true, |app| {
            app.manage(open);
        });
        // The saved mode makes the recording live, as in the app.
        f.patch(json!({"hostedFallback": chosen(), "deepgramMode": "live"}));
        Self { f, helper }
    }

    fn db(&self) -> std::path::PathBuf {
        self.app.state::<EchoStorage>().path().to_owned()
    }

    /// Lets the clock run until the overlay hears that the local model takes over.
    async fn switches(&self, id: &str) {
        while self.states(id) != FINISHED[..2] {
            next(Duration::from_millis(50)).await;
        }
    }

    /// A provider that accepts the recording and fails while the user still speaks.
    async fn fails_while_recording(&self, id: &str) -> String {
        let session = self.start(id).await.unwrap();
        let mut peer = self.connect().await;
        self.speak(SECOND);
        peer.failure("fixture_failed").await;
        self.switches(id).await;
        session
    }

    /// What the local model heard, in one piece.
    fn heard(&self) -> Vec<i16> {
        let heard = self.helper.heard.lock().unwrap();
        let samples = heard.iter().flat_map(|piece| samples(piece));
        samples.collect()
    }

    /// One saved local text of the whole recording, that names both models and is pasted once.
    /// `spoken` are the lengths of what the user said. `sent` is what became of the connection
    /// before it, if there was one: its outcome and the samples that left.
    fn check_local(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
        spoken: &[usize],
        sent: Option<(&str, usize)>,
    ) {
        let expected: Vec<i16> = spoken.iter().flat_map(|part| pcm(&speech(*part))).collect();
        assert!(self.heard() == expected, "not the whole recording");
        let heard = self.helper.heard.lock().unwrap();
        let text = heard.iter().map(|piece| samples(piece).next().unwrap());
        let text: Vec<_> = text.map(|first| format!("local-{first}")).collect();
        let runs = heard.iter().map(|piece| samples(piece).count());
        let run = |samples| format!("{LOCAL_MODEL_Q8} fallback succeeded {samples}");
        let runs: Vec<_> = runs.map(run).collect();
        drop(heard);
        assert_eq!(self.helper.counts(), (1, text.len(), 1));
        let record = &result.transcript;
        assert!(record.text == text.join(" "), "another text");
        assert_eq!(record.provider_id, "local");
        assert_eq!(record.provider_model.as_deref(), Some(LOCAL_MODEL_Q8));
        assert_eq!(record.fallback_from.as_deref(), Some(HOSTED.as_str()));
        assert_eq!(record.error_code, None);
        // What the local model did takes nothing away from what the provider was sent.
        let sent = sent.map(|(outcome, samples)| format!("nova-3-live {outcome} {samples} -"));
        self.check_usage(&record.id, sent, self.helper.counts().1);
        let usage = saved_usage(&self.db(), &record.id);
        assert_eq!(usage, ("complete unknown".into(), runs));
        self.check_delivered(request, result);
    }

    fn check_delivered(
        &self,
        request: &TranscribeArtifactRequest,
        result: &TranscribeArtifactResult,
    ) {
        assert!(result.persistence.saved);
        assert_eq!(self.history(), 1);
        let proof = Fixture::proof(request, result);
        let text = &result.transcript.text;
        let claims = (0..3)
            .filter_map(|_| {
                let jobs = self.jobs();
                jobs.claim_delivery("overlay", &proof, text, (true, true))
            })
            .count();
        assert_eq!(claims, 1);
        self.check_ended();
    }

    async fn retry(
        &self,
        request: &TranscribeArtifactRequest,
        token: &str,
    ) -> Result<Option<TranscribeArtifactResult>, SttJobError> {
        let app = self.app.handle();
        recover(app, &owner("overlay"), request.clone(), token, false).await
    }
}

/// How often the key was read since the last reset.
fn reads(f: &Fixture) -> usize {
    let calls = f.store.calls();
    calls.iter().filter(|call| **call == "read").count()
}

fn samples(wav: &[u8]) -> impl Iterator<Item = i16> + '_ {
    let data = crate::audio::wav::pcm16_mono_data(wav).unwrap();
    let pairs = data.chunks_exact(2);
    pairs.map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
}

fn pcm(samples: &[f32]) -> Vec<i16> {
    let level = |sample: &f32| (sample * f32::from(i16::MAX)) as i16;
    samples.iter().map(level).collect()
}

/// The provider got nothing after its failure but the end of the connection.
async fn heard_no_more(peer: Option<Peer>, case: &str) {
    if let Some(mut peer) = peer {
        let rest = peer.rest().await;
        assert!(rest.iter().all(|sent| *sent == Sent::Close), "{case}");
    }
}

// Keep: whichever way the provider fails, the user goes on speaking, the provider hears no more
// of it, and the local model gets the recording from its first sample to its last, once.
#[test]
fn every_failure_while_recording_ends_with_one_local_text_of_the_whole_recording() {
    for case in [
        "refused",
        "failed",
        "closed",
        "unreadable",
        "key changed",
        "not upgraded",
        "overflow",
        "missing key",
        "not a key",
    ] {
        run(async {
            let f = Local::new(Protocol::Json);
            match case {
                "missing key" => {
                    let service = f.app.state::<CredentialService>();
                    let storage = f.app.state::<EchoStorage>();
                    service.remove(&storage, HOSTED, |_| {}).unwrap();
                }
                "not a key" => f.store.overwrite_keys(" "),
                _ => {}
            }
            f.store.reset_calls();
            let session = f.start("one").await.unwrap();
            f.speak(SECOND);
            let mut spoken = vec![SECOND];
            let mut held = None;
            match case {
                "missing key" | "not a key" => {}
                "not upgraded" => {
                    let mut upgrade = f.provider.accept().await;
                    upgrade
                        .answer("HTTP/1.1 503 Fixture\r\nContent-Length: 0\r\n\r\n")
                        .await;
                }
                "overflow" => {
                    let upgrade = f.provider.accept().await;
                    f.speak(13 * SECOND);
                    spoken.push(13 * SECOND);
                    f.switches("one").await;
                    drop(upgrade);
                }
                _ => {
                    let mut peer = f.connect().await;
                    peer.audio(9).await;
                    peer.interim(0, "una muestra").await;
                    f.shows("una sustituto").await;
                    match case {
                        "refused" => peer.failure("fixture_refused").await,
                        "failed" => peer.failure("fixture_failed").await,
                        "unreadable" => peer.say(json!({"no": "type"})).await,
                        "key changed" => {
                            assert_eq!(reads(&f), 1);
                            // Saving a key reads the store as well.
                            f.save_key("invented-key-other");
                            f.store.reset_calls();
                        }
                        _ => {}
                    }
                    held = Some(peer).filter(|_| case != "closed");
                }
            }
            f.switches("one").await;
            let shown = f.shown().len();
            assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Recording);
            f.speak(SECOND / 2 + 3);
            spoken.push(SECOND / 2 + 3);
            heard_no_more(held, case).await;
            let request = f.stop("one", &session);
            assert_eq!(f.helper.counts(), (0, 0, 0), "{case} ran before the stop");
            let result = f.release(&request).await.unwrap().unwrap();
            let sent = match case {
                "missing key" | "not a key" => None,
                "not upgraded" | "overflow" => Some(("failed", 0)),
                _ => Some(("failed", 9 * CHUNK)),
            };
            f.check_local(&request, &result, &spoken, sent);
            assert_eq!(f.states("one"), FINISHED, "{case}");
            assert_eq!(f.shown().len(), shown, "{case} showed more");
            let more = !["missing key", "key changed"].contains(&case);
            assert_eq!(reads(&f), usize::from(more), "{case}");
            let status = (case == "refused").then_some("invalid");
            assert_eq!(f.key_status().as_deref(), status, "{case}");
        });
    }
}

// Keep: the provider has the time of the drain after the stop, and the upgrade its own ten seconds
// of it. After that, or when it fails in them, the local model starts, and words the provider had already settled are not part of the text.
#[test]
fn a_failure_after_the_stop_ends_with_the_local_text() {
    for protocol in PROTOCOLS {
        for case in ["silent", "failed", "never connected"] {
            run(async {
                let f = Local::new(protocol);
                *f.helper.words.lock().unwrap() = Some("otra muestra");
                let session = f.start("one").await.unwrap();
                let mut peer = if case == "never connected" {
                    None
                } else {
                    Some(f.connect().await)
                };
                f.speak(SECOND / 5 + 7);
                let request = f.stop("one", &session);
                let release = f.release(&request);
                let upgrade = match &mut peer {
                    Some(peer) => {
                        peer.audio(3).await;
                        tick(QUIET).await;
                        peer.expect(peer.last_request()).await;
                        None
                    }
                    None => Some(f.provider.accept().await),
                };
                if case == "failed" {
                    peer.as_mut().unwrap().failure("fixture_failed").await;
                } else {
                    let last = Duration::from_millis(100);
                    match &mut peer {
                        Some(peer) => {
                            let nearly = LIVE_DRAIN_TIMEOUT - QUIET - last;
                            assert_eq!(peer.attend(nearly).await, []);
                        }
                        None => tick(UPGRADE_TIMEOUT - last).await,
                    }
                    assert_eq!(f.states("one"), ["transcribing"], "{case}");
                    tick(Duration::from_millis(100)).await;
                }
                let result = release.await.unwrap().unwrap();
                drop(upgrade);
                assert!(f.heard() == pcm(&speech(SECOND / 5 + 7)));
                assert_eq!(f.helper.counts(), (1, 1, 1));
                assert_eq!(result.transcript.text, "otra sustituto");
                assert_eq!(
                    result.transcript.fallback_from.as_deref(),
                    Some(HOSTED.as_str())
                );
                // Both protocols fill up the third chunk.
                let sent = match case {
                    "never connected" => "nova-3-live timeout 0 -".into(),
                    "silent" => format!("nova-3-live timeout {} -", 3 * CHUNK),
                    _ => format!("nova-3-live failed {} -", 3 * CHUNK),
                };
                f.check_usage(&result.transcript.id, Some(sent), 1);
                f.check_delivered(&request, &result);
                assert_eq!(f.states("one"), FINISHED);
                assert!(f.shown().is_empty());
                heard_no_more(peer, case).await;
            });
        }
    }
}

// Keep: text whose key was replaced before the dictation ended is not kept, live or not.
#[test]
fn a_key_changed_after_the_live_text_still_selects_the_local_model() {
    run(async {
        let f = Local::new(Protocol::Binary);
        let session = f.start("one").await.unwrap();
        let mut peer = f.connect().await;
        f.speak(SECOND);
        let request = f.stop("one", &session);
        peer.audio(10).await;
        finish(&mut peer, 0, "una muestra").await;
        settle().await;
        assert_eq!(f.states("one"), ["transcribing"]);
        f.save_key("invented-key-other");
        let result = f.release(&request).await.unwrap().unwrap();
        // The provider did its work, whether Echo may use it or not.
        f.check_local(&request, &result, &[SECOND], Some(("succeeded", SECOND)));
        assert_eq!(f.states("one"), FINISHED);
    });
}

#[test]
fn a_provider_that_answers_leaves_the_local_model_out_and_drops_the_audio() {
    for protocol in PROTOCOLS {
        run(async {
            let f = Local::new(protocol);
            f.store.reset_calls();
            let (request, result) = f.dictate("one", "una muestra").await;
            let record = &result.transcript;
            assert_eq!(record.text, "una sustituto");
            assert_eq!(record.provider_id, HOSTED.as_str());
            assert_eq!(record.provider_model.as_deref(), Some("nova-3-live"));
            assert_eq!((&record.fallback_from, &record.error_code), (&None, &None));
            assert!(record.duration_ms > 0);
            f.check_delivered(&request, &result);
            let sent = format!("nova-3-live succeeded {SECOND} -");
            f.check_usage(&result.transcript.id, Some(sent), 0);
            let usage = saved_usage(&f.db(), &result.transcript.id);
            assert_eq!(usage, ("complete unknown".into(), vec![]));
            assert_eq!(f.helper.counts(), (0, 0, 0));
            assert_eq!(f.states("one"), ["transcribing", "completed"]);
            assert_eq!(f.store.calls(), ["construct", "read"]);
        });
    }
}

// Keep: a recording that misses a part, that was taken from the user or that has no words is not
// the provider's failure, and an unreadable store says nothing about the key.
#[test]
fn what_is_not_a_failure_of_the_provider_never_starts_the_local_model() {
    use SttJobErrorCode::*;
    for (case, code) in [
        ("lost audio", InvalidAudio),
        ("lost audio after the switch", InvalidAudio),
        ("no words", InvalidAudio),
        ("unreadable store", CredentialUnavailable),
        ("canceled", JobCanceled),
        ("canceled after the switch", JobCanceled),
    ] {
        run(async {
            let f = Local::new(Protocol::Json);
            f.store.deny_reads(case == "unreadable store");
            let switched = case.ends_with("switch");
            let mut peer = None;
            let session = if switched {
                f.fails_while_recording("one").await
            } else {
                let session = f.start("one").await.unwrap();
                f.speak(SECOND);
                if case != "unreadable store" {
                    let mut open = f.connect().await;
                    open.audio(9).await;
                    peer = Some(open);
                }
                session
            };
            if case.starts_with("lost") {
                f.input.feed_samples(&f.capture, &vec![0.2; 12 * SECOND]);
            }
            if case.starts_with("canceled") {
                f.end(End::User, &session).await;
            }
            settle().await;
            let request = f.stop("one", &session);
            let release = f.release(&request);
            if case == "no words" {
                let peer = peer.as_mut().unwrap();
                peer.audio(1).await;
                finish(peer, 0, "").await;
            }
            let error = release.await.unwrap().unwrap_err();
            assert_eq!(error.code, code, "{case}");
            assert!(
                error.recovery.is_none() && error.fallback.is_none(),
                "{case}"
            );
            assert_eq!(f.helper.counts(), (0, 0, 0), "{case}");
            assert!(!f.states("one").contains(&FINISHED[2].into()), "{case}");
            let switches = f.states("one").contains(&FINISHED[1].into());
            assert_eq!(switches, switched, "{case}");
            assert_eq!(f.history(), 0);
            until(|| f.capture.snapshot().unwrap().artifact_count == 0).await;
            f.check_ended();
        });
    }
}

// Keep: the text of the local model that took over is corrected like any other. Its one request is
// saved beside the broken connection and the RUNs, and what the provider had shown was never sent.
#[test]
fn the_correction_of_a_text_that_took_over_is_saved_beside_both_kinds_of_speech() {
    use crate::services::polish::Ready;
    const EDIT: &str = "Todo lo que se dijo.";
    run(async {
        let f = Local::new(Protocol::Json);
        f.patch(json!({"languageMode": "dynamic", "favoriteLanguages": ["es", "en"]}));
        const SAID: &str = "todos dijimos lo que se escucha";
        *f.helper.words.lock().unwrap() = Some(SAID);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let ready = Ready::new(move |body| {
            count.fetch_add(1, Ordering::SeqCst);
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let expected = json!({"dictation": SAID}).to_string();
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
        peer.interim(
            0,
            "todo lo que el proveedor dice antes de fallar en esta prueba tan larga",
        )
        .await;
        until(|| !f.shown().is_empty()).await;
        peer.failure("fixture_failed").await;
        f.switches("one").await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let request = f.stop("one", &session);
        let result = f.release(&request).await.unwrap().unwrap();
        assert!(result.transcript.text == EDIT, "not the corrected text");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let id = &result.transcript.id;
        assert_eq!(
            saved_corrections(&f.db(), id),
            local_corrections("cleanup.fast", &["final final succeeded"])
        );
        let runs = vec![format!("{LOCAL_MODEL_Q8} fallback succeeded {SECOND}")];
        assert_eq!(
            saved_usage(&f.db(), id),
            ("complete attempted".into(), runs)
        );
        let sent = saved_requests(&f.db(), id);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("nova-3-live stream failed "));
        f.check_delivered(&request, &result);
    });
}

// Keep: a recording without speech gives the local model nothing to do, so no engine opens.
#[test]
fn a_silent_recording_whose_provider_failed_reports_that_it_was_silent() {
    run(async {
        let f = Local::new(Protocol::Json);
        let session = f.start("one").await.unwrap();
        f.input.feed_samples(&f.capture, &vec![0.0; SECOND]);
        let mut peer = f.connect().await;
        peer.failure("fixture_failed").await;
        f.switches("one").await;
        let request = f.stop("one", &session);
        let error = f.release(&request).await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::InvalidAudio);
        assert_eq!(f.helper.counts(), (0, 0, 0));
        assert_eq!(
            f.states("one"),
            ["transcribing", "fallback_pending", "failed"]
        );
        assert_eq!(f.history(), 0);
        f.check_ended();
    });
}

#[test]
fn an_interruption_after_the_switch_cancels_without_a_local_run() {
    run(async {
        let f = Local::new(Protocol::Json);
        let session = f.fails_while_recording("one").await;
        f.input
            .notify(&f.capture, [cpal::ErrorKind::DeviceNotAvailable]);
        assert_eq!(f.capture.snapshot().unwrap().phase, CapturePhase::Idle);
        settle().await;
        let stop = StopCapture {
            owner: owner("overlay"),
            intent_id: "one".into(),
            session_id: session,
        };
        assert!(f.capture.stop(stop).is_err());
        assert_eq!((f.helper.counts(), f.history()), ((0, 0, 0), 0));
        f.check_ended();
    });
}

/// A dictation in its local run, which waits until the sender is dropped.
async fn in_its_local_run(
    f: &Local,
) -> (
    TranscribeArtifactRequest,
    tokio::task::JoinHandle<Outcome>,
    std::sync::mpsc::Sender<()>,
) {
    let (go, hold) = std::sync::mpsc::channel();
    *f.helper.hold.lock().unwrap() = Some(hold);
    let session = f.fails_while_recording("one").await;
    let request = f.stop("one", &session);
    let release = f.release(&request);
    until(|| f.helper.counts().1 == 1).await;
    (request, release, go)
}

// Keep: from the switch on, the text is delivered like any finished dictation, so the next
// recording neither ends the local run nor withdraws its paste.
#[test]
fn a_newer_recording_leaves_the_local_run_and_its_delivery_alone() {
    for after in [false, true] {
        run(async {
            let f = Local::new(Protocol::Json);
            let (request, release, go) = in_its_local_run(&f).await;
            if !after {
                f.end(End::Next, "").await;
            }
            drop(go);
            let result = release.await.unwrap().unwrap();
            assert!(f.heard() == pcm(&speech(SECOND)));
            if after {
                f.end(End::Next, "").await;
            }
            assert_eq!(f.states("one"), FINISHED);
            let proof = Fixture::proof(&request, &result);
            let text = &result.transcript.text;
            let claim = f
                .jobs()
                .claim_delivery("overlay", &proof, text, (true, true));
            assert!(claim.is_some_and(|claim| claim.live()), "{after}");
            assert_eq!(f.history(), 1);
        });
    }
}

#[test]
fn an_end_during_the_local_run_saves_and_keeps_nothing() {
    for how in [End::User, End::Overlay, End::Quit] {
        run(async {
            let f = Local::new(Protocol::Json);
            let (request, release, go) = in_its_local_run(&f).await;
            f.end(how, &request.session_id).await;
            let error = release.await.unwrap().unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{how:?}");
            drop(go);
            until(|| f.dictations().entries.lock().unwrap().is_empty()).await;
            assert_eq!((f.helper.counts(), f.history()), ((1, 1, 0), 0));
        });
    }
}

// Keep: only a local run that failed offers a retry, once, and the provider stays out of it.
#[test]
fn a_failed_local_run_offers_one_retry_and_a_missing_model_none() {
    run(async {
        let f = Local::new(Protocol::Json);
        *f.helper.fail_run.lock().unwrap() = Some(0);
        let session = f.fails_while_recording("one").await;
        let request = f.stop("one", &session);
        let error = f.release(&request).await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(error.fallback, Some(Failure::Failed));
        let offer = error.recovery.expect("a retry");
        assert!(offer.fallback && (1..=60_000).contains(&offer.expires_in_ms));
        assert_eq!(f.capture.snapshot().unwrap().artifact_count, 1);
        f.store.reset_calls();
        let result = f.retry(&request, &offer.token).await.unwrap().unwrap();
        assert_eq!(f.helper.counts(), (2, 2, 1));
        assert!(f.heard() == [pcm(&speech(SECOND)), pcm(&speech(SECOND))].concat());
        assert_eq!(result.transcript.provider_id, "local");
        let saved = saved_requests(&f.db(), &result.transcript.id);
        assert_eq!(saved.len(), 1);
        assert!(saved[0].starts_with("nova-3-live stream failed "));
        let run = |outcome| format!("{LOCAL_MODEL_Q8} fallback {outcome} {SECOND}");
        let runs = vec![run("failed"), run("succeeded")];
        let usage = saved_usage(&f.db(), &result.transcript.id);
        assert_eq!(usage, ("complete unknown".into(), runs));
        f.check_delivered(&request, &result);
        assert!(f.store.calls().is_empty(), "the retry read a key");
        let again = f.retry(&request, &offer.token).await.unwrap_err();
        assert_eq!(again.code, SttJobErrorCode::InvalidJob);
    });
    run(async {
        let f = Local::new(Protocol::Json);
        f.helper.missing.store(true, Ordering::SeqCst);
        let session = f.fails_while_recording("one").await;
        let request = f.stop("one", &session);
        let error = f.release(&request).await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::LocalFailed);
        assert_eq!(error.fallback, Some(Failure::Unavailable));
        assert_eq!((error.recovery, f.history()), (None, 0));
        f.check_ended();
    });
}

// Keep: with Debug log on, the local run of a live dictation leaves one line of closed words that
// says so. The log facade accepts one logger per process, so this runs in a child process.
#[test]
fn the_fallback_record_of_a_live_dictation_says_live() {
    const CHILD: &str = "ECHO_TEST_LIVE_FALLBACK_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let status = crate::test_support::clear_child_environment(&mut command)
            .env(CHILD, "1")
            .args([
                "--exact",
                "commands::stt::segments::tests::live_fallback::the_fallback_record_of_a_live_dictation_says_live",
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
    for debug in [false, true] {
        run(async {
            let f = Local::new(Protocol::Json);
            f.patch(json!({"debugLoggingEnabled": debug}));
            RECORDS.0.lock().unwrap().clear();
            let session = f.start("one").await.unwrap();
            let mut peer = f.connect().await;
            f.speak(SECOND);
            peer.interim(0, "una muestra").await;
            f.shows("una sustituto").await;
            peer.failure("fixture_failed").await;
            f.switches("one").await;
            let request = f.stop("one", &session);
            f.release(&request).await.unwrap().unwrap();
            let lines = RECORDS.0.lock().unwrap().clone();
            let private = ["muestra", "sustituto", "local-", KEY];
            for line in &lines {
                assert!(!private.iter().any(|word| line.contains(word)));
            }
            let fallback = lines.iter().filter(|line| line.contains("hosted_fallback"));
            let expected = format!(
                "hosted_fallback mode=live hosted={} local={LOCAL_MODEL_Q8} trigger=request_failed outcome=completed",
                HOSTED.as_str()
            );
            let expected = debug.then_some(&expected);
            assert_eq!(fallback.collect::<Vec<_>>(), Vec::from_iter(expected));
        });
    }
}

// Keep: the local model stands in for a provider that failed. A recording that nobody confirmed
// never had one, so it may not become a dictation that way either.
#[test]
fn a_recording_that_nobody_confirms_never_reaches_the_local_model() {
    for end in ["repeat", "overflow", "drain"] {
        run(async {
            let f = Local::new(Protocol::Json);
            f.store.reset_calls();
            if end == "repeat" {
                let session = f.press("one").await;
                f.speak(SECOND);
                f.assert_withheld("one").await;
                f.retire("one", &session).unwrap();
                tick(Duration::from_secs(20)).await;
                f.assert_withheld("one").await;
            } else {
                end_unconfirmed(&f, end == "overflow").await;
            }
            assert_eq!(f.helper.counts(), (0, 0, 0), "{end}");
            assert_eq!(f.history(), 0);
            f.check_ended();
        });
    }
}
