//! A Hosted recording that finishes with the chosen local model. The provider and the local
//! engine answer in this process: no request, model file or helper is involved.
use super::*;
use crate::services::dictation::fallback::{Failure, Fallback, Open, Stage};
use crate::services::local_engine::{Call, Engine, FAKE_STAGES};
use crate::storage::{HostedFallback, LocalModel, LOCAL_MODEL_Q8};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use tokio::sync::oneshot;

/// The local model of a test. It keeps what it heard and does what the test tells it.
#[derive(Default)]
pub(super) struct Helper {
    pub opens: AtomicUsize,
    pub heard: Mutex<Vec<Arc<[u8]>>>,
    pub finishes: AtomicUsize,
    pub missing: AtomicBool,
    /// The run at this position fails.
    pub fail_run: Mutex<Option<usize>>,
    pub fail_finish: AtomicBool,
    pub quiet: AtomicBool,
    pub hold: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// The answer to every run, instead of the ordinal of its piece.
    pub words: Mutex<Option<&'static str>>,
}

impl Helper {
    pub fn open(self: &Arc<Self>) -> Open {
        let helper = self.clone();
        Arc::new(move |choice: HostedFallback, _| {
            assert_eq!(choice, chosen());
            helper.opens.fetch_add(1, Ordering::SeqCst);
            let (helper, missing) = (helper.clone(), helper.missing.load(Ordering::SeqCst));
            Box::pin(async move {
                (!missing).then(|| {
                    Engine::fake(LOCAL_MODEL_Q8, Arc::new(move |call| helper.answer(call)))
                })
            })
        })
    }

    fn answer(&self, call: Call<'_>) -> Option<String> {
        let Call::Run(audio) = call else {
            self.finishes.fetch_add(1, Ordering::SeqCst);
            return (!self.fail_finish.load(Ordering::SeqCst)).then(String::new);
        };
        let position = {
            let mut heard = self.heard.lock().unwrap();
            heard.push(audio.clone());
            heard.len() - 1
        };
        if let Some(hold) = self.hold.lock().unwrap().as_ref() {
            let _ = hold.recv();
        }
        if *self.fail_run.lock().unwrap() == Some(position) {
            return None;
        }
        let words = *self.words.lock().unwrap();
        Some(if self.quiet.load(Ordering::SeqCst) {
            String::new()
        } else if let Some(words) = words {
            words.into()
        } else {
            format!("local-{}", ordinal(audio))
        })
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        (
            self.opens.load(Ordering::SeqCst),
            self.heard.lock().unwrap().len(),
            self.finishes.load(Ordering::SeqCst),
        )
    }
}

/// A failed recording can finish here, because the local model of `Helper` answers.
pub(super) const RUNS_LOCALLY: bool = true;

pub(super) fn chosen() -> HostedFallback {
    HostedFallback {
        model: LocalModel::ParakeetQ8,
        locale: None,
    }
}

fn configured() -> FrozenJobSettings {
    FrozenJobSettings {
        fallback: Some(chosen()),
        keyterms: vec!["Invented".into()],
        ..settings()
    }
}

fn ordinal(audio: &[u8]) -> u16 {
    u16::from_le_bytes([audio[44], audio[45]])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sent {
    Piece(u16),
    Pair,
    Whole,
}

/// A provider that answers "hosted-n" unless a test says otherwise.
#[derive(Default)]
struct Paid {
    sent: Mutex<Vec<Sent>>,
    fail: Vec<(u16, SttJobErrorCode)>,
    /// The answer to a piece waits until the test opens its gate.
    gates: Mutex<HashMap<u16, oneshot::Receiver<()>>>,
    waiting: AtomicUsize,
    key_changed: AtomicBool,
    /// The answer to every piece, instead of its ordinal.
    words: Option<&'static str>,
    retired: AtomicUsize,
}

struct Waiting<'a>(&'a AtomicUsize);
impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

type Answer<'a> =
    Pin<Box<dyn Future<Output = Result<TranscriptionResult, SttJobError>> + Send + 'a>>;

impl Paid {
    fn failing(fail: &[(u16, SttJobErrorCode)]) -> Arc<Self> {
        Arc::new(Self {
            fail: fail.to_vec(),
            ..Default::default()
        })
    }

    fn gate(&self, ordinal: u16) -> oneshot::Sender<()> {
        let (open, gate) = oneshot::channel();
        self.gates.lock().unwrap().insert(ordinal, gate);
        open
    }

    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }

    fn result(settings: &FrozenJobSettings, transcript: String) -> TranscriptionResult {
        TranscriptionResult {
            transcript,
            provider_id: settings.provider_id,
            provider_model: hosted(settings).model(),
            provider_ms: 1,
            edges: default_edges(hosted(settings)),
        }
    }
}

