//! What a permission for the drafts of a recording covers and how long, and what is noted of a
//! hosted model that gets them. Every provider here is a mock.
use super::*;
use crate::services::dictation::usage::CorrectionStarts;
use crate::storage::{CorrectionRequest, PolishPreferences, Strength};
use CorrectionPurpose::{Final, Preview};

const MODELS: [HostedModel; 3] = [Gpt, Haiku, Luna];

/// Each request in `usage`, in the order in which they started, and whether any is lost.
type Told = (
    Vec<(CorrectionPurpose, &'static str, CorrectionReport)>,
    bool,
);

/// What `usage` says about its corrections, all of which went to `model` beside drafts.
fn told(usage: &RecordingUsage, model: HostedModel) -> Told {
    let record = transcript("id", "2026-01-01T00:00:00Z");
    let known = usage.snapshot(&record, false, None);
    assert!(known.is_valid(&record, false));
    let sent = known.corrections.iter().map(|sent| {
        let CorrectionRequest::HostedLive(to, purpose) = sent.request else {
            panic!("another request");
        };
        assert_eq!(to, model);
        (purpose, sent.outcome, sent.reported)
    });
    let UsageCorrection::Attempted { lost } = known.correction else {
        panic!("no correction");
    };
    (sent.collect(), lost)
}

/// A finished answer of `model` that says nothing about its usage.
fn uncounted(model: HostedModel) -> Bytes {
    let reply = route_answer(Route::Hosted(model), EDIT);
    let mut reply: Value = serde_json::from_slice(&reply).unwrap();
    reply.as_object_mut().unwrap().remove("usage");
    reply.to_string().into()
}

struct Asked<'a> {
    text: &'a str,
    writes: Vec<Range<usize>>,
    language: Language,
    purpose: CorrectionPurpose,
}

fn plain(purpose: CorrectionPurpose) -> Asked<'static> {
    Asked {
        text: TEXT,
        writes: vec![],
        language: Language::English,
        purpose,
    }
}

async fn ask(
    ready: &Arc<Ready>,
    job: Dispatch<'_>,
    usage: Option<&RecordingUsage>,
    asked: Asked<'_>,
) -> Option<Edit> {
    let mut evaluation = Evaluation::new(Some(ready), None);
    if asked.purpose == Preview {
        evaluation.preview();
    }
    if let Some(usage) = usage {
        evaluation.measure(usage);
    }
    let low = Instructions::Low;
    let Asked {
        text,
        writes,
        language,
        ..
    } = asked;
    let work = ready.evaluate_for(text, writes, language, &low, job, &mut evaluation);
    work.await
}

// Keep: every request to a hosted model is noted once with its own counts, also when its answer lost
// a Replacement or nobody uses it. Drafts alone add no final request, and the final text adds one.
#[test]
fn every_draft_and_the_final_text_are_noted_once() {
    for model in MODELS {
        for (language, text, place) in [
            (Language::English, TEXT, 9..22),
            (
                Language::Spanish,
                "vamos a la oficina mañana temprano",
                11..18,
            ),
            (
                Language::Mixed,
                "we visit la oficina mañana temprano",
                12..19,
            ),
        ] {
            let f = Fixture::live(model);
            let ready = f.polish.ready().unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            f.polish.mock_transport(Arc::new(move |_| {
                let call = count.fetch_add(1, SeqCst) as u64;
                // The second draft loses its Replacement.
                let edit = if call == 1 { "lost" } else { text };
                let route = Route::Hosted(model);
                let reply = route_answer(route, &format!("{edit}!"));
                let mut reply: Value = serde_json::from_slice(&reply).unwrap();
                let counts = [json!(36 + call), json!(0), json!(null), json!(call)];
                reply["usage"] = spent(model, counts);
                Box::pin(async move { Ok((StatusCode::OK, vec![reply.to_string().into()])) })
            }));
            let usage = RecordingUsage::default();
            let send = |purpose| {
                let writes = vec![place.clone()];
                let asked = Asked {
                    text,
                    writes,
                    language,
                    purpose,
                };
                block_on(ask(&ready, f.job(), Some(&usage), asked)).map(|edit| edit.text)
            };
            let counted = |n: u64| report([Some(36 + n), Some(0), None, Some(n)]);
            let mut expected = vec![
                (Preview, "succeeded", counted(0)),
                (Preview, "failed", counted(1)),
                (Preview, "succeeded", counted(2)),
            ];
            let edit = Some(format!("{text}!"));
            assert_eq!(send(Preview), edit);
            assert_eq!(send(Preview), None);
            // Newer words replace this draft, so its answer is dropped.
            drop(send(Preview));
            assert_eq!(told(&usage, model), (expected.clone(), false), "{model:?}");
            assert_eq!(send(Final), edit);
            expected.push((Final, "succeeded", counted(3)));
            assert_eq!(told(&usage, model), (expected, false), "{model:?}");
            assert_eq!(calls.load(SeqCst), 4);
        }
    }
}

