//! One recording at a time: a synthetic model, saved keys in memory and a paused clock. That clock
//! waits while a key is being read, so every request has an exact time. A test makes the drafts
//! itself, or a provider on loopback says the words and the recording makes them. A recording in
//! pieces makes them of the answer that the test gives for each piece.
use super::*;
use crate::audio::tests::fixtures::{observe_capture, owner, FakeBackend, FakeInput};
use crate::audio::{
    encode_wav, AudioArtifactMetadata, AudioCapturePolicy, AudioSegment, CancelCapture,
    CaptureIntent, CapturePhase, CapturePurpose, DesktopAudioCapture, NativeAudioArtifact,
    SegmentCutKind, StopCapture,
};
use crate::providers::keys::KeyProvider;
use crate::providers::live::{deepgram, fixtures::JsonFixture, scribe, LiveAdapter};
use crate::providers::{ProviderId, TranscriptionResult};
use crate::services::credentials::polish::{KeyRef, ResolvedKey};
use crate::services::dictation::hosted_wait::{
    fixture::Told as SlowTold, SlowCorrection, Waiting, HOSTED_TIMEOUT,
};
use crate::services::dictation::live::tests::harness::{
    self, settle, tick, Listener, Peer, Protocol,
};
use crate::services::dictation::live::{self, LiveControl, LiveInput, LivePreviewEvent, LiveRun};
use crate::services::dictation::replacements::window_start;
use crate::services::dictation::usage::RecordingUsage;
use crate::services::dictation::{
    DictationCompletion, DispatchGate, FrozenJobSettings, JobRequest, KeyFuture, LanguageContext,
    PartialTranscriptEvent, PartialTranscriptStatus, ProviderFuture, SegmentProvider, SttJobError,
    SttJobErrorCode, SttJobStage,
};
use crate::services::polish::{HostedFixture, HostedModel, HostedReply, Notice, Ready};
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::storage::{
    test_support::transcript, CorrectionPurpose, CorrectionRequest, HostedFallback, LocalModel,
};
use futures_util::future::{join, Either, FutureExt};
use futures_util::StreamExt;
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Mutex};
use std::thread::ThreadId;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, Notify};
use tokio::time::{advance, sleep, sleep_until};
use tokio_tungstenite::tungstenite::protocol::Message;

const MODEL: HostedModel = HostedModel::Gpt;
/// No test may wait longer than this for another thread.
const REAL_LIMIT: Duration = Duration::from_secs(10);

type Act = Box<dyn FnOnce() + Send>;

/// What does `first`, tells the test, and does not return before that lets it.
fn holding(first: impl FnOnce() + Send + 'static) -> (Act, Held) {
    let (here, arrived) = oneshot::channel();
    let (go_on, waits) = mpsc::channel();
    let act = move || {
        first();
        let _ = here.send(());
        let _ = waits.recv_timeout(REAL_LIMIT);
    };
    (Box::new(act), Held { arrived, go_on })
}

/// Holds whoever is told the next text of one kind, or lets that text do something. It also wakes the
/// test that waits for what a log says.
#[derive(Default)]
struct Told {
    next: Mutex<Option<(&'static str, Act)>>,
    news: watch::Sender<()>,
}

impl Told {
    /// Holds the overlay while it is told of the next "speech", "edit" or "status".
    fn hold(&self, kind: &'static str) -> Held {
        let (act, held) = holding(|| {});
        *self.next.lock().unwrap() = Some((kind, act));
        held
    }

    /// Like `hold`, and once the overlay goes on it runs `end` itself. Then it is held again.
    fn hold_to(&self, kind: &'static str, end: impl FnOnce() + Send + 'static) -> (Held, Held) {
        let (here, arrived) = oneshot::channel();
        let (begin, waits) = mpsc::channel();
        let (did, ended) = oneshot::channel();
        let (go_on, waits_again) = mpsc::channel();
        let act = move || {
            let _ = here.send(());
            if waits.recv_timeout(REAL_LIMIT).is_ok() {
                end();
                let _ = did.send(());
                let _ = waits_again.recv_timeout(REAL_LIMIT);
            }
        };
        *self.next.lock().unwrap() = Some((kind, Box::new(act)));
        let before = Held {
            arrived,
            go_on: begin,
        };
        let after = Held {
            arrived: ended,
            go_on,
        };
        (before, after)
    }

    fn tell(&self, status: Option<PartialTranscriptStatus>, tag: Option<DraftTag>) {
        self.news.send_replace(());
        let kind = match (status, tag) {
            (Some(_), _) => "status",
            (_, Some(tag)) if tag.activation.is_some() => "edit",
            _ => "speech",
        };
        let act = (self.next.lock().unwrap()).take_if(|(next, _)| *next == kind);
        act.into_iter().for_each(|(_, act)| act());
    }

    /// Waits for `done`, which only news can change, while the clock stands still.
    async fn when(&self, done: impl Fn() -> bool) {
        let mut news = self.news.subscribe();
        let is_done = async { news.wait_for(|()| done()).await.map(drop) };
        told(is_done).await.unwrap();
    }
}

/// Somebody who does not return before the test lets them.
struct Held {
    arrived: oneshot::Receiver<()>,
    go_on: mpsc::Sender<()>,
}

impl Held {
    async fn arrives(&mut self) {
        told(&mut self.arrived).await.unwrap();
    }

    fn let_go(self) {
        let was_held = self.go_on.send(());
        was_held.expect("nobody waited for the test");
    }
}

/// How many results were handed over, and how many of these the scheduler knows to be over. Only then
/// may the clock go on, which waits for no thread of anybody else.
struct Handovers {
    /// The thread of the test, where the scheduler runs as well.
    home: ThreadId,
    runtime: Handle,
    returned: AtomicUsize,
    known: watch::Sender<usize>,
}

impl Handovers {
    fn new() -> Self {
        Self {
            home: std::thread::current().id(),
            runtime: Handle::current(),
            returned: AtomicUsize::new(0),
            known: watch::Sender::new(0),
        }
    }

    /// Whoever was told returns. The scheduler waits for that by then, because another task had its turn
    /// after it, so it surely wakes once more.
    fn note_return(&self) {
        let (here, waits) = mpsc::channel();
        self.runtime.spawn(async move {
            let _ = here.send(());
        });
        let _ = waits.recv_timeout(REAL_LIMIT);
        self.returned.fetch_add(1, SeqCst);
    }

    /// Somebody asks whether the recording is the newest, as the scheduler does whenever it wakes.
    fn note_step(&self) {
        if std::thread::current().id() == self.home {
            let returned = self.returned.load(SeqCst);
            self.known
                .send_if_modified(|known| std::mem::replace(known, returned) != returned);
        }
    }

    /// Waits until the scheduler goes on after this many handovers, while the clock stands still.
    async fn reach(&self, count: usize) {
        let mut known = self.known.subscribe();
        let is_known = async { known.wait_for(|known| *known >= count).await.map(drop) };
        told(is_known).await.unwrap();
        settle().await;
    }
}

/// Speech that waits for its key until the recording ends, or gets this one at once.
struct Speech(Option<Arc<ResolvedKey>>);

impl SegmentProvider for Speech {
    fn transcribe(
        &self,
        _: FrozenJobSettings,
        _: Arc<[u8]>,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        unreachable!()
    }

    fn transcribe_pair(
        &self,
        _: FrozenJobSettings,
        _: Arc<[u8]>,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        unreachable!()
    }

    fn transcribe_whole(
        &self,
        _: FrozenJobSettings,
        _: NativeAudioArtifact,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        unreachable!()
    }

    fn live_key(&self, _: FrozenJobSettings, _: Option<KeyRef>) -> KeyFuture<'_> {
        Box::pin(async {
            match &self.0 {
                Some(key) => Ok(key.clone()),
                None => std::future::pending().await,
            }
        })
    }
}

type Accept = dyn Fn(&DraftRevision, Option<Edit>) + Send + Sync;
type Log<T> = Arc<Mutex<Vec<T>>>;

/// A result that was handed over: the revision, the edit and what Replacements wrote in the draft.
#[derive(Clone)]
struct Taken {
    revision: u64,
    edit: Option<String>,
    writes: Vec<Range<usize>>,
}

impl Taken {
    fn new(now: &DraftRevision, edit: Option<Edit>) -> Self {
        Self {
            revision: now.revision,
            edit: edit.map(|edit| edit.text().to_owned()),
            writes: now.draft.as_ref().unwrap().writes.clone(),
        }
    }
}

/// What the model does with a text.
type Model = Box<dyn Fn(&str) -> (Duration, HostedReply) + Send + Sync>;

struct Rig {
    hosted: HostedFixture,
    ready: Option<Arc<Ready>>,
    jobs: TranscriptionJobs,
    run: Arc<SegmentedDictation>,
    usage: RecordingUsage,
    input: LiveInput,
    gesture: Mutex<Option<oneshot::Sender<bool>>>,
    /// Drafts that the test makes. `None` when they come from the speech, or once it closed them.
    feed: Mutex<Option<watch::Sender<DraftRevision>>>,
    /// Alive exactly as long as something may still hand a result over.
    sink: Mutex<Weak<Accept>>,
    provider: ProviderId,
    is_newest: Arc<AtomicBool>,
    /// How often a request or a handover asked whether the recording is still the newest. Both lock
    /// the dictation for that.
    looks: AtomicUsize,
    /// How often that was asked without the lock, as the scheduler does each time it wakes.
    steps: AtomicUsize,
    confirmed: Mutex<Instant>,
    model: Mutex<Model>,
    /// Each request, with the milliseconds since the confirmation.
    sent: Log<(u64, String)>,
    taken: Log<Taken>,
    handovers: Handovers,
    /// Closes when nothing can hand a result over any more.
    over: watch::Receiver<()>,
    /// What the overlay was told.
    shown: Log<LivePreviewEvent>,
    told: Told,
    /// Runs once, when the next answer is there and nothing has looked at it yet.
    on_answer: Mutex<Option<Act>>,
    /// Runs once, when an answer has passed every check of the correction and the scheduler asks a
    /// last time whether it may hand it over. The dictation is locked then.
    on_last_check: Mutex<Option<Act>>,
    /// Runs once, when the thread of whoever takes the results asks again right before it tells them.
    /// The dictation is locked then.
    on_recheck: Mutex<Option<Act>>,
    /// Runs once, inside the next handover.
    on_accept: Mutex<Option<Act>>,
}

/// What a test changes before the recording starts.
struct Setup {
    settings: FrozenJobSettings,
    /// Whether anything takes the results. Without that there are no drafts.
    has_feed: bool,
    /// Whether the test makes the drafts, and not the speech.
    is_fed: bool,
    speech: Speech,
    adapter: Box<dyn LiveAdapter>,
    /// The rules that were frozen with the recording, and those its dictation applies.
    replacements: Arc<Matcher>,
    bound: Option<Arc<Matcher>>,
}

fn corrected(text: &str) -> String {
    format!("Corrected: {text}")
}

/// Eleven words and `last`.
fn said(last: &str) -> String {
    format!("we will visit the old studio near the river on monday {last}")
}

/// One Replacement, which wrote the text up to `end`.
fn first(end: usize) -> Vec<Range<usize>> {
    std::iter::once(0..end).collect()
}

fn request() -> JobRequest {
    JobRequest {
        owner: "overlay".into(),
        artifact_id: "artifact".into(),
        session_id: "session".into(),
        intent_id: "intent".into(),
        artifact_intent_id: "intent".into(),
        created_at: "2026-11-01T00:00:00Z".into(),
    }
}

fn settings(correction: Option<Correction>) -> FrozenJobSettings {
    FrozenJobSettings {
        voice_isolation: false,
        correction,
        activity: Default::default(),
        local: None,
        fallback: None,
        provider_id: Some(ProviderId::DeepgramNova3),
        live: true,
        saved_key: None,
        language_context: LanguageContext::Fixed("en".into()),
        language: Some("en".into()),
        prompt: None,
        keyterms: Vec::new(),
        options: Default::default(),
        paste_after_transcription: true,
        restore_clipboard: true,
        diagnostics: false,
        usage: Default::default(),
    }
}

impl Rig {
    /// A recording that has not been confirmed.
    fn new(hosted: HostedFixture, change: impl FnOnce(&mut Setup)) -> Arc<Self> {
        let ready = hosted.polish.ready();
        let replacements = Arc::<Matcher>::default();
        let mut setup = Setup {
            settings: settings(ready.clone().map(Correction::fixture)),
            has_feed: true,
            is_fed: true,
            speech: Speech(None),
            adapter: Box::new(JsonFixture {
                origin: "ws://127.0.0.1:9",
                opened: None,
            }),
            bound: Some(replacements.clone()),
            replacements,
        };
        change(&mut setup);
        let provider = setup.settings.provider_id.unwrap();
        let usage = setup.settings.usage.clone();
        let jobs = TranscriptionJobs::default();
        let (admits, frozen) = (jobs.clone(), setup.settings.clone());
        let run = SegmentedDictation::new(
            request(),
            jobs.clone(),
            Arc::new(setup.speech),
            Arc::new(move |request| admits.admit_initial(request.clone(), frozen.clone())),
        );
        let _ = run.polish_markers.set(hosted.markers());
        if let Some(bound) = setup.bound {
            run.bind_replacements(bound);
        }
        let (mut queue, ingress) = live::queue(setup.adapter.tail());
        let input = LiveInput::new(queue.control(), ingress, Handle::current());
        let (gesture, decided) = oneshot::channel();
        let none = DraftRevision {
            revision: 0,
            draft: None,
        };
        let feed = setup.is_fed.then(|| {
            let (feed, latest) = watch::channel(none);
            // Without anybody who takes the results the recording must not get it, or it would keep it.
            queue.fed = setup.has_feed.then_some(latest);
            feed
        });
        let is_newest = Arc::new(AtomicBool::new(true));
        let newest = is_newest.clone();
        let (alive, over) = watch::channel(());
        let rig = Arc::new(Self {
            hosted,
            ready,
            jobs,
            run,
            usage,
            input,
            gesture: Mutex::new(Some(gesture)),
            feed: Mutex::new(feed),
            sink: Mutex::new(Weak::<fn(&DraftRevision, Option<Edit>)>::new()),
            provider,
            is_newest,
            looks: Default::default(),
            steps: Default::default(),
            confirmed: Mutex::new(Instant::now()),
            model: Mutex::new(Box::new(|text| {
                (Duration::ZERO, HostedReply::Edit(corrected(text)))
            })),
            sent: Default::default(),
            taken: Default::default(),
            handovers: Handovers::new(),
            over,
            shown: Default::default(),
            told: Default::default(),
            on_answer: Default::default(),
            on_last_check: Default::default(),
            on_recheck: Default::default(),
            on_accept: Default::default(),
        });
        let asked = Arc::downgrade(&rig);
        rig.hosted.answer_with(move |text| {
            let rig = asked.upgrade().unwrap();
            let at = rig.confirmed.lock().unwrap().elapsed().as_millis() as u64;
            let (delay, reply) = (rig.model.lock().unwrap())(&text);
            rig.sent.lock().unwrap().push((at, text));
            rig.told.news.send_replace(());
            async move {
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                let act = rig.on_answer.lock().unwrap().take();
                act.into_iter().for_each(|act| act());
                reply
            }
        });
        let taker = Arc::downgrade(&rig);
        let accept: Arc<Accept> = Arc::new(move |now, edit| {
            let _ = &alive;
            let rig = taker.upgrade().unwrap();
            // Whoever is called may use the dictation. Only the overlay's own thread may hold it for
            // a moment.
            let limit = std::time::Instant::now() + REAL_LIMIT;
            while rig.run.state.try_lock().is_err() {
                assert!(std::time::Instant::now() < limit, "the dictation is held");
                std::thread::yield_now();
            }
            rig.taken.lock().unwrap().push(Taken::new(now, edit));
            rig.told.news.send_replace(());
            let act = rig.on_accept.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
            rig.handovers.note_return();
        });
        *rig.sink.lock().unwrap() = Arc::downgrade(&accept);
        let (asked, shows) = (Arc::downgrade(&rig), Arc::downgrade(&rig));
        rig.run.stream(LiveRun {
            adapter: setup.adapter,
            confirmation: Box::pin(async { decided.await.unwrap_or(false) }),
            queue,
            route: Arc::new(setup.settings),
            saved_key: None,
            replacements: setup.replacements,
            confirmed: Box::new(|| {}),
            newest: Arc::new(move || {
                if let Some(rig) = asked.upgrade() {
                    rig.handovers.note_step();
                    if rig.run.state.try_lock().is_ok() {
                        rig.steps.fetch_add(1, SeqCst);
                    } else {
                        rig.looks.fetch_add(1, SeqCst);
                        // Whatever belongs to the runtime knows it, also a thread for blocking work.
                        if Handle::try_current().is_ok() {
                            rig.note_last_check();
                        } else {
                            let act = rig.on_recheck.lock().unwrap().take();
                            act.into_iter().for_each(|act| act());
                        }
                    }
                }
                newest.load(SeqCst)
            }),
            publish: Arc::new(move |event| {
                if let Some(rig) = shows.upgrade() {
                    let tag = event.draft;
                    rig.shown.lock().unwrap().push(event);
                    rig.told.tell(None, tag);
                }
            }),
            drafts: setup.has_feed.then_some(AcceptDraft::Observer(accept)),
            runtime: Handle::current(),
        });
        rig
    }

    /// A recording that has just been confirmed, with drafts permitted.
    async fn started() -> Arc<Self> {
        let rig = Self::new(HostedFixture::live(MODEL), |_| {});
        rig.confirm().await;
        rig
    }

    async fn confirm(&self) {
        *self.confirmed.lock().unwrap() = Instant::now();
        let gesture = self.gesture.lock().unwrap().take().unwrap();
        gesture.send(true).unwrap();
        settle().await;
    }

    /// Goes to this many milliseconds after the confirmation. All that was due before is done.
    async fn at(&self, ms: u64) {
        let until = *self.confirmed.lock().unwrap() + Duration::from_millis(ms);
        sleep_until(until).await;
        settle().await;
    }

    /// The recording now says this. A closed feed takes nothing.
    fn say(&self, draft: Option<Draft>) {
        if let Some(feed) = &*self.feed.lock().unwrap() {
            let revision = feed.borrow().revision + 1;
            feed.send_replace(DraftRevision {
                revision,
                draft: draft.map(Arc::new),
            });
        }
    }

    fn says(&self, text: &str) {
        self.write(text, vec![]);
    }

    fn write(&self, text: &str, writes: Vec<Range<usize>>) {
        self.say(Some(Draft {
            text: text.into(),
            writes,
        }));
    }

    fn answer(&self, model: impl Fn(&str) -> (Duration, HostedReply) + Send + Sync + 'static) {
        *self.model.lock().unwrap() = Box::new(model);
    }

    fn sent(&self) -> Vec<(u64, String)> {
        self.sent.lock().unwrap().clone()
    }

    /// The ordinal, the revision and the text of everything that the overlay was told, and whether it
    /// is an edit.
    fn shown(&self) -> Vec<(u32, u64, String, bool)> {
        let shown = self.shown.lock().unwrap();
        let rows = shown.iter().map(|event| {
            let tag = event
                .draft
                .expect("a recording with drafts names each text");
            (
                event.ordinal,
                tag.revision,
                event.text.clone(),
                tag.activation.is_some(),
            )
        });
        rows.collect()
    }

    /// The last speech that the overlay was told.
    fn speech(&self) -> String {
        let shown = self.shown();
        shown.into_iter().rfind(|row| !row.3).unwrap().2
    }

    fn accepted(&self) -> Vec<(u64, Option<String>)> {
        let taken = self.taken.lock().unwrap().clone();
        let rows = taken.into_iter().map(|taken| (taken.revision, taken.edit));
        rows.collect()
    }

    /// Waits until the scheduler goes on after this many handovers.
    async fn hands(&self, count: usize) {
        self.handovers.reach(count).await;
    }

    /// Waits until nothing can hand a result over any more: neither the scheduler nor whoever is still
    /// on the way to be told.
    async fn is_over(&self) {
        let mut over = self.over.clone();
        told(async { while over.changed().await.is_ok() {} }).await;
        assert!(!self.takes());
    }

    /// How many keys were read.
    fn lookups(&self) -> usize {
        self.hosted.store.read_accounts().len()
    }

    /// The correction asks whether the recording is the newest as well, but it keeps the permission
    /// taken until it has returned. So once a request was sent and the permission is free, only the
    /// handover can be asking.
    fn note_last_check(&self) {
        if self.on_last_check.lock().unwrap().is_none() || self.sent().is_empty() {
            return;
        }
        // Without a word there is nothing to correct, so this only tries to take the permission.
        if taken(self.ready.clone().unwrap(), "").is_none() {
            let act = self.on_last_check.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
        }
    }

    /// Whether anything still reads the drafts that the test makes.
    fn reads(&self) -> bool {
        let feed = self.feed.lock().unwrap();
        feed.as_ref().is_some_and(|feed| feed.receiver_count() > 0)
    }

    /// Whether anything may still hand a result over.
    fn takes(&self) -> bool {
        self.sink.lock().unwrap().strong_count() > 0
    }

    /// The texts that were sent, without their time.
    fn texts(&self) -> Vec<String> {
        self.sent().into_iter().map(|(_, text)| text).collect()
    }

    /// Whether the speech is still under way, also while it drains.
    fn speaks(&self) -> bool {
        self.run.state.lock().unwrap().pending == 1
    }

    /// Cancels the job alone. The dictation finds that by itself.
    fn cancel_job(&self) {
        let job = request();
        let canceled = (self.jobs).cancel(&job.owner, &job.session_id, &job.intent_id);
        canceled.unwrap();
    }

    /// Waits for the end of the speech, which the dictation tells its release.
    async fn ends(&self) {
        let mut changes = self.run.changes.lock().await;
        while self.speaks() {
            told(changes.recv()).await.unwrap();
        }
    }

    /// The purpose and the outcome of each request, as History would count them.
    fn requests(&self) -> Vec<(CorrectionPurpose, &'static str)> {
        let mut record = transcript("id", "2026-01-01T00:00:00Z");
        record.provider_id = self.provider.as_str().into();
        let model = match self.provider {
            ProviderId::ElevenLabsScribeV3 => scribe::MODEL,
            _ => deepgram::MODEL,
        };
        record.provider_model = Some(model.into());
        let known = self.usage.snapshot(&record, true, None);
        assert!(known.is_valid(&record, true));
        let rows = known.corrections.iter().map(|row| match row.request {
            CorrectionRequest::HostedLive(MODEL, purpose) => (purpose, row.outcome),
            _ => panic!("another request"),
        });
        rows.collect()
    }

