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

fn long_texts(bytes: usize) -> [String; 5] {
    ["and mañana we go otra vez ", "\"", "\\", "ñ", "👩‍💻"].map(|unit| filled(unit, bytes))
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
        for bytes in [398, 4096] {
            for text in long_texts(bytes) {
                let f = fixture();
                let sent = echo_after(&f, Duration::from_millis(2_900));
                let ready = f.polish.ready().unwrap();
                let mut evaluation = Evaluation::new(Some(&ready), None);
                let edit = with_paused_time(attempt(&f, &ready, &text, &mut evaluation));
                // Compared as a flag, so that a failure does not print kilobytes.
                assert!(edit.is_some_and(|edit| edit.text == format!("{text}!")));
                assert_eq!(evaluation.notice(), None);
                assert_eq!(sent.lock().unwrap().len(), 1);
            }
        }
    }
}

// Keep: Echo never sends a part of a text. One byte over the limit skips the whole text before the
// key is read, also when the limit falls inside a character.
#[test]
fn one_byte_over_the_limit_sends_nothing_and_says_so() {
    for fixture in MODELS {
        let split = format!("{}ñ", filled("ñ", 4095));
        assert!(split.len() == 4097 && !split.is_char_boundary(4096));
        for text in long_texts(4097).into_iter().chain([split]) {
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
        // Longer than any text that is sent.
        (filled("\\", 5000), 9990, [10_240, 9216, 9216]),
    ] {
        assert_eq!(json!({ "dictation": text }).to_string().len(), escaped);
        for (model, field, cap) in [
            (Gpt, "max_completion_tokens", gpt),
            (Haiku, "max_tokens", haiku),
            (Luna, "max_output_tokens", luna),
        ] {
            let route = Route::Hosted(model);
            let body = wire::serialize(route, &text, Language::Mixed, &Instructions::Low);
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body[field], cap, "{model:?} {escaped}");
            assert!(cap > escaped || escaped > 9216);
        }
        for route in [Route::Onivo, Route::S1] {
            let body = wire::serialize(route, &text, Language::English, &Instructions::Low);
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["max_tokens"], 144);
        }
    }
}

// Keep: every text up to the limit fits, whatever it escapes to and with the longest Custom text. One
// byte more of text or of request is skipped for its own reason. Its key is not read, and the model
// stays permitted.
#[test]
fn the_longest_text_fits_beside_the_longest_custom_instructions() {
    let longest = format!("{}x", "\"".repeat(custom_capacity() / 2));
    assert_eq!(custom_size(&longest), custom_capacity());
    let language = Language::Bilingual;
    for (fixture, model) in MODELS.into_iter().zip([Gpt, Haiku, Luna]) {
        let text = filled("\\", 4096);
        let empty = Instructions::Custom("".into());
        let used = wire::serialize(Route::Hosted(model), &text, language, &empty).len();
        let spare = 32 * 1024 - used;
        for (text, custom, skipped) in [
            (text.clone(), longest.clone(), None),
            (filled("\\", 4097), longest.clone(), Some("too_long")),
            // No Custom text that can be saved is this long. It fills the request to its limit.
            (text.clone(), "x".repeat(spare), None),
            (text, "x".repeat(spare + 1), Some("request_budget")),
        ] {
            let f = fixture();
            let sent = echo_after(&f, Duration::ZERO);
            let ready = f.polish.ready().unwrap();
            let (sink, records) = diagnostic_sink();
            let mut evaluation = Evaluation::new(Some(&ready), Some(&sink));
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
                assert_eq!(wire::reply(route, &reply).is_ok(), fits);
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
                let mut evaluation = Evaluation::new(Some(&ready), None);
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
                assert_eq!(late.send(()).is_err(), stall != "lookup");
                assert_eq!(calls.load(SeqCst), usize::from(stall != "lookup"));
            }
        }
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
// ends as another status.
#[test]
fn text_that_echo_may_not_send_is_skipped_with_a_notice() {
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