// Keep: only a request that the HTTP client got is noted, for a draft as for the final text. A check,
// a permission or a key that stops it before that leaves nothing, and neither does a key check.
#[test]
fn a_draft_that_is_never_sent_is_not_noted() {
    for (model, purpose) in MODELS
        .into_iter()
        .flat_map(|model| [(model, Preview), (model, Final)])
    {
        for case in ["too short", "off", "fence", "last fence", "no key", "busy"] {
            let f = Fixture::live(model);
            f.polish.mock_transport(Arc::new(|_| panic!("sent")));
            let ready = f.polish.ready().unwrap();
            let (release, paused) = std::sync::mpsc::channel::<()>();
            let (entered, looking) = std::sync::mpsc::channel();
            let mut busy = None;
            match case {
                "off" => f.off(),
                "no key" => f.store.deny_reads(true),
                "busy" => {
                    f.store.pause_after_read(move || {
                        entered.send(()).unwrap();
                        let _ = paused.recv_timeout(Duration::from_secs(5));
                    });
                    let (ready, job) = (ready.clone(), f.job());
                    busy = Some(tauri::async_runtime::spawn(async move {
                        ready.correct_for(TEXT, vec![], Some("en"), job).await
                    }));
                    looking.recv_timeout(Duration::from_secs(3)).unwrap();
                }
                _ => {}
            }
            let usage = RecordingUsage::default();
            let asked = Asked {
                text: if case == "too short" {
                    "we visit"
                } else {
                    TEXT
                },
                ..plain(purpose)
            };
            let fence = |check: &dyn Fn() -> bool| {
                let refused = match case {
                    "fence" => true,
                    "last fence" => !f.store.calls().is_empty(),
                    _ => false,
                };
                !refused && check()
            };
            let job = Dispatch {
                markers: Some(f.markers()),
                fence: &fence,
            };
            assert!(block_on(ask(&ready, job, Some(&usage), asked)).is_none());
            let record = transcript("id", "2026-01-01T00:00:00Z");
            let known = usage.snapshot(&record, false, None);
            assert_eq!(known.started, CorrectionStarts::Nothing, "{case}");
            assert_eq!(known.correction, UsageCorrection::Unknown, "{case}");
            assert!(known.corrections.is_empty(), "{case}");
            let looked = matches!(case, "last fence" | "no key" | "busy");
            assert_eq!(!f.store.calls().is_empty(), looked, "{case}");
            if let Some(busy) = busy {
                // Ends the other request before it could be sent.
                f.off();
                release.send(()).unwrap();
                assert!(block_on(busy).unwrap().is_none());
            }
        }
    }
}