impl SegmentProvider for Paid {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        Box::pin(async move {
            if !can_dispatch() {
                return Err(fixture_error(SttJobErrorCode::JobCanceled));
            }
            let ordinal = ordinal(&audio);
            self.sent.lock().unwrap().push(Sent::Piece(ordinal));
            let gate = self.gates.lock().unwrap().remove(&ordinal);
            if let Some(gate) = gate {
                let _waiting = Waiting::new(&self.waiting);
                let _ = gate.await;
            }
            match self.fail.iter().find(|(id, _)| *id == ordinal) {
                Some((_, code)) => Err(fixture_error(*code)),
                None => {
                    let text = self
                        .words
                        .map_or(format!("hosted-{ordinal}"), str::to_owned);
                    Ok(Self::result(&settings, text))
                }
            }
        })
    }

    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        _: Arc<[u8]>,
        _: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        self.sent.lock().unwrap().push(Sent::Pair);
        Box::pin(async move { Ok(Self::result(&settings, "hosted-pair".into())) })
    }

    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        _: NativeAudioArtifact,
        _: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        self.sent.lock().unwrap().push(Sent::Whole);
        Box::pin(async move { Ok(Self::result(&settings, "hosted-whole".into())) })
    }

    fn key_is_current(&self) -> bool {
        !self.key_changed.load(Ordering::SeqCst)
    }

    fn retire(&self) {
        self.retired.fetch_add(1, Ordering::SeqCst);
    }
}

/// A sealed recording. The first sample of each piece is its ordinal.
fn pieces(count: u16, piece_ms: u64, silent: &[u16]) -> NativeAudioArtifact {
    let mut bundle = audio(1, true, None);
    bundle.metadata.duration_ms = u64::from(count) * piece_ms;
    bundle.segments = (0..count)
        .map(|ordinal| AudioSegment {
            protected_samples: None,
            ordinal: ordinal.into(),
            cut_kind: crate::audio::SegmentCutKind::Valley,
            duration_ms: piece_ms,
            bytes: (!silent.contains(&ordinal)).then(|| {
                let mut wav = crate::audio::encode_wav(&[0.2; 16], 16_000, 1);
                wav[44..46].copy_from_slice(&ordinal.to_le_bytes());
                Arc::from(wav)
            }),
        })
        .collect::<Vec<_>>()
        .into();
    bundle
}

/// The same recording while it still runs, with its first `count` pieces.
fn so_far(audio: &NativeAudioArtifact, count: usize) -> NativeAudioArtifact {
    let mut open = audio.clone();
    open.is_complete = false;
    open.segments = audio.segments[..count].to_vec().into();
    open
}

struct Dictation<P = Paid> {
    run: Arc<SegmentedDictation>,
    paid: Arc<P>,
    helper: Arc<Helper>,
    stages: Arc<Mutex<Vec<Stage>>>,
    /// Every text the preview was told.
    shown: Arc<Mutex<Vec<String>>>,
}

impl<P: SegmentProvider + 'static> Dictation<P> {
    fn new(paid: Arc<P>, settings: FrozenJobSettings) -> Self {
        let jobs = TranscriptionJobs::default();
        let registry = jobs.clone();
        let shown = Arc::<Mutex<Vec<_>>>::default();
        let preview = shown.clone();
        let run = SegmentedDictation::new_with_publisher(
            request(),
            jobs,
            paid.clone(),
            Arc::new(move |request| registry.admit_initial(request.clone(), settings.clone())),
            Arc::new(move |event| preview.lock().unwrap().push(event.text)),
        );
        let (helper, stages) = (Arc::new(Helper::default()), Arc::<Mutex<Vec<_>>>::default());
        let seen = stages.clone();
        let hook = Fallback {
            open: helper.open(),
            notify: Arc::new(move |job, stage| {
                assert_eq!(job.request.intent_id, "intent");
                seen.lock().unwrap().push(stage);
            }),
        };
        assert!(run.fallback.set(hook).is_ok());
        Self {
            run,
            paid,
            helper,
            stages,
            shown,
        }
    }

    fn stages(&self) -> Vec<Stage> {
        self.stages.lock().unwrap().clone()
    }

    fn heard(&self) -> Vec<u16> {
        let heard = self.helper.heard.lock().unwrap();
        heard.iter().map(|audio| ordinal(audio)).collect()
    }
}