    /// Sends the final text the way a release does.
    async fn correct_final(&self, text: &str) -> Option<Edit> {
        let ready = self.ready.as_ref().unwrap();
        let mut evaluation = Evaluation::new(Some(ready), None);
        evaluation.measure(&self.usage);
        let dispatch = Dispatch {
            markers: Some(self.hosted.markers()),
            fence: &|check| check(),
        };
        let correction = Correction::fixture(ready.clone());
        let language = Language::for_job(&settings(None));
        let instructions = &correction.instructions;
        ready
            .evaluate_for(
                text,
                vec![],
                language,
                instructions,
                dispatch,
                &mut evaluation,
            )
            .await
    }

    async fn stall(&self) -> mpsc::Sender<()> {
        stall(&self.hosted).await
    }
}

/// What a correction of `text` finds taken now, to be told once that is free. It must end at once, so
/// `text` has no words or something is taken. Then no key is read and nothing is sent or noted.
fn taken(ready: Arc<Ready>, text: &str) -> Option<watch::Receiver<()>> {
    let correction = Correction::fixture(ready);
    let mut evaluation = Evaluation::new(Some(&correction.ready), None);
    let tried = correction.ready.evaluate_for(
        text,
        vec![],
        Language::for_job(&settings(None)),
        &correction.instructions,
        Dispatch::fixture(),
        &mut evaluation,
    );
    assert!(tried.now_or_never().is_some());
    evaluation.vacancy()
}

/// Lets one second pass, in which a key lookup starts. It stands still until the answer is dropped.
async fn stall(hosted: &HostedFixture) -> mpsc::Sender<()> {
    let (reads, reading) = mpsc::channel();
    let (go_on, waits) = mpsc::channel::<()>();
    hosted.store.pause_after_read(move || {
        let _ = reads.send(());
        let _ = waits.recv_timeout(REAL_LIMIT);
    });
    pass(1).await;
    reading.recv_timeout(REAL_LIMIT).unwrap();
    go_on
}

/// Runs a test on a paused clock that goes on by itself whenever every task waits, but not while a
/// blocking task runs. Like `finished`, it answers once nothing tells the overlay any more.
fn paused<T>(test: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let limit = Duration::from_secs(3_600);
    let done = runtime.block_on(async { tokio::time::timeout(limit, test).await });
    // This waits for each blocking function that has begun, and no task runs meanwhile.
    drop(runtime);
    done.expect("the test waits for something that never comes")
}

/// Runs one case with `harness::run` and answers what it leaves behind. The runtime of the case is gone
/// by then, and its end waits until whoever tells the overlay has returned. So nothing can be told after
/// this, also when to let the overlay go was the last thing that the case did. A live recording that
/// still ran ends with the runtime, so a case that needs it first waits for all that it expects.
fn finished<T>(case: impl Future<Output = T>) -> T {
    let mut left = None;
    harness::run(async { left = Some(case.await) });
    left.unwrap()
}

/// Lets everything run until `done`, without moving the clock.
async fn until(done: impl Fn() -> bool) {
    let limit = std::time::Instant::now() + REAL_LIMIT;
    while !done() {
        assert!(std::time::Instant::now() < limit, "it never happens");
        std::thread::sleep(Duration::from_micros(200));
        settle().await;
    }
}