// Keep: a draft without an answer ends as what stopped it, and holds up neither the next draft nor
// the final text.
#[test]
fn a_draft_without_an_answer_says_what_ended_it() {
    for model in MODELS {
        let f = Fixture::live(model);
        let ready = f.polish.ready().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        f.polish.mock_transport(Arc::new(move |_| {
            let call = count.fetch_add(1, SeqCst);
            Box::pin(async move {
                match call {
                    0 => Err(()),
                    1 => Ok((StatusCode::TOO_MANY_REQUESTS, vec![])),
                    2 => Ok((StatusCode::OK, vec![Bytes::from_static(b"{")])),
                    3 => Ok((StatusCode::OK, vec![hosted_transport::BROKEN.into()])),
                    4 => Ok((StatusCode::OK, vec![hosted_transport::STALLED.into()])),
                    7 => Ok((StatusCode::OK, vec![uncounted(model)])),
                    _ => pending().await,
                }
            })
        }));
        let usage = RecordingUsage::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            // The first four fail at once, and the others wait until their time is up.
            for _ in 0..6 {
                let draft = ask(&ready, f.job(), Some(&usage), plain(Preview));
                assert!(draft.await.is_none());
            }
            let mut dropped = Box::pin(ask(&ready, f.job(), Some(&usage), plain(Preview)));
            while calls.load(SeqCst) < 7 {
                poll_fn(|cx| {
                    assert!(dropped.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                tokio::task::yield_now().await;
            }
            drop(dropped);
            let edit = ask(&ready, f.job(), Some(&usage), plain(Final)).await;
            assert_eq!(edit.unwrap().text, EDIT);
        });
        let ends = [
            "failed", "failed", "failed", "failed", "timeout", "timeout", "canceled",
        ];
        let mut expected: Vec<_> = (ends.into_iter())
            .map(|end| (Preview, end, report([None; 4])))
            .collect();
        expected.push((Final, "succeeded", report([None; 4])));
        assert_eq!(told(&usage, model), (expected, false), "{model:?}");
    }
}

// Keep: an answer stays the outcome of its draft, and a request without one is canceled, when the
// user turns the model off meanwhile. Nothing is sent after that.
#[test]
fn a_model_that_is_turned_off_leaves_the_draft_it_got() {
    for (model, answered) in MODELS
        .into_iter()
        .flat_map(|model| [(model, false), (model, true)])
    {
        let f = Arc::new(Fixture::live(model));
        let ready = f.polish.ready().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (count, own) = (calls.clone(), Arc::downgrade(&f));
        f.polish.mock_transport(Arc::new(move |_| {
            count.fetch_add(1, SeqCst);
            let f = own.upgrade().unwrap();
            Box::pin(async move {
                if !answered {
                    f.off();
                    return pending().await;
                }
                Ok((StatusCode::OK, vec![uncounted(model)]))
            })
        }));
        let usage = RecordingUsage::default();
        // Echo asks the fence once more after an answer that came at once.
        let fence = |check: &dyn Fn() -> bool| {
            let record = transcript("id", "2026-01-01T00:00:00Z");
            let known = usage.snapshot(&record, false, None);
            let ended = known.corrections.first().map(|sent| sent.outcome);
            if ended == Some("succeeded") && f.polish.ready().is_some() {
                f.off();
            }
            check()
        };
        for purpose in [Preview, Final] {
            let job = Dispatch {
                markers: Some(f.markers()),
                fence: &fence,
            };
            assert!(block_on(ask(&ready, job, Some(&usage), plain(purpose))).is_none());
        }
        let end = if answered { "succeeded" } else { "canceled" };
        let expected = vec![(Preview, end, report([None; 4]))];
        assert_eq!(told(&usage, model), (expected, false), "{model:?}");
        assert_eq!(calls.load(SeqCst), 1);
    }
}

// Keep: measuring decides about nothing. A draft beyond the limit and a second final text are lost,
// and are still sent and used like any other. So are a draft and a final text that nobody measures.
#[test]
fn a_request_that_is_not_noted_is_still_sent_and_used() {
    for model in MODELS {
        let f = Fixture::live(model);
        let calls = Arc::new(AtomicUsize::new(0));
        f.reply(TEXT, EDIT, calls.clone());
        let ready = f.polish.ready().unwrap();
        let usage = RecordingUsage::default();
        let send = |purpose, usage| {
            let edit = block_on(ask(&ready, f.job(), usage, plain(purpose)));
            assert_eq!(edit.unwrap().text, EDIT);
        };
        (0..120).for_each(|_| send(Preview, Some(&usage)));
        send(Preview, None);
        send(Final, None);
        assert!(!told(&usage, model).1);
        send(Preview, Some(&usage));
        assert!(told(&usage, model).1);
        send(Final, Some(&usage));
        send(Final, Some(&usage));
        assert_eq!(calls.load(SeqCst), 125);
        let (sent, lost) = told(&usage, model);
        assert_eq!((sent.len(), lost), (121, true));
        let finals = sent.iter().filter(|(purpose, ..)| *purpose == Final);
        assert_eq!(finals.count(), 1);
    }
}

/// Every request in `usage`, in the order in which they started.
fn requests(usage: &RecordingUsage) -> Vec<CorrectionRequest> {
    let record = transcript("id", "2026-01-01T00:00:00Z");
    let known = usage.snapshot(&record, false, None);
    known.corrections.iter().map(|sent| sent.request).collect()
}

// Keep: the user allows drafts apart from the final text, and that alone decides whether a draft is
// sent and how a request is noted. Whether anybody measures changes nothing.
#[test]
fn only_a_permission_for_drafts_sends_one() {
    use CorrectionRequest::{Hosted, HostedLive};
    for model in MODELS {
        for (live, measured) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("{model:?} live {live} measured {measured}");
            let f = if live {
                Fixture::live(model)
            } else {
                let f = Fixture::new(destination(model).1);
                f.activate(model);
                f
            };
            let calls = Arc::new(AtomicUsize::new(0));
            f.reply(TEXT, EDIT, calls.clone());
            let ready = f.polish.ready().unwrap();
            // The second recording has no draft before its final text.
            for drafts in [2, 0] {
                let usage = RecordingUsage::default();
                let send = |purpose| {
                    let ledger = measured.then_some(&usage);
                    let edit = block_on(ask(&ready, f.job(), ledger, plain(purpose)));
                    assert_eq!(edit.expect(&case).text, EDIT);
                };
                for _ in 0..drafts {
                    if live {
                        send(Preview);
                    } else {
                        f.refuses_a_draft(&ready, &case);
                    }
                }
                send(Final);
                let mut expected = if live {
                    let mut all = vec![HostedLive(model, Preview); drafts];
                    all.push(HostedLive(model, Final));
                    all
                } else {
                    vec![Hosted(model)]
                };
                assert_eq!(calls.swap(0, SeqCst), expected.len(), "{case}");
                if !measured {
                    expected.clear();
                }
                assert_eq!(requests(&usage), expected, "{case}");
            }
            assert!(Arc::ptr_eq(&ready, &f.polish.ready().unwrap()), "{case}");
        }
    }
}