impl Dictation {
    fn sent_pieces(&self) -> Vec<u16> {
        let mut sent: Vec<_> = self
            .paid
            .sent()
            .into_iter()
            .map(|sent| match sent {
                Sent::Piece(ordinal) => ordinal,
                other => panic!("a configured recording sent {other:?}"),
            })
            .collect();
        sent.sort_unstable();
        sent
    }
}

fn local_text(ordinals: impl IntoIterator<Item = u16>) -> String {
    let words: Vec<_> = ordinals.into_iter().map(|n| format!("local-{n}")).collect();
    words.join(" ")
}

// Keep: only the listed failures move a recording to the local model, once, and the local text
// replaces every Hosted word. A configured recording never repeats a request, whatever failed.
#[test]
fn each_listed_failure_runs_the_whole_recording_locally_once_and_no_other_does() {
    use SttJobErrorCode::*;
    tauri::async_runtime::block_on(async {
        for code in [
            MissingProviderKey,
            ProviderCredentialRejected,
            ProviderFailed,
            ProviderTimeout,
            ProviderInvalidResponse,
        ] {
            let d = Dictation::new(Paid::failing(&[(1, code)]), configured());
            let (job, done) = d.run.release(&pieces(3, 1_000, &[])).await.unwrap();
            assert_eq!(done.provider.transcript, local_text(0..3), "{code:?}");
            assert_eq!(done.provider.provider_id, None);
            assert_eq!(done.provider.provider_model, LOCAL_MODEL_Q8);
            assert!(!done.partial && done.gap_ranges.is_empty());
            assert!(done.credential.is_none() && !done.credential_rejected);
            assert_eq!(job.settings.local.unwrap().stages(), FAKE_STAGES);
            assert_eq!(job.settings.prompt, None);
            assert_eq!(job.settings.language, None);
            assert!(job.settings.keyterms.is_empty());
            assert_eq!(d.helper.counts(), (1, 3, 1), "{code:?}");
            assert_eq!(d.heard(), [0, 1, 2]);
            assert_eq!(d.stages(), [Stage::Pending, Stage::Running]);
            assert_eq!(d.paid.retired.load(Ordering::SeqCst), 1);
            let mut sent = d.sent_pieces();
            sent.dedup();
            assert_eq!(
                sent.len(),
                d.paid.sent().len(),
                "{code:?} sent a piece twice"
            );
        }
        for (code, text) in [
            (
                CredentialUnavailable,
                "hosted-0 [Transcription gap] hosted-2",
            ),
            (UnsupportedProvider, "hosted-0 [Transcription gap] hosted-2"),
            (InvalidAudio, "hosted-0 [Transcription gap] hosted-2"),
            (
                ProviderLowConfidence,
                "hosted-0 [Transcription gap] hosted-2",
            ),
            (ProviderEmptyTranscript, "hosted-0 hosted-2"),
            (ProviderSilence, "hosted-0 hosted-2"),
        ] {
            let d = Dictation::new(Paid::failing(&[(1, code)]), configured());
            let (_, done) = d.run.release(&pieces(3, 1_000, &[])).await.unwrap();
            assert_eq!(done.provider.transcript, text, "{code:?}");
            assert_eq!(done.provider.provider_id, settings().provider_id);
            assert_eq!(d.sent_pieces(), [0, 1, 2], "{code:?}");
            assert_eq!((d.helper.counts(), d.stages()), ((0, 0, 0), vec![]));
        }
        // Nobody spoke, or the dictation was canceled.
        for (code, count, error) in [
            (ProviderSilence, 1, InvalidAudio),
            (ProviderEmptyTranscript, 1, InvalidAudio),
            (JobCanceled, 2, JobCanceled),
        ] {
            let d = Dictation::new(Paid::failing(&[(0, code)]), configured());
            let failed = d.run.release(&pieces(count, 1_000, &[])).await;
            assert_eq!(failed.unwrap_err().code, error);
            assert_eq!((d.helper.counts(), d.stages()), ((0, 0, 0), vec![]));
        }
    });
}

