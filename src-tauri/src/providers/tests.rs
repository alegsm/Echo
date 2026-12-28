use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;

use crate::services::dictation::usage::RecordingUsage;
use crate::storage::{
    test_support::transcript, HostedUsage, UsageAttempt, UsagePurpose, UsageReport,
};
use crate::test_support::clear_child_environment;

use super::{
    execute_with_verdict, multipart_file, parse_transcript, status_error, ProviderErrorCode,
    ProviderId, RequestOptions, TranscriptionRequest, MAX_PROVIDER_RESPONSE_BYTES,
};

fn test_client() -> reqwest::Client {
    super::http_client_builder()
        .https_only(false)
        .build()
        .expect("test client should build")
}

// Keep: child isolation catches ambient routing through the production builder.
#[test]
fn production_client_ignores_system_proxies() {
    const ORIGIN: &str = "ECHO_TEST_PROXY_ORIGIN";
    if let Ok(url) = std::env::var(ORIGIN) {
        let client = super::http_client_builder()
            .https_only(false)
            .build()
            .unwrap();
        let response = tauri::async_runtime::block_on(async {
            client
                .get(url)
                .bearer_auth("synthetic-fixture")
                .send()
                .await
                .unwrap()
        });
        assert_eq!(response.status(), StatusCode::OK);
        return;
    }
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    proxy.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    clear_child_environment(&mut command)
        .env(ORIGIN, format!("http://{}", origin.local_addr().unwrap()));
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env(name, &proxy_url);
    }
    let mut child = command
        .args([
            "--exact",
            "providers::tests::production_client_ignores_system_proxies",
            "--nocapture",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut origin_request = None;
    let mut proxy_connected = false;
    let status = loop {
        for (listener, is_proxy) in [(&origin, false), (&proxy, true)] {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // On macOS an accepted socket inherits the listener's
                    // non-blocking mode; reads must block until the request lands.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let request = read_http_request(&mut stream);
                    if is_proxy {
                        proxy_connected = true;
                    } else {
                        origin_request = Some(request);
                    }
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(error) => panic!("listener failed: {error}"),
            }
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("proxy test child exceeded five seconds");
        }
        thread::sleep(Duration::from_millis(5));
    };
    assert!(
        !proxy_connected,
        "production client connected to the system proxy"
    );
    assert!(status.success(), "proxy test child failed");
    let request = origin_request.expect("origin must receive the provider request");
    assert!(String::from_utf8_lossy(&request).contains("authorization: Bearer synthetic-fixture"));
}

#[test]
fn provider_client_settings_require_timeouts() {
    let settings = super::http_client_settings();
    assert_eq!(settings.connect_timeout, Duration::from_secs(10));
    assert_eq!(settings.timeout, Duration::from_secs(30));
}

#[test]
fn production_client_rejects_http_before_connecting() {
    let client = super::http_client().unwrap();
    let error =
        tauri::async_runtime::block_on(async { client.get("http://127.0.0.1:9").send().await })
            .expect_err("production requests require HTTPS");
    assert!(error.is_builder(), "HTTP must fail before connecting");
}