// Keep: a permission covers what the user agreed to when they gave it. New instructions do not
// widen it, a refused request leaves it alone, and only another Use or another key replaces it.
#[test]
fn only_another_use_changes_what_a_permission_covers() {
    use crate::services::credentials::polish::Action::{Inspect, Replace};
    for (address, model) in ITEMS {
        let f = Fixture::new(address);
        let bodies = Arc::new(Mutex::new(vec![]));
        let log = bodies.clone();
        f.polish.mock_transport(Arc::new(move |request| {
            let body = request.body().unwrap().as_bytes().unwrap().to_vec();
            log.lock().unwrap().push(body);
            let reply = route_answer(Route::Hosted(model), EDIT);
            Box::pin(async move { Ok((StatusCode::OK, vec![reply.into()])) })
        }));
        let starts = || {
            let saved = || Instructions::selected(f.db.polish_preferences().unwrap());
            Correction::at_start(&f.polish, saved).unwrap()
        };
        let send = |correction: &Correction, purpose| {
            let mut evaluation = Evaluation::new(Some(&correction.ready), None);
            if purpose == Preview {
                evaluation.preview();
            }
            let edit = block_on(correction.ready.evaluate_for(
                TEXT,
                vec![],
                Language::English,
                &correction.instructions,
                f.job(),
                &mut evaluation,
            ));
            assert_eq!(edit.unwrap().text, EDIT);
            bodies.lock().unwrap().pop().unwrap()
        };
        let asked = |instructions: &Instructions| {
            let route = Route::Hosted(model);
            wire::request(route, TEXT, Language::English, instructions).unwrap()
        };
        let grant = || {
            let shown = json!(f.status());
            assert_eq!(shown["hosted"]["active"], true);
            shown["hosted"]["grantId"].as_str().unwrap().to_owned()
        };
        const BOTH: (bool, bool) = (true, true);
        let ask_live = |generation: &str, row: &str, (final_text, drafts)| {
            let consent = LiveConsent { final_text, drafts };
            let proof = (generation, row.to_owned());
            f.polish
                .use_hosted_live(&f.credentials, &f.db, model, proof, consent)
                .map(drop)
        };
        let ask_final = |generation: &str, row: &str| {
            f.polish
                .use_hosted(&f.credentials, &f.db, model, generation, row.into())
                .map(drop)
        };
        // Neither Use may do anything for these proofs.
        let replayed = |generation: &str, row: &str, error: &'static str| {
            let shown = json!(f.status());
            let events = f.events.lock().unwrap().len();
            assert_eq!(ask_live(generation, row, BOTH), Err(error), "{address:?}");
            assert_eq!(ask_final(generation, row), Err(error), "{address:?}");
            assert_eq!(json!(f.status()), shown, "{address:?}");
            assert_eq!(f.events.lock().unwrap().len(), events, "{address:?}");
        };

        let row = f.generation.clone();
        let unused = f.status().generation;
        let first = f.activate(model);
        let first_id = grant();
        let used = f.status().generation;
        let before = starts();
        let medium = PolishPreferences {
            revision: 0,
            strength: Strength::Medium,
            custom: None,
        };
        (f.polish.save_preferences(&f.db, medium, &used, None)).unwrap();
        let after = starts();
        let now = f.status().generation;
        assert_ne!(now, used);
        for (generation, row) in [(&unused, &row), (&used, &row), (&now, &now)] {
            replayed(generation, row, "stale_generation");
        }
        let recording = f.gate.admit(None).unwrap();
        replayed(&now, &row, "busy");
        drop(recording);
        // Everything but the consent is right here, as the Use below shows.
        for consent in [(true, false), (false, true), (false, false)] {
            assert_eq!(ask_live(&now, &row, consent), Err("invalid_request"));
        }
        assert_eq!((grant(), f.status().generation), (first_id.clone(), now));
        for correction in [&before, &after] {
            assert!(Arc::ptr_eq(&correction.ready, &first));
            f.refuses_a_draft(&correction.ready, "after a replay");
        }
        assert_eq!(send(&before, Final), asked(&Instructions::Low));
        assert_eq!(send(&after, Final), asked(&Instructions::Medium));

        // The same key and model, and now with drafts. What started before gets none of it.
        let mut ids = vec![first_id];
        let mut last = first;
        let mut use_again = |live: bool, row: &str| {
            let generation = f.status().generation;
            f.events.lock().unwrap().clear();
            if live {
                ask_live(&generation, row, BOTH).unwrap();
            } else {
                ask_final(&generation, row).unwrap();
            }
            assert_eq!(*f.events.lock().unwrap(), [json!(f.status())]);
            let next = f.polish.ready().unwrap();
            assert_eq!(
                next.activation(),
                last.activation().map(|serial| serial + 1)
            );
            let id = grant();
            assert!(!ids.contains(&id));
            ids.push(id);
            f.refuses_all(&last, "replaced");
            last = next.clone();
            replayed(&generation, row, "stale_generation");
            next
        };
        for _ in 0..2 {
            use_again(true, &row);
            let live = starts();
            assert_eq!(send(&live, Preview), asked(&Instructions::Medium));
            assert_eq!(send(&live, Final), asked(&Instructions::Medium));
        }
        let again = use_again(false, &row);
        f.refuses_a_draft(&again, "used again");
        f.refuses_all(&before.ready, "before the second Use");

        // Another key needs a Use of its own, and that one covers only what it asks for.
        use_again(true, &row);
        let live = f.polish.ready().unwrap();
        let authority = &f.credentials.polish;
        let provider = model.provider();
        let current = || {
            let entries = json!(authority.snapshot().unwrap())["entries"].clone();
            let mut rows = entries.as_array().unwrap().iter();
            let row = rows.find(|row| row["provider"] == json!(provider));
            row.unwrap()["generation"].as_str().unwrap().to_owned()
        };
        for action in [Inspect, Replace("fixture-next".into()), Inspect] {
            let job = authority.begin(&f.gate, provider, &current(), action);
            let done = f
                .credentials
                .run_polish(&f.db, &f.gate, job.unwrap(), |_| {});
            assert!(done.unwrap().succeeded());
        }
        assert!(json!(f.status())["hosted"].is_null());
        f.refuses_all(&live, "another key");
        replayed(&f.status().generation, &row, "stale_generation");
        assert!(f.polish.ready().is_none());
        let next = use_again(false, &current());
        f.refuses_a_draft(&next, "another key");
        assert_eq!(send(&starts(), Final), asked(&Instructions::Medium));
        assert!(bodies.lock().unwrap().is_empty());
    }
}