// Keep: without a saved fallback the same failure still costs the requests it cost before.
#[test]
fn the_same_failure_repeats_requests_only_without_a_fallback() {
    tauri::async_runtime::block_on(async {
        let count = |sent: &[Sent], kind: Sent| sent.iter().filter(|s| **s == kind).count();
        for (fallback, text, piece, pairs, whole) in [
            (None, "hosted-whole", 2, 1, 1),
            (Some(chosen()), "local-0 local-1 local-2", 1, 0, 0),
        ] {
            let settings = FrozenJobSettings {
                fallback,
                ..settings()
            };
            let paid = Paid::failing(&[(2, SttJobErrorCode::ProviderTimeout)]);
            // The first two pieces finish and meet at a cut inside speech before the third fails.
            let third = paid.gate(2);
            let d = Dictation::new(paid, settings);
            let audio = pieces(3, 1_000, &[]);
            d.run.submit(&so_far(&audio, 2)).unwrap();
            wait_until(|| d.paid.sent().len() >= 2 + pairs).await;
            let run = d.run.clone();
            let release =
                tauri::async_runtime::spawn(async move { run.release(&audio).await.unwrap().1 });
            wait_until(|| d.paid.waiting.load(Ordering::SeqCst) == 1).await;
            third.send(()).unwrap();
            assert_eq!(release.await.unwrap().provider.transcript, text);
            let sent = d.paid.sent();
            assert_eq!(count(&sent, Sent::Piece(2)), piece, "{sent:?}");
            assert_eq!(count(&sent, Sent::Pair), pairs, "{sent:?}");
            assert_eq!(count(&sent, Sent::Whole), whole, "{sent:?}");
        }
    });
}

// Keep: a failure during the recording ends uploads at once. The local model still gets every
// piece with speech, the ones already answered and the ones spoken later included.
#[test]
fn a_failed_piece_stops_uploads_and_the_local_model_gets_every_piece_in_order() {
    tauri::async_runtime::block_on(async {
        // The last case fails in the piece that the release adds.
        for failed in [0, 2, 4] {
            for silent in [&[][..], &[1, 3][..]] {
                let paid = Paid::failing(&[(failed, SttJobErrorCode::ProviderFailed)]);
                let d = Dictation::new(
                    paid,
                    FrozenJobSettings {
                        voice_isolation: !silent.is_empty(),
                        ..configured()
                    },
                );
                let audio = pieces(5, 2_000, silent);
                for count in 1..=4 {
                    d.run.submit(&so_far(&audio, count)).unwrap();
                    let last = count as u16 - 1;
                    let expected = (0..=last.min(failed)).filter(|n| !silent.contains(n));
                    wait_until(|| d.paid.sent().len() == expected.clone().count()).await;
                    if last >= failed {
                        wait_until(|| d.stages() == [Stage::Pending]).await;
                    }
                }
                let (_, done) = d.run.release(&audio).await.unwrap();
                let spoken: Vec<_> = (0..5).filter(|n| !silent.contains(n)).collect();
                assert_eq!(d.heard(), spoken);
                assert_eq!(done.provider.transcript, local_text(spoken.clone()));
                spoken.iter().for_each(|n| {
                    let kept = audio.segments[usize::from(*n)].bytes.as_ref().unwrap();
                    let heard = d.helper.heard.lock().unwrap();
                    assert!(heard.iter().any(|audio| Arc::ptr_eq(audio, kept)));
                });
                let sent: Vec<_> = (0..=failed).filter(|n| !silent.contains(n)).collect();
                assert_eq!(d.sent_pieces(), sent);
                assert_eq!(d.stages(), [Stage::Pending, Stage::Running]);
            }
        }
    });
}

// Keep: ten minutes is the longest recording. Its fallback reads the kept pieces themselves, so
// it holds no second copy of the audio, and it loses none of them.
#[test]
fn a_ten_minute_recording_runs_all_301_pieces_without_a_copy() {
    tauri::async_runtime::block_on(async {
        let paid = Paid::failing(&[(150, SttJobErrorCode::ProviderTimeout)]);
        let d = Dictation::new(paid, configured());
        let audio = pieces(301, 1_993, &[]);
        d.run.submit(&so_far(&audio, 151)).unwrap();
        wait_until(|| d.stages() == [Stage::Pending]).await;
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..301));
        assert_eq!(d.helper.counts(), (1, 301, 1));
        let heard = d.helper.heard.lock().unwrap();
        for (heard, piece) in heard.iter().zip(audio.segments.iter()) {
            assert!(Arc::ptr_eq(heard, piece.bytes.as_ref().unwrap()));
        }
        assert!(d.paid.sent().len() <= 151);
    });
}