#[test]
fn provider_redirects_never_send_credentials_to_a_second_host() {
    for status in [301, 302, 303, 307, 308] {
        let target = TestServer::start(200, br#"{"text":"redirect followed"}"#, Duration::ZERO);
        let redirect =
            TestServer::start_redirect(status, target.url.replace("127.0.0.1", "localhost"));
        let provider = ProviderId::ElevenLabsScribeV3;
        let input = adapter_request(provider, None);
        let request = super::build_request(
            provider,
            &test_client(),
            &input,
            "test-only-key",
            &redirect.url,
        )
        .unwrap();
        let result = tauri::async_runtime::block_on(super::execute_with_verdict(
            provider,
            request,
            &input,
            Instant::now(),
            super::VerdictMode::Strict,
            None,
        ));
        let original = redirect.received();
        assert!(String::from_utf8_lossy(&original).contains("xi-api-key:"));
        assert!(matches!(
            target.request.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let error = result.expect_err("provider redirects must fail");
        assert_eq!(error.code, ProviderErrorCode::RequestFailed);
        assert_eq!(
            error.to_string(),
            "The transcription provider rejected the request."
        );
    }
}

#[test]
fn provider_ids_are_strict() {
    let expected = [
        "groq-whisper-turbo",
        "openai-gpt-4o-mini-transcribe",
        "elevenlabs-scribe-v3",
        "deepgram-nova-3",
    ];

    assert_eq!(ProviderId::ALL.map(ProviderId::as_str), expected);
    for provider_id in expected {
        let parsed = ProviderId::try_from(provider_id).expect("provider should be supported");
        assert_eq!(parsed.as_str(), provider_id);
    }

    // The accounts keep the name each key was saved under, and each appears once.
    let accounts: Vec<_> = ProviderId::accounts().collect();
    assert_eq!(
        accounts,
        [
            "groq-whisper-turbo",
            "openai-gpt-4o-mini-transcribe",
            "elevenlabs-scribe-v2",
            "deepgram-nova-3",
        ]
    );

    for refused in [
        "groq-secret-alias",
        "xai-stt",
        "elevenlabs-scribe-v2",
        "mistral-voxtral-3",
    ] {
        let error = ProviderId::try_from(refused).expect_err("ID must be rejected");
        assert_eq!(error.code, ProviderErrorCode::UnsupportedProvider);
    }
}

#[test]
fn provider_http_errors_never_include_the_response_body() {
    let unauthorized = status_error(StatusCode::UNAUTHORIZED);
    assert_eq!(unauthorized.code, ProviderErrorCode::CredentialRejected);
    assert_eq!(
        unauthorized.to_string(),
        "The transcription provider rejected the API key."
    );

    let failure = status_error(StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(failure.code, ProviderErrorCode::RequestFailed);
    assert_eq!(
        failure.to_string(),
        "The transcription provider rejected the request."
    );
}

#[test]
fn groq_silent_segments_are_rejected() {
    let payload = json!({
        "text": "hallucinated phrase",
        "segments": [
            { "no_speech_prob": 0.91, "avg_logprob": -0.82 },
            { "no_speech_prob": 0.86, "avg_logprob": -0.79 }
        ]
    });

    for (verdict, expected) in [
        (super::VerdictMode::Strict, ProviderErrorCode::LowConfidence),
        (
            super::VerdictMode::CaptureSegment,
            ProviderErrorCode::Silence,
        ),
    ] {
        let error = parse_transcript(
            ProviderId::GroqWhisperTurbo,
            &payload,
            &vocabulary_request(None),
            verdict,
        )
        .expect_err("silent segments must be rejected");
        assert_eq!(error.code, expected);
    }
}

#[test]
fn groq_drops_only_trailing_skip_rule_segments_in_both_verdict_modes() {
    let speech = json!({"text": " Ship it now.", "no_speech_prob": 0.1, "avg_logprob": -0.2});
    let next = json!({"text": " Then test.", "no_speech_prob": 0.2, "avg_logprob": -0.3});
    let tail = json!({"text": " Thank you.", "no_speech_prob": 0.8, "avg_logprob": -1.2});
    let full_text = "Ship it now. Then test. Thank you.";
    for (name, provider, segments, expected) in [
        (
            "skip tail",
            ProviderId::GroqWhisperTurbo,
            vec![speech.clone(), next.clone(), tail.clone()],
            Some("Ship it now. Then test."),
        ),
        (
            "keep confident tail",
            ProviderId::GroqWhisperTurbo,
            vec![
                speech.clone(),
                next.clone(),
                json!({"text": " Thank you.", "no_speech_prob": 0.8, "avg_logprob": -0.3}),
            ],
            Some(full_text),
        ),
        (
            "keep threshold equality",
            ProviderId::GroqWhisperTurbo,
            vec![
                speech.clone(),
                next.clone(),
                json!({"text": " Thank you.", "no_speech_prob": 0.6, "avg_logprob": -1.0}),
            ],
            Some(full_text),
        ),
        (
            "keep interior",
            ProviderId::GroqWhisperTurbo,
            vec![speech.clone(), tail.clone(), next.clone()],
            Some(full_text),
        ),
        (
            "all skipped",
            ProviderId::GroqWhisperTurbo,
            vec![tail.clone(), tail.clone()],
            None,
        ),
        (
            "OpenAI unchanged",
            ProviderId::OpenAiTranscribe,
            vec![speech.clone(), next.clone(), tail.clone()],
            Some(full_text),
        ),
        (
            "skip multiple tails",
            ProviderId::GroqWhisperTurbo,
            vec![speech, next, tail.clone(), tail],
            Some("Ship it now. Then test."),
        ),
    ] {
        let payload = json!({"text": full_text, "segments": segments});
        for verdict in [
            super::VerdictMode::CaptureSegment,
            super::VerdictMode::Strict,
        ] {
            let result = parse_transcript(provider, &payload, &vocabulary_request(None), verdict);
            if let Some(expected) = expected {
                assert_eq!(result.unwrap(), expected, "{name}");
            } else {
                let code = match verdict {
                    super::VerdictMode::CaptureSegment => ProviderErrorCode::Silence,
                    super::VerdictMode::Strict => ProviderErrorCode::LowConfidence,
                };
                assert_eq!(result.unwrap_err().code, code, "{name}");
            }
        }
    }
}

/// A Groq reply whose top-level text is every segment's text, as the real API sends.
fn reply(segments: Vec<serde_json::Value>) -> serde_json::Value {
    let text: String = segments
        .iter()
        .filter_map(|segment| segment["text"].as_str())
        .collect();
    json!({"text": text, "segments": segments})
}

/// Square wave at the given RMS levels, as 16 kHz mono PCM16 WAV.
fn level_wav(parts: &[(f64, f32)]) -> Arc<[u8]> {
    let mut samples = Vec::new();
    for &(seconds, rms) in parts {
        let count = (seconds * 16_000.0).round() as usize;
        samples.extend((0..count).map(|index| if index % 2 == 0 { rms } else { -rms }));
    }
    Arc::from(crate::audio::encode_wav(&samples, 16_000, 1))
}

fn request_with_audio(audio: Arc<[u8]>, diagnostics: bool) -> TranscriptionRequest {
    TranscriptionRequest {
        audio,
        diagnostics,
        ..vocabulary_request(None)
    }
}

fn timed(text: &str, start: serde_json::Value, end: serde_json::Value) -> serde_json::Value {
    json!({"text": text, "start": start, "end": end, "no_speech_prob": 0.1, "avg_logprob": -0.2})
}

// Keep: the level rule on a Groq reply, in both verdict modes. Audio is synthetic PCM and
// the replies are canned, so this proves the rule, not the live Groq timestamps.
#[test]
fn groq_drops_a_trailing_segment_far_quieter_than_the_speech() {
    let ship = timed(" Ship it now.", json!(0.0), json!(2.0));
    let thanks = |start: f64, end: f64| timed(" Thank you.", json!(start), json!(end));
    let quiet_tail = level_wav(&[(2.0, 0.1), (1.0, 0.002)]);
    let loud_tail = level_wav(&[(2.0, 0.1), (1.0, 0.1)]);
    let whisper = level_wav(&[(3.0, 0.01)]);
    let below_floor = level_wav(&[(3.0, 0.002)]);
    let quiet_middle = level_wav(&[(1.0, 0.1), (1.1, 0.002), (0.9, 0.1)]);
    let middle_piece = level_wav(&[(2.0, 0.1), (0.5, 0.002)]);
    // A short real word after a long pause, stamped from the end of the previous segment.
    let after_pause = level_wav(&[(0.3, 0.1), (1.6, 0.002), (0.2, 0.1), (0.4, 0.002)]);
    // Speech followed by the segmenter's 400 ms quiet pad.
    let trimmed = level_wav(&[(2.0, 0.1), (0.4, 0.002)]);
    let kept = "Ship it now. Thank you.";
    let dropped = "Ship it now.";
    for (name, provider, audio, segments, expected) in [
        (
            "quiet tail after speech",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![ship.clone(), thanks(2.1, 3.0)],
            dropped,
        ),
        (
            "a soft but real closing word, 10 dB below speech",
            ProviderId::GroqWhisperTurbo,
            level_wav(&[(2.0, 0.1), (1.0, 0.03)]),
            vec![ship.clone(), thanks(2.1, 3.0)],
            kept,
        ),
        (
            "the same words at speech level",
            ProviderId::GroqWhisperTurbo,
            loud_tail,
            vec![ship.clone(), thanks(2.1, 3.0)],
            kept,
        ),
        (
            "uniformly quiet recording (whisper)",
            ProviderId::GroqWhisperTurbo,
            whisper,
            vec![ship.clone(), thanks(2.1, 3.0)],
            kept,
        ),
        (
            "recording below the signal floor",
            ProviderId::GroqWhisperTurbo,
            below_floor,
            vec![ship.clone(), thanks(2.1, 3.0)],
            kept,
        ),
        (
            "interior segments are never dropped",
            ProviderId::GroqWhisperTurbo,
            quiet_middle,
            vec![
                timed(" Ship it now.", json!(0.0), json!(1.0)),
                thanks(1.1, 2.0),
                timed(" Then test.", json!(2.1), json!(3.0)),
            ],
            "Ship it now. Thank you. Then test.",
        ),
        (
            "middle piece ending in its quiet window",
            ProviderId::GroqWhisperTurbo,
            middle_piece,
            vec![ship.clone(), thanks(2.0, 2.5)],
            dropped,
        ),
        (
            "only 200 ms of the window inside the audio",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![ship.clone(), thanks(2.8, 3.0)],
            kept,
        ),
        (
            "end past the audio is clamped to 300 ms inside",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![ship.clone(), thanks(2.7, 30.0)],
            dropped,
        ),
        (
            "the first segment is never dropped by level",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![timed(" Thank you.", json!(2.1), json!(3.0))],
            "Thank you.",
        ),
        (
            "two quiet trailing segments",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![ship.clone(), thanks(2.1, 2.5), thanks(2.5, 3.0)],
            dropped,
        ),
        (
            "a missing timestamp keeps the segment",
            ProviderId::GroqWhisperTurbo,
            quiet_tail.clone(),
            vec![ship.clone(), timed(" Thank you.", json!(null), json!(3.0))],
            kept,
        ),
        (
            "a short real word after a long pause is kept",
            ProviderId::GroqWhisperTurbo,
            after_pause,
            vec![
                timed(" Okay.", json!(0.0), json!(0.3)),
                timed(" Yes.", json!(0.3), json!(2.5)),
            ],
            "Okay. Yes.",
        ),
        (
            "a phantom overlapping the last word by 100 ms is dropped",
            ProviderId::GroqWhisperTurbo,
            trimmed.clone(),
            vec![ship.clone(), thanks(1.9, 3.0)],
            dropped,
        ),
        (
            // Documented limit: the rule cannot tell this phantom from a real closer.
            "a phantom overlapping the last word by 250 ms is kept",
            ProviderId::GroqWhisperTurbo,
            trimmed,
            vec![ship.clone(), thanks(1.75, 3.0)],
            kept,
        ),
        (
            "other providers keep their text",
            ProviderId::OpenAiTranscribe,
            quiet_tail,
            vec![ship, thanks(2.1, 3.0)],
            kept,
        ),
    ] {
        let payload = reply(segments);
        for verdict in [
            super::VerdictMode::CaptureSegment,
            super::VerdictMode::Strict,
        ] {
            let request = request_with_audio(Arc::clone(&audio), false);
            let result = parse_transcript(provider, &payload, &request, verdict);
            assert_eq!(result.unwrap(), expected, "{name}");
        }
    }
}

// Keep: the rule works through the real response path, not only parse_transcript.
#[test]
fn groq_reply_over_loopback_loses_its_quiet_trailing_segment() {
    let server = TestServer::start(
        200,
        br#"{"text":" Ship it now. Thank you.","segments":[
            {"text":" Ship it now.","start":0.0,"end":2.0,"no_speech_prob":0.1,"avg_logprob":-0.2},
            {"text":" Thank you.","start":2.1,"end":3.0,"no_speech_prob":0.1,"avg_logprob":-0.2}]}"#,
        Duration::ZERO,
    );
    let request = request_with_audio(level_wav(&[(2.0, 0.1), (1.0, 0.002)]), false);
    let provider_request =
        super::groq::build_request(&test_client(), &request, "test-only-key", &server.url).unwrap();
    let result = tauri::async_runtime::block_on(execute_with_verdict(
        ProviderId::GroqWhisperTurbo,
        provider_request,
        &request,
        Instant::now(),
        super::VerdictMode::CaptureSegment,
        None,
    ))
    .unwrap();
    assert_eq!(result.transcript, "Ship it now.");
}

// Keep: the Debug log record carries numbers only and appears only when Debug log is on.
// The log facade accepts one logger per process, so this runs in a child process.
#[test]
fn quiet_tail_check_is_logged_only_with_diagnostics_and_never_with_text() {
    const CHILD: &str = "ECHO_TEST_QUIET_TAIL_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        let status = clear_child_environment(&mut command)
            .env(CHILD, "1")
            .args([
                "--exact",
                "providers::tests::quiet_tail_check_is_logged_only_with_diagnostics_and_never_with_text",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    struct Records(std::sync::Mutex<Vec<String>>);
    static RECORDS: Records = Records(std::sync::Mutex::new(Vec::new()));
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

    let quiet_tail = level_wav(&[(2.0, 0.1), (1.0, 0.002)]);
    let loud_tail = level_wav(&[(2.0, 0.1), (1.0, 0.1)]);
    let below_floor = level_wav(&[(3.0, 0.002)]);
    let ship = timed(" Ship it now.", json!(0.0), json!(2.0));
    let thanks = |start: f64, end: f64| timed(" Thank you.", json!(start), json!(end));
    let skipped = json!({"text": " Thank you.", "start": 2.1, "end": 3.0,
        "no_speech_prob": 0.9, "avg_logprob": -2.0});
    let parse = |diagnostics: bool, audio: &Arc<[u8]>, segments: Vec<serde_json::Value>| {
        let request = request_with_audio(Arc::clone(audio), diagnostics);
        parse_transcript(
            ProviderId::GroqWhisperTurbo,
            &reply(segments),
            &request,
            super::VerdictMode::CaptureSegment,
        )
        .unwrap();
    };
    let records = || RECORDS.0.lock().unwrap().clone();
    let head = "quiet_tail_check provider=groq-whisper-turbo";

    parse(false, &quiet_tail, vec![ship.clone(), thanks(2.1, 3.0)]);
    assert!(records().is_empty(), "diagnostics off must not log");

    // One record per reply of two or more segments; each describes the segment that
    // settled the decision, with "-" for what could not be measured.
    for (name, audio, segments, expected) in [
        (
            "quiet tail dropped",
            &quiet_tail,
            vec![ship.clone(), thanks(2.1, 3.0)],
            "decision=dropped reason=quiet segments=2 dropped=1 start_s=2.10 end_s=3.00 \
             inside_ms=900 loud_ms=0 speech_rms=0.1000 tail_peak_rms=0.0020 ratio=0.020",
        ),
        (
            "speech-level tail kept",
            &loud_tail,
            vec![ship.clone(), thanks(2.1, 3.0)],
            "decision=kept reason=speech segments=2 dropped=0 start_s=2.10 end_s=3.00 \
             inside_ms=900 loud_ms=900 speech_rms=0.1000 tail_peak_rms=0.1000 ratio=1.000",
        ),
        (
            "window too short",
            &quiet_tail,
            vec![ship.clone(), thanks(2.8, 3.0)],
            "decision=kept reason=short segments=2 dropped=0 start_s=2.80 end_s=3.00 \
             inside_ms=200 loud_ms=- speech_rms=- tail_peak_rms=- ratio=-",
        ),
        (
            "no timestamps",
            &quiet_tail,
            vec![ship.clone(), timed(" Thank you.", json!(null), json!(3.0))],
            "decision=kept reason=no_timestamps segments=2 dropped=0 start_s=- end_s=3.00 \
             inside_ms=- loud_ms=- speech_rms=- tail_peak_rms=- ratio=-",
        ),
        (
            "recording below the floor",
            &below_floor,
            vec![ship.clone(), thanks(2.1, 3.0)],
            "decision=kept reason=below_floor segments=2 dropped=0 start_s=2.10 end_s=3.00 \
             inside_ms=900 loud_ms=- speech_rms=- tail_peak_rms=- ratio=-",
        ),
        (
            "skip rule",
            &quiet_tail,
            vec![ship.clone(), skipped],
            "decision=dropped reason=skip_rule segments=2 dropped=1 start_s=2.10 end_s=3.00 \
             inside_ms=- loud_ms=- speech_rms=- tail_peak_rms=- ratio=-",
        ),
    ] {
        let before = records().len();
        parse(true, audio, segments);
        let new = records().split_off(before);
        let [record] = new.try_into().expect("exactly one record");
        assert_eq!(record, format!("{head} {expected}"), "{name}");
        assert!(
            !record.contains("Thank") && !record.contains("Ship"),
            "{name}"
        );
    }

    // A single segment has no trailing scan to report.
    let before = records().len();
    parse(true, &quiet_tail, vec![thanks(2.1, 3.0)]);
    assert_eq!(records().len(), before);
}

#[test]
fn provider_response_requires_non_empty_text() {
    let empty = parse_transcript(
        ProviderId::OpenAiTranscribe,
        &json!({ "text": " " }),
        &vocabulary_request(None),
        super::VerdictMode::Strict,
    )
    .expect_err("blank transcript must fail");
    assert_eq!(empty.code, ProviderErrorCode::EmptyTranscript);

    let transcript = parse_transcript(
        ProviderId::ElevenLabsScribeV3,
        &json!({ "text": "  hello  " }),
        &vocabulary_request(None),
        super::VerdictMode::Strict,
    )
    .expect("text should parse");
    assert_eq!(transcript, "hello");
}

#[test]
fn invalid_audio_mime_is_rejected_before_network_use() {
    let request = TranscriptionRequest {
        audio: Arc::from([1_u8, 2, 3]),
        mime_type: "not a mime".to_string(),
        file_name: "capture.wav".to_string(),
        dynamic_languages: Vec::new(),
        language: None,
        prompt: None,
        keyterms: Vec::new(),
        options: Default::default(),
        diagnostics: false,
    };

    let error = multipart_file(&request).expect_err("invalid MIME type must fail");
    assert_eq!(error.code, ProviderErrorCode::InvalidAudio);

    // Scribe v3 is told the upload is 16 kHz mono PCM, so any other audio stops here.
    let wav = level_wav(&[(0.1, 0.1)]);
    let patched = |offset: usize, value: u8| {
        let mut bytes = wav.to_vec();
        bytes[offset] = value;
        Arc::<[u8]>::from(bytes)
    };
    for (name, audio) in [
        ("not a WAV", Arc::from(*b"ECHO_AUDIO")),
        ("two channels", patched(22, 2)),
        ("another sample rate", patched(24, 0)),
        ("8-bit samples", patched(34, 8)),
        ("a missing last sample", Arc::from(&wav[..wav.len() - 2])),
    ] {
        let error = super::build_request(
            ProviderId::ElevenLabsScribeV3,
            &test_client(),
            &request_with_audio(audio, false),
            "test-only-key",
            "http://127.0.0.1:9",
        )
        .err()
        .expect(name);
        assert_eq!(error.code, ProviderErrorCode::InvalidAudio, "{name}");
    }
}

#[test]
fn segments_pair_wav_multipart_preserves_selected_pcm_and_frozen_fields() {
    use crate::audio::tests::fixtures::{begin, owner, spawn_coordinator, FakeBackend};
    use crate::audio::{
        ArtifactReleaseDisposition, ArtifactReleaseRequest, AudioCapturePolicy, StopCapture,
    };

    let (backend, input) = FakeBackend::continuous();
    let capture = spawn_coordinator(
        backend,
        AudioCapturePolicy {
            minimum_capture_duration: Duration::ZERO,
            minimum_sample_count: 0,
            ..Default::default()
        },
    );
    let owner = owner("overlay");
    let session = begin(&capture, owner.clone(), "multipart-whole");
    input.feed(&capture, 0.2, 2_000);
    input.feed(&capture, 0.0, 500);
    input.feed(&capture, 0.3, 2_000);
    input.feed(&capture, 0.0, 500);
    input.feed(&capture, 0.4, 500);
    let metadata = capture
        .stop(StopCapture {
            owner: owner.clone(),
            intent_id: "multipart-whole".into(),
            session_id: session.session_id,
        })
        .unwrap();
    let lease = capture
        .lease_artifact(owner.clone(), metadata.artifact_id.clone())
        .unwrap();
    let audio = capture
        .read_artifact(
            owner.clone(),
            metadata.artifact_id.clone(),
            lease.lease_id.clone(),
        )
        .unwrap();
    assert_eq!(audio.segments.len(), 3);
    for (wav, selected) in [
        (audio.pair_wav(1).unwrap(), &audio.segments[1..3]),
        (audio.whole_wav(), &audio.segments[..]),
    ] {
        let expected_pcm = selected
            .iter()
            .filter_map(|p| p.bytes.as_ref())
            .flat_map(|p| p[44..].iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(&wav[44..], expected_pcm);
        assert_eq!(
            u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize,
            wav.len() - 8
        );
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize,
            expected_pcm.len()
        );
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        let server = TestServer::start(200, b"{\"text\":\"whole transcript\"}", Duration::ZERO);
        let prompt =
            "Custom instruction\n\nThis is English dictation for software and product work. Use these exact spellings when heard: Sample, Echo.";
        let request = TranscriptionRequest {
            audio: Arc::clone(&wav),
            mime_type: "audio/wav".into(),
            file_name: "echo-dictation.wav".into(),
            dynamic_languages: Vec::new(),
            language: Some("en".into()),
            prompt: Some(prompt.into()),
            keyterms: Vec::new(),
            options: Default::default(),
            diagnostics: false,
        };
        let provider_request =
            super::groq::build_request(&test_client(), &request, "test-only-key", &server.url)
                .unwrap();
        let result = tauri::async_runtime::block_on(execute_with_verdict(
            ProviderId::GroqWhisperTurbo,
            provider_request,
            &request,
            Instant::now(),
            super::VerdictMode::Strict,
            None,
        ))
        .unwrap();
        assert_eq!(result.transcript, "whole transcript");
        let received = server.received();
        let start = find_bytes(&received, b"RIFF").expect("whole WAV must reach multipart upload");
        assert_eq!(&received[start..start + wav.len()], wav.as_ref());
        assert_eq!(
            received.windows(4).filter(|part| *part == b"RIFF").count(),
            1
        );
        let multipart = String::from_utf8_lossy(&received);
        for field in [
            "filename=\"echo-dictation.wav\"",
            "Content-Type: audio/wav",
            "name=\"model\"\r\n\r\nwhisper-large-v3-turbo",
            "name=\"language\"\r\n\r\nen",
            prompt,
        ] {
            assert!(
                multipart.contains(field),
                "missing multipart field: {field}"
            );
        }
    }
    capture
        .release_artifact(ArtifactReleaseRequest {
            owner,
            artifact_id: metadata.artifact_id,
            lease_id: lease.lease_id,
            disposition: ArtifactReleaseDisposition::Discard,
        })
        .unwrap();
}

#[test]
fn response_body_timeout_keeps_timeout_classification() {
    let server = TestServer::start(200, b"{\"text\":\"late\"}", Duration::from_millis(250));
    let client = test_client();

    let error = tauri::async_runtime::block_on(execute_with_verdict(
        ProviderId::OpenAiTranscribe,
        bare(client.get(&server.url).timeout(Duration::from_millis(75))),
        &vocabulary_request(None),
        Instant::now(),
        super::VerdictMode::Strict,
        None,
    ))
    .expect_err("delayed body must time out");

    assert_eq!(error.code, ProviderErrorCode::Timeout);
}

#[test]
fn declared_oversized_response_is_rejected_without_buffering() {
    let server =
        TestServer::start_with_length(200, b"", MAX_PROVIDER_RESPONSE_BYTES + 1, Duration::ZERO);

    let error = tauri::async_runtime::block_on(execute_with_verdict(
        ProviderId::DeepgramNova3,
        bare(test_client().get(&server.url)),
        &vocabulary_request(None),
        Instant::now(),
        super::VerdictMode::Strict,
        None,
    ))
    .expect_err("oversized response must fail");

    assert_eq!(error.code, ProviderErrorCode::InvalidResponse);
}

#[test]
fn loopback_status_errors_do_not_expose_response_body() {
    let server = TestServer::start(500, b"private provider body", Duration::ZERO);
    let error = tauri::async_runtime::block_on(execute_with_verdict(
        ProviderId::GroqWhisperTurbo,
        bare(test_client().get(&server.url)),
        &vocabulary_request(None),
        Instant::now(),
        super::VerdictMode::Strict,
        None,
    ))
    .expect_err("provider status must fail");

    assert_eq!(error.code, ProviderErrorCode::RequestFailed);
    assert!(!error.to_string().contains("private provider body"));
}

fn vocabulary_request(language: Option<&str>) -> TranscriptionRequest {
    TranscriptionRequest {
        audio: Arc::from(*b"ECHO_AUDIO"),
        mime_type: "audio/wav".into(),
        file_name: "capture.wav".into(),
        dynamic_languages: Vec::new(),
        language: language.map(str::to_owned),
        prompt: Some("Custom instruction".into()),
        keyterms: vec!["Sample".into(), "a<b".into(), "x\ny".into()],
        options: Default::default(),
        diagnostics: false,
    }
}

/// A request whose audio `provider` accepts: Scribe v3 takes nothing but Echo's own WAV.
fn adapter_request(provider: ProviderId, language: Option<&str>) -> TranscriptionRequest {
    let request = vocabulary_request(language);
    if provider != ProviderId::ElevenLabsScribeV3 {
        return request;
    }
    TranscriptionRequest {
        audio: level_wav(&[(0.1, 0.1)]),
        ..request
    }
}

// Keep: caps apply after invalid terms are dropped, and Unicode length counts characters.
#[test]
fn vocabulary_rules_drop_only_invalid_terms_and_preserve_order() {
    for (rules, terms, expected) in [
        (
            &super::openai::VOCABULARY_RULES,
            vec![
                "Sample".into(),
                "a<b".into(),
                "a>b".into(),
                "x\ny".into(),
                "x\ry".into(),
                "Echo".into(),
            ],
            vec!["Sample".into(), "Echo".into()],
        ),
        (
            &super::elevenlabs::VOCABULARY_RULES,
            vec!["a".repeat(51), "é".repeat(50), "a".repeat(50), "z".into()],
            vec!["é".repeat(50), "a".repeat(50), "z".into()],
        ),
        (
            &super::elevenlabs::VOCABULARY_RULES,
            std::iter::once("a".repeat(51))
                .chain((0..101).map(|i| format!("term{i}")))
                .collect(),
            (0..100).map(|i| format!("term{i}")).collect(),
        ),
        (
            &super::elevenlabs::VOCABULARY_RULES,
            vec![
                "one two three four five six".into(),
                "a<b".into(),
                "a>b".into(),
                "a{b".into(),
                "a}b".into(),
                "a[b".into(),
                "a]b".into(),
                "a\\b".into(),
                "a".repeat(51),
                "é".repeat(50),
                "one two three four five".into(),
            ],
            vec!["é".repeat(50), "one two three four five".into()],
        ),
    ] {
        assert_eq!(
            super::vocabulary(&terms, rules).collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }
    let terms: Vec<_> = (0..101).map(|i| format!("term{i}")).collect();
    for rules in [
        &super::elevenlabs::VOCABULARY_RULES,
        &super::deepgram::VOCABULARY_RULES,
    ] {
        assert_eq!(
            super::vocabulary(&terms, rules).collect::<Vec<_>>(),
            terms[..100].iter().map(String::as_str).collect::<Vec<_>>()
        );
    }
}

/// A request that no adapter built.
fn bare(request: reqwest::RequestBuilder) -> super::ProviderRequest {
    super::ProviderRequest {
        request,
        samples: None,
        usage: HostedUsage::new(ProviderId::OpenAiTranscribe),
    }
}

/// What a recording noted so far.
fn attempts(usage: &RecordingUsage) -> Vec<UsageAttempt> {
    let record = transcript("any", "2026-01-01T00:00:00Z");
    usage.snapshot(&record, false, None).attempts
}

/// The request and the usage of a recording, frozen as the app does it: Groq's Phrasebook terms are
/// fitted into the prompt and counted there.
fn frozen(
    provider: ProviderId,
    request: &TranscriptionRequest,
) -> (TranscriptionRequest, RecordingUsage) {
    let mut request = request.clone();
    let mut counted = None;
    if provider == ProviderId::GroqWhisperTurbo {
        let prompt = super::groq::prompt(request.prompt.as_deref(), &request.keyterms, false);
        (request.prompt, counted) = (prompt.text, Some(prompt.terms));
    }
    (request, RecordingUsage::frozen(counted))
}

/// The `offered` terms that Groq received, read from the list that ends its prompt.
fn prompt_terms(received: &[u8], offered: &[String]) -> Vec<String> {
    let prompt = form_values(received, "prompt").concat();
    let list = prompt.rsplit("\n\n").next().unwrap();
    let list = list.strip_suffix('.').unwrap_or(list).split(", ");
    let sent = list.filter(|term| offered.iter().any(|offered| offered == term));
    sent.map(str::to_owned).collect()
}

/// Checks that `usage` holds one request, and that it says what the provider received.
fn check_evidence(
    usage: &RecordingUsage,
    provider: ProviderId,
    request: &TranscriptionRequest,
    received: &[u8],
) {
    let noted = attempts(usage);
    let [attempt] = &noted[..] else {
        panic!("{} requests were noted", noted.len());
    };
    assert_eq!(attempt.model, provider.model());
    // Audio in another layout is sent as before, and its length is unknown.
    let pcm = crate::audio::wav::pcm16_mono_data(&request.audio);
    let samples = pcm.map(|pcm| pcm.chunks_exact(2).len() as u64);
    assert_eq!(attempt.samples, samples);
    let hosted = attempt.hosted.expect("a hosted request");
    assert_eq!(hosted.provider, provider);
    let nova = provider == ProviderId::DeepgramNova3;
    let query = |name| query_values(received, name);
    assert_eq!(
        (
            hosted.terms,
            hosted.multilingual,
            hosted.training_opt_out,
            hosted.remove_fillers
        ),
        (
            Some(match provider {
                ProviderId::GroqWhisperTurbo => prompt_terms(received, &request.keyterms).len(),
                ProviderId::OpenAiTranscribe => form_values(received, "keywords[]").len(),
                ProviderId::ElevenLabsScribeV3 => form_values(received, "keyterms").len(),
                ProviderId::DeepgramNova3 => query("keyterm").len(),
            }),
            nova.then(|| query("language") == ["multi"]),
            nova.then(|| query("mip_opt_out") == ["true"]),
            (provider == ProviderId::ElevenLabsScribeV3)
                .then(|| form_values(received, "no_verbatim") == ["true"]),
        ),
        "{}",
        provider.as_str()
    );
}

/// Sends `request` to a loopback server as `provider` and returns the raw bytes received. What was
/// measured has to match them.
fn sent_request(provider: ProviderId, request: &TranscriptionRequest) -> Vec<u8> {
    let (request, usage) = &frozen(provider, request);
    let server = TestServer::start(200, b"{\"text\":\"ok\"}", Duration::ZERO);
    // The reply only has to be accepted; Deepgram's transcript sits at another path, so
    // its verdict is ignored here.
    let _ = tauri::async_runtime::block_on(execute_with_verdict(
        provider,
        super::build_request(
            provider,
            &test_client(),
            request,
            "test-only-key",
            &server.url,
        )
        .unwrap(),
        request,
        Instant::now(),
        super::VerdictMode::Strict,
        Some((usage, UsagePurpose::Segment)),
    ));
    let received = server.received();
    check_evidence(usage, provider, request, &received);
    received
}

/// The values a request carries in its language fields: the multipart parts `language`,
/// `languages[]` and `language_code`, or Deepgram's `language` query parameter.
fn language_values(provider: ProviderId, received: &[u8]) -> Vec<String> {
    if provider == ProviderId::DeepgramNova3 {
        return query_values(received, "language");
    }
    ["language", "languages[]", "language_code"]
        .into_iter()
        .flat_map(|field| form_values(received, field))
        .collect()
}

/// Every value of one multipart text field, in order.
fn form_values(received: &[u8], field: &str) -> Vec<String> {
    let text = String::from_utf8_lossy(received);
    let marker = format!("name=\"{field}\"\r\n\r\n");
    text.match_indices(&marker)
        .map(|(at, _)| {
            let rest = &text[at + marker.len()..];
            rest[..rest.find("\r\n").unwrap()].to_owned()
        })
        .collect()
}

/// Every value of one parameter in the request's query string, in order.
fn query_values(received: &[u8], name: &str) -> Vec<String> {
    let text = String::from_utf8_lossy(received);
    let target = text.split_whitespace().nth(1).unwrap();
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
    url.query_pairs()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

// Keep: Auto-detect (no saved language) sends no language to any provider, never English.
// Deepgram alone, which assumes English when the language is omitted, gets its multilingual
// mode instead. Each model receives only codes its provider documents, because an
// unsupported one rejects the whole request.
#[test]
fn adapter_language_parts_follow_saved_tags_and_auto_detect() {
    const NONE: [&[&str]; 3] = [&[], &[], &[]];
    // Saved language, then what Groq, OpenAI and ElevenLabs send, then Deepgram.
    #[allow(clippy::type_complexity)]
    let mut rows: Vec<(Option<&str>, [&[&str]; 3], &[&str])> = vec![
        (None, NONE, &["multi"]),
        (Some(""), NONE, &["multi"]),
        (Some("  "), NONE, &["multi"]),
        (Some("en"), [&["en"]; 3], &["en"]),
        (Some("en-US"), [&["en"]; 3], &["en-US"]),
        (Some("pt-BR"), [&["pt"]; 3], &["pt-BR"]),
        (Some("es"), [&["es"]; 3], &["es"]),
        (Some("pl"), [&["pl"]; 3], &["pl"]),
        // Deepgram lists `es` but not `es-MX`.
        (Some("es-MX"), [&["es"]; 3], &["es"]),
        // OpenAI lists `zh-tw` beside the two-letter codes.
        (Some("zh-TW"), [&["zh"], &["zh-tw"], &["zh"]], &["zh-TW"]),
        // No two-letter primary subtag: the primary-subtag providers send nothing.
        (Some("fil"), NONE, &["multi"]),
        (Some("12"), NONE, &["multi"]),
        // Two bytes long but not ASCII letters: not a usable primary subtag either.
        (Some("é"), NONE, &["multi"]),
    ];
    // Echo's ten languages; `en` and `es` are above.
    const OTHERS: [[&str; 1]; 8] = [
        ["pt"],
        ["fr"],
        ["de"],
        ["it"],
        ["nl"],
        ["ja"],
        ["ko"],
        ["zh"],
    ];
    rows.extend(
        OTHERS
            .iter()
            .map(|code| (Some(code[0]), [&code[..]; 3], &code[..])),
    );
    for (language, [groq, openai, elevenlabs], deepgram) in rows {
        for (provider, expected) in [
            (ProviderId::GroqWhisperTurbo, groq),
            (ProviderId::OpenAiTranscribe, openai),
            (ProviderId::ElevenLabsScribeV3, elevenlabs),
            (ProviderId::DeepgramNova3, deepgram),
        ] {
            let received = sent_request(provider, &adapter_request(provider, language));
            let values = language_values(provider, &received);
            assert_eq!(values, expected, "{language:?} to {}", provider.as_str());
            if language.is_none_or(|tag| tag.trim().is_empty()) {
                assert!(
                    !values
                        .iter()
                        .any(|value| value.eq_ignore_ascii_case("en") || value.starts_with("en-")),
                    "{} sent English for Auto-detect",
                    provider.as_str()
                );
            }
        }
    }
    // A tag is saved as typed; each model gets the documented spelling.
    for (provider, expected) in [
        (ProviderId::GroqWhisperTurbo, "en"),
        (ProviderId::OpenAiTranscribe, "en"),
        (ProviderId::ElevenLabsScribeV3, "en"),
        (ProviderId::DeepgramNova3, "en-US"),
    ] {
        let received = sent_request(provider, &adapter_request(provider, Some("EN-us")));
        assert_eq!(language_values(provider, &received), [expected]);
    }
}

#[test]
fn upgraded_adapters_preserve_empty_and_credential_errors_without_body_text() {
    for provider in ProviderId::ALL
        .into_iter()
        .filter(|id| *id != ProviderId::GroqWhisperTurbo)
    {
        for (status, body, code) in [
            (
                401,
                b"private provider body".as_slice(),
                ProviderErrorCode::CredentialRejected,
            ),
            (
                403,
                b"private provider body".as_slice(),
                ProviderErrorCode::CredentialRejected,
            ),
            (
                404,
                b"private provider body".as_slice(),
                ProviderErrorCode::RequestFailed,
            ),
            (
                503,
                b"private provider body".as_slice(),
                ProviderErrorCode::RequestFailed,
            ),
            (
                200,
                b"{\"text\":\" \"}".as_slice(),
                ProviderErrorCode::EmptyTranscript,
            ),
        ] {
            let server = TestServer::start(status, body, Duration::ZERO);
            let error = tauri::async_runtime::block_on(execute_with_verdict(
                provider,
                super::build_request(
                    provider,
                    &test_client(),
                    &adapter_request(provider, None),
                    "test-only-key",
                    &server.url,
                )
                .unwrap(),
                &vocabulary_request(None),
                Instant::now(),
                super::VerdictMode::Strict,
                None,
            ))
            .unwrap_err();
            assert_eq!(error.code, code);
            assert!(!error.to_string().contains("private provider body"));
        }
    }
}

struct TestServer {
    url: String,
    request: mpsc::Receiver<Vec<u8>>,
}

impl TestServer {
    fn start(status: u16, body: &'static [u8], body_delay: Duration) -> Self {
        Self::start_with_fixture(TestResponse {
            status,
            body,
            content_length: body.len(),
            body_delay,
            location: None,
        })
    }

    fn start_redirect(status: u16, location: String) -> Self {
        Self::start_with_fixture(TestResponse {
            status,
            body: b"",
            content_length: 0,
            body_delay: Duration::ZERO,
            location: Some(location),
        })
    }

    fn start_with_length(
        status: u16,
        body: &'static [u8],
        content_length: usize,
        body_delay: Duration,
    ) -> Self {
        Self::start_with_fixture(TestResponse {
            status,
            body,
            content_length,
            body_delay,
            location: None,
        })
    }

    fn start_with_fixture(response: TestResponse) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener should bind");
        let address = listener
            .local_addr()
            .expect("listener should have an address");
        let (send_request, request) = mpsc::sync_channel(1);
        thread::spawn(move || serve_once(listener, response, send_request));
        Self {
            url: format!("http://{address}"),
            request,
        }
    }

    fn received(self) -> Vec<u8> {
        self.request
            .recv_timeout(Duration::from_secs(1))
            .expect("server should capture request")
    }
}

struct TestResponse {
    status: u16,
    body: &'static [u8],
    content_length: usize,
    body_delay: Duration,
    location: Option<String>,
}

fn serve_once(
    listener: TcpListener,
    response: TestResponse,
    request_sink: mpsc::SyncSender<Vec<u8>>,
) {
    let (mut stream, _) = listener.accept().expect("loopback request should connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .expect("read timeout should apply");
    let request = read_http_request(&mut stream);
    let reason = if response.status == 200 {
        "OK"
    } else {
        "Error"
    };
    write!(
        stream,
        "HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
        response.status,
        response.content_length,
        response
            .location
            .as_ref()
            .map(|url| format!("Location: {url}\r\n"))
            .unwrap_or_default()
    )
    .expect("response headers should write");
    stream.flush().expect("response headers should flush");
    thread::sleep(response.body_delay);
    let _ = stream.write_all(response.body);
    let _ = request_sink.send(request);
}

fn read_http_request(stream: &mut impl Read) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        // A read error is never the end of a request: a non-blocking socket or a stalled
        // client must fail the test here, not hand an empty request to its assertions.
        let read = stream.read(&mut buffer).unwrap_or_else(|error| {
            panic!(
                "test HTTP server read failed after {} bytes: {error}",
                request.len()
            )
        });
        if read == 0 {
            break;
        }
        request.extend_from_slice(&buffer[..read]);
        let Some(header_end) = find_bytes(&request, b"\r\n\r\n") else {
            continue;
        };
        let content_length = parse_content_length(&request[..header_end]);
        if request.len() >= header_end + 4 + content_length {
            break;
        }
    }
    request
}

fn parse_content_length(headers: &[u8]) -> usize {
    String::from_utf8_lossy(headers)
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_owned)
        })
        .and_then(|value| value.parse().ok())
        .unwrap_or_default()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[test]
fn segments_groq_no_speech_is_distinct_from_low_confidence() {
    for segments in [
        json!([]),
        json!([{ "no_speech_prob": 0.6 }]),
        json!([{ "no_speech_prob": 1.0 }, { "no_speech_prob": 0.5 }]),
    ] {
        let error =
            super::groq::reject_low_confidence(&json!({ "text": "silence", "segments": segments }))
                .unwrap_err();
        assert_eq!(error.code, ProviderErrorCode::Silence);
    }
}

#[test]
fn segments_groq_capture_keeps_uncertain_text_but_whole_dictation_stays_strict() {
    let payload =
        json!({"text":"uncertain speech", "segments":[{"no_speech_prob":0.1, "avg_logprob":-1.0}]});
    assert_eq!(
        super::parse_transcript(
            ProviderId::GroqWhisperTurbo,
            &payload,
            &vocabulary_request(None),
            super::VerdictMode::CaptureSegment
        )
        .unwrap(),
        "uncertain speech"
    );
    let error = parse_transcript(
        ProviderId::GroqWhisperTurbo,
        &payload,
        &vocabulary_request(None),
        super::VerdictMode::Strict,
    )
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::LowConfidence);
}

#[test]
fn segments_groq_edge_evidence_uses_only_first_and_last_segments() {
    let payload = json!({"avg_logprob": -0.1, "no_speech_prob": 0.0, "segments": [
        {"avg_logprob": -0.2, "no_speech_prob": 0.1},
        {"avg_logprob": -3.0, "no_speech_prob": 1.0},
        {"avg_logprob": -0.3, "no_speech_prob": 0.2}
    ]});
    let edges = super::groq::edge_confidence(&payload).unwrap();
    assert!(edges.first.unwrap().confident());
    assert!(edges.last.unwrap().confident());
    for segment in [
        json!({}),
        json!({"avg_logprob":"bad", "no_speech_prob":0.1}),
        json!({"avg_logprob":-0.75,"no_speech_prob":0.1}),
        json!({"avg_logprob":-0.1,"no_speech_prob":0.60}),
    ] {
        let edges = super::groq::edge_confidence(&json!({"segments":[segment]})).unwrap();
        assert!(!edges.first.is_some_and(|edge| edge.confident()));
        assert!(!edges.last.is_some_and(|edge| edge.confident()));
    }
    assert!(super::groq::edge_confidence(&json!({})).is_none());
}

#[test]
fn deepgram_reads_only_its_transcript_path_and_preserves_empty_verdict() {
    for (text, expected) in [
        (" hi ", Ok("hi".to_owned())),
        ("", Err(ProviderErrorCode::EmptyTranscript)),
    ] {
        let payload = json!({"text": "wrong path", "results": {"channels": [{"alternatives": [{"transcript": text}]}]}});
        assert_eq!(
            parse_transcript(
                ProviderId::DeepgramNova3,
                &payload,
                &vocabulary_request(None),
                super::VerdictMode::Strict
            )
            .map_err(|error| error.code),
            expected
        );
    }
}

struct AdapterCase {
    provider: ProviderId,
    request: TranscriptionRequest,
    model: &'static str,
    verify: fn(&[u8], &TranscriptionRequest),
}

#[test]
fn adapters_send_each_provider_request_contract() {
    let cases = [
        {
            let language = Some("en-US");
            let request = vocabulary_request(language);
            AdapterCase {
                provider: ProviderId::OpenAiTranscribe,
                request,
                model: "gpt-transcribe",
                verify: openai_adapter_sends_transcribe_language_and_keywords,
            }
        },
        {
            let request = TranscriptionRequest {
                audio: Arc::from(*b"ECHO_AUDIO"),
                mime_type: "audio/wav".to_string(),
                file_name: "capture.wav".to_string(),
                dynamic_languages: Vec::new(),
                language: None,
                prompt: Some("Sample Echo".to_string()),
                keyterms: Vec::new(),
                options: Default::default(),
                diagnostics: false,
            };
            AdapterCase {
                provider: ProviderId::GroqWhisperTurbo,
                request,
                model: "whisper-large-v3-turbo",
                verify: groq_adapter_serializes_prompt_without_language,
            }
        },
        {
            let mut request = vocabulary_request(None);
            request.prompt = Some("say it ".repeat(200));
            request.keyterms = oversized_phrasebook();
            AdapterCase {
                provider: ProviderId::GroqWhisperTurbo,
                request,
                model: "whisper-large-v3-turbo",
                verify: groq_adapter_sends_only_the_terms_that_fit,
            }
        },
        {
            let mut request = adapter_request(ProviderId::ElevenLabsScribeV3, Some("pt-BR"));
            request.keyterms = vec![
                "Sample".into(),
                "a{b}".into(),
                "one two three four five six".into(),
            ];
            AdapterCase {
                provider: ProviderId::ElevenLabsScribeV3,
                request,
                model: "scribe_v3",
                verify: scribe_v3_adapter_sends_raw_pcm_and_explicit_options,
            }
        },
        {
            let language = Some("en-US");
            let mut request = vocabulary_request(language);
            request.keyterms = vec!["Sample Echo".into(), "a&b+#?".into()];
            AdapterCase {
                provider: ProviderId::DeepgramNova3,
                request,
                model: "nova-3",
                verify: deepgram_adapter_sends_encoded_query_and_exact_raw_audio,
            }
        },
        {
            let language = None;
            let mut request = vocabulary_request(language);
            request.keyterms = vec!["Sample Echo".into(), "a&b+#?".into()];
            AdapterCase {
                provider: ProviderId::DeepgramNova3,
                request,
                model: "nova-3",
                verify: deepgram_adapter_sends_encoded_query_and_exact_raw_audio,
            }
        },
    ];
    for case in cases {
        let (body, transcript): (&'static [u8], _) = match case.provider {
            ProviderId::DeepgramNova3 => (
                br#"{"results":{"channels":[{"alternatives":[{"transcript":"hi"}]}]}}"#,
                "hi",
            ),
            ProviderId::ElevenLabsScribeV3 => (br#"{"text":"hi"}"#, "hi"),
            _ => (br#"{"text":"ok"}"#, "ok"),
        };
        let server = TestServer::start(200, body, Duration::ZERO);
        let (request, usage) = frozen(case.provider, &case.request);
        let result = tauri::async_runtime::block_on(execute_with_verdict(
            case.provider,
            super::build_request(
                case.provider,
                &test_client(),
                &request,
                "test-only-key",
                &server.url,
            )
            .unwrap(),
            &request,
            Instant::now(),
            super::VerdictMode::Strict,
            Some((&usage, UsagePurpose::Whole)),
        ))
        .unwrap();
        assert_eq!(result.transcript, transcript);
        assert_eq!(result.provider_model, case.model);
        let received = server.received();
        check_evidence(&usage, case.provider, &request, &received);
        let [attempt] = &attempts(&usage)[..] else {
            unreachable!()
        };
        assert_eq!(
            (attempt.purpose, attempt.outcome),
            (UsagePurpose::Whole, "succeeded")
        );
        (case.verify)(&received, &request);
    }
}

fn openai_adapter_sends_transcribe_language_and_keywords(
    bytes: &[u8],
    _request: &TranscriptionRequest,
) {
    let received = String::from_utf8_lossy(bytes);
    assert!(received.starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
    assert!(received.contains("authorization: Bearer test-only-key\r\n"));
    for field in [
        "name=\"model\"\r\n\r\ngpt-transcribe",
        "name=\"languages[]\"\r\n\r\nen",
        "name=\"keywords[]\"\r\n\r\nSample",
        "name=\"prompt\"\r\n\r\nCustom instruction",
        "filename=\"capture.wav\"",
        "Content-Type: audio/wav",
        "ECHO_AUDIO",
    ] {
        assert!(received.contains(field), "missing field {field}");
    }
    assert_eq!(received.matches("name=\"keywords[]\"").count(), 1);
    assert_eq!(
        received
            .matches("name=\"keywords[]\"\r\n\r\nSample\r\n")
            .count(),
        1
    );
    assert!(!received.contains("name=\"language\""));
    assert!(!received.contains("a<b"));
    assert!(!received.contains("x\ny"));
}

fn groq_adapter_serializes_prompt_without_language(bytes: &[u8], _request: &TranscriptionRequest) {
    let received = String::from_utf8_lossy(bytes);
    assert!(!received.contains("name=\"language\""));
    assert!(received.contains("name=\"prompt\"\r\n\r\nSample Echo"));
    assert!(received.contains("name=\"response_format\"\r\n\r\nverbose_json"));
}

fn groq_adapter_sends_only_the_terms_that_fit(bytes: &[u8], request: &TranscriptionRequest) {
    let sent = prompt_terms(bytes, &request.keyterms);
    assert!((17..100).contains(&sent.len()), "{}", sent.len());
    assert!(sent.ends_with(&request.keyterms[83..]));
}

fn scribe_v3_adapter_sends_raw_pcm_and_explicit_options(
    bytes: &[u8],
    request: &TranscriptionRequest,
) {
    let received = String::from_utf8_lossy(bytes);
    assert!(received.starts_with("POST /v1/speech-to-text HTTP/1.1"));
    assert!(received.contains("xi-api-key: test-only-key\r\n"));
    assert!(!received.contains("authorization:"));
    // Only the valid term is sent, and the prompt is not.
    assert_eq!(form_values(bytes, "keyterms"), ["Sample"]);
    assert!(!received.contains("a{b}"));
    assert!(!received.contains("one two three four five six"));
    assert!(!received.contains("name=\"prompt\""));
    for (field, expected) in [
        ("model_id", "scribe_v3"),
        ("language_code", "pt"),
        ("file_format", "pcm_s16le_16"),
        ("no_verbatim", "true"),
        ("tag_audio_events", "false"),
        ("diarize", "false"),
        ("timestamps_granularity", "word"),
    ] {
        assert_eq!(form_values(bytes, field), [expected], "{field}");
    }
    let head = b"name=\"file\"; filename=\"echo-dictation.pcm\"\r\nContent-Type: application/octet-stream\r\n\r\n";
    let start = find_bytes(bytes, head).expect("the PCM part") + head.len();
    // The samples follow the WAV header and nothing else does.
    let pcm = &request.audio[44..];
    assert_eq!(&bytes[start..start + pcm.len()], pcm);
    assert!(bytes[start + pcm.len()..].starts_with(b"\r\n--"));
    assert!(find_bytes(bytes, b"RIFF").is_none());
}

fn deepgram_adapter_sends_encoded_query_and_exact_raw_audio(
    bytes: &[u8],
    request: &TranscriptionRequest,
) {
    let language = request.language.as_deref();
    let header_end = find_bytes(bytes, b"\r\n\r\n").unwrap();
    assert_eq!(&bytes[header_end + 4..], request.audio.as_ref());
    let headers = String::from_utf8_lossy(&bytes[..header_end]);
    let target = headers
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap();
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).unwrap();
    assert_eq!(url.path(), "/v1/listen");
    let pairs = url.query_pairs().collect::<Vec<_>>();
    assert_eq!(
        pairs
            .iter()
            .map(|(key, value)| (key.as_ref(), value.as_ref()))
            .collect::<Vec<_>>(),
        [
            ("model", "nova-3"),
            ("smart_format", "true"),
            ("language", language.unwrap_or("multi")),
            ("mip_opt_out", "true"),
            ("keyterm", "Sample Echo"),
            ("keyterm", "a&b+#?")
        ]
    );
    assert!(!target.contains("test-only-key"));
    assert!(headers.contains("authorization: Token test-only-key"));
    assert!(headers.contains("content-type: audio/wav"));
    assert!(!headers.contains("multipart"));
}

#[test]
#[should_panic(expected = "test HTTP server read failed after 0 bytes")]
fn test_http_server_fails_on_a_read_error() {
    struct WouldBlock;
    impl Read for WouldBlock {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::WouldBlock.into())
        }
    }
    read_http_request(&mut WouldBlock);
}

#[test]
fn dynamic_languages_keep_all_ordered_hints_only_on_supported_routes() {
    let ids = ["es", "en", "zh", "pt", "fr", "nl", "de", "it", "ko", "ja"];
    for provider in ProviderId::ALL {
        let mut request = adapter_request(provider, None);
        request.dynamic_languages = ids.map(str::to_owned).to_vec();
        let received = sent_request(provider, &request);
        let fields = language_values(provider, &received);
        let text = String::from_utf8_lossy(&received);
        match provider {
            ProviderId::OpenAiTranscribe => {
                assert_eq!(fields, ids);
                assert_eq!(text.matches("name=\"languages[]\"").count(), ids.len());
            }
            ProviderId::DeepgramNova3 => {
                assert_eq!(fields, ["multi"]);
                assert_eq!(query_values(&received, "language_hint"), ids);
            }
            // The first favorite is the main language, the rest are secondary, in order.
            ProviderId::ElevenLabsScribeV3 => {
                assert_eq!(fields, ids[..1]);
                assert_eq!(form_values(&received, "secondary_language_codes"), ids[1..]);
            }
            _ => {
                assert!(fields.is_empty());
                assert!(!text.contains("name=\"format\""));
                assert!(!text.contains("language_hint"));
                assert!(!text.contains("secondary_language_codes"));
            }
        }
    }
}

// Keep: each option reaches the one field it controls, on its own.
#[test]
fn request_options_turn_off_filler_removal_and_training_opt_out() {
    for (remove_fillers, training_opt_out) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let sent = |provider| {
            let request = TranscriptionRequest {
                options: RequestOptions {
                    remove_fillers,
                    training_opt_out,
                },
                ..adapter_request(provider, None)
            };
            sent_request(provider, &request)
        };
        assert_eq!(
            form_values(&sent(ProviderId::ElevenLabsScribeV3), "no_verbatim"),
            [remove_fillers.to_string()]
        );
        assert_eq!(
            query_values(&sent(ProviderId::DeepgramNova3), "mip_opt_out"),
            vec!["true"; usize::from(training_opt_out)]
        );
    }
}

