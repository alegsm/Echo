//! One dictation through the app with a hosted correction that is slow, stalled, skipped or off.
//! The model is a mock, and the user must get their text once whatever it does.
use super::super::live_confirmation::Slow;
use super::*;
use crate::providers::keys::KeyAddress;
use crate::services::{
    credentials::polish::fixture_saved,
    dictation::hosted_wait::{HOSTED_TIMEOUT, HOSTED_WARNING},
    dictation::live::tests::harness::{run, tick},
    polish::{Action, HostedFixture, HostedModel, Polish},
};

const SPOKEN: &str = "we all heard sample today";
const REPLACED: &str = "we all heard replaced today";
const EDIT: &str = "We all heard replaced today.";

/// The text in History and in the one delivery, and what the overlay is told about the correction. With
/// a `tail` it may show the text before the delivery, from there on.
fn check(
    f: &Fixture,
    request: &TranscribeArtifactRequest,
    result: &TranscribeArtifactResult,
    text: &str,
    notice: Option<&str>,
    correction: &str,
    tail: Option<usize>,
) {
    assert_eq!(result.transcript.text, text);
    let storage = f.app.state::<EchoStorage>();
    let saved = storage.get_transcript(&result.transcript.id).unwrap();
    assert_eq!(saved.unwrap().record.text, text);
    assert_eq!(f.history(), 1);
    assert_eq!(
        saved_usage(&f.db, &result.transcript.id),
        (format!("complete {correction}"), vec![])
    );
    // The recording of `dictate` is one second long. The correction adds no speech.
    let sent = "gpt-transcribe segment succeeded 16000";
    assert_eq!(saved_requests(&f.db, &result.transcript.id), [sent]);
    // The field is absent, not null, when there is nothing to tell.
    let told = json!(result).get("correctionNotice").cloned();
    assert_eq!(told, notice.map(|notice| json!(notice)));
    // With a notice comes the activation that can still end it. Each case here has it as its first.
    let activation = json!(result).get("correctionActivation").cloned();
    assert_eq!(activation, notice.map(|_| json!(1)));
    let shown = json!(result).get("hostedFinal").cloned();
    let expected = tail.map(|tail| json!({ "activation": 1, "tailStart": tail }));
    assert_eq!(shown, expected);
    f.check_one_delivery(request, result);
}

