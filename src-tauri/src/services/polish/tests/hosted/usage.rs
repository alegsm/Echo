//! What is noted of a hosted model that also gets the drafts of a recording. Only tests ask for
//! that. Every provider here is a mock.
use super::*;
use crate::services::dictation::usage::CorrectionStarts;
use crate::storage::CorrectionRequest;
use CorrectionPurpose::{Final, Preview};

const MODELS: [(fn() -> Fixture, HostedModel); 3] = [
    (Fixture::gpt, Gpt),
    (Fixture::haiku, Haiku),
    (Fixture::luna, Luna),
];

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
    usage: &RecordingUsage,
    asked: Asked<'_>,
) -> Option<Edit> {
    let mut evaluation = Evaluation::new(Some(ready), None);
    evaluation.measure_live(usage, asked.purpose);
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
    for (fixture, model) in MODELS {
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
            let f = fixture();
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
                block_on(ask(&ready, f.job(), &usage.clone(), asked)).map(|edit| edit.text)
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
    for ((fixture, _), purpose) in MODELS
        .into_iter()
        .flat_map(|model| [(model, Preview), (model, Final)])
    {
        for case in ["too short", "off", "fence", "last fence", "no key", "busy"] {
            let f = fixture();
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
            assert!(block_on(ask(&ready, job, &usage, asked)).is_none());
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
    for (fixture, model) in MODELS {
        let f = fixture();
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
                assert!(ask(&ready, f.job(), &usage, plain(Preview)).await.is_none());
            }
            let mut dropped = Box::pin(ask(&ready, f.job(), &usage, plain(Preview)));
            while calls.load(SeqCst) < 7 {
                poll_fn(|cx| {
                    assert!(dropped.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                tokio::task::yield_now().await;
            }
            drop(dropped);
            let edit = ask(&ready, f.job(), &usage, plain(Final)).await;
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
    for ((fixture, model), answered) in MODELS
        .into_iter()
        .flat_map(|model| [(model, false), (model, true)])
    {
        let f = Arc::new(fixture());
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
            assert!(block_on(ask(&ready, job, &usage, plain(purpose))).is_none());
        }
        let end = if answered { "succeeded" } else { "canceled" };
        let expected = vec![(Preview, end, report([None; 4]))];
        assert_eq!(told(&usage, model), (expected, false), "{model:?}");
        assert_eq!(calls.load(SeqCst), 1);
    }
}

// Keep: measuring decides about nothing. A draft beyond the limit, a second final text and a request
// for another timing are lost, and are still sent and used like any other.
#[test]
fn a_request_that_is_not_noted_is_still_sent_and_used() {
    for (fixture, model) in MODELS {
        let f = fixture();
        let calls = Arc::new(AtomicUsize::new(0));
        f.reply(TEXT, EDIT, calls.clone());
        let ready = f.polish.ready().unwrap();
        let usage = RecordingUsage::default();
        let send = |purpose| {
            let edit = block_on(ask(&ready, f.job(), &usage, plain(purpose)));
            assert_eq!(edit.unwrap().text, EDIT);
        };
        (0..120).for_each(|_| send(Preview));
        assert!(!told(&usage, model).1);
        send(Preview);
        assert!(told(&usage, model).1);
        send(Final);
        send(Final);
        let mut evaluation = Evaluation::new(Some(&ready), None);
        evaluation.measure(&usage);
        let (language, low) = (Language::English, Instructions::Low);
        let work = ready.evaluate_for(TEXT, vec![], language, &low, f.job(), &mut evaluation);
        assert_eq!(block_on(work).unwrap().text, EDIT);
        assert_eq!(calls.load(SeqCst), 124);
        let (sent, lost) = told(&usage, model);
        assert_eq!((sent.len(), lost), (121, true));
        let finals = sent.iter().filter(|(purpose, ..)| *purpose == Final);
        assert_eq!(finals.count(), 1);
    }
}