thread_local! {
    /// Whether the clock of this test stands still anyway. Then nothing else has to hold it.
    static IS_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Runs one case with a clock that only the test moves and a single thread for blocking work, which
/// reads the keys and tells the overlay. Like `finished`, it answers once nothing does that any more.
fn crowded<T>(case: impl Future<Output = T>) -> T {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        // The other one holds the clock, and ends a case that hangs.
        .max_blocking_threads(2)
        .build()
        .unwrap();
    IS_HELD.set(true);
    let done = runtime.block_on(async {
        let (_running, ended) = mpsc::channel::<()>();
        let watchdog = tokio::task::spawn_blocking(move || {
            let _ = ended.recv_timeout(2 * REAL_LIMIT);
        });
        match select(pin!(case), watchdog).await {
            Either::Left((done, _)) => done,
            Either::Right(_) => panic!("the case waits for something that never comes"),
        }
    });
    drop(runtime);
    IS_HELD.set(false);
    done
}

/// Waits for what another thread tells, while the clock stands still. When nothing comes the clock
/// goes on, and `paused` ends the test.
async fn told<T>(signal: impl Future<Output = T>) -> T {
    if IS_HELD.get() {
        return signal.await;
    }
    let (done, waits) = mpsc::channel::<()>();
    let hold = tokio::task::spawn_blocking(move || {
        let _ = waits.recv_timeout(REAL_LIMIT);
    });
    let told = signal.await;
    drop(done);
    hold.await.unwrap();
    told
}

/// Moves the clock although a key is being read.
async fn pass(seconds: u64) {
    for _ in 0..seconds * 10 {
        advance(Duration::from_millis(100)).await;
        settle().await;
    }
}

// Keep: the clock starts when the key press is known to dictate, however long that and the speech's
// own key take. Then the newest text of twelve words goes out, once in five seconds.
#[test]
fn drafts_go_out_five_seconds_after_the_confirmation_and_after_each_other() {
    paused(async {
        let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
        let eleven = said("");
        assert_eq!((words(&eleven), words(&said("morning"))), (11, 12));
        rig.says(&said("morning"));
        sleep(Duration::from_secs(20)).await;
        assert_eq!(rig.lookups(), 0);
        rig.confirm().await;
        rig.at(4_999).await;
        assert_eq!(rig.lookups(), 0);
        rig.at(6_000).await;
        rig.hands(1).await;
        rig.says(&said("evening"));
        rig.at(7_000).await;
        rig.says(&said("at noon"));
        rig.at(12_000).await;
        rig.hands(2).await;
        rig.says(&eleven);
        rig.at(16_500).await;
        rig.says(&said("at night"));
        rig.at(40_000).await;
        rig.hands(3).await;
        let expected = [
            (5_000, said("morning")),
            (10_000, said("at noon")),
            (16_500, said("at night")),
        ];
        assert_eq!(rig.sent(), expected);
        let edits = [1, 3, 5].into_iter().zip(expected);
        let edits = edits.map(|(revision, (_, text))| (revision, Some(corrected(&text))));
        assert_eq!(rig.accepted(), edits.collect::<Vec<_>>());
        assert_eq!(rig.lookups(), 3);
        assert_eq!(
            rig.requests(),
            [(CorrectionPurpose::Preview, "succeeded"); 3]
        );
        assert!(rig.speaks());
    });
}

// Keep: without a feed, without a correction and without a permission for drafts nothing is kept,
// read or sent, and the speech goes on.
#[test]
fn only_a_feed_and_a_permission_for_drafts_start_anything() {
    paused(async {
        for case in ["no feed", "off", "final only", "local"] {
            let hosted = match case {
                "final only" => HostedFixture::gpt(),
                _ => HostedFixture::live(MODEL),
            };
            hosted.store.reset_calls();
            let rig = Rig::new(hosted, |setup| match case {
                "no feed" => setup.has_feed = false,
                "off" => setup.settings.correction = None,
                "local" => {
                    let ready = Ready::s1_fixture(|_| panic!("a local model got a draft"));
                    setup.settings.correction = Some(Correction::fixture(ready));
                }
                _ => {}
            });
            rig.confirm().await;
            rig.says(&said("morning"));
            assert_eq!((rig.reads(), rig.takes()), (false, false), "{case}");
            rig.at(30_000).await;
            assert!(rig.speaks(), "{case}");
            assert_eq!((rig.lookups(), rig.looks.load(SeqCst)), (0, 0), "{case}");
            assert_eq!(rig.steps.load(SeqCst), 0, "{case}");
            assert!(rig.sent().is_empty() && rig.requests().is_empty(), "{case}");
            rig.input.stop();
            rig.at(59_900).await;
            assert!(rig.speaks(), "{case}");
            rig.at(60_000).await;
            assert!(!rig.speaks(), "{case}");
        }
    });
}

// Keep: a draft that cannot be corrected is looked at once. It reads no key, and it takes the place
// of the text before it, which must not go out any more.
#[test]
fn a_draft_that_cannot_be_corrected_replaces_the_one_before_it() {
    paused(async {
        let rig = Rig::started().await;
        let limit = rig.ready.as_ref().unwrap().text_limit();
        let filled = |word: &str| {
            let mut text = word.repeat(limit / word.len());
            text.push_str(&"a".repeat(limit - text.len()));
            text
        };
        let good = said("morning");
        let plain = |text: String| Some((text, vec![]));
        let refused = [
            None,
            plain(said("")),
            plain(filled("casa ") + "a"),
            // Every quote takes two bytes in the request.
            plain(filled("\"a\" ")),
            plain(said("\0morning")),
            Some((good.clone(), first(good.len() + 1))),
            Some((said("año"), first(said("añ").len() - 1))),
            Some((good.clone(), vec![0..2; MAX_DRAFT_WRITES + 1])),
        ];
        for (index, draft) in refused.into_iter().enumerate() {
            rig.at(index as u64 * 1_000).await;
            rig.says(&good);
            rig.say(draft.map(|(text, writes)| Draft { text, writes }));
            let (looks, steps) = (rig.looks.load(SeqCst), rig.steps.load(SeqCst));
            rig.at(index as u64 * 1_000 + 999).await;
            assert!(rig.looks.load(SeqCst) - looks <= 1, "draft {index} spins");
            assert_eq!(rig.steps.load(SeqCst) - steps, 1, "draft {index} spins");
        }
        rig.at(20_000).await;
        assert_eq!((rig.lookups(), rig.sent().len()), (0, 0));
        // The longest text there is still fits, also when most letters take two bytes.
        let longest = filled("ñandú años ");
        rig.says(&longest);
        rig.at(21_000).await;
        assert_eq!(rig.sent(), [(20_000, longest)]);

        let rig = Rig::new(HostedFixture::live(MODEL), |setup| {
            setup.settings.language_context = LanguageContext::Fixed("fr".into());
        });
        rig.confirm().await;
        rig.says(&good);
        rig.at(30_000).await;
        assert_eq!((rig.lookups(), rig.sent().len()), (0, 0));
    });
}

// Keep: a valid draft that is taken back while it waits for its turn, or while its key is read, never
// goes out. The scheduler has seen it by then. The same text is still new when it comes back.
#[test]
fn a_waiting_draft_that_is_taken_back_is_not_sent() {
    paused(async {
        for moment in ["waiting", "lookup"] {
            let rig = Rig::started().await;
            rig.says(&said("morning"));
            rig.at(4_999).await;
            assert_eq!(rig.lookups(), 0, "{moment}");
            let looks = rig.looks.load(SeqCst);
            let stalled = match moment {
                "lookup" => Some(rig.stall().await),
                _ => None,
            };
            rig.say(None);
            settle().await;
            drop(stalled);
            rig.at(30_000).await;
            // Only the lookup that had begun was made. Without it no correction was even tried.
            let begun = usize::from(moment == "lookup");
            assert_eq!(rig.lookups(), begun, "{moment}");
            assert_eq!(rig.looks.load(SeqCst) > looks, begun == 1, "{moment}");
            assert!(rig.sent().is_empty(), "{moment}");
            assert!(rig.requests().is_empty(), "{moment}");
            assert!(rig.accepted().is_empty(), "{moment}");

            rig.says(&said("morning"));
            rig.at(31_000).await;
            rig.hands(1).await;
            assert_eq!(rig.sent(), [(30_000, said("morning"))], "{moment}");
            let edit = Some(corrected(&said("morning")));
            assert_eq!(rig.accepted(), [(3, edit)], "{moment}");
        }
    });
}

// Keep: a slow lookup moves the next draft, since the five seconds run from the request. A lookup that
// takes too long costs its draft and nothing else, and one that finds no key ends the permission.
#[test]
fn the_next_draft_waits_from_the_request_and_not_from_the_lookup() {
    paused(async {
        let rig = Rig::started().await;
        rig.says(&said("morning"));
        rig.at(4_999).await;
        let go_on = rig.stall().await;
        pass(1).await;
        drop(go_on);
        rig.hands(1).await;
        rig.says(&said("evening"));
        rig.at(11_998).await;
        assert_eq!(rig.lookups(), 1);
        let go_on = rig.stall().await;
        pass(HOSTED_TIMEOUT.as_secs()).await;
        drop(go_on);
        rig.at(60_000).await;
        assert_eq!((rig.lookups(), rig.sent().len()), (2, 1));
        rig.says(&said("at noon"));
        rig.at(61_000).await;
        rig.hands(2).await;
        let expected = [(6_999, said("morning")), (60_000, said("at noon"))];
        assert_eq!(rig.sent(), expected);
        assert_eq!(rig.requests().len(), 2);

        rig.hosted.store.deny_reads(true);
        rig.says(&said("at night"));
        rig.at(66_000).await;
        assert_eq!((rig.reads(), rig.takes()), (false, false));
        assert!(rig.speaks());
        assert_eq!((rig.lookups(), rig.sent().len()), (4, 2));
    });
}

// Keep: while the key is read nothing has been sent, so only the text that is still the latest may
// go. That holds when the same words come back, or when only Replacements wrote others of them.
#[test]
fn a_draft_that_changed_during_the_lookup_is_not_sent() {
    paused(async {
        let (a, b) = (said("morning"), said("evening"));
        for case in ["another text", "the same text again", "other ranges"] {
            let rig = Rig::started().await;
            rig.says(&a);
            rig.at(4_999).await;
            let go_on = rig.stall().await;
            match case {
                "another text" => rig.says(&b),
                "the same text again" => {
                    rig.says(&b);
                    rig.says(&a);
                }
                _ => rig.write(&a, first(2)),
            }
            assert!(rig.sent().is_empty(), "{case}");
            drop(go_on);
            rig.hands(1).await;
            rig.at(30_000).await;
            let sent = if case == "another text" { &b } else { &a };
            assert_eq!(rig.texts(), [sent.as_str()], "{case}");
            let last = if case == "the same text again" { 3 } else { 2 };
            assert_eq!(rig.accepted(), [(last, Some(corrected(sent)))], "{case}");
            assert_eq!(rig.requests().len(), 1, "{case}");
        }
    });
}

// Keep: newer text lets a request that has left finish and drops its answer. Only the last of many
// goes next, and no text goes twice, whatever its revision or ranges.
#[test]
fn newer_text_drops_the_answer_and_no_text_goes_twice() {
    paused(async {
        let rig = Rig::started().await;
        let a = said("morning");
        rig.answer(|text| {
            let reply = HostedReply::Edit(corrected(text));
            (Duration::from_secs(2), reply)
        });
        rig.says(&a);
        rig.at(6_000).await;
        rig.says(&said("evening"));
        rig.says(&a);
        rig.at(12_000).await;
        rig.write(&a, first(2));
        rig.at(14_000).await;
        assert_eq!(rig.sent(), [(5_000, a.clone())]);
        assert!(rig.accepted().is_empty());
        rig.says(&said("at noon"));
        rig.at(15_000).await;
        for minute in 0..50 {
            rig.says(&said(&format!("at noon plus {minute}")));
        }
        rig.at(40_000).await;
        rig.hands(1).await;
        let expected = [
            (5_000, a),
            (14_000, said("at noon")),
            (19_000, said("at noon plus 49")),
        ];
        assert_eq!(rig.sent(), expected);
        assert_eq!(
            rig.accepted(),
            [(55, Some(corrected(&said("at noon plus 49"))))]
        );
        assert_eq!(
            rig.requests(),
            [(CorrectionPurpose::Preview, "succeeded"); 3]
        );
    });
}

// Keep: a lookup that outlives its thirty seconds keeps the only place for a hosted correction. The
// text that waits for it goes out once that is free, without more speech and without asking for it
// in between.
#[test]
fn a_waiting_draft_goes_out_once_the_place_is_free() {
    paused(async {
        let rig = Rig::started().await;
        rig.says(&said("morning"));
        rig.at(4_999).await;
        let go_on = rig.stall().await;
        rig.says(&said("evening"));
        pass(HOSTED_TIMEOUT.as_secs()).await;
        let (looks, steps) = (rig.looks.load(SeqCst), rig.steps.load(SeqCst));
        pass(10).await;
        assert_eq!(rig.looks.load(SeqCst), looks);
        assert_eq!(rig.steps.load(SeqCst), steps);
        assert_eq!((rig.lookups(), rig.sent().len()), (1, 0));
        assert!(rig.requests().is_empty());
        drop(go_on);
        rig.hands(1).await;
        rig.at(80_000).await;
        assert_eq!(rig.sent(), [(45_999, said("evening"))]);
        assert_eq!((rig.lookups(), rig.requests().len()), (2, 1));
    });
}

// Keep: the same holds while another correction uses the permission, and the text that goes then is
// the latest one.
#[test]
fn a_waiting_draft_goes_out_once_the_permission_is_free() {
    paused(async {
        let rig = Rig::started().await;
        rig.answer(|text| {
            let reply = HostedReply::Edit(corrected(text));
            (Duration::from_secs(2), reply)
        });
        rig.says(&said("morning"));
        rig.at(4_000).await;
        let other = rig.clone();
        let other =
            tokio::spawn(async move { other.correct_final("another text of somebody").await });
        rig.at(5_100).await;
        let (looks, steps) = (rig.looks.load(SeqCst), rig.steps.load(SeqCst));
        rig.says(&said("evening"));
        rig.at(5_900).await;
        assert_eq!((rig.looks.load(SeqCst), rig.sent().len()), (looks, 1));
        // The newer text wakes the scheduler once, and the taken permission never does.
        assert_eq!(rig.steps.load(SeqCst) - steps, 1);
        rig.at(20_000).await;
        assert!(other.await.unwrap().is_some());
        rig.hands(1).await;
        assert_eq!(rig.sent()[1..], [(6_000, said("evening"))]);
        assert_eq!(rig.accepted().len(), 1);
    });
}

/// What ends the drafts of a recording, and whether the final text may still be corrected.
const ENDS: [(&str, bool); 11] = [
    ("stopped", true),
    ("input canceled", true),
    ("dictation canceled", true),
    ("owner canceled", true),
    ("feed closed", true),
    ("superseded", true),
    ("interrupted", true),
    ("failed", true),
    ("off", false),
    ("another model", false),
    ("another key", false),
];

fn end(rig: &Rig, how: &str) {
    match how {
        "stopped" => rig.input.stop(),
        "input canceled" => rig.input.cancel(),
        "dictation canceled" => rig.run.cancel(),
        "owner canceled" => assert_eq!(rig.jobs.cancel_owner("overlay").unwrap(), 1),
        "feed closed" => drop(rig.feed.lock().unwrap().take()),
        "superseded" => rig.is_newest.store(false, SeqCst),
        "interrupted" => rig.run.interrupt(),
        "failed" => rig.run.fail(SttJobError::invalid()),
        "off" => rig.hosted.off(),
        "another model" => rig.hosted.switch(),
        "another key" => rig.hosted.replace_key(MODEL),
        _ => unreachable!(),
    }
}

// Keep: a slow draft is named only while its answer may still show. Newer words take the name back at
// once and let the request finish, and whatever ends the drafts ends it with them. A key that takes
// long to read names nobody.
#[test]
fn a_slow_draft_is_named_until_nobody_waits_for_it() {
    let others = ["answered", "refused", "newer words", "no words"];
    for how in ENDS.map(|(how, _)| how).into_iter().chain(others) {
        paused(async {
            let slow = SlowTold::default();
            let rig = Rig::new(HostedFixture::live(MODEL), |setup| {
                setup.settings.usage.waits = slow.waits.clone();
            });
            rig.confirm().await;
            rig.answer(move |text| {
                let reply = match how {
                    "refused" => HostedReply::Broken,
                    _ => HostedReply::Edit(corrected(text)),
                };
                (Duration::from_secs(15), reply)
            });
            rig.says(&said("morning"));
            rig.at(4_999).await;
            let go_on = rig.stall().await;
            pass(12).await;
            assert!(slow.all().is_empty(), "{how}: the key was slow");
            drop(go_on);
            rig.at(27_998).await;
            assert_eq!(rig.sent(), [(17_999, said("morning"))], "{how}");
            assert!(slow.all().is_empty(), "{how}");
            rig.at(27_999).await;
            let named = Waiting::Draft(SlowCorrection {
                company: KeyProvider::Groq,
                activation: rig.ready.as_ref().unwrap().activation().unwrap(),
            });
            assert_eq!(slow.all(), [vec![named]], "{how}");
            match how {
                "answered" | "refused" => rig.at(32_999).await,
                "newer words" => rig.says(&said("evening")),
                "no words" => rig.say(None),
                _ => end(&rig, how),
            }
            if how == "superseded" {
                // Only this one tells nobody, so it ends with whatever wakes the drafts next.
                rig.says(&said("at noon"));
            }
            settle().await;
            assert_eq!(slow.all(), [vec![named], vec![]], "{how}");
            rig.at(42_998).await;
            assert_eq!(slow.all().len(), 2, "{how}");
            let goes_on = how == "newer words";
            let expected = if goes_on { 2 } else { 1 };
            assert_eq!(rig.sent().len(), expected, "{how}: another request");
            if goes_on {
                assert_eq!(rig.sent()[1], (32_999, said("evening")));
                assert_eq!(rig.requests()[0].1, "succeeded", "it was cut off");
            }
        });
    }
}

// Keep: whatever ends the recording or the permission ends the drafts at any moment. Nothing goes
// out after it and no answer arrives, but a request that had left stays noted. It ends no more than
// the drafts: the speech drains, and a permission that is left still corrects the final text.
#[test]
fn whatever_ends_the_recording_or_the_permission_ends_its_drafts() {
    paused(async {
        for (how, keeps) in ENDS {
            for moment in ["waiting", "lookup", "busy", "transport", "answer"] {
                let case = format!("{how}, {moment}");
                let rig = Rig::started().await;
                rig.answer(|text| {
                    let reply = HostedReply::Edit(corrected(text));
                    (Duration::from_secs(1), reply)
                });
                rig.says(&said("morning"));
                rig.at(4_999).await;
                let mut stalled = None;
                match moment {
                    "waiting" => end(&rig, how),
                    "lookup" | "busy" => {
                        let go_on = rig.stall().await;
                        if moment == "busy" {
                            rig.says(&said("evening"));
                            pass(HOSTED_TIMEOUT.as_secs()).await;
                        }
                        end(&rig, how);
                        stalled = Some(go_on);
                    }
                    "transport" => {
                        rig.at(5_500).await;
                        end(&rig, how);
                    }
                    _ => {
                        let ending = Arc::downgrade(&rig);
                        let act = move || end(&ending.upgrade().unwrap(), how);
                        *rig.on_answer.lock().unwrap() = Some(Box::new(act));
                        rig.at(6_100).await;
                    }
                }
                settle().await;
                // Only this one tells nobody, so the drafts end with whatever wakes them next.
                let waits = how == "superseded";
                assert_eq!((rig.reads(), rig.takes()), (waits, waits), "{case}");
                let drains = matches!(how, "stopped" | "superseded" | "off" | "feed closed");
                assert!(!drains || rig.speaks(), "{case}");
                rig.says(&said("at noon"));
                settle().await;
                assert_eq!((rig.reads(), rig.takes()), (false, false), "{case}");
                assert!(!drains || rig.speaks(), "{case}");
                let steps = rig.steps.load(SeqCst);
                drop(stalled);
                rig.at(60_000).await;
                assert_eq!(rig.steps.load(SeqCst), steps, "{case}");

                let sent = usize::from(matches!(moment, "transport" | "answer"));
                assert_eq!(rig.sent().len(), sent, "{case}");
                assert!(rig.accepted().is_empty(), "{case}");
                let rows = rig.requests();
                assert_eq!(rows.len(), sent, "{case}");
                // The answer was there when nobody wanted it any more, or it never came.
                let done = |row: &(CorrectionPurpose, &str)| {
                    row.0 == CorrectionPurpose::Preview && row.1 != "pending"
                };
                assert!(rows.iter().all(done), "{case}");

                let last = rig.correct_final(&said("in the end")).await;
                assert_eq!(last.is_some(), keeps, "{case}");
                let finals = rig.requests().split_off(sent);
                let expected = [(CorrectionPurpose::Final, "succeeded")];
                assert_eq!(finals, expected[..usize::from(keeps)], "{case}");
            }
        }
    });
}

// Keep: the permission can end after an answer passed every check of the correction. The last look
// before the handover then keeps back an edit and an answer that changes nothing alike.
#[test]
fn a_permission_that_ends_right_before_the_handover_keeps_the_answer_back() {
    paused(async {
        for (reply, ends) in [
            ("edit", false),
            ("edit", true),
            ("unchanged", false),
            ("unchanged", true),
        ] {
            let case = format!("{reply}, permission ends: {ends}");
            let rig = Rig::started().await;
            let edit = (reply == "edit").then(|| corrected(&said("morning")));
            let answer = edit.clone();
            rig.answer(move |text| {
                let text = answer.clone().unwrap_or_else(|| text.into());
                (Duration::ZERO, HostedReply::Edit(text))
            });
            let ending = Arc::downgrade(&rig);
            let act = move || {
                let rig = ending.upgrade().unwrap();
                assert!(!rig.ready.as_ref().unwrap().revoked());
                if ends {
                    end(&rig, "off");
                }
            };
            *rig.on_last_check.lock().unwrap() = Some(Box::new(act));
            rig.says(&said("morning"));
            rig.at(20_000).await;
            if ends {
                rig.is_over().await;
            } else {
                rig.hands(1).await;
            }

            assert!(rig.on_last_check.lock().unwrap().is_none(), "{case}");
            assert_eq!(rig.ready.as_ref().unwrap().revoked(), ends, "{case}");
            assert_eq!(rig.sent(), [(5_000, said("morning"))], "{case}");
            let valid = [(CorrectionPurpose::Preview, "succeeded")];
            assert_eq!(rig.requests(), valid, "{case}");
            let expected = (!ends).then_some((1, edit));
            assert_eq!(rig.accepted(), Vec::from_iter(expected), "{case}");
        }
    });
}

thread_local! {
    /// Goes with the thread that it was set on.
    static ENDS_WITH_THREAD: Cell<Option<oneshot::Sender<()>>> = const { Cell::new(None) };
}

// Keep: whoever takes an edit may end the recording with it. Nothing of the drafts is left then, not
// even the thread that told of the edit.
#[test]
fn whoever_takes_an_edit_may_end_the_recording() {
    paused(async {
        for (how, _) in ENDS {
            let rig = Rig::started().await;
            let ending = Arc::downgrade(&rig);
            let (runs, ended) = oneshot::channel();
            let act = move || {
                ENDS_WITH_THREAD.set(Some(runs));
                end(&ending.upgrade().unwrap(), how);
            };
            *rig.on_accept.lock().unwrap() = Some(Box::new(act));
            rig.says(&said("morning"));
            rig.at(6_000).await;
            rig.told.when(|| rig.accepted().len() == 1).await;
            rig.says(&said("evening"));
            rig.at(20_000).await;
            rig.is_over().await;
            assert!(told(ended).await.is_err(), "{how}");
            assert_eq!((rig.reads(), rig.takes()), (false, false), "{how}");
            assert_eq!(rig.accepted().len(), 1, "{how}");
            assert_eq!(rig.sent().len(), 1, "{how}");
            assert_eq!(rig.requests().len(), 1, "{how}");
        }
    });
}

// Keep: only a valid edit, or a valid answer that changes nothing, is handed over. Every request
// counts once for History and for the five seconds, whatever comes of it.
#[test]
fn every_request_counts_and_only_valid_answers_are_handed_over() {
    paused(async {
        let rig = Rig::started().await;
        let step = Arc::new(AtomicUsize::new(0));
        let next = step.clone();
        rig.answer(move |text| {
            let reply = match next.fetch_add(1, SeqCst) {
                0 => HostedReply::Edit(corrected(text)),
                1 => HostedReply::Edit(text.into()),
                2 => HostedReply::Malformed,
                // The Replacement at the start is gone.
                3 => HostedReply::Edit(text.replacen("we", "They", 1)),
                4 => HostedReply::Refused,
                5 => HostedReply::Broken,
                6 => return (Duration::from_secs(60), HostedReply::Malformed),
                _ => HostedReply::Edit(corrected(text)),
            };
            (Duration::ZERO, reply)
        });
        for turn in 0..8 {
            rig.at(turn * 5_000 + 4_000).await;
            // Only the first two answers are valid before the last one.
            rig.hands(turn.min(2) as usize).await;
            rig.write(&said(&format!("at {turn}")), first(2));
        }
        rig.at(64_999).await;
        assert_eq!(rig.sent().len(), 7);
        rig.at(70_000).await;
        rig.hands(3).await;
        let times: Vec<_> = rig.sent().into_iter().map(|(at, _)| at).collect();
        // The seventh request has its whole thirty seconds, and the next draft waits for its end.
        let mut expected: Vec<_> = (1..8).map(|turn| turn * 5_000).collect();
        expected.push(65_000);
        assert_eq!(times, expected);
        let last = Some(corrected(&said("at 7")));
        let expected = [(1, Some(corrected(&said("at 0")))), (2, None), (8, last)];
        assert_eq!(rig.accepted(), expected);
        let outcomes: Vec<_> = rig.requests().into_iter().map(|row| row.1).collect();
        let expected = [
            "succeeded",
            "succeeded",
            "failed",
            "failed",
            "failed",
            "failed",
            "timeout",
            "succeeded",
        ];
        assert_eq!(outcomes, expected);
    });
}

// Keep: a recording sends no more drafts than History can count, and the final text has a place of
// its own after them. One thread tells of all their answers.
#[test]
fn the_last_draft_leaves_a_place_for_the_final_text() {
    paused(async {
        let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
        let correction = rig.ready.clone().map(Correction::fixture);
        let mut frozen = settings(correction);
        frozen.usage = rig.usage.clone();
        let job = rig.jobs.admit_initial(request(), frozen).unwrap();
        rig.run.state.lock().unwrap().job = Some(job.clone());
        let (feed, latest) = watch::channel(DraftRevision {
            revision: 0,
            draft: None,
        });
        let handovers = Arc::new(Handovers::new());
        let (count, steps) = (handovers.clone(), handovers.clone());
        let threads = Arc::<Mutex<HashSet<ThreadId>>>::default();
        let tells = threads.clone();
        // Nothing but the scheduler ends this recording, which is longer than any the app makes.
        let recording = Recording {
            confirmed: Instant::now(),
            newest: Arc::new(move || {
                steps.note_step();
                true
            }),
            is_open: Box::new(|| true),
            ended: Box::pin(std::future::pending()),
        };
        let feed_of_drafts = DraftFeed {
            latest,
            accept: AcceptDraft::Observer(Arc::new(move |_, _| {
                tells.lock().unwrap().insert(std::thread::current().id());
                count.note_return();
            })),
        };
        let preview = Preview::new(
            &rig.run,
            &job,
            DraftLink::default(),
            Arc::new(|| true),
            || true,
            Arc::new(|_| {}),
            Handle::current(),
        );
        let drafts = rig
            .run
            .correct_drafts(&job, recording, feed_of_drafts, preview);
        let speech = async {
            // Each text is there well before it goes out, and stays until its answer is told.
            sleep(Duration::from_secs(1)).await;
            for revision in 1..=130 {
                let draft = Draft {
                    text: said(&format!("at {revision}")),
                    writes: vec![],
                };
                feed.send_replace(DraftRevision {
                    revision,
                    draft: Some(Arc::new(draft)),
                });
                sleep(Duration::from_secs(5)).await;
                handovers.reach(rig.sent().len()).await;
            }
        };
        join(speech, drafts.unwrap()).await;
        assert_eq!(rig.sent().len(), 120);
        assert_eq!(handovers.returned.load(SeqCst), 120);
        assert_eq!(threads.lock().unwrap().len(), 1);
        assert!(rig.correct_final(&said("in the end")).await.is_some());
        let mut expected = vec![(CorrectionPurpose::Preview, "succeeded"); 120];
        expected.push((CorrectionPurpose::Final, "succeeded"));
        assert_eq!(rig.requests(), expected);
    });
}

// Keep: a draft is made outside every lock, so newer text can come while that is under way. The older
// draft then never gets in, also when the same words come back. Nobody can reach the drafts any more
// once their scheduler is gone.
#[test]
fn a_draft_made_of_older_text_never_replaces_newer_text() {
    let draft = |text: &str| {
        let (text, writes) = (text.into(), vec![]);
        Some(Draft { text, writes })
    };
    let (source, latest) = DraftSource::new();
    let link = source.link();
    let now = || {
        let now = latest.borrow().clone();
        (now.revision, now.draft.map(|draft| draft.text.clone()))
    };
    let first = link.withdraw().unwrap();
    assert_eq!(first, 1);
    link.offer(first, || {
        assert_eq!(link.withdraw(), Some(2));
        draft("a")
    });
    assert_eq!(now(), (2, None));
    assert_eq!(link.withdraw(), Some(3));
    for older in [first, 2] {
        link.offer(older, || panic!("a draft was made of older text"));
    }
    link.offer(3, || None);
    assert_eq!(now(), (3, None));
    link.offer(3, || draft("a"));
    assert_eq!(now(), (3, Some("a".into())));
    link.offer(3, || panic!("a second draft was made of one text"));
    assert_eq!(link.withdraw(), Some(4));
    assert_eq!(now(), (4, None));

    link.offer(4, || {
        drop(source);
        draft("b")
    });
    assert_eq!(now(), (4, None));
    assert!(latest.has_changed().is_err());
    assert_eq!(link.withdraw(), None);
    link.offer(4, || panic!("a draft was made for nobody"));
}

// Keep: whoever hears that the session is over finds no draft of it. Text that comes with a
// cancellation, and is therefore shown to nobody, takes the draft back like any other.
#[test]
fn a_session_that_ends_leaves_no_draft_behind() {
    harness::run(async {
        for is_canceled in [false, true] {
            let (source, latest) = DraftSource::new();
            let link = source.link();
            let listener = Listener::bind();
            let cancels = Arc::new(OnceLock::<LiveControl>::new());
            let canceled = cancels.clone();
            let adapter = harness::WhileReading {
                adapter: harness::deepgram_at(&harness::MULTILINGUAL, listener.origin, None),
                act: move || {
                    canceled.get().into_iter().for_each(LiveControl::cancel);
                },
            };
            let (mut session, _ingress, control) = harness::start_drafting(adapter, link.clone());
            let mut peer = listener.accept().await.open(Protocol::Deepgram).await;
            peer.interim(0, "we will visit").await;
            assert!(session.next_preview().await.is_some());
            let draft = Draft {
                text: "we will visit".into(),
                writes: vec![],
            };
            link.offer(1, || Some(draft));
            assert!(latest.borrow().draft.is_some());
            if is_canceled {
                assert!(cancels.set(control).is_ok());
                peer.interim(0, "we will").await;
            } else {
                drop(peer);
            }
            assert!(session.finished().await.is_err());
            // Once for the text, if any came, and once for the end.
            let now = latest.borrow();
            assert!(now.draft.is_none());
            assert_eq!(now.revision, 2 + u64::from(is_canceled));
        }
    });
}

const PROVIDERS: [Protocol; 2] = [Protocol::Scribe, Protocol::Deepgram];

/// A recording that a provider on loopback hears. Only what that says makes drafts.
struct Heard {
    rig: Arc<Rig>,
    peer: Peer,
    _listener: Listener,
}

impl Heard {
    async fn new(
        protocol: Protocol,
        hosted: HostedFixture,
        change: impl FnOnce(&mut Setup),
    ) -> Self {
        let listener = Listener::bind();
        let origin = listener.origin;
        let rig = Rig::new(hosted, |setup| {
            setup.is_fed = false;
            setup.speech = Speech(Some(Arc::new(ResolvedKey::from("key"))));
            let model;
            (model, setup.adapter) = match protocol {
                Protocol::Scribe => {
                    let adapter = harness::scribe_at(&harness::PLAIN, origin, None);
                    (ProviderId::ElevenLabsScribeV3, Box::new(adapter) as _)
                }
                _ => {
                    let adapter = harness::deepgram_at(&harness::MULTILINGUAL, origin, None);
                    (ProviderId::DeepgramNova3, Box::new(adapter) as _)
                }
            };
            setup.settings.provider_id = Some(model);
            change(setup);
        });
        rig.confirm().await;
        let mut peer = listener.accept().await.open(protocol).await;
        rig.input.push(&harness::speech(0, harness::CHUNK));
        peer.audio(1).await;
        Self {
            rig,
            peer,
            _listener: listener,
        }
    }

    /// One whose user allowed drafts, with these Replacements.
    async fn permitted(protocol: Protocol, rules: &[(&str, &str)]) -> Self {
        let rules = Arc::new(Matcher::compile(rules.iter().copied()));
        Self::new(protocol, HostedFixture::live(MODEL), |setup| {
            setup.bound = Some(rules.clone());
            setup.replacements = rules;
        })
        .await
    }

    /// Returns once the recording has heard everything that was said before. It answers the pings
    /// of the recording as well.
    async fn read(&mut self) {
        self.peer.send(Message::Ping("read".into())).await;
        let read = Message::Pong("read".into());
        while self.peer.socket.next().await.unwrap().unwrap() != read {}
        settle().await;
    }

    async fn interim(&mut self, span: usize, text: &str) {
        self.peer.interim(span, text).await;
        self.read().await;
    }

    async fn committed(&mut self, span: usize, text: &str) {
        self.peer.committed(span, text).await;
        self.read().await;
    }

    /// Goes to this many milliseconds after the confirmation.
    async fn at(&mut self, ms: u64) {
        let until = *self.rig.confirmed.lock().unwrap() + Duration::from_millis(ms);
        while Instant::now() < until {
            tick(Duration::from_secs(1).min(until - Instant::now())).await;
            self.read().await;
        }
    }

    /// Waits for this many requests without moving the clock.
    async fn sends(&self, requests: usize) {
        let rig = &self.rig;
        rig.told.when(|| rig.sent().len() == requests).await;
        settle().await;
    }

    /// The user stops. Answers the audio for the release.
    async fn stops(&mut self) -> NativeAudioArtifact {
        self.read().await;
        self.rig.input.stop();
        self.rig.input.finish();
        tick(Duration::from_millis(500)).await;
        NativeAudioArtifact {
            stopped_at: None,
            is_complete: true,
            metadata: AudioArtifactMetadata {
                interrupted: false,
                artifact_id: "artifact".into(),
                session_id: "session".into(),
                intent_id: "intent".into(),
                purpose: CapturePurpose::PushToTalk,
                mime_type: "audio/wav",
                byte_size: 1,
                duration_ms: 5_000,
                sample_rate: 16_000,
                channel_count: 1,
            },
            segments: Vec::new().into(),
        }
    }

    /// The user stops and the dictation is released, while the provider ends `span` with `text`.
    async fn release(
        &mut self,
        span: usize,
        text: &str,
    ) -> Result<DictationCompletion, SttJobError> {
        let audio = self.stops().await;
        let last = self.peer.finish(span, text);
        let (released, ()) = join(self.rig.run.release(&audio), last).await;
        released.map(|(_, completion)| completion)
    }

    /// The same for an `act` that must come between the last words and the release, which therefore
    /// waits for the end of the speech here.
    async fn release_after(
        &mut self,
        span: usize,
        text: &str,
        act: impl FnOnce(),
    ) -> Result<DictationCompletion, SttJobError> {
        let audio = self.stops().await;
        self.peer.finish(span, text).await;
        self.rig.ends().await;
        act();
        let released = self.rig.run.release(&audio).await;
        released.map(|(_, completion)| completion)
    }
}

// Keep: a draft is everything the provider has said so far, final or not, with the Replacements a
// release would make now. One can begin in final words and end in others, which the overlay never
// shows. Twelve words and five seconds decide when it goes, to the millisecond.
#[test]
fn the_whole_speech_goes_out_with_the_replacements_of_a_release() {
    harness::run(async {
        let english = LanguageContext::Fixed("en".into());
        let spanish = LanguageContext::Fixed("es".into());
        let mixed = LanguageContext::Dynamic(vec!["en".into(), "es".into()]);
        let languages = [
            (
                english,
                "we will visit the studio of nova",
                ["lumen near the river", "lumen near the river soon"],
                "we will visit the studio of Ñova Lumen near the river soon",
                "after lunch",
            ),
            (
                spanish,
                "mañana visitamos el estudio nuevo de nova",
                ["lumen cerca del río", "lumen cerca del río pequeño"],
                "mañana visitamos el estudio nuevo de Ñova Lumen cerca del río pequeño",
                "después de comer",
            ),
            (
                mixed,
                "mañana we push the build to nova",
                ["lumen antes del meeting", "lumen antes del daily meeting"],
                "mañana we push the build to Ñova Lumen antes del daily meeting",
                "y luego we celebrate",
            ),
        ];
        for protocol in PROVIDERS {
            for (language, first, [short, long], whole, more) in &languages {
                let case = format!("{protocol:?}, {whole}");
                let rules = [("nova lumen", "Ñova Lumen")];
                let rules = Arc::new(Matcher::compile(rules));
                let mut heard = Heard::new(protocol, HostedFixture::live(MODEL), |setup| {
                    setup.settings.language_context = language.clone();
                    setup.bound = Some(rules.clone());
                    setup.replacements = rules;
                })
                .await;
                heard.committed(0, first).await;
                heard.interim(1, long).await;
                heard.at(4_999).await;
                assert_eq!(heard.rig.lookups(), 0, "{case}");
                heard.at(5_000).await;
                heard.rig.hands(1).await;

                // One word less, and then more than before.
                assert_eq!(words(&format!("{first} {short}")), 11, "{case}");
                heard.interim(1, short).await;
                heard.at(11_000).await;
                assert_eq!(heard.rig.lookups(), 1, "{case}");
                heard.committed(1, long).await;
                heard.interim(2, more).await;
                // The overlay has just been told, so this waits for its next turn.
                heard.at(11_100).await;
                heard.rig.hands(2).await;
                heard.interim(2, &format!("{more} {more}")).await;
                heard.at(16_099).await;
                assert_eq!(heard.rig.lookups(), 2, "{case}");
                heard.at(16_100).await;
                heard.rig.hands(3).await;

                let rig = &heard.rig;
                let expected = [
                    (5_000, whole.to_string()),
                    (11_100, format!("{whole} {more}")),
                    (16_100, format!("{whole} {more} {more}")),
                ];
                assert_eq!(rig.sent(), expected, "{case}");
                let edits = rig.accepted().into_iter().map(|(_, edit)| edit.unwrap());
                let expected = expected.iter().map(|(_, text)| corrected(text));
                assert!(edits.eq(expected), "{case}");
                for taken in rig.taken.lock().unwrap().iter() {
                    let written = taken.writes.iter().map(|range| &whole[range.clone()]);
                    assert!(written.eq(["Ñova Lumen"]), "{case}");
                }
                let preview = (CorrectionPurpose::Preview, "succeeded");
                assert_eq!(rig.requests(), [preview; 3], "{case}");
                // The overlay settles the final words alone, and is not what the model gets.
                let begins = format!("{first} lumen");
                let settles = || rig.speech().starts_with(&begins);
                rig.told.when(settles).await;
            }
        }
    });
}

// Keep: the limits of a draft count the text after Replacements in bytes, and every range they wrote,
// also where that is what was said. Text beyond a limit is never cut to fit. It sends nothing, the
// next text that fits goes at once, and the release still has every word.
#[test]
fn speech_beyond_a_limit_is_never_sent_in_part() {
    harness::run(async {
        let limit = HostedFixture::live(MODEL)
            .polish
            .ready()
            .unwrap()
            .text_limit();
        let same = [("casa", "casa")];
        let grows = [("casa", "ñandú muy grande")];
        let nul = [("casa", "ca\0sa")];
        let writes = |count: usize| vec!["casa"; count].join(" ");
        // As long as `bytes` once "casa" is replaced, and most letters take two of them.
        let grown = |bytes: usize| {
            let mut text = String::from("casa");
            let left = bytes - grows[0].1.len();
            text.push_str(&" ñoñería".repeat(left / " ñoñería".len()));
            text.push_str(&"a".repeat(left % " ñoñería".len()));
            text
        };
        let quoted = "\"a\" ".repeat(limit / 4 - 1);
        type Rules<'a> = &'a [(&'a str, &'a str)];
        let cases: [(&str, Rules, String, bool); 9] = [
            (
                "more words than the overlay",
                &[],
                "uno ".repeat(1_000),
                true,
            ),
            ("256 ranges", &same, writes(256), true),
            ("257 ranges", &same, writes(257), false),
            ("one byte less", &grows, grown(limit - 1), true),
            ("the longest text", &grows, grown(limit), true),
            ("one byte more", &grows, grown(limit + 1), false),
            ("too many escapes", &[], quoted, false),
            (
                "a failed Replacement",
                &nul,
                format!("{} casa", said("")),
                false,
            ),
            ("no words", &[], String::new(), false),
        ];
        for (case, rules, raw, fits) in cases {
            let mut heard = Heard::permitted(Protocol::Deepgram, rules).await;
            // What was good before it does not go out in its place.
            heard.interim(0, &said("morning")).await;
            heard.interim(0, &raw).await;
            heard.at(5_000).await;
            // What the release returns, whatever the drafts did.
            let mut whole = raw.trim().to_owned();
            if case != "a failed Replacement" {
                for (from, to) in rules {
                    whole = whole.replace(from, to);
                }
            }
            let bytes = match case {
                "one byte less" => limit - 1,
                "the longest text" => limit,
                "one byte more" => limit + 1,
                _ => whole.len(),
            };
            assert_eq!(whole.len(), bytes, "{case}");
            let preview = (CorrectionPurpose::Preview, "succeeded");
            if fits {
                heard.sends(1).await;
                assert!(heard.rig.texts() == [whole.as_str()], "{case}");
                heard.rig.hands(1).await;
                assert_eq!(heard.rig.requests(), [preview], "{case}");
                let ranges = raw.matches("casa").count();
                let written = heard.rig.taken.lock().unwrap()[0].writes.len();
                assert_eq!(written, ranges, "{case}");
            } else {
                heard.at(6_000).await;
                assert_eq!(heard.rig.lookups(), 0, "{case}");
                assert!(heard.rig.requests().is_empty(), "{case}");
                heard.interim(0, &said("evening")).await;
                heard.sends(1).await;
                assert_eq!(heard.rig.sent(), [(6_000, said("evening"))], "{case}");
            }
            let shown = heard.rig.shown.lock().unwrap().last().unwrap().text.clone();
            assert!(shown.split_whitespace().count() <= 768, "{case}");

            if raw.is_empty() {
                continue;
            }
            let released = heard.release(0, raw.trim()).await.unwrap();
            assert!(released.provider.transcript == whole, "{case}");
            // The answer to a draft that fits is reused. The final text has limits of its own, which
            // allow more ranges.
            let is_corrected = fits || case == "257 ranges";
            let edit = released.edit.as_ref().map(|edit| edit.text());
            let expected = is_corrected.then(|| corrected(&whole));
            assert!(edit == expected.as_deref(), "{case}");
            let notice = (!is_corrected).then_some(Notice::Skipped);
            assert_eq!(released.correction_notice, notice, "{case}");
            let mut rows = vec![PREVIEW];
            rows.extend((case == "257 ranges").then_some(FINAL));
            assert_eq!(heard.rig.requests(), rows, "{case}");
            assert_eq!(heard.rig.lookups(), rows.len(), "{case}");
        }
    });
}

// Keep: the longest transcript there can be is no draft and is released whole, and so is one that is a
// byte shorter. One byte more ends the speech as it always did. No part of any is ever sent.
#[test]
fn the_longest_speech_sends_no_draft_and_keeps_its_text() {
    harness::run(async {
        // One frame holds this much, and a space joins it to the one before it.
        const PIECE: usize = 50_000;
        const LAST: usize = MAX_TRANSCRIPT_BYTES / PIECE - 1;
        for bytes in [
            MAX_TRANSCRIPT_BYTES - 1,
            MAX_TRANSCRIPT_BYTES,
            MAX_TRANSCRIPT_BYTES + 1,
        ] {
            let mut heard = Heard::permitted(Protocol::Deepgram, &[]).await;
            heard.interim(0, &said("morning")).await;
            let piece = "casa ".repeat(PIECE / 5);
            for span in 0..LAST {
                heard.committed(span, piece.trim_end()).await;
            }
            let end = "b".repeat(bytes - LAST * PIECE);
            if bytes <= MAX_TRANSCRIPT_BYTES {
                heard.interim(LAST, &end).await;
                heard.at(6_000).await;
                let released = heard.release(LAST, &end).await.unwrap();
                let whole = piece.repeat(LAST) + &end;
                assert_eq!(whole.len(), bytes);
                assert!(released.provider.transcript == whole && released.edit.is_none());
            } else {
                heard.peer.interim(LAST, &end).await;
                until(|| !heard.rig.speaks()).await;
                let state = heard.rig.run.state.lock().unwrap();
                let error = state.error.as_ref().unwrap();
                assert_eq!(error.code, SttJobErrorCode::ProviderInvalidResponse);
            }
            assert!(!heard.rig.takes());
            assert_eq!((heard.rig.lookups(), heard.rig.sent().len()), (0, 0));
            assert!(heard.rig.requests().is_empty());
        }
    });
}

// Keep: changed text takes the draft back the moment it is read, although the overlay and the next
// draft wait for their tenth of a second. The due time falls into that wait here.
#[test]
fn changed_text_takes_a_draft_back_before_the_overlay_shows_it() {
    harness::run(async {
        for protocol in PROVIDERS {
            for (case, next) in [
                ("another text", said("at noon")),
                ("too short", "we will".into()),
                ("no text", String::new()),
            ] {
                let case = format!("{protocol:?}, {case}");
                let mut heard = Heard::permitted(protocol, &[]).await;
                heard.interim(0, &said("morning")).await;
                heard.at(4_950).await;
                heard.interim(0, &said("evening")).await;
                heard.at(4_990).await;
                heard.interim(0, &next).await;
                let rig = heard.rig.clone();
                rig.told.when(|| rig.speech() == said("evening")).await;
                heard.at(5_049).await;
                assert_eq!(rig.speech(), said("evening"), "{case}");
                assert_eq!(heard.rig.lookups(), 0, "{case}");
                heard.at(5_050).await;
                rig.told.when(|| rig.speech() == next).await;
                if words(&next) < MIN_DRAFT_WORDS {
                    heard.at(9_000).await;
                    assert_eq!(heard.rig.lookups(), 0, "{case}");
                    assert!(heard.rig.requests().is_empty(), "{case}");
                } else {
                    heard.sends(1).await;
                    assert_eq!(heard.rig.sent(), [(5_050, next)], "{case}");
                }
            }
        }
    });
}

// Keep: while a key is read and while a request is under way, any change of the speech ends the older
// draft: other words, none, the same ones again, or the same ones now final. Nothing that has not
// left goes out, no late answer is used, and only a request that left counts.
#[test]
fn a_late_lookup_or_answer_never_brings_an_older_draft_back() {
    harness::run(async {
        for protocol in PROVIDERS {
            for change in ["shorter", "gone", "back again", "final"] {
                for moment in ["lookup", "transport"] {
                    let case = format!("{protocol:?}, {change}, {moment}");
                    let first = said("morning");
                    let mut heard = Heard::permitted(protocol, &[]).await;
                    heard.rig.answer(|text| {
                        let reply = HostedReply::Edit(corrected(text));
                        (Duration::from_secs(1), reply)
                    });
                    heard.interim(0, &first).await;
                    heard.at(4_999).await;
                    let mut stalled = None;
                    if moment == "lookup" {
                        stalled = Some(heard.rig.stall().await);
                    } else {
                        heard.at(5_000).await;
                        heard.sends(1).await;
                        heard.at(5_500).await;
                    }
                    match change {
                        "shorter" => heard.interim(0, "we will visit").await,
                        "gone" => heard.interim(0, "").await,
                        "back again" => {
                            heard.peer.interim(0, "we will visit").await;
                            heard.interim(0, &first).await;
                        }
                        _ => heard.committed(0, &first).await,
                    }
                    drop(stalled);
                    // The same words are new again only if they never went out.
                    let returns = matches!(change, "back again" | "final");
                    let again = moment == "lookup" && returns;
                    if again {
                        tick(Duration::from_millis(100)).await;
                        heard.sends(1).await;
                    }
                    heard.at(20_000).await;
                    heard.rig.hands(usize::from(again)).await;

                    let rig = &heard.rig;
                    let sent = usize::from(again || moment == "transport");
                    assert_eq!(rig.texts(), vec![first.clone(); sent], "{case}");
                    let edit = Some(corrected(&first));
                    let accepted: Vec<_> = rig.accepted().into_iter().map(|row| row.1).collect();
                    assert_eq!(accepted, vec![edit; usize::from(again)], "{case}");
                    let row = (CorrectionPurpose::Preview, "succeeded");
                    assert_eq!(rig.requests(), vec![row; sent], "{case}");
                    assert_eq!(rig.lookups(), 1 + usize::from(again), "{case}");
                }
            }
        }
    });
}

// Keep: the release of a real live recording cuts off its draft at once and still waits for the last
// words, and its final text is corrected.
#[test]
fn the_release_drops_a_draft_and_corrects_the_final_text() {
    harness::run(async {
        for protocol in PROVIDERS {
            let mut heard = Heard::permitted(protocol, &[("river", "River")]).await;
            let rig = heard.rig.clone();
            rig.answer(|_| (Duration::from_secs(60), HostedReply::Malformed));
            heard.interim(0, &said("morning")).await;
            heard.at(5_000).await;
            heard.sends(1).await;

            rig.input.stop();
            settle().await;
            assert!(!rig.takes() && rig.speaks(), "{protocol:?}");
            let canceled = (CorrectionPurpose::Preview, "canceled");
            assert_eq!(rig.requests(), [canceled], "{protocol:?}");
            // It still speaks, and that is no draft any more.
            heard.interim(0, &said("evening")).await;
            rig.answer(|text| (Duration::ZERO, HostedReply::Edit(corrected(text))));
            let text = format!("{} after lunch", said("morning"));
            let released = heard.release(0, &text).await.unwrap();

            let text = text.replace("river", "River");
            assert_eq!(released.provider.transcript, text, "{protocol:?}");
            assert_eq!(released.edit.unwrap().text(), corrected(&text));
            let drafted = said("morning").replace("river", "River");
            assert_eq!(rig.texts(), [drafted, text], "{protocol:?}");
            let last = (CorrectionPurpose::Final, "succeeded");
            assert_eq!(rig.requests(), [canceled, last], "{protocol:?}");
            assert!(rig.accepted().is_empty(), "{protocol:?}");
        }
    });
}

// Keep: a broken connection, a cancellation, a newer recording and the end of the permission stop the
// drafts of real speech. More speech brings none back. The local fallback takes over as before.
#[test]
fn whatever_ends_the_speech_or_the_permission_ends_the_drafts_it_makes() {
    harness::run(async {
        for protocol in PROVIDERS {
            for how in [
                "broken",
                "broken, fallback",
                "canceled",
                "superseded",
                "superseded, silence",
                "off",
            ] {
                for moment in ["waiting", "transport"] {
                    let case = format!("{protocol:?}, {how}, {moment}");
                    let hosted = HostedFixture::live(MODEL);
                    let mut heard = Heard::new(protocol, hosted, |setup| {
                        setup.settings.fallback =
                            (how == "broken, fallback").then_some(HostedFallback {
                                model: LocalModel::ParakeetQ8,
                                locale: None,
                            });
                    })
                    .await;
                    let rig = heard.rig.clone();
                    rig.answer(|text| {
                        let reply = HostedReply::Edit(corrected(text));
                        (Duration::from_secs(1), reply)
                    });
                    heard.interim(0, &said("morning")).await;
                    heard.at(4_999).await;
                    if moment == "transport" {
                        heard.at(5_000).await;
                        heard.sends(1).await;
                        heard.at(5_500).await;
                    }
                    match how {
                        "canceled" => rig.input.cancel(),
                        "superseded" | "superseded, silence" => {
                            rig.is_newest.store(false, SeqCst);
                        }
                        "off" => rig.hosted.off(),
                        _ => {}
                    }
                    if how.starts_with("broken") {
                        drop(heard);
                        until(|| !rig.speaks()).await;
                        assert_eq!(rig.run.fell_back(), how.ends_with("fallback"), "{case}");
                    } else {
                        settle().await;
                        heard.peer.feed(Message::Pong("still here".into())).await;
                        if how == "off" {
                            assert!(rig.speaks(), "{case}");
                            heard.interim(0, &said("evening")).await;
                        }
                        if how.starts_with("superseded") {
                            // Nobody has told the drafts. Newer words do, or else the time of the
                            // next request or the answer to the last one. The speech goes on.
                            assert!(rig.takes(), "{case}");
                            if how == "superseded" {
                                heard.interim(0, &said("evening")).await;
                            } else {
                                heard.at(6_500).await;
                                until(|| !rig.takes()).await;
                            }
                            assert!(rig.speaks() && !rig.takes(), "{case}");
                            let steps = rig.steps.load(SeqCst);
                            heard.interim(0, &said("at noon")).await;
                            assert_eq!(rig.steps.load(SeqCst), steps, "{case}");
                        }
                    }
                    assert!(!rig.takes(), "{case}");
                    let steps = rig.steps.load(SeqCst);
                    tick(Duration::from_secs(8)).await;
                    settle().await;
                    assert_eq!(rig.steps.load(SeqCst), steps, "{case}");

                    let sent = usize::from(moment == "transport");
                    assert_eq!((rig.lookups(), rig.sent().len()), (sent, sent), "{case}");
                    assert!(rig.accepted().is_empty(), "{case}");
                    let rows = rig.requests();
                    assert_eq!(rows.len(), sent, "{case}");
                    let is_done = |row: &(CorrectionPurpose, &str)| {
                        row.0 == CorrectionPurpose::Preview && row.1 != "pending"
                    };
                    assert!(rows.iter().all(is_done), "{case}");
                }
            }
        }
    });
}

// Keep: without somebody who takes the results, a permission for drafts and the very rules that were
// frozen with the recording, real speech makes no draft and reads no key. Drafts change nothing of
// what the overlay shows or the release returns.
#[test]
fn speech_without_every_condition_makes_no_drafts_and_stays_the_same() {
    harness::run(async {
        for protocol in PROVIDERS {
            for case in [
                "drafts",
                "no feed",
                "off",
                "final only",
                "local",
                "no rules",
                "other rules",
            ] {
                let name = format!("{protocol:?}, {case}");
                let hosted = match case {
                    "final only" => HostedFixture::gpt(),
                    _ => HostedFixture::live(MODEL),
                };
                hosted.store.reset_calls();
                let rules = || Arc::new(Matcher::compile([("river", "River")]));
                let mut heard = Heard::new(protocol, hosted, |setup| {
                    setup.replacements = rules();
                    setup.bound = match case {
                        "no rules" => None,
                        "other rules" => Some(rules()),
                        _ => Some(setup.replacements.clone()),
                    };
                    match case {
                        "no feed" => setup.has_feed = false,
                        "off" => setup.settings.correction = None,
                        "local" => {
                            let ready = Ready::s1_fixture(|_| panic!("a local model got a draft"));
                            setup.settings.correction = Some(Correction::fixture(ready));
                        }
                        _ => {}
                    }
                })
                .await;
                let rig = heard.rig.clone();
                assert_eq!(rig.takes(), case == "drafts", "{name}");
                heard.interim(0, "we will visit").await;
                let count = || rig.shown.lock().unwrap().len();
                rig.told.when(|| count() == 1).await;
                heard.at(1_000).await;
                heard.interim(0, &said("morning")).await;
                heard.at(5_000).await;
                if case == "drafts" {
                    heard.sends(1).await;
                }
                heard.at(6_000).await;
                let drafts = usize::from(case == "drafts");
                assert_eq!(
                    (rig.lookups(), rig.sent().len()),
                    (drafts, drafts),
                    "{name}"
                );

                let replaced = |text: String| match case {
                    "no rules" => text,
                    _ => text.replace("river", "River"),
                };
                let mut expected =
                    vec![(0, "we will visit".into()), (1, replaced(said("morning")))];
                if case == "drafts" {
                    // Each speech leaves room for its edit and for itself once more.
                    let edit = corrected(&replaced(said("morning")));
                    expected = vec![
                        (1, expected.remove(0).1),
                        (4, expected.remove(0).1),
                        (5, edit),
                    ];
                }
                rig.told.when(|| count() == expected.len()).await;
                let shown = rig.shown.lock().unwrap().clone();
                assert!(shown
                    .iter()
                    .all(|e| e.draft.is_some() == (case == "drafts")));
                let shown: Vec<_> = shown.into_iter().map(|e| (e.ordinal, e.text)).collect();
                assert_eq!(shown, expected, "{name}");
                if case == "local" {
                    // Its final text needs a real engine, which has tests of its own.
                    continue;
                }
                let released = heard.release(0, &said("in the end")).await.unwrap();
                let text = replaced(said("in the end"));
                assert_eq!(released.provider.transcript, text, "{name}");
                let edit = released.edit.map(|edit| edit.text().to_owned());
                let expected = (case != "off").then(|| corrected(&text));
                assert_eq!(edit, expected, "{name}");
                let last = usize::from(case != "off");
                assert_eq!(rig.sent().len(), drafts + last, "{name}");
            }
        }
    });
}

#[derive(Clone)]
enum Answer {
    Words(String),
    Fails,
    /// Fails once. The next request for the piece waits for another answer.
    Stumbles,
}

const REPAIRED: &str = "every word was repaired";

/// Speech recognition that answers a piece once the test has said what it holds. A repair waits for a
/// permit and never has the words of the pieces it covers.
struct Answers {
    pieces: watch::Sender<BTreeMap<u8, Answer>>,
    repairs: Semaphore,
    /// What it hears in the whole recording. Without this it fails.
    whole: Mutex<Option<String>>,
}

impl SegmentProvider for Answers {
    fn transcribe(
        &self,
        settings: FrozenJobSettings,
        audio: Arc<[u8]>,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        Box::pin(async move {
            let mut answers = self.pieces.subscribe();
            let known = answers
                .wait_for(|known| known.contains_key(&audio[44]))
                .await;
            let answer = known.unwrap()[&audio[44]].clone();
            match answer {
                Answer::Words(text) => Ok(heard(&settings, text)),
                Answer::Fails => Err(broken()),
                Answer::Stumbles => {
                    self.pieces.send_modify(|known| {
                        known.remove(&audio[44]);
                    });
                    Err(SttJobError {
                        retryable: true,
                        ..broken()
                    })
                }
            }
        })
    }

    fn transcribe_pair(
        &self,
        settings: FrozenJobSettings,
        _: Arc<[u8]>,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        Box::pin(async move {
            self.repairs.acquire().await.unwrap().forget();
            Ok(heard(&settings, REPAIRED.into()))
        })
    }

    fn transcribe_whole(
        &self,
        settings: FrozenJobSettings,
        _: NativeAudioArtifact,
        _: DispatchGate,
    ) -> ProviderFuture<'_> {
        Box::pin(async move {
            let whole = self.whole.lock().unwrap().clone();
            whole.map(|text| heard(&settings, text)).ok_or_else(broken)
        })
    }
}