/// 100 terms of ten letters, except the oldest, which is short enough for the room that
/// longer terms leave over.
fn oversized_phrasebook() -> Vec<String> {
    (0..100_u8)
        .map(|index| {
            if index == 0 {
                return "zed".into();
            }
            let letter = |value: u8| char::from(b'a' + value);
            format!("fixture{}{}s", letter(index / 26), letter(index % 26))
        })
        .collect()
}

// Keep: an oversized Phrasebook sends the newest terms that fit, in saved order. A term that
// does not fit is skipped, not the end of the list.
#[test]
fn oversized_phrasebooks_send_the_newest_terms_that_fit() {
    let terms = oversized_phrasebook();
    let sent = |provider, field: fn(&[u8]) -> Vec<String>| {
        let request = TranscriptionRequest {
            keyterms: terms.clone(),
            ..adapter_request(provider, None)
        };
        field(&sent_request(provider, &request))
    };

    // 45 terms cost 11 each; the 5 left over hold the oldest term.
    let deepgram = sent(ProviderId::DeepgramNova3, |bytes| {
        query_values(bytes, "keyterm")
    });
    assert_eq!(deepgram, [&terms[..1], &terms[55..]].concat());
    assert_eq!(
        deepgram.iter().map(|term| term.len() + 1).sum::<usize>(),
        499
    );

    let openai = sent(ProviderId::OpenAiTranscribe, |bytes| {
        form_values(bytes, "keywords[]")
    });
    assert_eq!(openai, terms[50..]);

    let scribe = sent(ProviderId::ElevenLabsScribeV3, |bytes| {
        form_values(bytes, "keyterms")
    });
    assert_eq!(scribe, terms);
}