// Keep: the first failure decides. Requests still open are dropped with their capacity, and an
// answer or a second failure that arrives later changes nothing.
#[test]
fn open_requests_are_dropped_and_late_answers_and_failures_are_ignored() {
    tauri::async_runtime::block_on(async {
        let paid = Paid::failing(&[
            (0, SttJobErrorCode::ProviderTimeout),
            (1, SttJobErrorCode::ProviderCredentialRejected),
        ]);
        let gates: Vec<_> = (0..4).map(|n| paid.gate(n)).collect();
        let d = Dictation::new(paid, configured());
        let audio = pieces(4, 1_000, &[]);
        d.run.submit(&so_far(&audio, 4)).unwrap();
        wait_until(|| d.paid.waiting.load(Ordering::SeqCst) == 4).await;
        let mut gates = gates.into_iter();
        gates.next().unwrap().send(()).unwrap();
        // The others leave while nobody has answered them.
        wait_until(|| d.paid.waiting.load(Ordering::SeqCst) == 0).await;
        gates.for_each(|gate| {
            let _ = gate.send(());
        });
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..4));
        assert_eq!(d.sent_pieces(), [0, 1, 2, 3]);
        assert_eq!(d.stages(), [Stage::Pending, Stage::Running]);

        // Two failures and one answer released together still start one local run.
        let paid = Paid::failing(&[
            (0, SttJobErrorCode::ProviderTimeout),
            (1, SttJobErrorCode::ProviderFailed),
        ]);
        let gates: Vec<_> = (0..3).map(|n| paid.gate(n)).collect();
        let d = Dictation::new(paid, configured());
        d.run.submit(&so_far(&audio, 3)).unwrap();
        wait_until(|| d.paid.waiting.load(Ordering::SeqCst) == 3).await;
        gates.into_iter().for_each(|gate| {
            let _ = gate.send(());
        });
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..4));
        assert_eq!(d.helper.counts(), (1, 4, 1));
        assert_eq!(d.stages(), [Stage::Pending, Stage::Running]);
    });
}

/// A saved key that every dictation of a test reads.
struct SavedKey {
    service: crate::services::credentials::CredentialService,
    storage: crate::storage::EchoStorage,
    _folder: tempfile::TempDir,
}

impl Default for SavedKey {
    fn default() -> Self {
        use crate::services::credentials::{tests::CountingStore, CredentialService};
        let folder = tempfile::tempdir().unwrap();
        let storage = crate::storage::test_support::initialized(&folder.path().join("db"));
        let service = CredentialService::new(CountingStore::default());
        let provider = settings().provider_id.unwrap();
        service
            .save(&storage, provider, "synthetic", |_| {})
            .unwrap();
        Self {
            service,
            storage,
            _folder: folder,
        }
    }
}

impl SavedKey {
    fn read(&self) -> crate::services::credentials::polish::ResolvedKey {
        let provider = settings().provider_id.unwrap();
        self.service
            .resolve(&self.storage, provider, |_| {})
            .unwrap()
    }
}

/// The provider path of the app, with a key cell of its own. It counts the requests that start.
#[derive(Default)]
struct Wired {
    credential: crate::commands::stt::pipeline::DictationCredential,
    saved: SavedKey,
    lookups: AtomicUsize,
    started: Mutex<Vec<u16>>,
    /// The first piece fails when the test lets it.
    answer: Mutex<Option<oneshot::Receiver<()>>>,
}

impl SegmentProvider for Wired {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        can_dispatch: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        Box::pin(async move {
            assert!(settings.has_fallback());
            self.credential.yield_to_local();
            let resolve = || async {
                self.lookups.fetch_add(1, Ordering::SeqCst);
                Ok(self.saved.read())
            };
            let send = |_| async move {
                let ordinal = ordinal(&audio);
                self.started.lock().unwrap().push(ordinal);
                if ordinal > 0 {
                    return Ok(Paid::result(&settings, format!("hosted-{ordinal}")));
                }
                let answer = self.answer.lock().unwrap().take().unwrap();
                let _ = answer.await;
                Err(crate::providers::ProviderError::new(
                    crate::providers::ProviderErrorCode::Timeout,
                    "Fixture",
                ))
            };
            transcribe_segment_with(&self.credential, can_dispatch, resolve, send).await
        })
    }

    fn transcribe_pair(
        &self,
        _: FrozenJobSettings,
        _: Arc<[u8]>,
        _: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        panic!("a configured recording asked for a repair")
    }

    fn transcribe_whole(
        &self,
        _: FrozenJobSettings,
        _: NativeAudioArtifact,
        _: crate::services::dictation::DispatchGate,
    ) -> Answer<'_> {
        panic!("a configured recording asked for a repair")
    }

    fn retire(&self) {
        self.credential.retire();
    }
}