fn heard(settings: &FrozenJobSettings, transcript: String) -> TranscriptionResult {
    TranscriptionResult {
        transcript,
        edges: None,
        provider_id: settings.provider_id,
        provider_model: settings.model(),
        provider_ms: 1,
    }
}

fn broken() -> SttJobError {
    let (code, stage) = (SttJobErrorCode::ProviderFailed, SttJobStage::Provider);
    SttJobError::new(code, stage, false, "Fixture failure.")
}

/// A recording in pieces that runs in a real capture. The test says what each piece holds.
struct Pieces {
    hosted: HostedFixture,
    capture: DesktopAudioCapture,
    request: JobRequest,
    jobs: TranscriptionJobs,
    run: Arc<SegmentedDictation>,
    usage: RecordingUsage,
    answers: Arc<Answers>,
    cut: SegmentCutKind,
    confirmed: Arc<Mutex<Instant>>,
    /// How long the model takes for each request.
    delay: Arc<Mutex<Duration>>,
    /// Whether the model gives every text back as it is.
    changes_nothing: Arc<AtomicBool>,
    sent: Log<(u64, String)>,
    taken: Log<Taken>,
    /// What the overlay was told.
    shown: Log<PartialTranscriptEvent>,
    told: Arc<Told>,
    /// Told when the first piece asks for the job.
    admitted: Arc<Notify>,
    /// Told after each handover.
    handed: Arc<Notify>,
    /// Runs once, inside the next handover.
    on_accept: Arc<Mutex<Option<Act>>>,
    _input: FakeInput,
}

impl Pieces {
    fn new(rules: &[(&str, &str)]) -> Self {
        Self::with(rules, true, |_| {})
    }

    /// Without somebody who `takes` the results the capture is never asked for drafts.
    fn with(
        rules: &[(&str, &str)],
        takes: bool,
        change: impl FnOnce(&mut FrozenJobSettings),
    ) -> Self {
        let hosted = HostedFixture::live(MODEL);
        let mut route = settings(hosted.polish.ready().map(Correction::fixture));
        route.live = false;
        change(&mut route);
        let (route, usage) = (Arc::new(route.clone()), route.usage);
        let replacements = Arc::new(Matcher::compile(rules.iter().copied()));

        let (backend, input) = FakeBackend::continuous();
        let artifact = Arc::<Mutex<Option<String>>>::default();
        let named = artifact.clone();
        let capture = observe_capture(
            backend,
            AudioCapturePolicy {
                minimum_capture_duration: Duration::ZERO,
                minimum_sample_count: 0,
                ..Default::default()
            },
            Arc::new(move |event| {
                if event.outcome == "segment_closed" {
                    *named.lock().unwrap() = event.artifact_id;
                }
            }),
        );
        capture.freeze_time();
        let intent = CaptureIntent {
            intent_id: "intent".into(),
            purpose: CapturePurpose::PushToTalk,
        };
        let mut reservation = capture.reserve(owner("overlay"), intent).unwrap();
        reservation.route = Some(route.clone());
        reservation.replacements = replacements.clone();
        let taken = Log::default();
        let handed = Arc::<Notify>::default();
        let on_accept = Arc::<Mutex<Option<Act>>>::default();
        if takes {
            let takes = Arc::clone(&taken);
            let (tells, acts) = (handed.clone(), on_accept.clone());
            let accept = AcceptDraft::Observer(Arc::new(move |now, edit| {
                takes.lock().unwrap().push(Taken::new(now, edit));
                let act = acts.lock().unwrap().take();
                act.into_iter().for_each(|act| act());
                tells.notify_one();
            }));
            reservation.drafts = capture.prepare_drafts(&reservation, accept);
            assert!(reservation.drafts.is_some());
        }
        let session_id = capture.begin(reservation).unwrap().session_id;
        input.feed(&capture, 0.2, 2_000);
        input.feed(&capture, 0.0, 500);
        let request = JobRequest {
            artifact_id: artifact.lock().unwrap().take().unwrap(),
            session_id,
            ..request()
        };

        let jobs = TranscriptionJobs::default();
        let answers = Arc::new(Answers {
            pieces: Default::default(),
            repairs: Semaphore::new(0),
            whole: Default::default(),
        });
        let (admits, frozen) = (jobs.clone(), (*route).clone());
        let admitted = Arc::<Notify>::default();
        let tells = admitted.clone();
        let shown = Log::default();
        let told = Arc::<Told>::default();
        let (shows, tells_overlay) = (Arc::clone(&shown), told.clone());
        let run = SegmentedDictation::new_with_publisher(
            request.clone(),
            jobs.clone(),
            answers.clone(),
            Arc::new(move |request| {
                tells.notify_one();
                admits.admit_initial(request.clone(), frozen.clone())
            }),
            Arc::new(move |event: PartialTranscriptEvent| {
                let (status, tag) = (event.status, event.draft);
                shows.lock().unwrap().push(event);
                tells_overlay.tell(status, tag);
            }),
        );
        let _ = run.polish_markers.set(hosted.markers());
        run.bind_replacements(replacements.clone());
        let drafts = capture.bind_drafts(&request, &route, &replacements);
        assert_eq!(drafts.is_some(), takes);
        if let Some(drafts) = drafts {
            run.expect_drafts(drafts);
        }

        let confirmed = Arc::new(Mutex::new(Instant::now()));
        let (delay, sent) = (Arc::<Mutex<Duration>>::default(), Log::default());
        let (clock, wait, log) = (confirmed.clone(), delay.clone(), Arc::clone(&sent));
        let changes_nothing = Arc::<AtomicBool>::default();
        let is_same = changes_nothing.clone();
        hosted.answer_with(move |text: String| {
            let at = clock.lock().unwrap().elapsed().as_millis() as u64;
            let wait = *wait.lock().unwrap();
            let reply = if is_same.load(SeqCst) {
                text.clone()
            } else {
                corrected(&text)
            };
            log.lock().unwrap().push((at, text));
            async move {
                sleep(wait).await;
                HostedReply::Edit(reply)
            }
        });
        Self {
            hosted,
            capture,
            request,
            jobs,
            run,
            usage,
            answers,
            cut: SegmentCutKind::QuietWindow,
            confirmed,
            delay,
            changes_nothing,
            sent,
            taken,
            shown,
            told,
            admitted,
            handed,
            on_accept,
            _input: input,
        }
    }