// Keep: Groq has one 224-token field for the custom prompt and the terms. Neither may push
// the other out, and the estimate must hold for text that costs a full token per byte.
#[test]
fn groq_prompt_fits_the_custom_prompt_and_the_newest_terms() {
    fn estimate(text: &str) -> f64 {
        let cheap = text
            .bytes()
            .filter(|byte| byte.is_ascii_lowercase() || *byte == b' ')
            .count();
        text.len() as f64 - cheap as f64 / 2.0
    }
    let terms = oversized_phrasebook();
    for (name, custom, kept) in [
        ("words", "say it ".repeat(200), "say it say"),
        ("one long word", "x".repeat(1_000), "xxxxxxxxxx"),
        ("two-byte letters", "é".repeat(500), "éééééééééé"),
        // One early space must not cost the text after it: Japanese and Chinese have none.
        (
            "early space",
            format!("Notas: {}", "語".repeat(600)),
            "Notas: 語語語語語語語語語語",
        ),
    ] {
        let prompt = super::groq::prompt(Some(&custom), &terms, true);
        let text = prompt.text.unwrap();
        assert!(prompt.cut, "{name}");
        assert!(estimate(&text) <= 224.0, "{name}: {}", estimate(&text));
        let (custom_part, list) = text.split_once("\n\n").unwrap();
        assert!(custom_part.starts_with(kept) && custom.starts_with(custom_part));
        assert!(
            name != "words" || custom[custom_part.len()..].starts_with(' '),
            "{name}: cut inside a word"
        );
        let list: Vec<_> = list.strip_suffix('.').unwrap().split(", ").collect();
        assert_eq!(list.len(), prompt.terms, "{name}");
        // Their 112 tokens hold 17 terms of 6.5 each, the newest ones.
        assert_eq!(list[list.len() - 17..], terms[83..], "{name}");
    }

    // Alone, the terms fill the whole budget.
    let alone = super::groq::prompt(None, &terms, true);
    assert!(!alone.cut);
    assert!(estimate(alone.text.as_deref().unwrap()) <= 224.0);
    assert!(alone.terms > 30);

    // A short custom prompt stays whole, and terms take the room it leaves.
    let short = super::groq::prompt(Some("Team notes"), &terms, false);
    assert!(!short.cut && short.terms > 17);
    assert!(short.text.unwrap().starts_with("Team notes\n\n"));

    // The English sentence gives way before a term does.
    let some = &terms[70..];
    let english = super::groq::prompt(None, some, true);
    assert_eq!(english.terms, 30);
    assert_eq!(english.text, Some(format!("{}.", some.join(", "))));
}