// Keep: a piece may already be allowed to send when another one fails. Its request has not
// started, so it never does, and the provider is not paid for text that nobody uses.
#[test]
fn a_piece_allowed_before_the_switch_starts_no_request_after_it() {
    tauri::async_runtime::block_on(async {
        let (fail, answer) = oneshot::channel();
        let paid = Arc::new(Wired {
            answer: Mutex::new(Some(answer)),
            ..Default::default()
        });
        let d = Dictation::new(paid.clone(), configured());
        let audio = pieces(3, 1_000, &[]);
        d.run.submit(&so_far(&audio, 1)).unwrap();
        wait_until(|| *paid.started.lock().unwrap() == [0]).await;

        // The second piece stops after its permission and before its request.
        let (allowed, reached) = std::sync::mpsc::channel();
        let (go, hold) = std::sync::mpsc::channel::<()>();
        let (allowed, hold) = (Mutex::new(allowed), Mutex::new(hold));
        let pause = move || {
            let _ = allowed.lock().unwrap().send(());
            tokio::task::block_in_place(|| hold.lock().unwrap().recv()).unwrap();
        };
        assert!(paid.credential.before_request.set(Box::new(pause)).is_ok());
        d.run.submit(&so_far(&audio, 2)).unwrap();
        tauri::async_runtime::spawn_blocking(move || reached.recv().unwrap())
            .await
            .unwrap();
        fail.send(()).unwrap();
        wait_until(|| d.stages() == [Stage::Pending]).await;
        go.send(()).unwrap();

        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..3));
        // The release waited for the held piece to end.
        assert_eq!(*paid.started.lock().unwrap(), [0], "a request started late");
        assert_eq!(paid.lookups.load(Ordering::SeqCst), 1);
        assert_eq!(d.helper.counts(), (1, 3, 1));
    });
}

// Keep: another dictation can learn that the key is refused after this one was allowed to send
// and before its request starts. The refused key is not sent, and the local model takes over.
#[test]
fn a_key_refused_elsewhere_just_before_the_request_is_not_sent() {
    tauri::async_runtime::block_on(async {
        // A request that starts anyway fails at once, so the test ends in both cases.
        let (_, answer) = oneshot::channel();
        let paid = Arc::new(Wired {
            answer: Mutex::new(Some(answer)),
            ..Default::default()
        });
        let elsewhere = paid.saved.read();
        let refuse = move || assert!(elsewhere.refuse(|_| {}), "the key was refused twice");
        assert!(paid.credential.before_request.set(Box::new(refuse)).is_ok());
        let d = Dictation::new(paid.clone(), configured());
        let audio = pieces(2, 1_000, &[]);
        d.run.submit(&so_far(&audio, 1)).unwrap();
        wait_until(|| d.stages() == [Stage::Pending]).await;
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..2));
        assert!(
            paid.started.lock().unwrap().is_empty(),
            "a refused key was sent"
        );
        assert_eq!(paid.lookups.load(Ordering::SeqCst), 1);
        assert_eq!(d.helper.counts(), (1, 2, 1));
    });
}

// Keep: one piece can end the use of the key, or the switch can, while another piece is about to
// take it. That piece found the way to the provider open, and it still reads no second key.
#[test]
fn a_piece_that_found_the_key_in_use_reads_no_other_after_it_is_dropped() {
    use crate::commands::stt::{errors::provider_error, pipeline::DictationCredential};
    use crate::providers::{ProviderError, ProviderErrorCode};
    tauri::async_runtime::block_on(async {
        let mut seen = Vec::new();
        for end in ["refused", "switched"] {
            let cell = Arc::new(DictationCredential::default());
            cell.yield_to_local();
            let (lookups, sent) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let resolve = || async {
                lookups.fetch_add(1, Ordering::SeqCst);
                Ok("synthetic".into())
            };
            let key = cell.resolve_with(resolve).await.unwrap();
            let first = Arc::downgrade(&cell);
            let close = move || {
                let (first, key) = (first.upgrade().unwrap(), key.clone());
                if end == "switched" {
                    return first.retire();
                }
                // The first piece gets its answer now.
                let piece = std::thread::spawn(move || {
                    let refused = |_| async {
                        let code = ProviderErrorCode::CredentialRejected;
                        Err(ProviderError::new(code, "Fixture"))
                    };
                    tauri::async_runtime::block_on(first.send(key, refused, provider_error))
                });
                let code = piece.join().unwrap().unwrap_err().code;
                assert_eq!(code, SttJobErrorCode::ProviderCredentialRejected);
            };
            assert!(cell.found_open.set(Box::new(close)).is_ok());
            let send = |_| async {
                sent.fetch_add(1, Ordering::SeqCst);
                Ok(Paid::result(&configured(), "hosted".into()))
            };
            let second = transcribe_segment_with(&cell, Arc::new(|| true), resolve, send).await;
            assert_eq!(
                second.unwrap_err().code,
                SttJobErrorCode::MissingProviderKey
            );
            let count = |calls: &AtomicUsize| calls.load(Ordering::SeqCst);
            seen.push((end, count(&lookups), count(&sent)));
        }
        assert_eq!(seen, [("refused", 1, 0), ("switched", 1, 0)]);
    });
}