// Keep: a model may need seconds for its answer, and that answer still replaces the text in History
// and in the one paste. So does the answer to a text of more than 4,096 bytes, which goes out whole.
#[test]
fn an_edit_that_takes_more_than_a_second_is_saved_and_delivered_once() {
    let long: &str = "we all heard them "
        .repeat(228)
        .trim_end()
        .to_owned()
        .leak();
    assert_eq!(long.len(), 4103);
    let long_edit: &str = format!("{long}.").leak();
    // One word more, which takes four bytes and two UTF-16 units.
    let marked: &str = format!("🎧 {long}").leak();
    let marked_edit: &str = format!("{marked}.").leak();
    tauri::async_runtime::block_on(async {
        // The overlay shows the last 768 words of 912 and of 913.
        for (spoken, replaced, edit, delay, tail) in [
            (SPOKEN, REPLACED, EDIT, Duration::from_millis(1_200), 0),
            (long, long, long_edit, Duration::ZERO, 648),
            (marked, marked, marked_edit, Duration::ZERO, 651),
        ] {
            let f = Fixture::new(words(spoken));
            let hosted = HostedFixture::gpt();
            let calls = Arc::new(AtomicUsize::new(0));
            hosted.reply_after(delay, replaced, edit, calls.clone());
            f.allow_groq_correction(&hosted);
            let (request, result) = f.dictate("first").await;
            let result = result.unwrap();
            check(&f, &request, &result, edit, None, "attempted", Some(tail));
            // This reply says nothing about its usage.
            assert_eq!(
                saved_corrections(&f.db, &result.transcript.id),
                [
                    "attempted complete",
                    "groq openai/gpt-oss-20b final final succeeded possible",
                ]
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    });
}

// Keep: a stalled correction holds the text for thirty seconds at most, and turning it off ends the
// wait at once. The stalled work is still blocked when the user has their text, and a cancelled
// dictation has no text to give.
#[test]
fn a_stalled_correction_gives_the_replaced_text_once_or_nothing_after_a_cancel() {
    for stall in ["lookup", "transport"] {
        for end in ["timeout", "off", "cancel"] {
            run(async {
                let case = format!("{stall}, {end}");
                let f = Fixture::new(words(SPOKEN));
                let hosted = HostedFixture::gpt();
                let (entered, looking) = std::sync::mpsc::channel();
                let (release, paused) = std::sync::mpsc::channel::<()>();
                if stall == "lookup" {
                    hosted.store.pause_after_read(move || {
                        entered.send(()).unwrap();
                        let _ = paused.recv_timeout(Duration::from_secs(10));
                    });
                }
                let calls = Arc::new(AtomicUsize::new(0));
                let count = calls.clone();
                hosted.polish.mock_transport(Arc::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Box::pin(std::future::pending())
                }));
                f.allow_groq_correction(&hosted);
                let slow = Slow::of(&f.overlay);
                let request = f.record("first").await;
                let (app, sent) = (f.app.handle().clone(), request.clone());
                let running =
                    tokio::spawn(async move { execute(&app, &owner("overlay"), sent).await });
                if stall == "lookup" {
                    wait_until(|| looking.try_recv().is_ok()).await;
                } else {
                    wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
                }
                // Nobody is slow before anything was sent to them.
                let own = ("first", &*request.session_id);
                let warned = json!({ "final": { "company": "groq", "activation": 1 } });
                let told = [warned, json!({})];
                let told = if stall == "transport" { &told[..] } else { &[] };
                // Only the test moves the clock, so nothing but the limit can end the wait here.
                tick(HOSTED_WARNING).await;
                // Another thread tells the overlay. A wait that ends first would never show.
                slow.check(own, &told[..told.len() / 2], &case).await;
                tick(HOSTED_TIMEOUT - HOSTED_WARNING - Duration::from_millis(1)).await;
                assert!(!running.is_finished(), "{case} ended early");
                if end == "off" {
                    hosted.off();
                } else if end == "cancel" {
                    let dictations = f.app.state::<CaptureDictations>();
                    assert!(dictations.cancel_session("first", None).is_some());
                } else {
                    tick(Duration::from_millis(1)).await;
                }
                let result = running.await.unwrap();
                slow.check(own, told, &case).await;
                // An unclaimed delivery keeps the registry busy, whatever transcript it is for.
                let idle = f.app.state::<TranscriptionJobs>().idle_sequence(&[]);
                assert_eq!(idle.is_some(), end == "cancel", "{case}");
                if end == "cancel" {
                    assert_eq!(result.unwrap_err().code, SttJobErrorCode::JobCanceled);
                    assert_eq!(f.history(), 0);
                    let db = rusqlite::Connection::open(&f.db).unwrap();
                    let all = "SELECT count(*) FROM transcript_usage";
                    let rows: usize = db.query_row(all, [], |row| row.get(0)).unwrap();
                    assert_eq!(rows, 0, "{case}");
                } else {
                    let notice = (end == "timeout").then_some("timeout");
                    let sent = stall == "transport";
                    let state = if sent { "attempted" } else { "unknown" };
                    let result = result.unwrap();
                    check(&f, &request, &result, REPLACED, notice, state, None);
                    let ended = if end == "off" { "canceled" } else { "timeout" };
                    let row = format!("groq openai/gpt-oss-20b final final {ended} possible");
                    let expected = if sent {
                        vec!["attempted complete".to_owned(), row]
                    } else {
                        vec!["unknown unmeasured".to_owned()]
                    };
                    let saved = saved_corrections(&f.db, &result.transcript.id);
                    assert_eq!(saved, expected, "{case}");
                }
                let _ = release.send(());
                let expected = usize::from(stall == "transport");
                assert_eq!(calls.load(Ordering::SeqCst), expected, "{case}");
            });
        }
    }
}