/// The ways a request of a recording is sent.
#[derive(Clone, Copy, Debug)]
enum Path {
    /// A piece of a recording with a local fallback.
    Once,
    /// A piece of a recording without one.
    Segment,
    Strict,
}

const PATHS: [Path; 3] = [Path::Once, Path::Segment, Path::Strict];

async fn send_measured(
    path: Path,
    client: &reqwest::Client,
    (provider, request, key): (ProviderId, &TranscriptionRequest, &str),
    url: &str,
    usage: &RecordingUsage,
) -> Result<super::TranscriptionResult, super::ProviderError> {
    let measured = (usage, UsagePurpose::Segment);
    match path {
        Path::Once => super::send_once(client, provider, request, key, url, measured).await,
        Path::Segment => super::send_segment(client, provider, request, key, url, measured).await,
        Path::Strict => {
            let built = super::build_request(provider, client, request, key, url)?;
            let (now, verdict) = (Instant::now(), super::VerdictMode::Strict);
            execute_with_verdict(provider, built, request, now, verdict, Some(measured)).await
        }
    }
}

// Keep: the outcome says whether the provider gave a readable answer, whatever Echo makes of it, and
// what a reply reports about its own usage is kept even when the reply is useless. The caller's
// verdict stays as it was.
#[test]
fn an_outcome_tells_a_readable_answer_from_an_unreadable_one() {
    use ProviderErrorCode::*;
    use ProviderId::*;
    let silent = json!({"text": "Thank you.", "segments": [{"no_speech_prob": 0.9}]});
    let unsure = json!({"text": "hi", "segments": [{"no_speech_prob": 0.1, "avg_logprob": -1.0}]});
    let nova = |transcript: serde_json::Value| {
        json!({"metadata": {"duration": 25.933313},
            "results": {"channels": [{"alternatives": [{"transcript": transcript}]}]}})
    };
    let tokens = json!({"type": "tokens", "input_tokens": 14, "output_tokens": 0});
    let usage_only = json!({"usage": tokens});
    let nothing = UsageReport::default();
    let seconds = UsageReport {
        ms: Some(25_933),
        ..nothing
    };
    let counted = UsageReport {
        input_tokens: Some(14),
        output_tokens: Some(0),
        ..nothing
    };
    for (case, provider, status, body, outcome, reported, verdicts) in [
        (
            "text",
            DeepgramNova3,
            200,
            nova(json!("hi")).to_string(),
            "succeeded",
            seconds,
            [None; 3],
        ),
        (
            "empty",
            DeepgramNova3,
            200,
            nova(json!("")).to_string(),
            "succeeded",
            seconds,
            [Some(EmptyTranscript); 3],
        ),
        (
            "silent",
            GroqWhisperTurbo,
            200,
            silent.to_string(),
            "succeeded",
            nothing,
            [Some(Silence), Some(Silence), Some(LowConfidence)],
        ),
        (
            "unsure",
            GroqWhisperTurbo,
            200,
            unsure.to_string(),
            "succeeded",
            nothing,
            [None, None, Some(LowConfidence)],
        ),
        (
            "no segments",
            GroqWhisperTurbo,
            200,
            json!({"segments": []}).to_string(),
            "failed",
            nothing,
            [Some(InvalidResponse), Some(Silence), Some(LowConfidence)],
        ),
        (
            "missing",
            OpenAiTranscribe,
            200,
            usage_only.to_string(),
            "failed",
            counted,
            [
                Some(InvalidResponse),
                Some(EmptyTranscript),
                Some(EmptyTranscript),
            ],
        ),
        (
            "no string",
            DeepgramNova3,
            200,
            nova(json!(5)).to_string(),
            "failed",
            seconds,
            [
                Some(InvalidResponse),
                Some(EmptyTranscript),
                Some(EmptyTranscript),
            ],
        ),
        (
            "malformed",
            ElevenLabsScribeV3,
            200,
            "private body".into(),
            "failed",
            nothing,
            [Some(InvalidResponse); 3],
        ),
        (
            "oversized",
            OpenAiTranscribe,
            200,
            String::new(),
            "failed",
            nothing,
            [Some(InvalidResponse); 3],
        ),
        (
            "refused",
            ElevenLabsScribeV3,
            401,
            usage_only.to_string(),
            "failed",
            nothing,
            [Some(CredentialRejected); 3],
        ),
        (
            "failed",
            OpenAiTranscribe,
            500,
            usage_only.to_string(),
            "failed",
            nothing,
            [Some(RequestFailed); 3],
        ),
        (
            "redirect",
            OpenAiTranscribe,
            302,
            String::new(),
            "failed",
            nothing,
            [Some(RequestFailed); 3],
        ),
    ] {
        for (path, verdict) in PATHS.into_iter().zip(verdicts) {
            let body: &'static [u8] = body.clone().leak().as_bytes();
            let length = if case == "oversized" {
                MAX_PROVIDER_RESPONSE_BYTES + 1
            } else {
                body.len()
            };
            let server = TestServer::start_with_length(status, body, length, Duration::ZERO);
            let usage = RecordingUsage::default();
            let request = request_with_audio(level_wav(&[(0.1, 0.1)]), false);
            let sent = (provider, &request, "test-only-key");
            let result = tauri::async_runtime::block_on(send_measured(
                path,
                &test_client(),
                sent,
                &server.url,
                &usage,
            ));
            let case = format!("{case} {path:?}");
            assert_eq!(result.err().map(|error| error.code), verdict, "{case}");
            let noted = attempts(&usage);
            assert_eq!(noted.len(), 1, "{case}");
            assert_eq!(
                (noted[0].outcome, noted[0].samples),
                (outcome, Some(1_600)),
                "{case}"
            );
            assert_eq!(noted[0].hosted.unwrap().reported, reported, "{case}");
        }
    }
}

