//! What a hosted correction may take, spend and wait for, and what the user is told when that ends
//! it. Every provider here is a mock.
use super::super::super::Notice;
use super::*;

const MODELS: [fn() -> Fixture; 3] = [Fixture::gpt, Fixture::haiku, Fixture::luna];

/// Runs with virtual time, so three seconds cost nothing and an exact limit can be asserted.
fn with_paused_time<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(work)
}

/// Exactly `bytes` bytes that start with five words and go on with `unit`.
fn filled(unit: &str, bytes: usize) -> String {
    let mut text = String::from("we visit la oficina today ");
    while text.len() + unit.len() <= bytes {
        text.push_str(unit);
    }
    let rest = bytes - text.len();
    text.push_str(&"x".repeat(rest));
    assert_eq!(text.len(), bytes);
    text
}

/// Texts of `bytes` bytes that JSON does not have to escape.
fn plain_texts(bytes: usize) -> [String; 5] {
    let repeated = |unit: &str| {
        let mut text = unit.repeat(bytes / unit.len());
        text.push_str(&"x".repeat(bytes - text.len()));
        text
    };
    [
        repeated("then we can all go there again "),
        repeated("mañana vamos otra vez al año próximo "),
        filled("and mañana we go otra vez ", bytes),
        filled("ñ", bytes),
        filled("👩‍💻", bytes),
    ]
}

/// The same, and two texts in which almost every byte needs an escape.
fn long_texts(bytes: usize) -> impl Iterator<Item = String> {
    let escaped = ["\"", "\\"].map(|unit| filled(unit, bytes));
    plain_texts(bytes).into_iter().chain(escaped)
}

/// Texts of one byte over `bytes` that a cut at `bytes` would split inside their last character.
fn split_texts(bytes: usize) -> [String; 2] {
    ["ñ", "👩"].map(|last| {
        let text = filled("ñ", bytes + 1 - last.len()) + last;
        assert!(text.len() == bytes + 1 && !text.is_char_boundary(bytes));
        text
    })
}

/// The bytes that an answer with the same text has, which is also what the model reads.
fn escaped(text: &str) -> usize {
    json!({ "dictation": text }).to_string().len()
}

/// Answers with the text it got and an exclamation mark, `delay` after the request.
fn echo_after(f: &Fixture, delay: Duration) -> Arc<Mutex<Vec<Value>>> {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    f.polish.mock_transport(Arc::new(move |request| {
        let body = request.body().unwrap().as_bytes().unwrap();
        assert!(body.len() <= 32 * 1024, "{} bytes", body.len());
        let body: Value = serde_json::from_slice(body).unwrap();
        let said: Value = serde_json::from_str(parts(&body).1).unwrap();
        let edit = format!("{}!", said["dictation"].as_str().unwrap());
        let route = ROUTES.into_iter().find(|route| body["model"] == route.id());
        let reply = route_answer(route.unwrap(), &edit);
        log.lock().unwrap().push(body);
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok((StatusCode::OK, vec![reply.into()]))
        })
    }));
    sent
}

async fn attempt(
    f: &Fixture,
    ready: &Arc<Ready>,
    text: &str,
    evaluation: &mut Evaluation<'_>,
) -> Option<Edit> {
    let (language, low) = (Language::English, Instructions::Low);
    let ready = ready.evaluate_for(text, vec![], language, &low, f.job(), evaluation);
    ready.await
}

// Keep: a normal spoken paragraph is longer than what the local models can take, and a provider may
// need more than a second for it. The whole text is sent once and the whole reply is used.
#[test]
fn every_hosted_model_corrects_long_text_with_a_reply_that_takes_seconds() {
    for fixture in MODELS {
        let texts = [398, 4096, 4097].into_iter().flat_map(long_texts);
        for text in texts.chain(split_texts(4096)).chain(plain_texts(8176)) {
            let f = fixture();
            let sent = echo_after(&f, Duration::from_millis(2_900));
            let ready = f.polish.ready().unwrap();
            let mut evaluation = Evaluation::new(Some(&ready), None);
            let edit = with_paused_time(attempt(&f, &ready, &text, &mut evaluation));
            // Compared as a flag, so that a failure does not print kilobytes.
            let whole = edit.is_some_and(|edit| edit.text == format!("{text}!"));
            assert!(whole, "{} bytes, {} escaped", text.len(), escaped(&text));
            assert_eq!(evaluation.notice(), None);
            assert_eq!(sent.lock().unwrap().len(), 1);
        }
    }
}