// Keep: a text that is over the limit after Replacements, or whose escaped answer would be, is
// delivered whole and at once, and the user hears why it was not corrected. A recording that starts
// while the instructions cannot be read is not corrected either.
#[test]
fn a_text_that_is_too_long_is_delivered_unchanged_with_a_notice() {
    tauri::async_runtime::block_on(async {
        // As spoken, each of them is short enough.
        let long = "we all heard sample today "
            .repeat(293)
            .trim_end()
            .to_owned();
        let quoted = format!("{SPOKEN} {}", "\"".repeat(4075));
        let replaced = |text: &str| text.replace(SPOKEN, REPLACED);
        assert!(long.len() < 8176 && replaced(&long).len() > 8176);
        let escaped = |text: &str| json!({ "dictation": text }).to_string().len();
        assert_eq!(
            [&quoted, &replaced(&quoted)].map(|t| escaped(t)),
            [8192, 8194]
        );
        for (spoken, text, notice) in [
            (long.as_str(), replaced(&long), Some("skipped")),
            (quoted.as_str(), replaced(&quoted), Some("skipped")),
            (SPOKEN, REPLACED.to_owned(), None),
        ] {
            let f = Fixture::new(words(spoken));
            let hosted = HostedFixture::gpt();
            hosted.polish.mock_transport(Arc::new(|_| panic!("sent")));
            f.allow_groq_correction(&hosted);
            if notice.is_none() {
                let db = rusqlite::Connection::open(&f.db).unwrap();
                db.execute_batch("DELETE FROM polish_preferences").unwrap();
            }
            let (request, result) = f.dictate("first").await;
            let result = result.unwrap();
            check(&f, &request, &result, &text, notice, "skipped", None);
            // No request is saved with the entry.
            let saved = saved_corrections(&f.db, &result.transcript.id);
            assert_eq!(saved, ["skipped complete"]);
            assert!(hosted.store.calls().is_empty());
        }
    });
}

// Keep: a dictation with AI Correction off owes it nothing. It ends while the correction service
// is blocked, although a slow model was in use just before, and turning a model on again during the
// recording does not reach it.
#[test]
fn a_dictation_that_starts_with_correction_off_never_waits_for_it() {
    for (spoken, text) in [
        (SPOKEN, REPLACED),
        ("we all heard them today", "we all heard them today"),
    ] {
        for reactivated in [false, true] {
            let f = Fixture::new(words(spoken));
            let hosted = HostedFixture::gpt();
            hosted.polish.mock_transport(Arc::new(|_| panic!("sent")));
            f.allow_groq_correction(&hosted);
            hosted.off();
            hosted.store.reset_calls();
            let mut finished = None;
            if reactivated {
                let request = tauri::async_runtime::block_on(f.record("first"));
                hosted.switch();
                hosted.store.reset_calls();
                hosted.polish.while_locked(|| {
                    let result = tauri::async_runtime::block_on(f.execute(&request));
                    finished = Some((request, result));
                });
            } else {
                hosted.polish.while_locked(|| {
                    finished = Some(tauri::async_runtime::block_on(f.dictate("first")));
                });
            }
            let (request, result) = finished.unwrap();
            check(&f, &request, &result.unwrap(), text, None, "disabled", None);
            assert!(hosted.store.calls().is_empty());
        }
    }
}