// Keep: a request that never starts leaves no trace, and one that did is noted before its answer,
// whether the answer comes too late or nobody waits for it any more.
#[test]
fn a_request_is_noted_when_it_starts_and_never_before() {
    let input = request_with_audio(level_wav(&[(0.1, 0.1)]), false);
    let no_mime = TranscriptionRequest {
        mime_type: "not a mime".into(),
        ..input.clone()
    };
    let unknown = vocabulary_request(None);
    let quick = |millis| {
        let client = super::http_client_builder().https_only(false);
        client
            .timeout(Duration::from_millis(millis))
            .build()
            .unwrap()
    };
    for path in PATHS {
        // Nothing listens here, so a request that starts by mistake fails and is noted.
        let nowhere = "http://127.0.0.1:9";
        for provider in ProviderId::ALL {
            let usage = RecordingUsage::default();
            // The key fails in the builder of two adapters and in the request of the others.
            let sent = (provider, &input, "test\nonly");
            let result = tauri::async_runtime::block_on(send_measured(
                path,
                &test_client(),
                sent,
                nowhere,
                &usage,
            ));
            assert_eq!(result.unwrap_err().code, ProviderErrorCode::RequestFailed);
            assert!(attempts(&usage).is_empty(), "{provider:?} {path:?}");
        }
        let usage = RecordingUsage::default();
        for (provider, request) in [
            (ProviderId::OpenAiTranscribe, &no_mime),
            (ProviderId::ElevenLabsScribeV3, &unknown),
        ] {
            let sent = (provider, request, "test-only-key");
            let client = test_client();
            let sending = send_measured(path, &client, sent, nowhere, &usage);
            let error = tauri::async_runtime::block_on(sending).unwrap_err();
            assert_eq!(error.code, ProviderErrorCode::InvalidAudio);
        }
        let sent = (ProviderId::OpenAiTranscribe, &input, "test-only-key");
        let client = test_client();
        drop(send_measured(path, &client, sent, nowhere, &usage));
        assert!(attempts(&usage).is_empty(), "{path:?}");

        // The connection is accepted by the system, and nobody ever answers.
        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let late = TestServer::start(200, b"{\"text\":\"late\"}", Duration::from_millis(250));
        for (url, client) in [(&url, quick(75)), (&late.url, quick(75))] {
            let sending = send_measured(path, &client, sent, url, &usage);
            let error = tauri::async_runtime::block_on(sending).unwrap_err();
            assert_eq!(error.code, ProviderErrorCode::Timeout);
        }
        tauri::async_runtime::block_on(async {
            let mut sending = Box::pin(send_measured(path, &client, sent, &url, &usage));
            assert!(poll_once(sending.as_mut()).await.is_pending());
            assert_eq!(attempts(&usage).last().unwrap().outcome, "pending");
        });
        let outcomes: Vec<_> = attempts(&usage).iter().map(|sent| sent.outcome).collect();
        assert_eq!(outcomes, ["timeout", "timeout", "canceled"], "{path:?}");
    }
}