    async fn confirm(&self) {
        *self.confirmed.lock().unwrap() = Instant::now();
        let wake = self
            .capture
            .confirm_drafts("intent", &self.request.session_id);
        drop(wake.unwrap());
        settle().await;
    }

    async fn at(&self, ms: u64) {
        let until = *self.confirmed.lock().unwrap() + Duration::from_millis(ms);
        sleep_until(until).await;
        settle().await;
    }

    /// The first `count` pieces of the recording. Those of `silent` hold no speech.
    fn audio(&self, count: u8, silent: &[u8], is_complete: bool) -> NativeAudioArtifact {
        let segments = (0..count).map(|ordinal| AudioSegment {
            protected_samples: None,
            ordinal: ordinal.into(),
            cut_kind: self.cut,
            duration_ms: 1_000,
            bytes: (!silent.contains(&ordinal)).then(|| {
                let mut wav = encode_wav(&[0.2; 16], 16_000, 1);
                // The first sample tells the pieces apart.
                wav[44] = ordinal;
                wav.into()
            }),
        });
        NativeAudioArtifact {
            stopped_at: None,
            is_complete,
            metadata: AudioArtifactMetadata {
                interrupted: false,
                artifact_id: self.request.artifact_id.clone(),
                session_id: self.request.session_id.clone(),
                intent_id: "intent".into(),
                purpose: CapturePurpose::PushToTalk,
                mime_type: "audio/wav",
                byte_size: count.into(),
                duration_ms: u64::from(count) * 1_000,
                sample_rate: 16_000,
                channel_count: 1,
            },
            segments: segments.collect::<Vec<_>>().into(),
        }
    }

    fn records(&self, count: u8, silent: &[u8]) {
        self.run.submit(&self.audio(count, silent, false)).unwrap();
    }

    /// Speech recognition answers this piece, without any time passing. `None` is a failure.
    async fn says(&self, ordinal: u8, text: Option<&str>) {
        self.lands(|| {
            self.answers.pieces.send_modify(|known| {
                let words = text.map(|text| Answer::Words(text.into()));
                known.insert(ordinal, words.unwrap_or(Answer::Fails));
            });
        })
        .await;
    }

    /// The first request for this piece fails and there is a second one. It gets the next answer.
    async fn stumbles(&self, ordinal: u8) {
        let pieces = &self.answers.pieces;
        pieces.send_modify(|known| {
            known.insert(ordinal, Answer::Stumbles);
        });
        let mut answers = pieces.subscribe();
        let is_taken = async {
            let taken = answers.wait_for(|known| !known.contains_key(&ordinal));
            taken.await.map(drop)
        };
        told(is_taken).await.unwrap();
    }

    /// Lets one request for speech recognition get its answer, and waits until the dictation has used
    /// it. The dictation then tells its release, and nothing else may be under way that does.
    async fn lands(&self, answer: impl FnOnce()) {
        let mut changes = self.run.changes.lock().await;
        // There is room for one, and submitted audio tells as well.
        let _ = changes.try_recv();
        answer();
        told(changes.recv()).await.unwrap();
        drop(changes);
        settle().await;
    }

    async fn is_admitted(&self) {
        told(self.admitted.notified()).await;
        // The dictation is locked until the drafts of the job were started.
        assert!(self.run.job().is_some());
        settle().await;
    }

    fn stop(&self) {
        self.capture.stop(self.stop_request()).unwrap();
    }

    fn stop_request(&self) -> StopCapture {
        StopCapture {
            owner: owner("overlay"),
            intent_id: "intent".into(),
            session_id: self.request.session_id.clone(),
        }
    }

    fn cancel(&self) {
        self.capture.cancel(self.cancel_request()).unwrap();
    }

    fn cancel_request(&self) -> CancelCapture {
        CancelCapture {
            owner: owner("overlay"),
            intent_id: "intent".into(),
            session_id: None,
            reason: "test",
        }
    }

    /// The text without its correction, and the correction.
    async fn release(&self, count: u8, silent: &[u8]) -> (String, Option<String>) {
        let audio = self.audio(count, silent, true);
        let (_, done) = self.run.release(&audio).await.unwrap();
        let edit = done.edit.map(|edit| edit.text().to_owned());
        (done.provider.transcript, edit)
    }

    fn sent(&self) -> Vec<(u64, String)> {
        self.sent.lock().unwrap().clone()
    }

    fn accepted(&self) -> Vec<Option<String>> {
        let taken = self.taken.lock().unwrap().clone();
        taken.into_iter().map(|taken| taken.edit).collect()
    }

    /// Waits for the end of the next handover, while the clock stands still. The scheduler goes on
    /// after that, and the edit shows only then.
    async fn hands(&self) {
        told(self.handed.notified()).await;
    }

    fn lookups(&self) -> usize {
        self.hosted.store.read_accounts().len()
    }

    /// The purpose and the outcome of each correction that History would count.
    fn requests(&self) -> Vec<(CorrectionPurpose, &'static str)> {
        let mut record = transcript("id", "2026-01-01T00:00:00Z");
        record.provider_id = ProviderId::DeepgramNova3.as_str().into();
        let known = self.usage.snapshot(&record, true, None);
        let rows = known.corrections.iter().map(|row| match row.request {
            CorrectionRequest::HostedLive(MODEL, purpose) => (purpose, row.outcome),
            _ => panic!("another request"),
        });
        rows.collect()
    }
}

const PREVIEW: (CorrectionPurpose, &str) = (CorrectionPurpose::Preview, "succeeded");
const FINAL: (CorrectionPurpose, &str) = (CorrectionPurpose::Final, "succeeded");

// Keep: a draft of a recording in pieces is the very text that its release would send. The pieces
// may be answered in any order, some hold no speech, and a rule may match across two of them.
#[test]
fn pieces_go_out_as_the_text_that_their_release_corrects() {
    paused(async {
        let english = LanguageContext::Fixed("en".into());
        let spanish = LanguageContext::Fixed("es".into());
        let mixed = LanguageContext::Dynamic(vec!["en".into(), "es".into()]);
        for (language, first, second, whole, more) in [
            (
                english,
                "we will visit the studio of nova",
                "lumen near the river soon",
                "we will visit the studio of Ñova Lumen near the river soon",
                "after lunch",
            ),
            (
                spanish,
                "mañana visitamos el estudio nuevo de nova",
                "lumen cerca del río pequeño",
                "mañana visitamos el estudio nuevo de Ñova Lumen cerca del río pequeño",
                "después de comer",
            ),
            (
                mixed,
                "mañana we push the build to nova",
                "lumen antes del daily meeting",
                "mañana we push the build to Ñova Lumen antes del daily meeting",
                "y luego we celebrate",
            ),
        ] {
            let rules = [("nova lumen", "Ñova Lumen")];
            let p = Pieces::with(&rules, true, |route| route.language_context = language);
            // The second piece is silence, and the fourth turns out to be.
            p.records(4, &[1]);
            p.confirm().await;
            p.says(3, Some("")).await;
            p.says(2, Some(second)).await;
            p.at(4_000).await;
            p.says(0, Some(first)).await;
            p.at(4_999).await;
            assert_eq!(p.lookups(), 0, "{whole}");
            p.at(6_000).await;
            p.hands().await;
            let shows_edit = || p.texts().last().is_some_and(|text| text.3);
            p.told.when(shows_edit).await;
            p.records(5, &[1]);
            p.says(4, Some(more)).await;
            p.at(12_000).await;
            p.hands().await;
            let longer = format!("{whole} {more}");
            let expected = [(5_000, whole.to_owned()), (10_000, longer.clone())];
            assert_eq!(p.sent(), expected);
            let edits = [whole, &longer].map(|text| Some(corrected(text)));
            assert_eq!(p.accepted(), edits);
            for taken in p.taken.lock().unwrap().iter() {
                let written = taken.writes.iter().map(|range| &whole[range.clone()]);
                assert!(written.eq(["Ñova Lumen"]), "{whole}");
            }

            p.stop();
            let released = p.release(5, &[1]).await;
            assert_eq!(released, (longer.clone(), Some(corrected(&longer))));
            // It is that very text, so its answer is there already.
            assert_eq!(p.sent(), expected);
            assert_eq!((p.lookups(), p.requests()), (2, vec![PREVIEW; 2]));
        }
    });
}

// Keep: the five seconds run from the gesture, whether the first piece is admitted before it, after
// it, or late because every place is taken. Speech recognition never waits for the gesture.
#[test]
fn the_gesture_alone_starts_the_clock_of_the_pieces() {
    paused(async {
        for case in ["gesture first", "speech first", "no place"] {
            let p = Pieces::new(&[]);
            let mut places = Vec::new();
            match case {
                "gesture first" => {
                    p.confirm().await;
                    p.at(2_000).await;
                    p.records(1, &[]);
                    p.says(0, Some(&said("morning"))).await;
                }
                "speech first" => {
                    p.records(1, &[]);
                    p.says(0, Some(&said("morning"))).await;
                    sleep(Duration::from_secs(20)).await;
                    assert_eq!((p.lookups(), p.sent().len()), (0, 0));
                    p.confirm().await;
                }
                _ => {
                    for _ in 0..crate::services::transcription_jobs::MAX_ACTIVE_JOBS {
                        places.push(p.jobs.provider_permit().await);
                    }
                    p.records(1, &[]);
                    p.confirm().await;
                    p.at(3_000).await;
                    assert!(p.run.job().is_none());
                    places.clear();
                    p.says(0, Some(&said("morning"))).await;
                }
            }
            p.at(4_999).await;
            assert_eq!(p.lookups(), 0, "{case}");
            p.at(5_000).await;
            p.hands().await;
            assert_eq!(p.accepted().len(), 1, "{case}");
            assert_eq!(p.sent(), [(5_000, said("morning"))], "{case}");
        }

        // Eleven words wait for a twelfth, however late.
        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(2, &[]);
        p.says(0, Some(&said(""))).await;
        p.at(8_000).await;
        assert_eq!(p.lookups(), 0);
        p.says(1, Some("morning")).await;
        p.at(9_000).await;
        assert_eq!(p.sent(), [(8_000, said("morning"))]);
    });
}

// Keep: a missing or failed piece, and a text beyond a limit, take back the draft before them. What
// comes late never brings that one back, and the release still has every word that was heard.
#[test]
fn what_makes_no_whole_text_takes_the_draft_back() {
    paused(async {
        let (first, last) = (said("morning"), "and then we go home");
        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(3, &[]);
        p.says(0, Some(&first)).await;
        p.at(4_000).await;
        p.says(2, Some(last)).await;
        p.at(20_000).await;
        assert_eq!((p.lookups(), p.sent().len()), (0, 0), "a gap went out");
        p.says(1, Some("near the bridge")).await;
        p.at(21_000).await;
        let whole = format!("{first} near the bridge {last}");
        assert_eq!(p.sent(), [(20_000, whole)]);

        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(3, &[]);
        p.says(0, Some(&first)).await;
        p.at(4_000).await;
        p.says(1, None).await;
        p.says(2, Some(last)).await;
        p.at(20_000).await;
        p.stop();
        let (text, edit) = p.release(3, &[]).await;
        assert!(text.starts_with(&first) && text.ends_with(last), "{text}");
        assert_eq!((edit, p.lookups()), (None, 0), "a failure went out");

        // With a local fallback the first failure hands the whole recording to the local model.
        let fallback = HostedFallback {
            model: LocalModel::ParakeetQ8,
            locale: None,
        };
        let p = Pieces::with(&[], true, |route| route.fallback = Some(fallback));
        p.confirm().await;
        p.records(2, &[]);
        p.says(0, Some(&first)).await;
        p.at(4_000).await;
        p.says(1, None).await;
        assert!(p.run.fell_back());
        p.at(20_000).await;
        assert_eq!((p.lookups(), p.sent().len()), (0, 0), "the provider failed");

        let limit = p.hosted.polish.ready().unwrap().text_limit();
        let same = [("casa", "casa")];
        let grows = [("casa", "ñandú muy grande")];
        let casas = |count: usize| vec!["casa"; count].join(" ");
        // As long as `bytes` once "casa" is replaced.
        let grown = |bytes: usize| {
            let left = bytes - grows[0].1.len() - 1;
            format!("casa {}", "a".repeat(left))
        };
        let twelve = "uno ".repeat(12);
        for (case, rules, added, fits) in [
            ("256 ranges", &same, casas(256), true),
            ("257 ranges", &same, casas(257), false),
            ("the longest", &grows, grown(limit - twelve.len()), true),
            (
                "one byte more",
                &grows,
                grown(limit - twelve.len() + 1),
                false,
            ),
        ] {
            let p = Pieces::new(rules);
            p.confirm().await;
            p.records(2, &[]);
            p.says(0, Some(&twelve)).await;
            p.at(4_000).await;
            p.says(1, Some(&added)).await;
            p.at(20_000).await;
            let whole = format!("{twelve}{}", added.replace("casa", rules[0].1));
            let expected = fits.then(|| (5_000, whole.clone()));
            assert_eq!(p.sent(), Vec::from_iter(expected), "{case}");
            p.stop();
            assert_eq!(p.release(2, &[]).await.0, whole, "{case}");
        }
    });
}

// Keep: while a piece is missing there is no draft, also when what follows it holds no words. The one
// before it is not sent, or its answer is dropped, until the missing piece is known.
#[test]
fn a_missing_piece_takes_the_draft_back_whatever_follows_it() {
    paused(async {
        let first = said("morning");
        for later in [Some(""), Some("… ..."), None] {
            for (is_sent, missing) in [(false, ""), (false, " in the rain"), (true, " in the rain")]
            {
                let case = format!("{later:?}, {is_sent}, {missing:?}");
                let p = Pieces::new(&[]);
                *p.delay.lock().unwrap() = Duration::from_secs(2);
                p.confirm().await;
                p.records(2, &[]);
                p.says(0, Some(&first)).await;
                p.at(if is_sent { 6_000 } else { 4_000 }).await;
                match later {
                    Some(text) => {
                        p.records(3, &[]);
                        p.says(2, Some(text)).await;
                    }
                    None => p.records(3, &[2]),
                }
                p.at(20_000).await;
                let mut sent = Vec::from_iter(is_sent.then(|| (5_000, first.clone())));
                assert_eq!(p.sent(), sent, "{case}");
                assert!(p.accepted().is_empty(), "{case}");

                p.says(1, Some(missing)).await;
                p.at(25_000).await;
                p.hands().await;
                let whole = format!("{first}{missing}");
                sent.push((20_000, whole.clone()));
                assert_eq!(p.sent(), sent, "{case}");
                assert_eq!(p.accepted(), [Some(corrected(&whole))], "{case}");
            }
        }
    });
}

// Keep: a piece that asks for drafts never waits for the capture gate when there are none to get,
// because nobody takes them or because the first piece got them already.
#[test]
fn pieces_without_drafts_to_get_leave_the_capture_gate_alone() {
    paused(async {
        for takes in [false, true] {
            let p = Pieces::with(&[], takes, |_| {});
            let (capture, request) = (p.capture.clone(), p.request.clone());
            let (answer, answered) = mpsc::channel();
            let mut got = None;
            let cancel = CancelCapture {
                owner: owner("overlay"),
                intent_id: "intent".into(),
                session_id: None,
                reason: "recopy_gesture",
            };
            // The gate is locked while a cancellation is marked.
            let marked = p.capture.cancel_recopy(cancel, || {
                std::thread::spawn(move || {
                    let (route, rules) = (Arc::new(settings(None)), Arc::default());
                    let drafts = capture.bind_drafts(&request, &route, &rules);
                    let _ = answer.send(drafts.is_some());
                });
                got = answered.recv_timeout(REAL_LIMIT).ok();
            });
            marked.unwrap();
            assert_eq!(got, Some(false), "taken: {takes}");
        }
    });
}

// Keep: a piece with words drops the answer to the text before it, and the longer text goes at its
// own time. A piece without words changes nothing, and neither does a repair, which only the release
// uses.
#[test]
fn only_new_words_drop_the_answer_to_a_draft_of_pieces() {
    paused(async {
        let mut p = Pieces::new(&[]);
        p.cut = SegmentCutKind::Valley;
        *p.delay.lock().unwrap() = Duration::from_secs(2);
        let first = said("morning");
        p.confirm().await;
        p.records(4, &[]);
        p.says(0, Some(&first)).await;
        p.at(6_000).await;
        p.says(1, Some("in the rain")).await;
        p.at(9_000).await;
        assert!(p.accepted().is_empty(), "an old answer was handed over");
        p.at(11_000).await;
        // Everything up to these is known, so they are silence at the end.
        p.says(2, Some("")).await;
        p.says(3, Some("… ...")).await;
        p.records(5, &[4]);
        p.lands(|| p.answers.repairs.add_permits(1)).await;
        assert!(p.accepted().is_empty(), "the request is still under way");
        p.at(13_000).await;
        p.hands().await;
        let whole = format!("{first} in the rain");
        assert_eq!(p.sent(), [(5_000, first), (10_000, whole.clone())]);
        assert_eq!(p.accepted(), [Some(corrected(&whole))]);
        p.at(30_000).await;
        assert_eq!(p.requests(), [PREVIEW; 2]);
        p.stop();
        let edit = Some(corrected(REPAIRED));
        assert_eq!(p.release(5, &[4]).await, (REPAIRED.into(), edit));
        assert_eq!(p.requests(), [PREVIEW, PREVIEW, FINAL]);
    });
}

// Keep: the end of the recording, of the dictation or of the permission stops the drafts at once,
// before a key is read, while one is read and while a request is under way. Nothing is sent or handed
// over after it. A release then sends the final text without waiting for the model.
#[test]
fn every_end_stops_the_drafts_of_pieces_at_once() {
    paused(async {
        for moment in ["waiting", "lookup", "transport"] {
            for how in [
                "stopped",
                "superseded",
                "canceled",
                "overlay closed",
                "dictation canceled",
                "off",
            ] {
                let case = format!("{how}, {moment}");
                let p = Pieces::new(&[]);
                *p.delay.lock().unwrap() = Duration::from_secs(3);
                p.confirm().await;
                p.records(2, &[]);
                p.says(0, Some(&said("morning"))).await;
                p.at(4_999).await;
                let mut stalled = None;
                match moment {
                    "lookup" => stalled = Some(stall(&p.hosted).await),
                    "transport" => {
                        p.at(5_500).await;
                        assert_eq!(p.sent().len(), 1, "{case}");
                    }
                    _ => {}
                }
                match how {
                    "stopped" => p.stop(),
                    "superseded" => {
                        p.stop();
                        let next = CaptureIntent {
                            intent_id: "next".into(),
                            purpose: CapturePurpose::PushToTalk,
                        };
                        p.capture.reserve(owner("overlay"), next).unwrap();
                    }
                    "canceled" => p.cancel(),
                    "overlay closed" => p.capture.cleanup_owner(owner("overlay")).unwrap(),
                    "dictation canceled" => p.run.cancel(),
                    _ => p.hosted.off(),
                }
                settle().await;
                match stalled {
                    // The lookup keeps the one place for a request until its thread is done, whenever
                    // that is. The final text needs that place, so its release comes after that.
                    Some(go_on) if matches!(how, "stopped" | "superseded") => {
                        let ready = p.hosted.polish.ready().unwrap();
                        // The draft has let go of the permission, so only the place is still taken.
                        assert!(taken(ready.clone(), "").is_none(), "{case}");
                        let mut place = taken(ready, &said("evening")).expect(&case);
                        drop(go_on);
                        told(place.changed()).await.unwrap();
                    }
                    others => drop(others),
                }
                let drafts = usize::from(moment == "transport");
                if how != "dictation canceled" {
                    p.says(1, Some("in the rain")).await;
                }
                if matches!(how, "stopped" | "superseded") {
                    *p.delay.lock().unwrap() = Duration::ZERO;
                    let stopped = Instant::now();
                    let text = format!("{} in the rain", said("morning"));
                    let edit = Some(corrected(&text));
                    assert_eq!(p.release(2, &[]).await, (text, edit), "{case}");
                    assert_eq!(stopped.elapsed(), Duration::ZERO, "{case}");
                    assert_eq!(p.sent().len(), drafts + 1, "{case}");
                    // The stop dropped the request of the draft, if there was one.
                    let mut rows = vec![(CorrectionPurpose::Preview, "canceled"); drafts];
                    rows.push(FINAL);
                    assert_eq!(p.requests(), rows, "{case}");
                    let lookups = 1 + usize::from(moment != "waiting");
                    assert_eq!(p.lookups(), lookups, "{case}");
                } else {
                    sleep(Duration::from_secs(20)).await;
                    assert_eq!(p.sent().len(), drafts, "{case}");
                    assert_eq!(p.requests().len(), drafts, "{case}");
                }
                assert!(p.accepted().is_empty(), "{case}");
                let rows = p.requests();
                assert!(rows.iter().all(|row| row.1 != "pending"), "{case}");
            }
        }
    });
}

// Keep: a release that follows its stop at once still finds the model free, although a request for a
// draft was under way and its task had no turn to end yet.
#[test]
fn a_release_right_after_the_stop_gets_the_model_from_the_last_draft() {
    paused(async {
        let p = Pieces::new(&[]);
        *p.delay.lock().unwrap() = Duration::from_secs(3);
        let text = said("morning");
        p.confirm().await;
        p.records(1, &[]);
        p.says(0, Some(&text)).await;
        p.at(5_500).await;
        assert_eq!(p.sent().len(), 1);
        *p.delay.lock().unwrap() = Duration::ZERO;
        p.stop();
        let released = p.release(1, &[]).await;
        assert_eq!(released, (text.clone(), Some(corrected(&text))));
        assert_eq!(p.sent(), [(5_000, text.clone()), (5_500, text)]);
        assert_eq!(p.confirmed.lock().unwrap().elapsed().as_millis(), 5_500);
        assert_eq!(p.requests().len(), 2);
        assert!(p.accepted().is_empty());
    });
}