// Keep: whatever ends a permission for drafts ends it for the final text too, wherever a request is
// by then. What was sent stays noted, its text is not used, and a refusal that comes late says
// nothing about a permission that the user gave since.
#[test]
fn a_permission_that_ends_takes_its_drafts_along_and_spares_the_next_one() {
    for (address, model) in ITEMS {
        for moment in [
            "lookup",
            "transport",
            "refusal",
            "answer",
            "before the paste",
        ] {
            for end in ["off", "revoke", "used again", "live again", "closed"] {
                let case = format!("{address:?} {moment}, {end}");
                let f = Arc::new(Fixture::new(address));
                let old = f.activate_live(model);
                let own = Arc::downgrade(&f);
                let act = move || {
                    let f = own.upgrade().unwrap();
                    let shown = json!(f.status());
                    let generation = shown["generation"].as_str().unwrap();
                    let id = shown["hosted"]["grantId"].as_str().unwrap();
                    match end {
                        "off" => drop(f.polish.request(Action::Off, generation).unwrap()),
                        "revoke" => drop(f.polish.revoke_hosted(generation, id).unwrap()),
                        "used again" => drop(f.activate(model)),
                        "live again" => drop(f.activate_live(model)),
                        _ => f.polish.close(),
                    }
                };
                let calls = Arc::new(AtomicUsize::new(0));
                let (count, ends) = (calls.clone(), act.clone());
                f.polish.mock_transport(Arc::new(move |_| {
                    let first = count.fetch_add(1, SeqCst) == 0;
                    if first && matches!(moment, "transport" | "refusal") {
                        ends();
                    }
                    Box::pin(async move {
                        match moment {
                            "transport" if first => pending().await,
                            "refusal" if first => Ok((StatusCode::UNAUTHORIZED, vec![])),
                            _ => Ok((StatusCode::OK, vec![uncounted(model)])),
                        }
                    })
                }));
                if moment == "lookup" {
                    f.store.pause_after_read(act.clone());
                }
                let usage = RecordingUsage::default();
                // Echo asks the fence once more after an answer that came at once.
                let fence = |check: &dyn Fn() -> bool| {
                    let sent = noted_as(&usage);
                    if moment == "answer" && sent == Some("succeeded") && !old.revoked() {
                        act();
                    }
                    check()
                };
                let job = Dispatch {
                    markers: Some(f.markers()),
                    fence: &fence,
                };
                let edit = block_on(ask(&old, job, Some(&usage), plain(Preview)));
                if moment == "before the paste" {
                    let edit = edit.expect(&case);
                    assert_eq!(edit.text(), EDIT, "{case}");
                    act();
                    assert!(edit.into_live_text().is_none(), "{case}");
                } else {
                    assert!(edit.is_none(), "{case}");
                }
                let sent = match moment {
                    "lookup" => None,
                    "transport" => Some("canceled"),
                    "refusal" => Some("failed"),
                    _ => Some("succeeded"),
                };
                assert_eq!(noted_as(&usage), sent, "{case}");
                let sent = usize::from(sent.is_some());
                // Neither the next draft nor the final text of that recording goes out.
                if end == "closed" {
                    assert!(f.polish.ready().is_none(), "{case}");
                    for purpose in [Preview, Final] {
                        let late = ask(&old, f.job(), Some(&usage), plain(purpose));
                        assert!(block_on(late).is_none(), "{case}");
                    }
                } else {
                    f.refuses_all(&old, &case);
                }
                assert_eq!(calls.load(SeqCst), sent, "{case}");
                let Some(next) = f.polish.ready() else {
                    assert!(!end.ends_with("again"), "{case}");
                    continue;
                };
                assert!(end.ends_with("again"), "{case}");
                let live = end == "live again";
                if !live {
                    f.refuses_a_draft(&next, &case);
                }
                let usage = RecordingUsage::default();
                let send = || block_on(ask(&next, f.job(), Some(&usage), plain(Final)));
                let mut edit = send();
                // The old lookup keeps the only slot until its thread is done.
                let until = std::time::Instant::now() + Duration::from_secs(3);
                while moment == "lookup" && edit.is_none() && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(1));
                    edit = send();
                }
                let text = edit.and_then(Edit::into_live_text);
                assert_eq!(text.as_deref(), Some(EDIT), "{case}");
                let request = if live {
                    CorrectionRequest::HostedLive(model, Final)
                } else {
                    CorrectionRequest::Hosted(model)
                };
                assert_eq!(requests(&usage), [request], "{case}");
                assert_eq!(calls.load(SeqCst), sent + 1, "{case}");
            }
        }
    }
}