// Keep: text of a key that was replaced before the text is chosen is not kept.
#[test]
fn a_key_changed_after_the_last_answer_still_selects_the_local_model() {
    tauri::async_runtime::block_on(async {
        let d = Dictation::new(Paid::failing(&[]), configured());
        let audio = pieces(2, 1_000, &[]);
        d.run.submit(&so_far(&audio, 2)).unwrap();
        wait_until(|| d.paid.sent().len() == 2).await;
        d.paid.key_changed.store(true, Ordering::SeqCst);
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, "local-0 local-1");
        assert_eq!(d.sent_pieces(), [0, 1]);
    });
}

// Keep: a stopped dictation starts no local run, even when its provider had already failed.
#[test]
fn cancel_microphone_failure_and_interruption_never_start_the_local_model() {
    tauri::async_runtime::block_on(async {
        for end in ["cancel", "microphone", "interruption"] {
            let paid = Paid::failing(&[(0, SttJobErrorCode::ProviderTimeout)]);
            let answer = paid.gate(0);
            let d = Dictation::new(paid, configured());
            let audio = pieces(2, 1_000, &[]);
            d.run.submit(&so_far(&audio, 1)).unwrap();
            wait_until(|| d.paid.waiting.load(Ordering::SeqCst) == 1).await;
            if end == "interruption" {
                d.run.interrupt();
            }
            answer.send(()).unwrap();
            if end == "interruption" {
                wait_until(|| d.paid.retired.load(Ordering::SeqCst) == 1).await;
                // Nothing is told or run until the user asks for the recording.
                assert_eq!((d.helper.counts(), d.stages()), ((0, 0, 0), vec![]));
                continue;
            }
            wait_until(|| d.stages() == [Stage::Pending]).await;
            if end == "cancel" {
                d.run.cancel();
            } else {
                d.run.fail(fixture_error(SttJobErrorCode::ArtifactNotFound));
            }
            assert!(d.run.release(&audio).await.is_err(), "{end}");
            assert_eq!(d.helper.counts(), (0, 0, 0), "{end}");
            assert_eq!(d.stages(), [Stage::Pending], "{end}");
        }
    });
}

// Keep: a canceled or closing Echo stops the local run between two pieces and keeps no text.
#[test]
fn canceling_a_local_run_ends_it_before_the_next_piece() {
    tauri::async_runtime::block_on(async {
        let d = Dictation::new(
            Paid::failing(&[(0, SttJobErrorCode::ProviderTimeout)]),
            configured(),
        );
        let (go, hold) = std::sync::mpsc::channel();
        *d.helper.hold.lock().unwrap() = Some(hold);
        let run = d.run.clone();
        let release =
            tauri::async_runtime::spawn(async move { run.release(&pieces(3, 1_000, &[])).await });
        wait_until(|| d.heard() == [0]).await;
        d.run.cancel();
        let error = release.await.unwrap().unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::JobCanceled);
        go.send(()).unwrap();
        drop(go);
        assert_eq!(d.helper.counts(), (1, 1, 0));
    });
}