/// Polls `future` once.
async fn poll_once<F: std::future::Future>(
    mut future: std::pin::Pin<&mut F>,
) -> std::task::Poll<F::Output> {
    std::future::poll_fn(|context| std::task::Poll::Ready(future.as_mut().poll(context))).await
}

// Keep: a number the provider gives is stored as given, in whole milliseconds or whole tokens. One
// that is missing or cannot be right stays unknown and is never turned into zero.
#[test]
fn reported_usage_is_taken_only_when_it_can_be_right() {
    for (seconds, ms) in [
        (json!(25.933313), Some(25_933)),
        (json!(1.001), Some(1_001)),
        (json!(7), Some(7_000)),
        (json!(0), Some(0)),
        (json!(0.0), Some(0)),
        (json!(0.0006), Some(1)),
        // A float skips the odd numbers from 2^53 on.
        (
            json!(9_007_199_254_740_991_u64),
            Some(9_007_199_254_740_991_000),
        ),
        (
            json!(9_007_199_254_740_992_u64),
            Some(9_007_199_254_740_992_000),
        ),
        (
            json!(9_007_199_254_740_993_u64),
            Some(9_007_199_254_740_993_000),
        ),
        // The last whole second that the database can hold, and the next.
        (
            json!(9_223_372_036_854_775_u64),
            Some(9_223_372_036_854_775_000),
        ),
        (json!(9_223_372_036_854_776_u64), None),
        (json!(u64::MAX), None),
        (json!(-1), None),
        (json!(0.0004), None),
        (json!(-0.5), None),
        (json!(9.3e15), None),
        (json!(1e308), None),
        (json!("7"), None),
        (json!(null), None),
    ] {
        for (provider, payload) in [
            (
                ProviderId::DeepgramNova3,
                json!({"metadata": {"duration": seconds}}),
            ),
            (
                ProviderId::OpenAiTranscribe,
                json!({"usage": {"type": "duration", "seconds": seconds}}),
            ),
        ] {
            let expected = UsageReport {
                ms,
                ..Default::default()
            };
            assert_eq!(super::reported(provider, &payload), expected, "{payload}");
            assert!(expected.can_come_from(provider), "{payload}");
        }
    }
    // The input, the output, then the audio and the text in the input.
    let too_many = i64::MAX as u64 + 1;
    for (usage, expected) in [
        (
            json!({"input_tokens": 14, "output_tokens": 45, "input_token_details": {"audio_tokens": 10, "text_tokens": 4}}),
            [Some(14), Some(45), Some(10), Some(4)],
        ),
        (
            json!({"input_tokens": 0, "output_tokens": 0, "input_token_details": {"audio_tokens": 0, "text_tokens": 0}}),
            [Some(0); 4],
        ),
        (
            json!({"input_tokens": 14, "input_token_details": {"audio_tokens": 10}}),
            [Some(14), None, Some(10), None],
        ),
        (
            json!({"output_tokens": 45, "input_token_details": {"text_tokens": 4}}),
            [None, Some(45), None, Some(4)],
        ),
        (
            json!({"input_tokens": 1.5, "output_tokens": -1, "input_token_details": {"audio_tokens": "10", "text_tokens": null}}),
            [None; 4],
        ),
        (
            json!({"input_tokens": too_many, "output_tokens": i64::MAX}),
            [None, Some(i64::MAX as u64), None, None],
        ),
        (
            json!({"input_tokens": 14, "output_tokens": 45, "input_token_details": {"audio_tokens": 10, "text_tokens": 5}}),
            [Some(14), Some(45), None, None],
        ),
        (
            json!({"input_tokens": 14, "input_token_details": {"audio_tokens": 15}}),
            [Some(14), None, None, None],
        ),
        (json!({}), [None; 4]),
    ] {
        let [input_tokens, output_tokens, audio_input_tokens, text_input_tokens] = expected;
        let report = |kind: serde_json::Value| {
            let mut usage = usage.clone();
            usage["type"] = kind;
            super::reported(ProviderId::OpenAiTranscribe, &json!({"usage": usage}))
        };
        let expected = UsageReport {
            ms: None,
            input_tokens,
            output_tokens,
            audio_input_tokens,
            text_input_tokens,
        };
        assert_eq!(report(json!("tokens")), expected, "{usage}");
        assert!(expected.can_come_from(ProviderId::OpenAiTranscribe));
        for other in [json!("duration"), json!("credits"), json!(null)] {
            assert_eq!(report(other), UsageReport::default(), "{usage}");
        }
    }
}