// Keep: the overlay names the company that is slow, and never one that Echo has not asked yet. So the
// ten seconds run from the request, and the thirty from before the key is read. Whatever ends the
// request takes the warning back.
#[test]
fn a_correction_is_slow_ten_seconds_after_its_request_and_until_it_ends() {
    use crate::services::dictation::hosted_wait::{fixture::Told, SlowCorrection, Waiting};
    use crate::services::dictation::live::tests::harness::{run, settle, tick};
    const MOMENT: Duration = Duration::from_millis(1);
    const LOOKUP: Duration = Duration::from_secs(4);
    let company = |model| match model {
        Gpt => KeyProvider::Groq,
        Haiku => KeyProvider::Anthropic,
        Luna => KeyProvider::OpenAi,
    };
    for (model, purpose) in MODELS
        .into_iter()
        .flat_map(|model| [(model, Preview), (model, Final)])
    {
        for end in ["answer", "timeout", "body", "drop", "off", "superseded"] {
            let case = format!("{model:?} {purpose:?} {end}");
            let f = Fixture::live(model);
            let (answer, answered) = tokio::sync::oneshot::channel::<()>();
            let answered = Mutex::new(Some(answered));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            f.polish.mock_transport(Arc::new(move |_| {
                count.fetch_add(1, SeqCst);
                let answered = answered.lock().unwrap().take().unwrap();
                Box::pin(async move {
                    if end == "body" {
                        return Ok((StatusCode::OK, vec![hosted_transport::STALLED.into()]));
                    }
                    answered.await.map_err(|_| ())?;
                    Ok((StatusCode::OK, vec![uncounted(model)]))
                })
            }));
            let (entered, looking) = std::sync::mpsc::channel();
            let (release, paused) = std::sync::mpsc::channel::<()>();
            f.store.pause_after_read(move || {
                entered.send(()).unwrap();
                let _ = paused.recv_timeout(Duration::from_secs(10));
            });
            let ready = f.polish.ready().unwrap();
            let activation = ready.activation().unwrap();
            let slow = SlowCorrection {
                company: company(model),
                activation,
            };
            let slow = vec![match purpose {
                Preview => Waiting::Draft(slow),
                Final => Waiting::Final(slow),
            }];
            let overlay = Told::default();
            let mut usage = RecordingUsage::default();
            usage.waits = overlay.waits.clone();
            let noted = usage.clone();
            run(async {
                let (newer, overtaken) = tokio::sync::oneshot::channel::<()>();
                let job = f.job();
                let work = tokio::spawn(async move {
                    let mut evaluation = Evaluation::new(Some(&ready), None);
                    if purpose == Preview {
                        evaluation.preview();
                    }
                    evaluation.measure(&usage);
                    if end == "superseded" {
                        evaluation.warn_until(async { drop(overtaken.await) });
                    }
                    let (language, low) = (Language::English, Instructions::Low);
                    let sent = (TEXT, vec![], language, &low, job);
                    let (text, writes, language, low, job) = sent;
                    let work =
                        ready.evaluate_for(text, writes, language, low, job, &mut evaluation);
                    let edit = work.await.map(|edit| edit.text);
                    (edit, evaluation.notice())
                });
                settle().await;
                looking.recv_timeout(Duration::from_secs(3)).unwrap();
                tick(LOOKUP).await;
                drop(release);
                while calls.load(SeqCst) == 0 {
                    tokio::task::spawn_blocking(std::thread::yield_now)
                        .await
                        .unwrap();
                }
                tick(HOSTED_WARNING - MOMENT).await;
                assert!(overlay.all().is_empty(), "{case}");
                tick(MOMENT).await;
                assert_eq!(overlay.all(), std::slice::from_ref(&slow), "{case}");
                let rest = HOSTED_TIMEOUT - LOOKUP - HOSTED_WARNING;
                let (edit, notice) = match end {
                    "answer" => {
                        tick(rest - MOMENT).await;
                        answer.send(()).unwrap();
                        work.await.unwrap()
                    }
                    "timeout" | "body" => {
                        tick(rest - MOMENT).await;
                        assert!(!work.is_finished(), "{case}");
                        tick(MOMENT).await;
                        work.await.unwrap()
                    }
                    "drop" => {
                        work.abort();
                        assert!(work.await.unwrap_err().is_cancelled());
                        (None, None)
                    }
                    "off" => {
                        f.off();
                        work.await.unwrap()
                    }
                    _ => {
                        newer.send(()).unwrap();
                        tick(MOMENT).await;
                        assert_eq!(overlay.all().len(), 2, "{case}");
                        assert!(!work.is_finished(), "{case}: the request was ended");
                        answer.send(()).unwrap();
                        work.await.unwrap()
                    }
                };
                let is_answered = matches!(end, "answer" | "superseded");
                assert_eq!(edit.as_deref(), is_answered.then_some(EDIT), "{case}");
                let is_late = matches!(end, "timeout" | "body");
                assert_eq!(notice, is_late.then_some(Notice::Timeout), "{case}");
                assert_eq!(overlay.all(), [slow, vec![]], "{case}");
            });
            let outcome = match end {
                "answer" | "superseded" => "succeeded",
                "timeout" | "body" => "timeout",
                _ => "canceled",
            };
            let expected = vec![(purpose, outcome, report([None; 4]))];
            assert_eq!(told(&noted, model), (expected, false), "{case}");
            assert_eq!(calls.load(SeqCst), 1, "{case}");
        }
    }
}