// Keep: Echo never sends a part of a text. One byte over the limit skips the whole text before the
// key is read, also when the limit falls inside a character.
#[test]
fn one_byte_over_the_limit_sends_nothing_and_says_so() {
    for fixture in MODELS {
        for text in long_texts(8177).chain(split_texts(8176)) {
            let f = fixture();
            f.polish.mock_transport(Arc::new(|_| panic!("sent")));
            let ready = f.polish.ready().unwrap();
            let mut evaluation = Evaluation::new(Some(&ready), None);
            assert!(block_on(attempt(&f, &ready, &text, &mut evaluation)).is_none());
            assert!(evaluation.status == Status::Skipped(Skip::TooLong));
            assert_eq!(evaluation.notice(), Some(Notice::Skipped));
            assert!(f.store.calls().is_empty());
        }
    }
}

// Keep: a cap below the text cuts the answer, and a needless one lets a model that runs away cost
// more. The caps follow from the text as the answer has to escape it.
#[test]
fn the_output_cap_follows_the_escaped_text_between_fixed_ends() {
    let quotes = filled("\"", 4096);
    for (text, escaped, [gpt, haiku, luna]) in [
        (TEXT.to_owned(), 49, [512, 256, 144]),
        (filled("ñ", 398), 414, [833, 465, 465]),
        (filled("ñ", 4096), 4112, [5140, 4626, 4626]),
        (quotes, 8182, [10_226, 9204, 9204]),
        (filled("\\", 4097), 8184, [10_230, 9207, 9207]),
        // The longest text that is sent, and the longest answer that still gets its eighth.
        (filled("ñ", 8176), 8192, [10_240, 9216, 9216]),
        (filled("\\", 4101), 8192, [10_240, 9216, 9216]),
        // Only a text of up to 4,096 bytes is sent with a cap that leaves less than that.
        (
            format!("a b c d {}", "\"".repeat(4088)),
            8200,
            [10_240, 9216, 9216],
        ),
    ] {
        assert_eq!(self::escaped(&text), escaped);
        for (model, field, cap) in [
            (Gpt, "max_completion_tokens", gpt),
            (Haiku, "max_tokens", haiku),
            (Luna, "max_output_tokens", luna),
        ] {
            let route = Route::Hosted(model);
            let body = wire::serialize(route, &text, Language::Mixed, &Instructions::Low);
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body[field], cap, "{model:?} {escaped}");
            assert!(cap > escaped);
        }
        for route in [Route::Onivo, Route::S1] {
            let body = wire::serialize(route, &text, Language::English, &Instructions::Low);
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["max_tokens"], 144);
        }
    }
}