// Keep: every upload has thirty seconds of its own until the last byte of its reply, and the overlay
// names its company after ten. A check of a key belongs to no recording and tells nobody.
#[test]
fn an_upload_is_slow_after_ten_seconds_and_over_after_thirty() {
    use super::keys::KeyProvider;
    use crate::services::dictation::hosted_wait::{fixture::Told, Waiting};
    use crate::services::dictation::hosted_wait::{HOSTED_TIMEOUT, HOSTED_WARNING};
    use crate::services::dictation::live::tests::harness::{run, tick};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const MOMENT: Duration = Duration::from_millis(1);
    let input = request_with_audio(level_wav(&[(0.1, 0.1)]), false);
    let nova = json!({"results": {"channels": [{"alternatives": [{"transcript": "hi"}]}]}});
    for (provider, company) in [
        (ProviderId::GroqWhisperTurbo, KeyProvider::Groq),
        (ProviderId::OpenAiTranscribe, KeyProvider::OpenAi),
        (ProviderId::ElevenLabsScribeV3, KeyProvider::ElevenLabs),
        (ProviderId::DeepgramNova3, KeyProvider::Deepgram),
    ] {
        let reply = match provider {
            ProviderId::DeepgramNova3 => nova.to_string(),
            _ => json!({"text": "hi"}).to_string(),
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            reply.len()
        );
        for path in PATHS.map(Some).into_iter().chain([None]) {
            run(async {
                let case = format!("{provider:?} {path:?}");
                let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", server.local_addr().unwrap());
                let told = Told::default();
                let mut usage = RecordingUsage::default();
                usage.waits = told.waits.clone();
                let send = || {
                    let (input, url, usage) = (input.clone(), url.clone(), usage.clone());
                    tokio::spawn(async move {
                        let (client, key) = (test_client(), "test-only-key");
                        let Some(path) = path else {
                            let verdict = super::VerdictMode::Strict;
                            let sent = (&client, provider, &input, key, &*url);
                            let (client, provider, input, key, url) = sent;
                            return super::send_with_verdict(
                                client, provider, input, key, url, verdict, None,
                            )
                            .await;
                        };
                        send_measured(path, &client, (provider, &input, key), &url, &usage).await
                    })
                };
                let accept = async || {
                    let (mut stream, _) = server.accept().await.unwrap();
                    assert!(stream.read(&mut [0; 1024]).await.unwrap() > 0);
                    stream
                };
                let slow = path.map(|_| Waiting::Speech(company));
                let warned: Vec<Vec<_>> = slow.map(|slow| vec![slow]).into_iter().collect();
                // The first one gets no answer and the second one only half of it. The one after
                // them is a retry, and has all of its time again.
                for (answered, before) in [("never", 0), ("half", 2), ("late", 4)] {
                    let before = if path.is_some() { before } else { 0 };
                    let sending = send();
                    let mut stream = accept().await;
                    if answered == "half" {
                        stream.write_all(head.as_bytes()).await.unwrap();
                        stream.write_all(&reply.as_bytes()[..3]).await.unwrap();
                    }
                    tick(HOSTED_WARNING - MOMENT).await;
                    assert_eq!(told.all().len(), before, "{case} {answered}");
                    tick(MOMENT).await;
                    assert_eq!(told.all()[before..], warned, "{case} {answered}");
                    tick(HOSTED_TIMEOUT - HOSTED_WARNING - MOMENT).await;
                    assert!(!sending.is_finished(), "{case} {answered}");
                    if answered == "late" {
                        let all = format!("{head}{reply}");
                        stream.write_all(all.as_bytes()).await.unwrap();
                        assert_eq!(sending.await.unwrap().unwrap().transcript, "hi", "{case}");
                    } else {
                        tick(MOMENT).await;
                        let error = sending.await.unwrap().unwrap_err();
                        assert_eq!(error.code, ProviderErrorCode::Timeout, "{case} {answered}");
                    }
                    let after = before + 2 * warned.len();
                    assert_eq!(told.all().len(), after, "{case} {answered}");
                    assert!(told.all().last().is_none_or(Vec::is_empty), "{case}");
                }
                let noted = attempts(&usage);
                let outcomes: Vec<_> = noted.iter().map(|sent| sent.outcome).collect();
                let expected: &[_] = match path {
                    Some(_) => &["timeout", "timeout", "succeeded"],
                    None => &[],
                };
                assert_eq!(outcomes, expected, "{case}");
            });
        }
    }
}