// Keep: a release never waits for whoever takes the result of a draft, not even for one that returns
// only after that release. All of this shares one thread for blocking work, and it still shows newer
// speech, takes the answer that is there and reads the key for any other text.
#[test]
fn a_release_does_not_wait_for_whoever_takes_a_draft() {
    let first = said("morning");
    let longer = format!("{first} after lunch");
    for (case, text, is_answered) in [
        ("stopped by the consumer", &first, true),
        ("more words at the release", &longer, true),
        ("more words before the stop", &longer, true),
        ("superseded", &first, true),
        ("off", &first, false),
        ("canceled", &first, false),
    ] {
        crowded(async {
            let p = Pieces::new(&[]);
            let (capture, stop) = (p.capture.clone(), p.stop_request());
            let stops = case == "stopped by the consumer";
            let (act, mut held) = holding(move || {
                if stops {
                    capture.stop(stop).unwrap();
                }
            });
            *p.on_accept.lock().unwrap() = Some(act);
            p.confirm().await;
            p.records(1, &[]);
            p.says(0, Some(&first)).await;
            p.pass_to(5_000).await;
            held.arrives().await;
            match case {
                // Speech recognition answers it as soon as the release asks for it.
                "more words at the release" => p.answers.pieces.send_modify(|known| {
                    known.insert(1, Answer::Words("after lunch".into()));
                }),
                "more words before the stop" => {
                    p.records(2, &[]);
                    p.says(1, Some("after lunch")).await;
                    let rows = [(1, 1, first.clone(), false), (4, 2, longer.clone(), false)];
                    p.tells(&rows, case).await;
                }
                "off" => p.hosted.off(),
                "canceled" => p.run.cancel(),
                _ => {}
            }
            if !stops {
                p.stop();
            }
            if case == "superseded" {
                let next = CaptureIntent {
                    intent_id: "next".into(),
                    purpose: CapturePurpose::PushToTalk,
                };
                p.capture.reserve(owner("overlay"), next).unwrap();
            }
            let has_more = *text == longer;
            let audio = p.audio(1 + u8::from(has_more), &[], true);
            let released = p.run.release(&audio).await.map(|(_, done)| done);
            if case == "canceled" {
                let error = released.map(|done| done.provider.transcript).unwrap_err();
                assert_eq!(error.code, SttJobErrorCode::JobCanceled);
            } else {
                let done = released.unwrap();
                assert_eq!(done.provider.transcript, *text, "{case}");
                let edit = done.edit.map(|edit| edit.text().to_owned());
                assert_eq!(edit, is_answered.then(|| corrected(text)), "{case}");
                assert_eq!(done.correction_notice, None, "{case}");
            }
            let mut rows = vec![PREVIEW];
            rows.extend(has_more.then_some(FINAL));
            assert_eq!(p.requests(), rows, "{case}");
            held.let_go();
            p.hands().await;
            p.pass_to(30_000).await;
            assert_eq!(p.accepted(), [Some(corrected(&first))], "{case}");
            assert_eq!((p.lookups(), p.sent().len()), (rows.len(), rows.len()));
            assert!(p.texts().iter().all(|text| !text.3), "{case}");
        });
    }
}

/// Whether the valid answer behind a release changes the text. `None` without such an answer.
fn answered(done: &DictationCompletion) -> Option<bool> {
    done.corrections.hosted.map(|answer| answer.is_changed)
}

// Keep: a live release takes the last valid answer if that was for exactly this text and these ranges
// of Replacements, whatever was said in between. It then reads no key and sends nothing. Every other
// text gets one request of its own.
#[test]
fn a_live_release_takes_the_last_valid_answer_to_exactly_its_text() {
    const LOST: (CorrectionPurpose, &str) = (CorrectionPurpose::Preview, "failed");
    harness::run(async {
        let spanish = (
            LanguageContext::Fixed("es".into()),
            "mañana visitamos el viejo estudio de nova lumen cerca del río por la",
            "tarde",
        );
        let mixed = (
            LanguageContext::Dynamic(vec!["en".into(), "es".into()]),
            "mañana we push the last build to nova lumen antes del daily",
            "meeting",
        );
        for (protocol, (language, start, end)) in PROVIDERS.into_iter().zip([spanish, mixed]) {
            let raw = format!("{start} {end}");
            let text = raw.replace("nova lumen", "Ñova");
            for (case, rows) in [
                ("the same", vec![PREVIEW]),
                ("unchanged", vec![PREVIEW]),
                ("final before the stop", vec![PREVIEW]),
                ("other words that waited", vec![PREVIEW]),
                ("other words that were too few", vec![PREVIEW]),
                ("other words without an answer", vec![PREVIEW, LOST]),
                ("other words with a late answer", vec![PREVIEW, PREVIEW]),
                ("other words with an answer", vec![PREVIEW, PREVIEW, FINAL]),
                ("other words at the end", vec![PREVIEW, FINAL]),
                ("other ranges", vec![PREVIEW, FINAL]),
                ("no valid answer", vec![LOST, FINAL]),
                ("nothing before the stop", vec![FINAL]),
            ] {
                let name = format!("{protocol:?}, {case}");
                let hosted = HostedFixture::live(MODEL);
                let mut heard = Heard::new(protocol, hosted, |setup| {
                    let rules = Arc::new(Matcher::compile([("nova lumen", "Ñova")]));
                    setup.settings.language_context = language.clone();
                    setup.bound = Some(rules.clone());
                    setup.replacements = rules;
                })
                .await;
                let rig = heard.rig.clone();
                let has_failed = AtomicBool::new(false);
                rig.answer(move |text| {
                    let is_other = text.ends_with("casa");
                    let fails = match case {
                        "other words without an answer" => is_other,
                        "no valid answer" => !has_failed.swap(true, SeqCst),
                        _ => false,
                    };
                    let reply = match case {
                        _ if fails => HostedReply::Malformed,
                        "unchanged" => HostedReply::Edit(text.into()),
                        _ => HostedReply::Edit(corrected(text)),
                    };
                    let is_late = is_other && case == "other words with a late answer";
                    (Duration::from_secs(is_late.into()), reply)
                });
                let other = format!("{raw} y luego a casa");
                if case != "nothing before the stop" {
                    heard.interim(0, &raw).await;
                    heard.at(5_000).await;
                    heard.sends(1).await;
                    if case != "no valid answer" {
                        rig.hands(1).await;
                    }
                }
                match case {
                    "final before the stop" => {
                        heard.committed(0, &raw).await;
                        heard.at(20_000).await;
                    }
                    "other words that waited" => {
                        heard.interim(0, &other).await;
                        heard.at(9_000).await;
                    }
                    "other words that were too few" => {
                        heard.interim(0, "casa").await;
                        heard.at(20_000).await;
                    }
                    "other words without an answer" | "other words with an answer" => {
                        heard.interim(0, &other).await;
                        heard.at(10_000).await;
                        heard.sends(2).await;
                        if case == "other words with an answer" {
                            rig.hands(2).await;
                        }
                    }
                    "other words with a late answer" => {
                        heard.interim(0, &other).await;
                        heard.at(10_000).await;
                        heard.sends(2).await;
                        heard.interim(0, &raw).await;
                        heard.at(20_000).await;
                        assert_eq!(rig.accepted().len(), 1, "{name}");
                    }
                    _ => {}
                }
                let said = match case {
                    "other words at the end" => &other,
                    // The rule finds nothing in it, so the same text comes without any range.
                    "other ranges" => &text,
                    _ => &raw,
                };
                let span = usize::from(case == "final before the stop");
                let last = if span == 1 { "" } else { said };
                let released = heard.release(span, last).await.unwrap();
                let whole = said.replace("nova lumen", "Ñova");
                assert_eq!(released.provider.transcript, whole, "{name}");
                let is_changed = case != "unchanged";
                let edit = released.edit.as_ref().map(|edit| edit.text());
                let expected = is_changed.then(|| corrected(&whole));
                assert_eq!(edit, expected.as_deref(), "{name}");
                assert_eq!(answered(&released), Some(is_changed), "{name}");
                assert_eq!(released.correction_notice, None, "{name}");
                assert_eq!(rig.requests(), rows, "{name}");
                assert_eq!((rig.lookups(), rig.sent().len()), (rows.len(), rows.len()));
            }
        }
    });
}

// Keep: the same for a recording in pieces, also when a newer recording has begun. A missing piece that
// turns out to be empty brings the text back, but one that failed ends the answer for good, whatever
// the whole recording then says. Whoever ends the permission ends an answer without changes as well.
#[test]
fn a_release_of_pieces_takes_the_last_valid_answer_to_exactly_its_text() {
    paused(async {
        let first = said("morning");
        let longer = format!("{first} after lunch");
        let gone = format!("{first} [Transcription gap]");
        for is_changed in [true, false] {
            for (case, text, rows, is_answered) in [
                ("the same", &first, vec![PREVIEW], true),
                ("silence", &first, vec![PREVIEW], true),
                ("a missing piece", &first, vec![PREVIEW], true),
                ("superseded", &first, vec![PREVIEW], true),
                ("more words", &longer, vec![PREVIEW, FINAL], true),
                ("interrupted", &first, vec![PREVIEW, FINAL], true),
                ("recovered", &first, vec![PREVIEW, FINAL], true),
                ("failed", &gone, vec![PREVIEW], false),
                ("off", &first, vec![PREVIEW], false),
                ("another model", &first, vec![PREVIEW], false),
                ("another key", &first, vec![PREVIEW], false),
            ] {
                let name = format!("{case}, changed: {is_changed}");
                // A gap has its mark only with a rule.
                let p = Pieces::new(&[("nova", "Nova")]);
                p.changes_nothing.store(!is_changed, SeqCst);
                p.confirm().await;
                p.records(1, &[]);
                p.says(0, Some(&first)).await;
                p.at(5_000).await;
                p.hands().await;
                let (mut count, mut silent) = (1, &[][..]);
                match case {
                    "silence" => {
                        p.records(3, &[1]);
                        p.says(2, Some("… ...")).await;
                        (count, silent) = (3, &[1]);
                    }
                    "a missing piece" => {
                        p.records(3, &[2]);
                        p.says(1, Some("")).await;
                        (count, silent) = (3, &[2]);
                    }
                    "more words" => {
                        p.records(2, &[]);
                        p.says(1, Some("after lunch")).await;
                        count = 2;
                    }
                    "failed" | "recovered" => {
                        let whole = (case == "recovered").then(|| first.clone());
                        *p.answers.whole.lock().unwrap() = whole;
                        p.records(2, &[]);
                        p.says(1, None).await;
                        count = 2;
                    }
                    "interrupted" => {
                        p.run.interrupt();
                        p.run.resume(None);
                    }
                    "off" => p.hosted.off(),
                    "another model" => p.hosted.switch(),
                    "another key" => p.hosted.replace_key(MODEL),
                    _ => {}
                }
                p.stop();
                if case == "superseded" {
                    let next = CaptureIntent {
                        intent_id: "next".into(),
                        purpose: CapturePurpose::PushToTalk,
                    };
                    p.capture.reserve(owner("overlay"), next).unwrap();
                }
                // Another model reads its key when it is chosen.
                let (stopped, lookups) = (Instant::now(), p.lookups());
                let audio = p.audio(count, silent, true);
                let (_, done) = p.run.release(&audio).await.unwrap();
                assert_eq!(stopped.elapsed(), Duration::ZERO, "{name}");
                assert_eq!(done.provider.transcript, *text, "{name}");
                let edit = done.edit.as_ref().map(|edit| edit.text().to_owned());
                let expected = (is_answered && is_changed).then(|| corrected(text));
                assert_eq!(edit, expected, "{name}");
                assert_eq!(answered(&done), is_answered.then_some(is_changed), "{name}");
                let notice = (case == "failed").then_some(Notice::Skipped);
                assert_eq!(done.correction_notice, notice, "{name}");
                assert_eq!(p.requests(), rows, "{name}");
                assert_eq!(p.lookups() - lookups, rows.len() - 1, "{name}");
                assert_eq!(p.accepted().len(), 1, "{name}");
            }
        }
    });
}

// Keep: a valid answer completes nothing after a cancellation. A newer recording cancels a live one in
// the same way, whether or not the answer changes the text.
#[test]
fn a_cancellation_before_the_release_leaves_the_last_answer_unused() {
    harness::run(async {
        for protocol in PROVIDERS {
            for is_changed in [true, false] {
                for how in [
                    "nothing",
                    "dictation canceled",
                    "job canceled",
                    "owner canceled",
                    "superseded",
                ] {
                    let case = format!("{protocol:?}, {how}, changed: {is_changed}");
                    let mut heard = Heard::permitted(protocol, &[]).await;
                    let rig = heard.rig.clone();
                    rig.answer(move |text| {
                        let edit = if is_changed {
                            corrected(text)
                        } else {
                            text.into()
                        };
                        (Duration::ZERO, HostedReply::Edit(edit))
                    });
                    let text = said("morning");
                    heard.interim(0, &text).await;
                    heard.at(5_000).await;
                    rig.hands(1).await;
                    let ends = rig.clone();
                    let act = move || match how {
                        "job canceled" => ends.cancel_job(),
                        "nothing" => {}
                        _ => end(&ends, how),
                    };
                    let released = heard.release_after(0, &text, act).await;
                    assert_eq!(rig.requests(), [PREVIEW], "{case}");
                    assert_eq!(rig.lookups(), 1, "{case}");
                    if how == "nothing" {
                        assert_eq!(answered(&released.unwrap()), Some(is_changed), "{case}");
                    } else {
                        let error = released.map(|done| done.provider.transcript);
                        let error = error.unwrap_err();
                        assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{case}");
                    }
                }
            }
        }
    });
}

// Keep: an answer that is there needs neither the key nor the model, so the release uses it while
// another correction has both. Any other text goes without its correction, and only then with a notice.
#[test]
fn a_busy_model_costs_only_a_text_without_an_answer_its_correction() {
    paused(async {
        for has_more in [false, true] {
            let p = Pieces::new(&[]);
            let first = said("morning");
            p.confirm().await;
            p.records(1, &[]);
            p.says(0, Some(&first)).await;
            p.at(5_000).await;
            p.hands().await;
            p.stop();
            settle().await;
            let correction = Correction::fixture(p.hosted.polish.ready().unwrap());
            let markers = Some(p.hosted.markers());
            let busy = tokio::spawn(async move {
                let ready = &correction.ready;
                let dispatch = Dispatch {
                    markers,
                    ..Dispatch::fixture()
                };
                let mut evaluation = Evaluation::new(Some(ready), None);
                let (text, language) = ("another text of somebody", Language::English);
                let instructions = &correction.instructions;
                let work = ready.evaluate_for(
                    text,
                    vec![],
                    language,
                    instructions,
                    dispatch,
                    &mut evaluation,
                );
                work.await.is_some()
            });
            let stalled = stall(&p.hosted).await;
            if has_more {
                p.answers.pieces.send_modify(|known| {
                    known.insert(1, Answer::Words("after lunch".into()));
                });
            }
            let stopped = Instant::now();
            let audio = p.audio(1 + u8::from(has_more), &[], true);
            let (_, done) = p.run.release(&audio).await.unwrap();
            assert_eq!(stopped.elapsed(), Duration::ZERO, "more words: {has_more}");
            let edit = done.edit.map(|edit| edit.text().to_owned());
            let (notice, expected) = if has_more {
                (Some(Notice::Skipped), None)
            } else {
                (None, Some(corrected(&first)))
            };
            assert_eq!((done.correction_notice, edit), (notice, expected));
            assert_eq!(p.requests(), [PREVIEW], "more words: {has_more}");
            assert!(!busy.is_finished(), "the model was free");
            drop(stalled);
            assert!(busy.await.unwrap());
        }
    });
}

// Keep: a stop that comes right after the scheduler has asked for it leaves the answer to the release,
// which then sends nothing. Nobody is told of it any more.
#[test]
fn a_stop_right_after_the_last_check_leaves_the_answer_to_the_release() {
    harness::run(async {
        for protocol in PROVIDERS {
            for stops in [false, true] {
                let case = format!("{protocol:?}, stops: {stops}");
                let mut heard = Heard::permitted(protocol, &[]).await;
                let rig = heard.rig.clone();
                let ending = Arc::downgrade(&rig);
                let (did, asked) = oneshot::channel();
                let act = move || {
                    if stops {
                        ending.upgrade().unwrap().input.stop();
                    }
                    let _ = did.send(());
                };
                *rig.on_last_check.lock().unwrap() = Some(Box::new(act));
                let text = said("morning");
                heard.interim(0, &text).await;
                heard.at(5_000).await;
                told(asked).await.unwrap();
                if !stops {
                    rig.hands(1).await;
                }
                let released = heard.release(0, &text).await.unwrap();
                assert_eq!(released.edit.unwrap().text(), corrected(&text), "{case}");
                assert_eq!(rig.requests(), [PREVIEW], "{case}");
                rig.is_over().await;
                assert_eq!(rig.accepted().len(), usize::from(!stops), "{case}");
            }
        }
    });
}

// Keep: the same for a live recording. Whoever takes the results is held until the release is over, on
// the same runtime and with one thread for blocking work.
#[test]
fn whoever_takes_a_draft_never_holds_up_the_live_speech() {
    let first = said("morning");
    let longer = format!("{first} after lunch");
    for protocol in PROVIDERS {
        for (how, text, is_answered) in [
            ("the same words", &first, true),
            ("more words", &longer, true),
            ("off", &first, false),
            ("dictation canceled", &first, false),
            ("superseded", &first, false),
        ] {
            let case = format!("{protocol:?}, {how}");
            crowded(async {
                let mut heard = Heard::permitted(protocol, &[]).await;
                let rig = heard.rig.clone();
                let (act, mut held) = holding(|| {});
                *rig.on_accept.lock().unwrap() = Some(act);
                heard.interim(0, &first).await;
                heard.at(5_000).await;
                held.arrives().await;
                heard.interim(0, &said("evening")).await;
                heard.at(6_000).await;
                rig.told.when(|| rig.speech() == said("evening")).await;
                let released = match how {
                    "the same words" | "more words" => heard.release(0, text).await,
                    _ => heard.release_after(0, text, || end(&rig, how)).await,
                };
                if matches!(how, "dictation canceled" | "superseded") {
                    let error = released.map(|done| done.provider.transcript).unwrap_err();
                    assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{case}");
                } else {
                    let done = released.unwrap();
                    assert_eq!(done.provider.transcript, *text, "{case}");
                    let edit = done.edit.map(|edit| edit.text().to_owned());
                    assert_eq!(edit, is_answered.then(|| corrected(text)), "{case}");
                    assert_eq!(done.correction_notice, None, "{case}");
                }
                let mut rows = vec![PREVIEW];
                rows.extend((how == "more words").then_some(FINAL));
                assert_eq!(rig.requests(), rows, "{case}");
                assert_eq!(rig.lookups(), rows.len(), "{case}");
                held.let_go();
                rig.is_over().await;
                assert_eq!(rig.accepted().len(), 1, "{case}");
                // The edit of the first text was never told after the second one.
                assert!(rig.shown().iter().all(|row| !row.3), "{case}");
            });
        }
    }
}

// Keep: an answer on its way is asked about again right before somebody is told of it. Newer text, a
// newer recording and the end of the permission all keep it back there. The release still has it, if
// that may go on and the permission holds.
#[test]
fn an_answer_on_its_way_reaches_nobody_once_it_is_over() {
    harness::run(async {
        for protocol in PROVIDERS {
            for how in ["nothing", "newer text", "superseded", "off"] {
                let case = format!("{protocol:?}, {how}");
                // The test makes the drafts, and the provider says what the release gets.
                let hosted = HostedFixture::live(MODEL);
                let mut heard = Heard::new(protocol, hosted, |setup| setup.is_fed = true).await;
                let rig = heard.rig.clone();
                let ending = Arc::downgrade(&rig);
                let (did, asked) = oneshot::channel();
                let act = move || {
                    let rig = ending.upgrade().unwrap();
                    match how {
                        "nothing" => {}
                        "newer text" => rig.says(&said("evening")),
                        _ => end(&rig, how),
                    }
                    let _ = did.send(());
                };
                *rig.on_recheck.lock().unwrap() = Some(Box::new(act));
                let text = said("morning");
                rig.says(&text);
                heard.at(5_000).await;
                told(asked).await.unwrap();
                if how == "nothing" {
                    rig.hands(1).await;
                }
                let released = heard.release(0, &text).await;
                if how == "superseded" {
                    let error = released.map(|done| done.provider.transcript).unwrap_err();
                    assert_eq!(error.code, SttJobErrorCode::JobCanceled, "{case}");
                } else {
                    let done = released.unwrap();
                    assert_eq!(done.provider.transcript, text, "{case}");
                    let edit = done.edit.map(|edit| edit.text().to_owned());
                    let expected = (how != "off").then(|| corrected(&text));
                    assert_eq!(edit, expected, "{case}");
                }
                assert_eq!(rig.requests(), [PREVIEW], "{case}");
                assert_eq!(rig.lookups(), 1, "{case}");
                rig.is_over().await;
                let told = usize::from(how == "nothing");
                assert_eq!(rig.accepted().len(), told, "{case}");
            }
        }
    });
}

// Keep: whoever takes the results and panics is told of nothing more, and no edit shows. The drafts go
// on all the same, and the release has the last answer.
#[test]
fn a_consumer_that_panics_costs_the_release_nothing() {
    harness::run(async {
        for protocol in PROVIDERS {
            let mut heard = Heard::permitted(protocol, &[]).await;
            let rig = heard.rig.clone();
            let (runs, ended) = oneshot::channel::<()>();
            let act = move || {
                let _runs = runs;
                panic!("the consumer of this test panics");
            };
            *rig.on_accept.lock().unwrap() = Some(Box::new(act));
            heard.interim(0, &said("morning")).await;
            heard.at(5_000).await;
            assert!(told(ended).await.is_err(), "{protocol:?}");
            heard.interim(0, &said("evening")).await;
            heard.at(10_000).await;
            heard.sends(2).await;
            let released = heard.release(0, &said("evening")).await.unwrap();
            let edit = released.edit.map(|edit| edit.text().to_owned());
            assert_eq!(edit, Some(corrected(&said("evening"))), "{protocol:?}");
            assert_eq!(rig.requests(), [PREVIEW; 2], "{protocol:?}");
            rig.is_over().await;
            assert_eq!(rig.accepted().len(), 1, "{protocol:?}");
            assert!(rig.shown().iter().all(|row| !row.3), "{protocol:?}");
        }
    });
}