// Keep: a text over 4,096 bytes is sent only when the output cap has room for its whole escaped
// answer and an eighth more. A shorter one is sent whatever it escapes to. Both fit beside the
// longest Custom text. One byte more of text, of answer or of request is skipped for its own reason.
// Its key is not read, nothing is noted as sent, and the model stays permitted.
#[test]
fn the_longest_text_and_answer_fit_beside_the_longest_custom_instructions() {
    let longest = format!("{}x", "\"".repeat(custom_capacity() / 2));
    assert_eq!(custom_size(&longest), custom_capacity());
    let language = Language::Bilingual;
    for (fixture, model) in MODELS.into_iter().zip([Gpt, Haiku, Luna]) {
        let text = filled("\\", 4096);
        let empty = Instructions::Custom("".into());
        let used = wire::serialize(Route::Hosted(model), &text, language, &empty).len();
        let spare = 32 * 1024 - used;
        let (answer, budget) = (filled("\\", 4101), Some("request_budget"));
        let short = format!("a b c d {}", "\"".repeat(4088));
        assert_eq!((answer.len(), escaped(&answer)), (4101, 8192));
        assert_eq!((short.len(), escaped(&short)), (4096, 8200));
        for (text, custom, skipped) in [
            (text.clone(), longest.clone(), None),
            (filled("\\", 4097), longest.clone(), None),
            (filled("ñ", 8176), longest.clone(), None),
            (filled("ñ", 8177), longest.clone(), Some("too_long")),
            (answer.clone(), longest.clone(), None),
            (format!("{answer}x"), longest.clone(), budget),
            (short.clone(), longest.clone(), None),
            (format!("{short}x"), longest.clone(), budget),
            (filled("\"", 8176), longest.clone(), budget),
            (filled("\"", 8177), longest.clone(), Some("too_long")),
            // No Custom text that can be saved is this long. It fills the request to its limit.
            (text.clone(), "x".repeat(spare), None),
            (text, "x".repeat(spare + 1), budget),
        ] {
            let f = fixture();
            let sent = echo_after(&f, Duration::ZERO);
            let ready = f.polish.ready().unwrap();
            let (sink, records) = diagnostic_sink();
            let usage = RecordingUsage::default();
            let mut evaluation = Evaluation::new(Some(&ready), Some(&sink));
            evaluation.measure(&usage);
            let instructions = Instructions::Custom(custom.clone().into());
            let edit = with_paused_time(ready.evaluate_for(
                &text,
                vec![],
                language,
                &instructions,
                f.job(),
                &mut evaluation,
            ));
            let fits = skipped.is_none();
            assert_eq!(
                edit.map(|e| e.text == format!("{text}!")),
                fits.then_some(true)
            );
            assert_eq!(evaluation.notice(), (!fits).then_some(Notice::Skipped));
            drop(evaluation);
            let (stage, outcome) = if fits {
                ("transport_invoked", "accepted")
            } else {
                ("not_started", "skipped")
            };
            records.expect(printed(model), stage, outcome, skipped.unwrap_or("none"));
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), usize::from(fits));
            assert_eq!(noted(&usage).is_some(), fits);
            assert!(sent.iter().all(|body| parts(body).0.contains(&custom)));
            assert_eq!(f.store.calls().is_empty(), !fits);
            assert!(Arc::ptr_eq(&ready, &f.polish.ready().unwrap()));
        }
    }
}

// Keep: a reply is read up to its limit, whole or in pieces, and one byte more drops all of it.
#[test]
fn a_reply_is_used_up_to_sixty_four_kib_and_never_in_part() {
    const LIMIT: usize = 64 * 1024;
    for model in [Gpt, Haiku, Luna] {
        let route = Route::Hosted(model);
        for (bytes, fits) in [(LIMIT, true), (LIMIT + 1, false)] {
            for piece in [LIMIT + 1, 1000] {
                let f = match model {
                    Gpt => Fixture::gpt(),
                    Haiku => Fixture::haiku(),
                    Luna => Fixture::luna(),
                };
                let mut reply = route_answer(route, EDIT);
                reply.resize(bytes, b' ');
                assert_eq!(wire::reply(route, &reply).0.is_ok(), fits);
                f.polish.mock_transport(Arc::new(move |_| {
                    let chunks = reply.chunks(piece).map(Bytes::copy_from_slice).collect();
                    Box::pin(async move { Ok((StatusCode::OK, chunks)) })
                }));
                let ready = f.polish.ready().unwrap();
                let mut evaluation = Evaluation::new(Some(&ready), None);
                let edit = block_on(attempt(&f, &ready, TEXT, &mut evaluation));
                assert_eq!(edit.map(|e| e.text), fits.then(|| EDIT.to_owned()));
                assert_eq!(evaluation.notice(), None);
            }
        }
    }
}

