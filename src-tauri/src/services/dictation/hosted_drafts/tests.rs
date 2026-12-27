//! One recording at a time: a synthetic model, saved keys in memory and a paused clock. That clock
//! waits while a key is being read, so every request has an exact time.
use super::*;
use crate::audio::{AudioArtifactMetadata, CapturePurpose, NativeAudioArtifact};
use crate::providers::live::{deepgram, fixtures::JsonFixture, Tail};
use crate::providers::ProviderId;
use crate::services::credentials::polish::{KeyRef, ResolvedKey};
use crate::services::dictation::live::tests::harness::{self, settle, tick, Listener, Protocol};
use crate::services::dictation::live::{self, LiveInput, LiveRun};
use crate::services::dictation::usage::RecordingUsage;
use crate::services::dictation::{
    DispatchGate, FrozenJobSettings, JobRequest, KeyFuture, LanguageContext, ProviderFuture,
    SegmentProvider, SttJobError,
};
use crate::services::polish::{HostedFixture, HostedModel, HostedReply, Ready};
use crate::services::transcription_jobs::TranscriptionJobs;
use crate::storage::{test_support::transcript, CorrectionPurpose, CorrectionRequest};
use futures_util::future::{join, FutureExt};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Mutex};
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::time::{advance, sleep, sleep_until};

const MODEL: HostedModel = HostedModel::Gpt;
/// No test may wait longer than this for another thread.
const REAL_LIMIT: Duration = Duration::from_secs(10);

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

type Act = Box<dyn FnOnce() + Send>;
type Log<T> = Arc<Mutex<Vec<T>>>;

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
    feed: Mutex<Option<watch::Sender<DraftRevision>>>,
    is_newest: Arc<AtomicBool>,
    /// How often anything asked whether the recording is still the newest.
    looks: Arc<AtomicUsize>,
    confirmed: Mutex<Instant>,
    model: Mutex<Model>,
    /// Each request, with the milliseconds since the confirmation.
    sent: Log<(u64, String)>,
    /// Each result that was handed over: its revision and its edit.
    accepted: Log<(u64, Option<String>)>,
    /// Runs once, when the next answer is there and nothing has looked at it yet.
    on_answer: Mutex<Option<Act>>,
    /// Runs once, when an answer has passed every check of the correction and the scheduler asks a
    /// last time whether it may hand it over. The dictation is locked then.
    on_last_check: Mutex<Option<Act>>,
    /// Runs once, inside the next handover.
    on_accept: Mutex<Option<Act>>,
}