// Keep: the two ways to end without text differ, because only a failed run can be tried again.
#[test]
fn a_missing_model_and_a_failed_run_report_different_reasons() {
    tauri::async_runtime::block_on(async {
        for (case, reason, counts) in [
            ("missing", Failure::Unavailable, (1, 0, 0)),
            ("run", Failure::Failed, (1, 2, 0)),
            ("finish", Failure::Failed, (1, 3, 1)),
        ] {
            let d = Dictation::new(
                Paid::failing(&[(0, SttJobErrorCode::ProviderTimeout)]),
                configured(),
            );
            match case {
                "missing" => d.helper.missing.store(true, Ordering::SeqCst),
                "run" => *d.helper.fail_run.lock().unwrap() = Some(1),
                _ => d.helper.fail_finish.store(true, Ordering::SeqCst),
            }
            let error = d.run.release(&pieces(3, 1_000, &[])).await.unwrap_err();
            assert_eq!(error.code, SttJobErrorCode::LocalFailed, "{case}");
            assert_eq!(error.stage, SttJobStage::Local);
            assert_eq!(error.fallback, Some(reason), "{case}");
            assert_eq!(d.helper.counts(), counts, "{case}");
        }
        // Local silence is an answer. It ends like any recording without speech.
        let d = Dictation::new(
            Paid::failing(&[(0, SttJobErrorCode::ProviderTimeout)]),
            configured(),
        );
        d.helper.quiet.store(true, Ordering::SeqCst);
        let error = d.run.release(&pieces(2, 1_000, &[])).await.unwrap_err();
        assert_eq!(error.code, SttJobErrorCode::InvalidAudio);
        assert_eq!((error.fallback, d.helper.counts()), (None, (1, 2, 1)));
    });
}

// Keep: the retry repeats only the local run. The provider is out, whatever it would answer.
#[test]
fn a_retry_runs_the_recording_locally_without_the_provider() {
    tauri::async_runtime::block_on(async {
        let d = Dictation::new(Paid::failing(&[]), configured());
        d.run.retry_fallback();
        let (_, done) = d.run.release(&pieces(2, 1_000, &[])).await.unwrap();
        assert_eq!(done.provider.transcript, "local-0 local-1");
        assert_eq!(d.paid.sent(), []);
        assert_eq!(d.stages(), [Stage::Running]);
    });
}

// Keep: a correction may already be working on Hosted text when the provider fails. It ends with
// that text, and the local text gets its own correction, which starts from nothing.
#[test]
fn a_running_correction_of_hosted_text_is_dropped_with_it() {
    use crate::services::polish::Ready;
    const HOSTED: &str = "one two three four five six seven eight nine ten eleven twelve.";
    const EDIT: &str = "Local-0 local-1 local-2 local-3 local-4.";
    tauri::async_runtime::block_on(async {
        let paid = Arc::new(Paid {
            fail: vec![(1, SttJobErrorCode::ProviderTimeout)],
            words: Some(HOSTED),
            ..Default::default()
        });
        let second = paid.gate(1);
        let asked = Arc::<Mutex<Vec<String>>>::default();
        let open = Arc::new(());
        let (seen, held) = (asked.clone(), open.clone());
        let ready = Ready::new(move |body| {
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let input = body["messages"][1]["content"].as_str().unwrap().to_owned();
            let (hosted, held) = (input.contains("twelve"), held.clone());
            seen.lock().unwrap().push(input);
            Box::pin(async move {
                let _held = held;
                if hosted {
                    std::future::pending::<()>().await;
                }
                let content = serde_json::json!({"dictation": EDIT});
                let reply = serde_json::json!({"choices": [{"finish_reason": "stop", "message": {
                    "role": "assistant", "content": content.to_string()}}]});
                Ok(reply.to_string().into_bytes())
            })
        });
        let settings = FrozenJobSettings {
            correction: Some(Correction::fixture(ready)),
            ..configured()
        };
        let usage = settings.usage.clone();
        let d = Dictation::new(paid, settings);
        let audio = pieces(5, 1_000, &[]);
        d.run.submit(&so_far(&audio, 2)).unwrap();
        wait_until(|| asked.lock().unwrap().len() == 1).await;
        assert_eq!(Arc::strong_count(&open), 3);
        let shown = d.shown.lock().unwrap().len();
        assert!(shown > 0, "no hosted preview to forget");
        second.send(()).unwrap();
        wait_until(|| Arc::strong_count(&open) == 2).await;
        let (_, done) = d.run.release(&audio).await.unwrap();
        assert_eq!(done.provider.transcript, local_text(0..5));
        assert_eq!(done.edit.unwrap().text(), EDIT);
        assert_eq!(asked.lock().unwrap().len(), 2);
        // The one that was dropped had been sent, so it stays in the usage.
        let sent = ["live preview canceled", "live final succeeded"];
        assert_eq!(
            stored_corrections(&usage, 2),
            local_corrections("cleanup.fast", &sent)
        );
        assert!(asked.lock().unwrap()[1].contains(&local_text(0..5)));
        assert_eq!(d.shown.lock().unwrap().len(), shown);
        // The final text is new. It names no hosted preview as the text it corrects.
        for corrections in [done.corrections.original, done.corrections.polished] {
            let corrections = serde_json::to_value(corrections.unwrap()).unwrap();
            assert_eq!(corrections.get("baseOrdinal"), None);
        }
    });
}