/// Polls `work` once. It must have to wait.
async fn starts(mut work: std::pin::Pin<&mut impl Future>) {
    poll_fn(|cx| {
        assert!(work.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

// Keep: the user waits three seconds at most, wherever the time goes, and nothing that comes later
// is sent or used. Switching the model off ends the wait at once and says nothing.
#[test]
fn stalled_work_ends_at_three_seconds_or_when_the_model_is_switched_off() {
    for fixture in MODELS {
        for stall in ["lookup", "transport", "first chunk", "later chunk"] {
            for off in [false, true] {
                let f = fixture();
                let (entered, looking) = std::sync::mpsc::channel();
                let (release, paused) = std::sync::mpsc::channel();
                if stall == "lookup" {
                    f.store.pause_after_read(move || {
                        entered.send(()).unwrap();
                        paused.recv_timeout(Duration::from_secs(5)).unwrap();
                    });
                }
                let calls = Arc::new(AtomicUsize::new(0));
                let count = calls.clone();
                // Its receiver goes with the transport, so a send fails once that has ended.
                let (late, answer) = tokio::sync::oneshot::channel::<()>();
                let answer = Mutex::new(Some(answer));
                f.polish.mock_transport(Arc::new(move |_| {
                    count.fetch_add(1, SeqCst);
                    let answer = answer.lock().unwrap().take();
                    Box::pin(async move {
                        let stalled = hosted_transport::STALLED.into();
                        let chunks = match stall {
                            "transport" => {
                                answer.unwrap().await.unwrap();
                                vec![]
                            }
                            "first chunk" => vec![stalled],
                            _ => vec![Bytes::from_static(b"{"), stalled],
                        };
                        Ok((StatusCode::OK, chunks))
                    })
                }));
                let ready = f.polish.ready().unwrap();
                let usage = RecordingUsage::default();
                let mut evaluation = Evaluation::new(Some(&ready), None);
                evaluation.measure(&usage);
                with_paused_time(async {
                    let start = Instant::now();
                    let mut work = std::pin::pin!(attempt(&f, &ready, TEXT, &mut evaluation));
                    starts(work.as_mut()).await;
                    if stall == "lookup" {
                        looking.recv_timeout(Duration::from_secs(3)).unwrap();
                    } else {
                        while calls.load(SeqCst) == 0 {
                            tokio::task::yield_now().await;
                            starts(work.as_mut()).await;
                        }
                    }
                    tokio::time::advance(Duration::from_millis(2_999)).await;
                    starts(work.as_mut()).await;
                    let waited = if off {
                        f.off();
                        2_999
                    } else {
                        tokio::time::advance(Duration::from_millis(1)).await;
                        3_000
                    };
                    assert!(work.await.is_none());
                    assert_eq!(start.elapsed(), Duration::from_millis(waited));
                    // The runtime waits for a late lookup before it ends, so what that starts
                    // counts below.
                    let _ = release.send(());
                });
                let (status, notice) = if off {
                    (Status::Revoked, None)
                } else {
                    (Status::Timeout, Some(Notice::Timeout))
                };
                assert!(evaluation.status == status, "{stall} {off}");
                assert_eq!(evaluation.notice(), notice, "{stall} {off}");
                // A lookup sends nothing, whoever gave up on it.
                let ended = if off { "canceled" } else { "timeout" };
                let sent = noted(&usage).map(|(_, outcome, reported)| (outcome, reported));
                let expected = (stall != "lookup").then_some((ended, report([None; 4])));
                assert_eq!(sent, expected, "{stall} {off}");
                assert_eq!(late.send(()).is_err(), stall != "lookup");
                assert_eq!(calls.load(SeqCst), usize::from(stall != "lookup"));
            }
        }
    }
}

/// Answers every request with what the returned reply holds by then.
fn answers(f: &Fixture) -> Arc<Mutex<Vec<u8>>> {
    let reply = Arc::new(Mutex::new(vec![]));
    let current = reply.clone();
    f.polish.mock_transport(Arc::new(move |_| {
        let reply = Bytes::from(current.lock().unwrap().clone());
        Box::pin(async move { Ok((StatusCode::OK, vec![reply])) })
    }));
    reply
}

/// A finished reply of `model` with `text` that says `usage` about itself.
fn counted_reply(model: HostedModel, text: &str, usage: Value) -> Value {
    let reply = route_answer(Route::Hosted(model), text);
    let mut reply: Value = serde_json::from_slice(&reply).unwrap();
    reply["usage"] = usage;
    reply
}

// Keep: each provider counts in its own way. A number that is missing or cannot be right is unknown,
// costs no other number and never turns into a zero, and none of them decides about the text.
#[test]
fn each_reported_number_stands_on_its_own_and_costs_no_edit() {
    const MOST: u64 = i64::MAX as u64;
    let whole = [Some(36), Some(4), Some(2), Some(16)];
    let mut rows: Vec<([Value; 4], [Option<u64>; 4])> = vec![
        (whole.map(|n| json!(n)), whole),
        ([0; 4].map(|n| json!(n)), [Some(0); 4]),
        ([MOST; 4].map(|n| json!(n)), [Some(MOST); 4]),
        ([(); 4].map(|()| json!(null)), [None; 4]),
    ];
    for wrong in [
        json!(null),
        json!(-1),
        json!(16.0),
        json!(1e30),
        json!("16"),
        json!(true),
        json!([16]),
        json!({"tokens":16}),
        json!(MOST + 1),
        json!(u64::MAX),
    ] {
        for field in 0..4 {
            let (mut said, mut known) = (whole.map(|n| json!(n)), whole);
            (said[field], known[field]) = (wrong.clone(), None);
            rows.push((said, known));
        }
    }
    for (fixture, model) in MODELS.into_iter().zip([Gpt, Haiku, Luna]) {
        let f = fixture();
        let ready = f.polish.ready().unwrap();
        let answer = answers(&f);
        let check = |reply: Vec<u8>, expected: [Option<u64>; 4], accepted: bool| {
            let case = format!("{model:?} {}", String::from_utf8_lossy(&reply));
            *answer.lock().unwrap() = reply;
            let usage = RecordingUsage::default();
            let mut evaluation = Evaluation::new(Some(&ready), None);
            evaluation.measure(&usage);
            let edit = block_on(attempt(&f, &ready, TEXT, &mut evaluation));
            assert_eq!(
                edit.map(|e| e.text),
                accepted.then(|| EDIT.into()),
                "{case}"
            );
            let ended = if accepted { "succeeded" } else { "failed" };
            let expected = Some((model, ended, report(expected)));
            assert_eq!(noted(&usage), expected, "{case}");
        };
        let own = |mut known: [Option<u64>; 4]| {
            // Only Anthropic counts what it writes to its cache.
            known[2] = known[2].filter(|_| model == Haiku);
            known
        };
        let reply = |said| counted_reply(model, EDIT, spent(model, said)).to_string();
        for (said, known) in &rows {
            check(reply(said.clone()).into(), own(*known), true);
        }
        // The cache of Anthropic is apart from its input. Elsewhere it is a part of the input.
        let above = [36, 37, 0, 16];
        let mut known = above.map(Some);
        known[1] = known[1].filter(|_| model == Haiku);
        check(reply(above.map(|n| json!(n))).into(), own(known), true);
        for nothing in [json!(null), json!([]), json!("36"), json!(36), json!({})] {
            let reply = counted_reply(model, EDIT, nothing).to_string();
            check(reply.into(), [None; 4], true);
        }
        // A reply that says a number twice is no reply that Echo can read.
        let twice = reply(whole.map(|n| json!(n))).replace(":16", ":16,\"output_tokens\":16");
        let twice = twice.replace("\"completion_tokens\"", "\"output_tokens\"");
        check(twice.into(), [None; 4], false);
    }
}

// Keep: the provider's answer is what the request came to. That Echo has no use for it, or may no
// longer use it, does not make it a request without an answer.
#[test]
fn an_answer_stays_the_outcome_when_its_edit_is_not_used() {
    for (fixture, model) in MODELS.into_iter().zip([Gpt, Haiku, Luna]) {
        for (text, end) in [(EDIT, ""), (TEXT, "")]
            .into_iter()
            .chain(["job", "off"].map(|end| (EDIT, end)))
        {
            let case = format!("{model:?} {end} {text}");
            let f = fixture();
            let numbers = [36, 4, 0, 16].map(|n| json!(n));
            let reply = counted_reply(model, text, spent(model, numbers));
            *answers(&f).lock().unwrap() = reply.to_string().into();
            let ready = f.polish.ready().unwrap();
            let usage = RecordingUsage::default();
            // Echo asks the fence once more after an answer that came at once.
            let fence = |check: &dyn Fn() -> bool| {
                if noted_as(&usage) == Some("succeeded") && !end.is_empty() {
                    if end == "off" && f.polish.ready().is_some() {
                        f.off();
                    }
                    return false;
                }
                check()
            };
            let mut evaluation = Evaluation::new(Some(&ready), None);
            evaluation.measure(&usage);
            let edit = block_on(ready.evaluate_for(
                TEXT,
                vec![],
                Language::English,
                &Instructions::Low,
                Dispatch {
                    markers: Some(f.markers()),
                    fence: &fence,
                },
                &mut evaluation,
            ));
            assert_eq!(edit.is_some(), end.is_empty() && text == EDIT, "{case}");
            let status = match (end, text) {
                ("job", _) => Status::Cancelled,
                ("off", _) => Status::Revoked,
                (_, TEXT) => Status::Unchanged,
                _ => Status::Accepted,
            };
            assert!(evaluation.status == status, "{case}");
            let write = (model == Haiku).then_some(0);
            let counted = report([Some(36), Some(4), write, Some(16)]);
            assert_eq!(noted(&usage), Some((model, "succeeded", counted)), "{case}");
        }
    }
}

/// How the one request in `usage` ended so far.
fn noted_as(usage: &RecordingUsage) -> Option<&'static str> {
    let record = transcript("id", "2026-01-01T00:00:00Z");
    let snapshot = usage.snapshot(&record, false, None);
    snapshot.corrections.first().map(|attempt| attempt.outcome)
}

// Keep: a correction that is dropped with its dictation leaves an outcome too, and the time limit
// is what ended it when that had passed.
#[test]
fn a_dropped_request_is_canceled_until_its_time_is_up() {
    for (waited, outcome) in [(2_999, "canceled"), (3_000, "timeout")] {
        let f = Fixture::luna();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        f.polish.mock_transport(Arc::new(move |_| {
            count.fetch_add(1, SeqCst);
            Box::pin(pending())
        }));
        let ready = f.polish.ready().unwrap();
        let usage = RecordingUsage::default();
        let mut evaluation = Evaluation::new(Some(&ready), None);
        evaluation.measure(&usage);
        with_paused_time(async {
            let mut work = Box::pin(attempt(&f, &ready, TEXT, &mut evaluation));
            while calls.load(SeqCst) == 0 {
                tokio::task::yield_now().await;
                starts(work.as_mut()).await;
            }
            assert_eq!(noted_as(&usage), Some("pending"));
            tokio::time::advance(Duration::from_millis(waited)).await;
            drop(work);
        });
        assert_eq!(noted(&usage), Some((Luna, outcome, report([None; 4]))));
    }
}

// Keep: only a skip or a timeout of a permitted hosted model reaches the user. Everything else that
// leaves the text alone is silent, and so is every local model.
#[test]
fn only_a_hosted_skip_or_timeout_gives_a_notice() {
    let hosted = Fixture::gpt().polish.ready().unwrap();
    let local =
        [Route::Onivo, Route::S1].map(|route| Ready::with_route(route, |_| Box::pin(pending())));
    let skips = [
        Skip::Busy,
        Skip::MissingSpeech,
        Skip::Partial,
        Skip::Gaps,
        Skip::ProtectionUnavailable,
        Skip::UnsupportedLanguage,
        Skip::TooLong,
        Skip::Controls,
        Skip::TooShort,
        Skip::InvalidRange,
        Skip::RequestBudget,
    ];
    let silent = [
        Status::Skipped(Skip::Inactive),
        Status::Revoked,
        Status::Malformed,
        Status::Cut,
        Status::ReplacementChanged,
        Status::ResponseFraming,
        Status::WatchFailed,
        Status::Cancelled,
        Status::Failed,
        Status::Accepted,
        Status::Unchanged,
    ];
    let told = skips
        .map(|reason| (Status::Skipped(reason), Some(Notice::Skipped)))
        .into_iter()
        .chain([(Status::Timeout, Some(Notice::Timeout))]);
    for (status, notice) in told.chain(silent.map(|status| (status, None))) {
        let after = |ready: Option<&Ready>| {
            let mut evaluation = Evaluation::new(ready, None);
            evaluation.status = status;
            evaluation.notice()
        };
        assert_eq!(after(Some(&hosted)), notice);
        assert_eq!(after(None), None);
        for ready in &local {
            assert_eq!(after(Some(ready)), None);
        }
    }
}

// Keep: the checks before the request give the same notice as the table above says, so none of them
// ends as another status. A long text passes the same checks, before its size is weighed.
#[test]
fn text_that_echo_may_not_send_is_skipped_with_a_notice() {
    let control = filled("\"", 8175) + "\u{7}";
    let three_words = format!("three short words {}", "\"".repeat(8000));
    for fixture in MODELS {
        for (text, language, writes, skip) in [
            (
                "on y va demain matin",
                Language::Unsupported,
                None,
                Skip::UnsupportedLanguage,
            ),
            ("three short words", Language::English, None, Skip::TooShort),
            (
                "we visit the\u{7} market today",
                Language::English,
                None,
                Skip::Controls,
            ),
            (&control, Language::English, None, Skip::Controls),
            (&three_words, Language::English, None, Skip::TooShort),
            (
                "we visit the market today",
                Language::English,
                Some(0..99),
                Skip::InvalidRange,
            ),
        ] {
            let f = fixture();
            f.polish.mock_transport(Arc::new(|_| panic!("sent")));
            let ready = f.polish.ready().unwrap();
            let mut evaluation = Evaluation::new(Some(&ready), None);
            let low = Instructions::Low;
            let writes = writes.into_iter().collect();
            let work = ready.evaluate_for(text, writes, language, &low, f.job(), &mut evaluation);
            assert!(block_on(work).is_none());
            assert!(evaluation.status == Status::Skipped(skip), "{skip:?}");
            assert_eq!(evaluation.notice(), Some(Notice::Skipped));
            assert!(f.store.calls().is_empty());
        }
    }
}

// Keep: a recording that starts while AI Correction is off reads no preferences and waits for no
// lock, also right after a model was in use. What it kept at its start stays its own.
#[test]
fn a_start_while_off_reads_nothing_and_waits_for_nothing() {
    let f = Fixture::gpt();
    let unread = || -> Option<Instructions> { panic!("read the preferences") };
    let start = || Correction::at_start(&f.polish, || Some(Instructions::Medium));
    let kept = start().unwrap();
    assert!(Arc::ptr_eq(&kept.ready, &f.polish.ready().unwrap()));
    assert_eq!(format!("{kept:?}"), "Correction");

    // The model can be switched off while the preferences are read, or they can be unusable.
    assert!(Correction::at_start(&f.polish, || None).is_none());
    let ended = Correction::at_start(&f.polish, || {
        f.off();
        Some(Instructions::Low)
    });
    assert!(ended.is_none() && kept.ready.revoked());

    let polish = f.polish.clone();
    f.polish.while_locked(|| {
        let (done, started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            done.send(Correction::at_start(&polish, unread).is_none())
                .unwrap();
        });
        assert_eq!(started.recv_timeout(Duration::from_secs(3)), Ok(true));
    });

    // Turned on again, a new start gets the new permission and the earlier one stays ended.
    let fresh = f.activate(Gpt);
    assert!(Arc::ptr_eq(&start().unwrap().ready, &fresh));
    assert!(!Arc::ptr_eq(&kept.ready, &fresh) && kept.ready.revoked());
    for end in ["revoked", "key lost", "closed"] {
        let active = f.activate(Gpt);
        assert!(start().is_some(), "{end}");
        match end {
            "revoked" => {
                let status = f.status();
                let grant = json!(status)["hosted"]["grantId"].clone();
                let grant = grant.as_str().unwrap();
                f.polish.revoke_hosted(&status.generation, grant).unwrap();
            }
            "key lost" => {
                assert!(f.polish.invalidate(&f.generation, None).is_some());
            }
            _ => f.polish.close(),
        }
        assert!(active.revoked(), "{end}");
        assert!(Correction::at_start(&f.polish, unread).is_none(), "{end}");
    }
}