// Keep: a key lookup for a draft that still stands at the stop keeps the one place for a request. The
// release does not wait for it. The user gets the text as it was heard and a notice, and neither the
// draft nor the final text goes out later.
#[test]
fn a_key_that_is_still_being_read_at_the_stop_leaves_the_text_without_its_correction() {
    paused(async {
        let p = Pieces::new(&[]);
        let text = said("morning");
        p.confirm().await;
        p.records(1, &[]);
        p.says(0, Some(&text)).await;
        p.at(4_999).await;
        let stalled = stall(&p.hosted).await;
        p.stop();
        let stopped = Instant::now();
        let released = p.run.release(&p.audio(1, &[], true)).await;
        let (_, done) = released.unwrap();
        assert_eq!(stopped.elapsed(), Duration::ZERO);
        assert_eq!(done.provider.transcript, text);
        assert!(done.edit.is_none());
        assert_eq!(done.correction_notice, Some(Notice::Skipped));
        drop(stalled);
        sleep(Duration::from_secs(20)).await;
        assert_eq!((p.lookups(), p.sent().len()), (1, 0));
        assert!(p.accepted().is_empty() && p.requests().is_empty());
    });
}

// Keep: whatever ends the drafts ends their task at once, also while the gesture is still to come. The
// gesture of a recording that goes on counts all the same, starts nothing and leaves its text alone.
#[test]
fn nothing_waits_for_the_gesture_once_the_drafts_are_over() {
    paused(async {
        // The drafts are all that ever runs on this runtime beside the test.
        let tasks = || Handle::current().metrics().num_alive_tasks();
        for how in [
            "off",
            "off before the first piece",
            "failed",
            "fell back",
            "interrupted",
            "dictation canceled",
            "stopped",
            "canceled",
        ] {
            let p = Pieces::with(&[], true, |route| {
                route.fallback = (how == "fell back").then_some(HostedFallback {
                    model: LocalModel::ParakeetQ8,
                    locale: None,
                });
            });
            let is_early = how == "off before the first piece";
            if is_early {
                p.hosted.off();
            }
            p.records(1, &[]);
            p.is_admitted().await;
            assert_eq!(tasks(), usize::from(!is_early), "{how}");
            match how {
                "off" => p.hosted.off(),
                "failed" => p.run.fail(broken()),
                "fell back" => p.says(0, None).await,
                "interrupted" => p.run.interrupt(),
                "dictation canceled" => p.run.cancel(),
                "stopped" => p.stop(),
                "canceled" => p.cancel(),
                _ => {}
            }
            settle().await;
            assert_eq!(tasks(), 0, "{how}: something still waits");
            if !matches!(how, "stopped" | "canceled") {
                p.confirm().await;
                let phase = p.capture.snapshot().unwrap().phase;
                assert_eq!(phase, CapturePhase::Recording, "{how}");
            }
            if how.starts_with("off") {
                let text = said("morning");
                p.says(0, Some(&text)).await;
                p.at(20_000).await;
                p.stop();
                assert_eq!(p.release(1, &[]).await, (text, None), "{how}");
            }
            sleep(Duration::from_secs(20)).await;
            assert_eq!((tasks(), p.lookups()), (0, 0), "{how}");
            assert!(p.accepted().is_empty(), "{how}");
        }
    });
}

// Keep: without somebody who takes the results, without a gesture, or when the first piece finds a
// place only after the recording is complete, nothing goes out before the final text.
#[test]
fn pieces_without_every_condition_send_only_their_final_text() {
    paused(async {
        for case in ["nobody takes them", "no gesture", "complete at once"] {
            let p = Pieces::with(&[], case != "nobody takes them", |_| {});
            if case == "complete at once" {
                p.confirm().await;
            } else {
                p.records(1, &[]);
                p.is_admitted().await;
            }
            let text = said("morning");
            let release = async {
                if case == "complete at once" {
                    p.run.submit(&p.audio(1, &[], true)).unwrap();
                    p.is_admitted().await;
                }
                p.says(0, Some(&text)).await;
                sleep(Duration::from_secs(20)).await;
                assert_eq!(p.lookups(), 0, "{case}");
                p.stop();
                p.release(1, &[]).await
            };
            let released = release.await;
            assert_eq!(released, (text.clone(), Some(corrected(&text))), "{case}");
            assert_eq!(p.requests(), [FINAL], "{case}");
            assert!(p.accepted().is_empty(), "{case}");
        }
    });
}

/// A model that replaces some words and keeps the rest.
fn replacing(rules: &'static [(&str, &str)]) -> impl Fn(&str) -> HostedReply + Send + Sync {
    move |text| {
        let text = rules
            .iter()
            .fold(text.to_owned(), |text, (from, to)| text.replace(from, to));
        HostedReply::Edit(text)
    }
}

/// The marked parts of a text, which are counted in UTF-16 units.
fn marked(text: &str, ranges: &[Range<usize>]) -> Vec<String> {
    let units: Vec<_> = text.encode_utf16().collect();
    let part = |range: &Range<usize>| String::from_utf16(&units[range.clone()]).unwrap();
    ranges.iter().map(part).collect()
}

// Keep: speech shows at once and its edit follows while the user still records, also in a pause. The
// next speech takes the place of the edit although its words are the same, and all that follows is
// made of what was said and never of what was shown.
#[test]
fn an_edit_shows_in_place_of_its_speech() {
    const RULES: &[(&str, &str)] = &[("caza", "casa"), ("shed ule", "schedule")];
    const SECOND: Duration = Duration::from_secs(1);
    for protocol in PROVIDERS {
        for (language, text, edit, words) in [
            (
                "en",
                "we will look at the shed ule for the studio on monday morning",
                "we will look at the schedule for the studio on monday morning",
                "schedule",
            ),
            (
                "es",
                "🎧 mañana volvemos a la caza de Nova con los niños por la tarde",
                "🎧 mañana volvemos a la casa de Ñova 🎧 con los niños por la tarde",
                "casa",
            ),
        ] {
            let case = format!("{protocol:?}, {language}");
            let (rig, expected) = finished(async {
                let rules = Arc::new(Matcher::compile([("Nova", "Ñova 🎧")]));
                let hosted = HostedFixture::live(MODEL);
                let mut heard = Heard::new(protocol, hosted, |setup| {
                    setup.settings.language_context = LanguageContext::Fixed(language.into());
                    setup.bound = Some(rules.clone());
                    setup.replacements = rules;
                })
                .await;
                let rig = heard.rig.clone();
                // Nobody moves the clock while a release waits for its own correction.
                let waits = Arc::new(Mutex::new(vec![Duration::ZERO, SECOND, SECOND]));
                rig.answer(move |text| {
                    (waits.lock().unwrap().pop().unwrap(), replacing(RULES)(text))
                });
                let speech = text.replace("Nova", "Ñova 🎧");
                heard.interim(0, text).await;
                rig.told.when(|| rig.shown().len() == 1).await;
                heard.at(5_000).await;
                heard.sends(1).await;
                assert_eq!(rig.shown(), [(1, 1, speech.clone(), false)], "{case}");
                heard.at(6_000).await;
                rig.told.when(|| rig.shown().len() == 2).await;
                {
                    let shown = rig.shown.lock().unwrap();
                    let ready = rig.ready.as_ref().unwrap();
                    let tag = shown[1].draft.unwrap();
                    assert_eq!((tag.revision, tag.activation), (1, ready.activation()));
                    assert_eq!(
                        (shown[1].ordinal, shown[1].text.as_str()),
                        (2, edit),
                        "{case}"
                    );
                    assert_eq!(marked(edit, &shown[1].changed_words), [words], "{case}");
                    let names = |event: &LivePreviewEvent| {
                        let ids = (event.session_id.clone(), event.dictation_id.clone());
                        (event.live, ids, event.job_sequence)
                    };
                    assert_eq!(names(&shown[0]), names(&shown[1]), "{case}");
                }

                // The same words, now final, and later some more.
                heard.committed(0, text).await;
                rig.told.when(|| rig.shown().len() == 3).await;
                assert_eq!(rig.shown()[2], (4, 2, speech.clone(), false), "{case}");
                heard.at(12_000).await;
                assert_eq!((rig.shown().len(), rig.sent().len()), (3, 1), "{case}");
                heard.interim(1, "caza").await;
                heard.sends(2).await;
                rig.told.when(|| rig.shown().len() == 4).await;
                let released = heard.release(1, "caza").await.unwrap();
                let whole = format!("{speech} caza");
                assert_eq!(released.provider.transcript, whole, "{case}");
                assert_eq!(
                    released.edit.unwrap().text(),
                    format!("{edit} casa"),
                    "{case}"
                );
                let sent = [speech.clone(), whole.clone(), whole.clone()];
                assert_eq!(rig.texts(), sent, "{case}");
                assert_eq!(rig.accepted().len(), 1, "{case}");
                let rows = [
                    (CorrectionPurpose::Preview, "succeeded"),
                    (CorrectionPurpose::Preview, "canceled"),
                    (CorrectionPurpose::Final, "succeeded"),
                ];
                assert_eq!(rig.requests(), rows, "{case}");
                let expected = [
                    (1, 1, speech.clone(), false),
                    (2, 1, edit.to_owned(), true),
                    (4, 2, speech, false),
                    (7, 3, whole, false),
                ];
                (rig, expected)
            });
            assert_eq!(rig.shown(), expected, "{case}");
        }
    }
}

// Keep: a slow overlay holds up neither the speech nor the release. Whatever happens while it is told
// of a speech or of its edit, it is told of newer speech next, and never of a text whose recording,
// dictation or permission is over.
#[test]
fn a_held_overlay_hears_nothing_that_is_over() {
    for protocol in PROVIDERS {
        for kind in ["speech", "edit"] {
            for how in [
                "nothing",
                "newer speech",
                "the same speech",
                "off",
                "stopped",
                "canceled",
                "dictation canceled",
                "job canceled",
                "broken",
                "superseded",
            ] {
                let case = format!("{protocol:?}, {kind}, {how}");
                let (rig, expected) = finished(async {
                    let hosted = HostedFixture::live(MODEL);
                    let mut heard = Heard::new(protocol, hosted, |setup| {
                        setup.settings.fallback = (how == "broken").then_some(HostedFallback {
                            model: LocalModel::ParakeetQ8,
                            locale: None,
                        });
                    })
                    .await;
                    let rig = heard.rig.clone();
                    let mut held = rig.told.hold(kind);
                    let first = said("morning");
                    heard.interim(0, &first).await;
                    heard.at(5_000).await;
                    rig.hands(1).await;
                    held.arrives().await;
                    let mut expected = vec![(1, 1, first.clone(), false)];
                    if kind == "edit" {
                        expected.push((2, 1, corrected(&first), true));
                    }
                    assert_eq!(rig.shown(), expected, "{case}");
                    // The edit waits behind its speech. Behind an edit there would be nothing to stop.
                    let is_over = !matches!(how, "nothing" | "newer speech" | "the same speech");
                    if kind == "edit" && is_over {
                        heard.interim(0, &said("evening")).await;
                        tick(Duration::from_millis(300)).await;
                        if how == "off" {
                            // The permission is for the edits alone.
                            expected.push((4, 2, said("evening"), false));
                        }
                    }
                    match how {
                        "newer speech" => {
                            heard.interim(0, &said("at noon")).await;
                            heard.at(5_200).await;
                            heard.interim(0, &said("at night")).await;
                            expected.push((7, 3, said("at night"), false));
                        }
                        "the same speech" => {
                            heard.committed(0, &first).await;
                            expected.push((4, 2, first.clone(), false));
                        }
                        "off" => rig.hosted.off(),
                        "stopped" => {
                            let released = heard.release(0, &first).await.unwrap();
                            assert_eq!(released.provider.transcript, first, "{case}");
                            assert!(!rig.takes(), "{case}");
                        }
                        "canceled" => rig.input.cancel(),
                        "dictation canceled" => rig.run.cancel(),
                        "job canceled" => rig.cancel_job(),
                        "superseded" => rig.is_newest.store(false, SeqCst),
                        "nothing" if kind == "speech" => {
                            expected.push((2, 1, corrected(&first), true));
                        }
                        _ => {}
                    }
                    if how == "broken" {
                        drop(heard);
                        rig.ends().await;
                        assert!(rig.run.fell_back(), "{case}");
                    } else {
                        // What the overlay is told next was staged, and that needs its cadence.
                        settle().await;
                        tick(Duration::from_millis(300)).await;
                    }
                    held.let_go();
                    rig.told.when(|| rig.shown().len() >= expected.len()).await;
                    (rig, expected)
                });
                assert_eq!(rig.shown(), expected, "{case}");
            }
        }
    }
}

// Keep: whoever is told of a live speech or of its edit may itself stop or cancel the recording. It
// returns at once, and nothing that already waits behind it shows. The release after such a stop has the
// whole text and its correction although the overlay still has not returned.
#[test]
fn an_overlay_may_end_the_live_recording_it_is_told_of() {
    for protocol in PROVIDERS {
        for kind in ["speech", "edit"] {
            for how in ["stopped", "canceled", "dictation canceled"] {
                let case = format!("{protocol:?}, {kind}, {how}");
                let (rig, expected) = finished(async {
                    let mut heard = Heard::permitted(protocol, &[]).await;
                    let rig = heard.rig.clone();
                    let ends = Arc::downgrade(&rig);
                    let (mut held, mut ended) = rig.told.hold_to(kind, move || {
                        let rig = ends.upgrade().unwrap();
                        match how {
                            "stopped" => rig.input.stop(),
                            "canceled" => rig.input.cancel(),
                            _ => rig.run.cancel(),
                        }
                    });
                    let first = said("morning");
                    heard.interim(0, &first).await;
                    heard.at(5_000).await;
                    rig.hands(1).await;
                    held.arrives().await;
                    let mut expected = vec![(1, 1, first.clone(), false)];
                    if kind == "edit" {
                        expected.push((2, 1, corrected(&first), true));
                        // Newer speech waits behind the edit, as the edit does behind its speech.
                        heard.interim(0, &said("evening")).await;
                        tick(Duration::from_millis(300)).await;
                    }
                    held.let_go();
                    ended.arrives().await;
                    let mut requests = vec![(CorrectionPurpose::Preview, "succeeded")];
                    if how == "stopped" {
                        let last = said("in the end");
                        let released = heard.release(0, &last).await.unwrap();
                        assert_eq!(released.provider.transcript, last, "{case}");
                        assert_eq!(released.edit.unwrap().text(), corrected(&last), "{case}");
                        requests.push((CorrectionPurpose::Final, "succeeded"));
                    }
                    rig.ends().await;
                    assert!(!rig.takes(), "{case}");
                    assert_eq!(rig.requests(), requests, "{case}");
                    ended.let_go();
                    (rig, expected)
                });
                assert_eq!(rig.shown(), expected, "{case}");
            }
        }
    }
}

impl Pieces {
    /// Goes on by hand, also while something else stands still.
    async fn pass_to(&self, ms: u64) {
        let until = *self.confirmed.lock().unwrap() + Duration::from_millis(ms);
        while Instant::now() < until {
            advance(Duration::from_millis(100).min(until - Instant::now())).await;
            settle().await;
        }
    }

    /// What the overlay was told of the text: ordinal, revision, text and whether it is an edit.
    fn texts(&self) -> Vec<(u32, u64, String, bool)> {
        let shown = self.shown.lock().unwrap();
        let rows = shown.iter().filter(|event| event.status.is_none());
        let rows = rows.map(|event| {
            let tag = event
                .draft
                .expect("a recording with drafts names each text");
            assert!(event.changed_words.is_some() && event.can_correct == Some(true));
            (
                event.ordinal,
                tag.revision,
                event.text.clone(),
                tag.activation.is_some(),
            )
        });
        rows.collect()
    }

    /// Everything that the overlay was told: a text or what happened to a piece, with its ordinal.
    fn events(&self) -> Vec<(u32, Result<String, PartialTranscriptStatus>)> {
        let shown = self.shown.lock().unwrap();
        let rows = shown.iter().map(|event| match event.status {
            Some(status) => {
                assert!(event.text.is_empty() && event.draft.is_none());
                (event.ordinal, Err(status))
            }
            None => (event.ordinal, Ok(event.text.clone())),
        });
        rows.collect()
    }

    /// Waits until the overlay was told all of these texts. Whatever else comes, the next look finds
    /// it, and the last one is after the runtime of the recording has ended.
    async fn tells(&self, expected: &[(u32, u64, String, bool)], case: &str) {
        self.told
            .when(|| self.texts().len() >= expected.len())
            .await;
        assert_eq!(self.texts(), expected, "{case}");
    }

    /// Whether an edit of this whole text would show now.
    fn shows_edits(&self, revision: u64, whole: &str) -> bool {
        let preview = self.run.state.lock().unwrap().drafts.preview.clone();
        let draft = DraftRevision {
            revision,
            draft: Some(Arc::new(Draft {
                text: whole.into(),
                writes: vec![],
            })),
        };
        let edit = preview.unwrap().edited(&draft, &corrected(whole));
        edit.is_some()
    }
}

// Keep: speech in pieces shows as one whole text with its seams, gaps and Replacements, with or without
// rules. An edit takes its place until a piece with words comes. When a piece is missing the text
// before it shows again as it was said. Silence at the end changes nothing.
#[test]
fn an_edit_shows_in_place_of_its_pieces() {
    for rules in [&[][..], &[("nova lumen", "Ñova Lumen")][..]] {
        let case = format!("{} rules", rules.len());
        let (p, expected) = paused(async {
            let p = Pieces::new(rules);
            let nova = if rules.is_empty() {
                "nova lumen"
            } else {
                "Ñova Lumen"
            };
            let first = "we will visit the old studio near the river with nova";
            p.records(1, &[]);
            p.says(0, Some(first)).await;
            let mut expected = vec![(1, 1, first.to_owned(), false)];
            p.tells(&expected, &case).await;
            p.confirm().await;
            p.records(2, &[]);
            p.says(1, Some("lumen on monday")).await;
            let second =
                format!("we will visit the old studio near the river with {nova} on monday");
            expected.push((4, 2, second.clone(), false));
            p.tells(&expected, &case).await;
            p.at(5_000).await;
            p.hands().await;
            expected.push((5, 2, corrected(&second), true));
            p.tells(&expected, &case).await;

            p.records(3, &[2]);
            p.records(6, &[2]);
            p.says(3, Some("… ...")).await;
            p.tells(&expected, &case).await;
            p.says(5, Some("after lunch")).await;
            // The silent piece took an ordinal, and never a revision.
            expected.push((10, 3, second.clone(), false));
            p.tells(&expected, &case).await;
            p.says(4, Some("lunch")).await;
            let third = format!("{second} lunch after lunch");
            // Both pieces came at once, and only the last of them shows.
            expected.push((16, 4, third.clone(), false));
            p.tells(&expected, &case).await;
            p.at(12_000).await;
            expected.push((17, 4, corrected(&third), true));
            p.tells(&expected, &case).await;
            p.stop();
            let released = p.release(6, &[2]).await;
            assert_eq!(released, (third.clone(), Some(corrected(&third))), "{case}");
            assert_eq!(p.requests(), [PREVIEW, PREVIEW], "{case}");
            (p, expected)
        });
        assert_eq!(p.texts(), expected, "{case}");
    }
}

// Keep: a failed piece shows its gap in the text and tells of it, in this order, and neither brings an
// edit back.
#[test]
fn a_gap_shows_in_the_text_and_beside_it() {
    let (p, expected) = paused(async {
        let first = said("morning");
        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(1, &[]);
        p.says(0, Some(&first)).await;
        p.at(5_000).await;
        p.hands().await;
        let mut expected = vec![
            (1, 1, first.clone(), false),
            (2, 1, corrected(&first), true),
        ];
        p.tells(&expected, "edited").await;
        p.records(3, &[]);
        p.says(1, None).await;
        let text = format!("{first} [Transcription gap]");
        expected.push((4, 2, text.clone(), false));
        p.tells(&expected, "failed").await;
        {
            let shown = p.shown.lock().unwrap();
            let kinds: Vec<_> = shown[2..].iter().map(|event| event.status).collect();
            assert_eq!(kinds, [Some(PartialTranscriptStatus::Gap), None]);
            assert_eq!((shown[2].ordinal, shown[2].draft), (1, None));
        }
        p.at(30_000).await;
        // It has no whole text any more, but its speech goes on.
        p.says(2, Some("after lunch")).await;
        expected.push((7, 3, format!("{text} after lunch"), false));
        p.tells(&expected, "goes on").await;
        (p, expected)
    });
    assert_eq!(p.texts(), expected);
    assert_eq!(p.events().len(), expected.len() + 1);
}

// Keep: a piece that is too long to show leaves the text before it, without its edit. That text is not
// what the next draft says, so no edit of that draft or of a later one shows. Whoever takes the results
// still gets each of them, and the release has every word.
#[test]
fn no_edit_shows_in_place_of_a_text_without_a_piece() {
    let first = said("morning");
    let long = "uno ".repeat(800);
    for case in ["too long", "too long and late"] {
        let (p, expected) = paused(async {
            let p = Pieces::new(&[]);
            p.confirm().await;
            p.records(1, &[]);
            p.says(0, Some(&first)).await;
            p.at(5_000).await;
            p.hands().await;
            assert!(p.shows_edits(1, &first));
            let mut expected = vec![
                (1, 1, first.clone(), false),
                (2, 1, corrected(&first), true),
            ];
            p.tells(&expected, case).await;
            let (count, mut whole) = if case == "too long" {
                p.records(3, &[]);
                p.says(1, Some(&long)).await;
                // The skipped piece took an ordinal.
                expected.push((7, 2, first.clone(), false));
                (2, format!("{first} {}", long.trim()))
            } else {
                p.records(4, &[]);
                // It waits for the piece before it, and then both are used at once.
                p.says(2, Some(&long)).await;
                expected.push((4, 2, first.clone(), false));
                p.tells(&expected, case).await;
                p.says(1, Some("in the rain")).await;
                let text = format!("{first} in the rain");
                expected.push((7, 3, text.clone(), false));
                (3, format!("{text} {}", long.trim()))
            };
            p.tells(&expected, case).await;
            let (ordinal, revision, ..) = *expected.last().unwrap();
            p.at(12_000).await;
            p.hands().await;
            assert_eq!(p.accepted().last(), Some(&Some(corrected(&whole))));
            assert!(!p.shows_edits(revision, &whole), "{case}");

            p.says(count, Some("after lunch")).await;
            let next = ordinal + if count == 2 { 3 } else { 6 };
            expected.push((next, revision + 1, "after lunch".into(), false));
            whole.push_str(" after lunch");
            p.tells(&expected, case).await;
            p.at(20_000).await;
            p.hands().await;
            assert_eq!(p.accepted().last(), Some(&Some(corrected(&whole))));
            assert!(!p.shows_edits(revision + 1, &whole), "{case}");
            p.stop();
            let released = p.release(count + 1, &[]).await;
            assert_eq!(released, (whole.clone(), Some(corrected(&whole))), "{case}");
            (p, expected)
        });
        assert_eq!(p.texts(), expected, "{case}");
    }

    // The text before a missing piece is all of the text once that piece turns out to be empty.
    let (p, expected) = paused(async {
        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(1, &[]);
        p.says(0, Some(&first)).await;
        let mut expected = vec![(1, 1, first.clone(), false)];
        p.tells(&expected, "first").await;
        p.records(3, &[2]);
        expected.push((4, 2, first.clone(), false));
        p.tells(&expected, "missing").await;
        assert!(!p.shows_edits(2, &first));
        p.says(1, Some("…")).await;
        expected.push((10, 3, first.clone(), false));
        p.tells(&expected, "empty").await;
        p.at(5_000).await;
        p.hands().await;
        expected.push((11, 3, corrected(&first), true));
        p.tells(&expected, "edited").await;
        (p, expected)
    });
    assert_eq!(p.texts(), expected);
}