// Keep: whatever a hosted model answers, the entry says what was asked of it, and what the provider
// counted stays when the text is of no use. The text is delivered once and the speech stays complete.
#[test]
fn each_hosted_model_leaves_one_correction_with_the_entry_whatever_it_answers() {
    use HostedModel::{Gpt, Haiku, Luna};
    let models = [
        (
            Gpt,
            KeyAddress::GroqSpeech,
            "groq openai/gpt-oss-20b",
            json!({"prompt_tokens": 36, "completion_tokens": 16,
                "prompt_tokens_details": {"cached_tokens": 4}}),
            vec![
                "cached_input_tokens 4 reported",
                "input_tokens 36 reported",
                "output_tokens 16 reported",
            ],
        ),
        (
            Haiku,
            KeyAddress::Anthropic,
            "anthropic claude-haiku-5-5",
            json!({"input_tokens": 36, "output_tokens": 16, "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 0}),
            vec![
                "billable_output_tokens 16 inferred",
                "cache_write_tokens 0 reported",
                "cached_input_tokens 40 reported",
                "input_tokens 36 reported",
                "output_tokens 16 reported",
            ],
        ),
        (
            Luna,
            KeyAddress::OpenAi,
            "openai gpt-6-luna",
            json!({"input_tokens": 36, "output_tokens": 16,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 9}}),
            vec![
                "billable_output_tokens 16 inferred",
                "cached_input_tokens 0 reported",
                "input_tokens 36 reported",
                "output_tokens 16 reported",
            ],
        ),
    ];
    tauri::async_runtime::block_on(async {
        for (model, address, dispatch, usage, counted) in models {
            for (case, answer, text, outcome) in [
                ("edit", Some(EDIT), EDIT, "succeeded"),
                ("same text", Some(REPLACED), REPLACED, "succeeded"),
                (
                    "lost Replacement",
                    Some("We all heard."),
                    REPLACED,
                    "failed",
                ),
                ("refused key", None, REPLACED, "failed"),
            ] {
                // An answer that changes nothing counts as much as an edit.
                let accepted = (outcome == "succeeded").then_some(0);
                let case = format!("{model:?} {case}");
                let f = Fixture::new(words(SPOKEN));
                let folder = f._root.path().to_owned();
                let polish = Polish::new(folder, f.models.engine.clone(), |_| {});
                let credentials = f.app.state::<CredentialService>();
                credentials.polish.bind(&polish);
                f.app.manage(polish.clone());
                let calls = Arc::new(AtomicUsize::new(0));
                let (count, usage) = (calls.clone(), usage.clone());
                polish.mock_transport(Arc::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    let content = json!({"dictation": answer}).to_string();
                    let mut reply = match model {
                        Gpt => json!({"choices": [{"finish_reason": "stop", "message": {
                            "role": "assistant", "content": content}}]}),
                        Haiku => json!({"type": "message", "role": "assistant",
                            "stop_reason": "end_turn",
                            "content": [{"type": "text", "text": content}]}),
                        Luna => json!({"object": "response", "status": "completed", "output": [{
                            "type": "message", "role": "assistant", "status": "completed",
                            "content": [{"type": "output_text", "text": content}]}]}),
                    };
                    reply["usage"] = usage.clone();
                    let status = match answer {
                        Some(_) => reqwest::StatusCode::OK,
                        None => reqwest::StatusCode::UNAUTHORIZED,
                    };
                    let reply = vec![reply.to_string().into_bytes().into()];
                    Box::pin(async move { Ok((status, reply)) })
                }));
                let storage = f.app.state::<EchoStorage>();
                let row = fixture_saved(&credentials, &storage, &f.models.engine, address);
                let status = json!(polish.request(Action::Read, "").unwrap());
                let generation = status["generation"].as_str().unwrap();
                polish
                    .use_hosted(&credentials, &storage, model, generation, row)
                    .unwrap();

                let (request, result) = f.dictate("first").await;
                let result = result.unwrap();
                check(&f, &request, &result, text, None, "attempted", accepted);
                let mut expected = vec![
                    "attempted complete".to_owned(),
                    format!("{dispatch} final final {outcome} possible"),
                ];
                // The body of a refusal is not read.
                if answer.is_some() {
                    expected.extend(counted.iter().map(|unit| unit.to_string()));
                }
                let saved = saved_corrections(&f.db, &result.transcript.id);
                assert_eq!(saved, expected, "{case}");
                assert_eq!(calls.load(Ordering::SeqCst), 1, "{case}");
                // A refused key ends the permission, and the request was made all the same.
                assert_eq!(polish.ready().is_some(), answer.is_some(), "{case}");
            }
        }
    });
}