/// What a test changes before the recording starts.
struct Setup {
    settings: FrozenJobSettings,
    has_feed: bool,
    speech: Speech,
    origin: &'static str,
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
        let mut setup = Setup {
            settings: settings(ready.clone().map(Correction::fixture)),
            has_feed: true,
            speech: Speech(None),
            origin: "ws://127.0.0.1:9",
        };
        change(&mut setup);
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
        let (queue, ingress) = live::queue(Tail::Padded);
        let input = LiveInput::new(queue.control(), ingress, Handle::current());
        let (gesture, decided) = oneshot::channel();
        let none = DraftRevision {
            revision: 0,
            draft: None,
        };
        let (feed, latest) = watch::channel(none);
        let looks = Arc::<AtomicUsize>::default();
        let is_newest = Arc::new(AtomicBool::new(true));
        let (count, newest) = (looks.clone(), is_newest.clone());
        let rig = Arc::new(Self {
            hosted,
            ready,
            jobs,
            run,
            usage,
            input,
            gesture: Mutex::new(Some(gesture)),
            feed: Mutex::new(Some(feed)),
            is_newest,
            looks,
            confirmed: Mutex::new(Instant::now()),
            model: Mutex::new(Box::new(|text| {
                (Duration::ZERO, HostedReply::Edit(corrected(text)))
            })),
            sent: Default::default(),
            accepted: Default::default(),
            on_answer: Default::default(),
            on_last_check: Default::default(),
            on_accept: Default::default(),
        });
        let asked = Arc::downgrade(&rig);
        rig.hosted.answer_with(move |text| {
            let rig = asked.upgrade().unwrap();
            let at = rig.confirmed.lock().unwrap().elapsed().as_millis() as u64;
            let (delay, reply) = (rig.model.lock().unwrap())(&text);
            rig.sent.lock().unwrap().push((at, text));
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
        let accept: AcceptDraft = Arc::new(move |now, edit| {
            let rig = taker.upgrade().unwrap();
            // Whoever is called may use the dictation, so nobody holds it now.
            assert!(rig.run.state.try_lock().is_ok());
            let text = edit.map(|edit| edit.text().to_owned());
            rig.accepted.lock().unwrap().push((now.revision, text));
            let act = rig.on_accept.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
        });
        let asked = Arc::downgrade(&rig);
        rig.run.stream(LiveRun {
            adapter: Box::new(JsonFixture {
                origin: setup.origin,
                opened: None,
            }),
            confirmation: Box::pin(async { decided.await.unwrap_or(false) }),
            queue,
            route: Arc::new(setup.settings),
            saved_key: None,
            replacements: Default::default(),
            confirmed: Box::new(|| {}),
            newest: Arc::new(move || {
                count.fetch_add(1, SeqCst);
                if let Some(rig) = asked.upgrade() {
                    rig.note_last_check();
                }
                newest.load(SeqCst)
            }),
            publish: Arc::new(|_| {}),
            drafts: setup.has_feed.then_some(DraftFeed { latest, accept }),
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

    fn accepted(&self) -> Vec<(u64, Option<String>)> {
        self.accepted.lock().unwrap().clone()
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
        let correction = Correction::fixture(self.ready.clone().unwrap());
        let mut evaluation = Evaluation::new(Some(&correction.ready), None);
        // Without a word there is nothing to correct, so this only tries to take the permission.
        let tried = correction.ready.evaluate_for(
            "",
            vec![],
            Language::for_job(&settings(None)),
            &correction.instructions,
            Dispatch::fixture(),
            &mut evaluation,
        );
        assert!(tried.now_or_never().is_some());
        if evaluation.vacancy().is_none() {
            let act = self.on_last_check.lock().unwrap().take();
            act.into_iter().for_each(|act| act());
        }
    }

    /// Whether anything still takes drafts of this recording.
    fn listens(&self) -> bool {
        let feed = self.feed.lock().unwrap();
        feed.as_ref().is_some_and(|feed| feed.receiver_count() > 0)
    }

    /// Whether the speech is still under way, also while it drains.
    fn speaks(&self) -> bool {
        self.run.state.lock().unwrap().pending == 1
    }

    /// The purpose and the outcome of each request, as History would count them.
    fn requests(&self) -> Vec<(CorrectionPurpose, &'static str)> {
        let mut record = transcript("id", "2026-01-01T00:00:00Z");
        record.provider_id = ProviderId::DeepgramNova3.as_str().into();
        record.provider_model = Some(deepgram::MODEL.into());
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

    /// Lets one second pass, in which a key lookup starts. It stands still until the answer is
    /// dropped.
    async fn stall(&self) -> mpsc::Sender<()> {
        let (reads, reading) = mpsc::channel();
        let (go_on, waits) = mpsc::channel::<()>();
        self.hosted.store.pause_after_read(move || {
            let _ = reads.send(());
            let _ = waits.recv_timeout(REAL_LIMIT);
        });
        pass(1).await;
        reading.recv_timeout(REAL_LIMIT).unwrap();
        go_on
    }
}

/// Runs a test on a paused clock that goes on by itself whenever every task waits, but not while a
/// blocking task runs.
fn paused(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let limit = Duration::from_secs(3_600);
    let done = runtime.block_on(async { tokio::time::timeout(limit, test).await });
    assert!(
        done.is_ok(),
        "the test waits for something that never comes"
    );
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
        rig.says(&said("evening"));
        rig.at(7_000).await;
        rig.says(&said("at noon"));
        rig.at(12_000).await;
        rig.says(&eleven);
        rig.at(16_500).await;
        rig.says(&said("at night"));
        rig.at(40_000).await;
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
            assert!(!rig.listens(), "{case}");
            rig.at(30_000).await;
            assert!(rig.speaks(), "{case}");
            assert_eq!((rig.lookups(), rig.looks.load(SeqCst)), (0, 0), "{case}");
            assert!(rig.sent().is_empty() && rig.requests().is_empty(), "{case}");
            rig.input.stop();
            rig.at(32_900).await;
            assert!(rig.speaks(), "{case}");
            rig.at(33_000).await;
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
            let before = rig.looks.load(SeqCst);
            rig.at(index as u64 * 1_000 + 999).await;
            assert!(rig.looks.load(SeqCst) - before <= 1, "draft {index} spins");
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
        until(|| rig.accepted().len() == 1).await;
        rig.says(&said("evening"));
        rig.at(11_998).await;
        assert_eq!(rig.lookups(), 1);
        let go_on = rig.stall().await;
        pass(3).await;
        drop(go_on);
        rig.at(30_000).await;
        assert_eq!((rig.lookups(), rig.sent().len()), (2, 1));
        rig.says(&said("at noon"));
        rig.at(31_000).await;
        let expected = [(6_999, said("morning")), (30_000, said("at noon"))];
        assert_eq!(rig.sent(), expected);
        assert_eq!(rig.requests().len(), 2);

        rig.hosted.store.deny_reads(true);
        rig.says(&said("at night"));
        rig.at(36_000).await;
        assert!(!rig.listens() && rig.speaks());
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
            until(|| rig.accepted().len() == 1).await;
            rig.at(30_000).await;
            let sent = if case == "another text" { &b } else { &a };
            let texts: Vec<_> = rig.sent().into_iter().map(|(_, text)| text).collect();
            assert_eq!(texts, [sent.as_str()], "{case}");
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

// Keep: a lookup that outlives its three seconds keeps the only place for a hosted correction. The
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
        pass(4).await;
        let looks = rig.looks.load(SeqCst);
        pass(10).await;
        assert_eq!(rig.looks.load(SeqCst), looks);
        assert_eq!((rig.lookups(), rig.sent().len()), (1, 0));
        assert!(rig.requests().is_empty());
        drop(go_on);
        until(|| rig.accepted().len() == 1).await;
        rig.at(60_000).await;
        assert_eq!(rig.sent(), [(19_999, said("evening"))]);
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
        let looks = rig.looks.load(SeqCst);
        rig.says(&said("evening"));
        rig.at(5_900).await;
        assert_eq!((rig.looks.load(SeqCst), rig.sent().len()), (looks, 1));
        rig.at(20_000).await;
        assert!(other.await.unwrap().is_some());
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
                            pass(4).await;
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
                // Only this one tells nobody. It holds at the next request or answer.
                assert_eq!(rig.listens(), how == "superseded", "{case}");
                let drains = matches!(how, "stopped" | "superseded" | "off" | "feed closed");
                assert!(!drains || rig.speaks(), "{case}");
                rig.says(&said("at noon"));
                drop(stalled);
                rig.at(25_000).await;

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

// Keep: whoever takes an edit may end the recording with it.
#[test]
fn whoever_takes_an_edit_may_end_the_recording() {
    paused(async {
        for (how, _) in ENDS {
            let rig = Rig::started().await;
            let ending = Arc::downgrade(&rig);
            let act = move || end(&ending.upgrade().unwrap(), how);
            *rig.on_accept.lock().unwrap() = Some(Box::new(act));
            rig.says(&said("morning"));
            rig.at(6_000).await;
            rig.says(&said("evening"));
            rig.at(20_000).await;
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
            rig.write(&said(&format!("at {turn}")), first(2));
        }
        rig.at(60_000).await;
        let times: Vec<_> = rig.sent().into_iter().map(|(at, _)| at).collect();
        assert_eq!(times, (1..9).map(|turn| turn * 5_000).collect::<Vec<_>>());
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
// its own after them.
#[test]
fn the_last_draft_leaves_a_place_for_the_final_text() {
    paused(async {
        let rig = Rig::new(HostedFixture::live(MODEL), |_| {});
        let correction = rig.ready.clone().map(Correction::fixture);
        let mut frozen = settings(correction);
        frozen.usage = rig.usage.clone();
        let job = rig.jobs.admit_initial(request(), frozen).unwrap();
        let (feed, latest) = watch::channel(DraftRevision {
            revision: 0,
            draft: None,
        });
        let accepted = Arc::<AtomicUsize>::default();
        let count = accepted.clone();
        // Nothing but the scheduler ends this recording, which is longer than any the app makes.
        let recording = Recording {
            confirmed: Instant::now(),
            newest: Arc::new(|| true),
            is_open: Box::new(|| true),
            ended: Box::pin(std::future::pending()),
        };
        let feed_of_drafts = DraftFeed {
            latest,
            accept: Arc::new(move |_, _| {
                count.fetch_add(1, SeqCst);
            }),
        };
        let drafts = rig.run.correct_drafts(&job, recording, feed_of_drafts);
        let speech = async {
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
            }
        };
        join(speech, drafts.unwrap()).await;
        assert_eq!(rig.sent().len(), 120);
        assert_eq!(accepted.load(SeqCst), 120);
        assert!(rig.correct_final(&said("in the end")).await.is_some());
        let mut expected = vec![(CorrectionPurpose::Preview, "succeeded"); 120];
        expected.push((CorrectionPurpose::Final, "succeeded"));
        assert_eq!(rig.requests(), expected);
    });
}

// Keep: the release of a real live recording cuts off its draft at once and still waits for the last
// words, and its final text is corrected.
#[test]
fn the_release_drops_a_draft_and_corrects_the_final_text() {
    harness::run(async {
        let listener = Listener::bind();
        let origin = listener.origin;
        let rig = Rig::new(HostedFixture::live(MODEL), |setup| {
            setup.speech = Speech(Some(Arc::new(ResolvedKey::from("key"))));
            setup.origin = origin;
        });
        rig.confirm().await;
        let mut peer = listener.accept().await.complete(Protocol::Json).await;
        rig.input.push(&harness::speech(0, harness::CHUNK));
        peer.audio(1).await;
        peer.interim(0, &said("morning")).await;
        rig.answer(|_| (Duration::from_secs(60), HostedReply::Malformed));
        rig.says(&said("morning"));
        tick(Duration::from_millis(5_100)).await;
        until(|| rig.sent().len() == 1).await;

        rig.input.stop();
        settle().await;
        assert!(!rig.listens() && rig.speaks());
        assert_eq!(rig.requests(), [(CorrectionPurpose::Preview, "canceled")]);
        rig.input.finish();
        tick(Duration::from_millis(500)).await;
        rig.answer(|text| (Duration::ZERO, HostedReply::Edit(corrected(text))));
        let audio = NativeAudioArtifact {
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
        };
        let text = format!("{} after lunch", said("morning"));
        let last = async {
            assert!(rig.speaks());
            peer.finish(0, &text).await;
        };
        let (released, ()) = join(rig.run.release(&audio), last).await;
        let edit = released.unwrap().1.edit.unwrap();
        assert_eq!(edit.text(), corrected(&text));
        assert_eq!(rig.sent()[1].1, text);
        assert_eq!(rig.requests()[1], (CorrectionPurpose::Final, "succeeded"));
        assert!(rig.accepted().is_empty());
    });
}