// Keep: a piece without words changes no text, also when it is longer than the overlay may show. The
// text before it stays, and with the piece after it that is exactly what the next draft and the release
// say.
#[test]
fn a_piece_without_words_leaves_the_text_whole_however_long_it_is() {
    let first = said("morning");
    let whole = format!("{first} after lunch");
    for (limit, empty) in [("words", "… ".repeat(769)), ("bytes", "…".repeat(6_000))] {
        for is_late in [false, true] {
            let case = format!("{limit}, late {is_late}");
            let (p, expected) = paused(async {
                let p = Pieces::new(&[]);
                p.confirm().await;
                p.records(1, &[]);
                p.says(0, Some(&first)).await;
                p.at(5_000).await;
                p.hands().await;
                let mut expected = vec![
                    (1, 1, first.clone(), false),
                    (2, 1, corrected(&first), true),
                ];
                p.tells(&expected, &case).await;
                p.records(3, &[]);
                let (ordinal, revision) = if is_late {
                    p.says(2, Some("after lunch")).await;
                    expected.push((4, 2, first.clone(), false));
                    p.tells(&expected, &case).await;
                    p.says(1, Some(&empty)).await;
                    (10, 3)
                } else {
                    p.says(1, Some(&empty)).await;
                    p.tells(&expected, &case).await;
                    assert!(p.shows_edits(1, &first), "{case}");
                    p.says(2, Some("after lunch")).await;
                    (7, 2)
                };
                // The piece without words took an ordinal.
                expected.push((ordinal, revision, whole.clone(), false));
                p.tells(&expected, &case).await;
                p.at(10_000).await;
                p.hands().await;
                let edits = [Some(corrected(&first)), Some(corrected(&whole))];
                assert_eq!(p.accepted(), edits, "{case}");
                expected.push((ordinal + 1, revision, corrected(&whole), true));
                p.tells(&expected, &case).await;
                p.stop();
                let released = p.release(3, &[]).await;
                assert_eq!(released, (whole.clone(), Some(corrected(&whole))), "{case}");
                let sent = [(5_000, first.clone()), (10_000, whole.clone())];
                assert_eq!(p.sent(), sent, "{case}");
                assert_eq!(p.requests(), [PREVIEW, PREVIEW], "{case}");
                (p, expected)
            });
            assert_eq!(p.texts(), expected, "{case}");
        }
    }
}

// Keep: a slow overlay never holds up recognition or the release of a recording in pieces. After it
// lets go it hears newer speech and nothing that is over.
#[test]
fn a_held_overlay_hears_nothing_of_pieces_that_is_over() {
    let first = said("morning");
    for kind in ["speech", "edit"] {
        for how in [
            "nothing",
            "newer speech",
            "missing piece",
            "off",
            "stopped",
            "canceled",
            "dictation canceled",
            "interrupted",
            "fell back",
            "superseded",
        ] {
            let case = format!("{kind}, {how}");
            let (p, expected) = finished(async {
                let p = Pieces::with(&[], true, |route| {
                    route.fallback = (how == "fell back").then_some(HostedFallback {
                        model: LocalModel::ParakeetQ8,
                        locale: None,
                    });
                });
                let mut held = p.told.hold(kind);
                p.confirm().await;
                p.records(3, &[]);
                p.says(0, Some(&first)).await;
                p.pass_to(5_000).await;
                p.hands().await;
                held.arrives().await;
                let mut expected = vec![(1, 1, first.clone(), false)];
                if kind == "edit" {
                    expected.push((2, 1, corrected(&first), true));
                }
                assert_eq!(p.texts(), expected, "{case}");
                // The edit waits behind its speech. Behind an edit there would be nothing to stop.
                let is_over = !matches!(how, "nothing" | "newer speech" | "missing piece");
                if kind == "edit" && is_over {
                    p.says(1, Some("in the")).await;
                    if how == "off" {
                        // The permission is for the edits alone.
                        expected.push((4, 2, format!("{first} in the"), false));
                    }
                }
                match how {
                    "newer speech" => {
                        p.says(1, Some("in the rain")).await;
                        expected.push((4, 2, format!("{first} in the rain"), false));
                    }
                    "missing piece" => {
                        p.says(2, Some("in the rain")).await;
                        expected.push((4, 2, first.clone(), false));
                    }
                    "off" => p.hosted.off(),
                    "stopped" => {
                        p.stop();
                        if kind == "speech" {
                            p.says(1, Some("in the")).await;
                        }
                        p.says(2, Some("rain")).await;
                        let text = format!("{first} in the rain");
                        let edit = Some(corrected(&text));
                        assert_eq!(p.release(3, &[]).await, (text, edit), "{case}");
                    }
                    "canceled" => p.cancel(),
                    "dictation canceled" => p.run.cancel(),
                    "interrupted" => p.run.interrupt(),
                    "fell back" => p.says(2, None).await,
                    "superseded" => {
                        p.stop();
                        let next = CaptureIntent {
                            intent_id: "next".into(),
                            purpose: CapturePurpose::PushToTalk,
                        };
                        p.capture.reserve(owner("overlay"), next).unwrap();
                    }
                    _ if kind == "speech" => expected.push((2, 1, corrected(&first), true)),
                    _ => {}
                }
                settle().await;
                held.let_go();
                p.tells(&expected, &case).await;
                (p, expected)
            });
            assert_eq!(p.texts(), expected, "{case}");
        }
    }
}

// Keep: what happened to the pieces is told completely and in order, however slow the overlay is. It
// goes before the text that waits with it, of which only the newest shows. It changes no text itself,
// so an edit whose speech still shows comes after it.
#[test]
fn a_held_overlay_hears_every_status_in_order_and_then_the_newest_text() {
    use PartialTranscriptStatus::{Gap, Recovered, Retrying};
    let first = said("morning");
    let edit = corrected(&first);
    let rain = format!("{first} in the rain");
    for (case, kind, words, expected) in [
        (
            "newer words behind a retry",
            "status",
            "in the rain",
            vec![
                (1, Ok(first.clone())),
                (1, Err(Retrying)),
                (1, Err(Recovered)),
                (2, Err(Gap)),
                (7, Ok(format!("{rain} [Transcription gap]"))),
            ],
        ),
        (
            "a retry and newer words behind a text",
            "speech",
            "in the rain",
            vec![
                (1, Ok(first.clone())),
                (1, Err(Retrying)),
                (1, Err(Recovered)),
                (2, Err(Gap)),
                (7, Ok(format!("{rain} [Transcription gap]"))),
            ],
        ),
        (
            "an edit behind a retry without words",
            "status",
            "",
            vec![
                (1, Ok(first.clone())),
                (1, Err(Retrying)),
                (1, Err(Recovered)),
                (2, Ok(edit.clone())),
            ],
        ),
    ] {
        let p = finished(async {
            let p = Pieces::new(&[]);
            let mut held = p.told.hold(kind);
            p.confirm().await;
            p.records(3, &[]);
            p.says(0, Some(&first)).await;
            p.told.when(|| !p.events().is_empty()).await;
            p.stumbles(1).await;
            held.arrives().await;
            if words.is_empty() {
                p.pass_to(5_000).await;
                p.hands().await;
            }
            p.says(1, Some(words)).await;
            if !words.is_empty() {
                p.says(2, None).await;
            }
            held.let_go();
            p.told.when(|| p.events().len() >= expected.len()).await;
            p
        });
        assert_eq!(p.events(), expected, "{case}");
    }
}

// Keep: whoever is told of pieces may itself stop or cancel the recording, also when it is told of a
// retry. No text that waits behind that shows. After a stop the release goes on, and what happened to a
// piece is still told, but after a cancellation nothing is.
#[test]
fn an_overlay_may_end_the_recording_in_pieces_it_is_told_of() {
    use PartialTranscriptStatus::{Recovered, Retrying};
    let first = said("morning");
    for kind in ["speech", "edit", "status"] {
        for how in ["stopped", "canceled", "dictation canceled"] {
            let case = format!("{kind}, {how}");
            let (p, expected) = finished(async {
                let p = Pieces::new(&[]);
                let (run, capture) = (Arc::downgrade(&p.run), p.capture.clone());
                let stop = p.stop_request();
                let cancel = p.cancel_request();
                let (mut held, mut ended) = p.told.hold_to(kind, move || match how {
                    "stopped" => drop(capture.stop(stop).unwrap()),
                    "canceled" => capture.cancel(cancel).unwrap(),
                    _ => run.upgrade().unwrap().cancel(),
                });
                p.confirm().await;
                p.records(2, &[]);
                p.says(0, Some(&first)).await;
                let mut expected = vec![(1, Ok(first.clone()))];
                p.told.when(|| !p.events().is_empty()).await;
                match kind {
                    "status" => {
                        p.stumbles(1).await;
                        expected.push((1, Err(Retrying)));
                    }
                    _ => {
                        p.pass_to(5_000).await;
                        p.hands().await;
                    }
                }
                held.arrives().await;
                // The edit waits behind its speech, and more words do behind the others.
                if kind != "speech" {
                    p.says(1, Some("in the rain")).await;
                }
                match kind {
                    "edit" => expected.push((2, Ok(corrected(&first)))),
                    "status" if how != "dictation canceled" => expected.push((1, Err(Recovered))),
                    _ => {}
                }
                held.let_go();
                ended.arrives().await;
                if how == "stopped" {
                    if kind == "speech" {
                        p.says(1, Some("in the rain")).await;
                    }
                    let text = format!("{first} in the rain");
                    let edit = Some(corrected(&text));
                    assert_eq!(p.release(2, &[]).await, (text, edit), "{case}");
                }
                ended.let_go();
                (p, expected)
            });
            assert_eq!(p.events(), expected, "{case}");
        }
    }
}

// Keep: the speech outlives the drafts. Once the permission has ended, more words still show as one
// whole text under newer revisions, and no edit comes with them.
#[test]
fn speech_goes_on_as_whole_texts_after_the_drafts_are_over() {
    for protocol in PROVIDERS {
        let (rig, expected) = finished(async {
            let mut heard = Heard::permitted(protocol, &[]).await;
            let rig = heard.rig.clone();
            let mut expected = Vec::new();
            for (ordinal, revision, last) in
                [(1, 1, "morning"), (4, 2, "evening"), (7, 3, "at noon")]
            {
                heard.at((revision - 1) * 1_000).await;
                heard.interim(0, &said(last)).await;
                expected.push((ordinal, revision, said(last), false));
                rig.told.when(|| rig.shown().len() >= expected.len()).await;
                assert_eq!(rig.shown(), expected, "{protocol:?}");
                // Only the first of them comes before the end of the permission.
                rig.hosted.off();
                settle().await;
            }
            (rig, expected)
        });
        assert_eq!(rig.shown(), expected, "{protocol:?}");
    }
    let (p, expected) = paused(async {
        let p = Pieces::new(&[]);
        p.confirm().await;
        p.records(2, &[]);
        p.says(0, Some(&said("morning"))).await;
        let mut expected = vec![(1, 1, said("morning"), false)];
        p.tells(&expected, "permitted").await;
        p.hosted.off();
        settle().await;
        p.says(1, Some("after lunch")).await;
        let whole = format!("{} after lunch", said("morning"));
        expected.push((4, 2, whole, false));
        p.tells(&expected, "off").await;
        (p, expected)
    });
    assert_eq!(p.texts(), expected);
}

// Keep: speech that waits for a slow overlay does not show once the user no longer records, whatever
// ended that. The dictation itself has not heard of it yet: once the overlay goes on no task runs.
#[test]
fn waiting_speech_ends_with_the_recording() {
    let (first, last) = (said("morning"), said("evening"));
    for protocol in PROVIDERS {
        for how in ["nothing", "stopped", "canceled", "lost audio", "overflow"] {
            let (rig, expected) = finished(async {
                let mut heard = Heard::permitted(protocol, &[]).await;
                let rig = heard.rig.clone();
                let mut held = rig.told.hold("speech");
                heard.interim(0, &first).await;
                held.arrives().await;
                heard.interim(0, &last).await;
                heard.at(1_000).await;
                match how {
                    "stopped" => rig.input.stop(),
                    "canceled" => rig.input.cancel(),
                    "lost audio" => rig.input.lose(),
                    // More than the twelve seconds that may wait.
                    "overflow" => rig.input.push(&harness::speech(0, 130 * harness::CHUNK)),
                    _ => {}
                }
                held.let_go();
                let mut expected = vec![(1, 1, first.clone(), false)];
                if how == "nothing" {
                    expected.push((4, 2, last.clone(), false));
                    rig.told.when(|| rig.shown().len() == 2).await;
                }
                (rig, expected)
            });
            assert_eq!(rig.shown(), expected, "{protocol:?}, {how}");
        }
    }

    // The end of the permission has ended the drafts already, and nothing has sealed the dictation.
    for how in ["nothing", "stopped", "canceled"] {
        let (p, expected) = finished(async {
            let p = Pieces::new(&[]);
            let mut held = p.told.hold("speech");
            p.confirm().await;
            p.records(2, &[]);
            p.says(0, Some(&first)).await;
            held.arrives().await;
            p.hosted.off();
            settle().await;
            p.says(1, Some("after lunch")).await;
            match how {
                "stopped" => p.stop(),
                "canceled" => p.cancel(),
                _ => {}
            }
            held.let_go();
            let mut expected = vec![(1, 1, first.clone(), false)];
            if how == "nothing" {
                expected.push((4, 2, format!("{first} after lunch"), false));
                p.tells(&expected, how).await;
            }
            (p, expected)
        });
        assert_eq!(p.texts(), expected, "in pieces, {how}");
    }
}

// Keep: an edit that waits for a slow overlay does not show once the permission of its model has ended,
// a newer recording has begun or the job is canceled, although nothing has told its drafts yet. Here
// nobody sends them and no recording ends with the runtime, so only that can keep the edit back.
#[test]
fn a_waiting_edit_shows_only_while_it_still_may() {
    for how in ["nothing", "off", "superseded", "job canceled"] {
        let (shown, ..) = finished(async {
            let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
            let correction = rig.ready.clone().map(Correction::fixture);
            let job = rig.jobs.admit_initial(request(), settings(correction));
            let job = job.unwrap();
            let (source, _) = DraftSource::new();
            let overlay = Arc::<Told>::default();
            let is_newest = rig.is_newest.clone();
            let shown = Log::default();
            let (told, log) = (overlay.clone(), Arc::clone(&shown));
            let preview = Preview::new(
                &rig.run,
                &job,
                source.link(),
                Arc::new(move || is_newest.load(SeqCst)),
                || true,
                Arc::new(move |event| {
                    log.lock().unwrap().push(event.text);
                    told.tell(None, event.draft);
                }),
                Handle::current(),
            );
            let mut held = overlay.hold("speech");
            preview.withdraw(source.link().withdraw());
            let speech = preview.event(preview.next_ordinal(), "la caza".into(), vec![]);
            preview.speak(Some(speech), true);
            held.arrives().await;
            let draft = Draft {
                text: "la caza".into(),
                writes: vec![],
            };
            let draft = DraftRevision {
                revision: 1,
                draft: Some(Arc::new(draft)),
            };
            preview.correct(preview.edited(&draft, "la casa").unwrap());
            match how {
                "off" => rig.hosted.off(),
                "superseded" => rig.is_newest.store(false, SeqCst),
                "job canceled" => rig.cancel_job(),
                _ => {}
            }
            held.let_go();
            (shown, rig, source)
        });
        let expected = ["la caza", "la casa"];
        let expected = &expected[..1 + usize::from(how == "nothing")];
        assert_eq!(*shown.lock().unwrap(), expected, "{how}");
    }
}

// Keep: speech that waited for the dictation does not show once newer speech is there, also after the
// drafts are over and when both have the same words. The check that asks for the newest recording
// stands for that wait: it runs after the speech was taken from its place.
#[test]
fn speech_that_was_replaced_on_its_way_never_shows() {
    paused(async {
        let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
        let correction = rig.ready.clone().map(Correction::fixture);
        let job = rig.jobs.admit_initial(request(), settings(correction));
        let job = job.unwrap();
        for case in ["newer words", "the same words", "the text before"] {
            let preview = Arc::<OnceLock<Weak<Preview>>>::default();
            let (told, texts) = mpsc::channel();
            let (known, is_first) = (preview.clone(), AtomicBool::new(true));
            let newest = Arc::new(move || {
                if is_first.swap(false, SeqCst) {
                    let preview = known.get().unwrap().upgrade().unwrap();
                    preview.withdraw(None);
                    let next = match case {
                        "newer words" => Some("la casa azul"),
                        "the same words" => Some("la casa"),
                        _ => None,
                    };
                    let next = next.map(|text| {
                        let ordinal = preview.next_ordinal();
                        preview.event(ordinal, text.into(), vec![])
                    });
                    preview.speak(next, true);
                }
                true
            });
            let shows = Arc::new(move |event: PartialTranscriptEvent| {
                let revision = event.draft.unwrap().revision;
                told.send((event.ordinal, revision, event.text)).unwrap();
            });
            // Nothing sends the drafts of this one.
            let link = DraftLink::default();
            let runtime = Handle::current();
            let run = &rig.run;
            let own = Preview::new(run, &job, link, newest, || true, shows, runtime);
            preview.set(Arc::downgrade(&own)).unwrap();
            own.withdraw(None);
            let speech = own.event(own.next_ordinal(), "la casa".into(), vec![]);
            own.speak(Some(speech), true);
            let text = match case {
                "newer words" => "la casa azul",
                _ => "la casa",
            };
            let shown = texts.recv_timeout(REAL_LIMIT).unwrap();
            assert_eq!(shown, (4, 2, text.into()), "{case}");
            // The last job that knows this preview lets go of `told`, and then nothing can come.
            drop(own);
            let end = texts.recv_timeout(REAL_LIMIT);
            assert_eq!(end, Err(mpsc::RecvTimeoutError::Disconnected), "{case}");
        }
    });
}

// Keep: only words that are surely new are marked. A word that repeats, a word next to a cut and what
// looks the same as before are not, and a long edit shows its newest words within the limits.
#[test]
fn only_words_that_are_surely_new_are_marked() {
    paused(async {
        let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
        let correction = rig.ready.clone().map(Correction::fixture);
        let job = rig.jobs.admit_initial(request(), settings(correction));
        let job = job.unwrap();
        let long = |last: &str| format!("{}{last}", "uno dos ".repeat(400));
        let wide = "ñ".repeat(9_000);
        let many = |word: &str| format!("{word} uno ").repeat(300);
        for (case, before, after, expected) in [
            ("a word", "la caza azul", "la casa azul", Some(vec!["casa"])),
            ("two words", "a b c", "a x y c", Some(vec!["x y"])),
            (
                "a mark",
                "🎧 hola que tal",
                "🎧 Hola, ¿qué tal?",
                Some(vec!["Hola, ¿qué tal?"]),
            ),
            ("a repeat", "sí hola", "sí sí hola", Some(vec![])),
            ("more repeats", "sí hola", "sí sí sí hola", Some(vec![])),
            ("a repeated phrase", "a b", "a b a b a b", Some(vec![])),
            (
                "a new word among repeats",
                "🎧 sí sí hola",
                "🎧 sí ¡ya! 🎉 sí sí sí hola fin",
                Some(vec!["¡ya! 🎉", "fin"]),
            ),
            ("a removal", "eh pues hola", "pues hola", Some(vec![])),
            ("a loose accent", "a b", "a \u{301}x b", Some(vec![])),
            ("the same", "hola que tal", "hola\nque tal ", None),
            ("nothing", "hola", "  ", None),
            ("too wide", "hola", &wide, None),
        ] {
            assert_eq!(
                shown_edit(&rig, &job, before, after),
                expected.map(|words| {
                    let start = after.trim();
                    (
                        start.to_owned(),
                        words.into_iter().map(str::to_owned).collect(),
                    )
                }),
                "{case}"
            );
        }
        let (text, words) = shown_edit(&rig, &job, &long("fin"), &long("tres final")).unwrap();
        assert_eq!(
            (text.split_whitespace().count(), words),
            (768, vec!["tres final".into()])
        );
        let after = long("ahora dos dos dos fin");
        let (text, words) = shown_edit(&rig, &job, &long("fin"), &after).unwrap();
        assert_eq!(text.split_whitespace().count(), 768);
        assert_eq!(words, ["ahora"]);
        // Without its first words the text begins with ones that nobody can compare.
        let shorter = format!("tres {}", "uno dos ".repeat(380));
        let (text, words) = shown_edit(&rig, &job, &long("fin"), &shorter).unwrap();
        assert!(text.starts_with("tres") && words.is_empty());
        let (_, words) = shown_edit(&rig, &job, &many("a"), &many("b")).unwrap();
        assert_eq!(words, vec!["b"; 256]);
    });
}

/// What an edit of `before` shows and marks, right after that was shown whole.
fn shown_edit(
    rig: &Rig,
    job: &ActiveJob,
    before: &str,
    after: &str,
) -> Option<(String, Vec<String>)> {
    let preview = Preview::new(
        &rig.run,
        job,
        DraftLink::default(),
        Arc::new(|| true),
        || true,
        Arc::new(|_| {}),
        Handle::current(),
    );
    preview.withdraw(Some(3));
    let cut = window_start(before, &[], 0);
    let speech = preview.event(preview.next_ordinal(), before[cut..].to_owned(), vec![]);
    preview.speak(Some(speech), true);
    let draft = |revision| DraftRevision {
        revision,
        draft: Some(Arc::new(Draft {
            text: before.to_owned(),
            writes: vec![],
        })),
    };
    assert!(preview.edited(&draft(2), after).is_none(), "an older draft");
    let edit = preview.edited(&draft(3), after)?;
    assert!(edit.text.len() <= 16_384 && edit.corrections.is_none());
    let words = marked(&edit.text, &edit.changed_words.unwrap());
    Some((edit.text, words))
}
