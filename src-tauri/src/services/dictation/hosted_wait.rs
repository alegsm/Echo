//! How long Echo waits for a provider, and which company the overlay names when that takes long. Each
//! request says for itself that it is slow and takes that back when it ends, however it ends. So
//! requests that overlap never hide each other. The overlay is told by one short job at a time, on a
//! thread for blocking work and without any lock, and it gets only the state that counts by then.

use std::future::{pending, poll_fn, Future};
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;

use serde::Serialize;
use tokio::runtime::Handle;
use tokio::time::sleep;

use crate::providers::keys::KeyProvider;

/// When the overlay says that a provider is slow.
pub(crate) const HOSTED_WARNING: Duration = Duration::from_secs(10);
/// When Echo stops waiting for it.
pub(crate) const HOSTED_TIMEOUT: Duration = Duration::from_secs(30);

/// A slow correction, and the permission it was sent under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SlowCorrection {
    pub company: KeyProvider,
    pub activation: u64,
}

/// What a slow request is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Waiting {
    Speech(KeyProvider),
    Draft(SlowCorrection),
    Final(SlowCorrection),
}

/// The slow requests of one recording. A later one has a higher revision and replaces it whole.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct HostedWait {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech: Option<KeyProvider>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<SlowCorrection>,
    #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
    pub last: Option<SlowCorrection>,
}

#[derive(Default)]
struct Slow {
    /// In the order in which they became slow. The first one of each kind is named.
    requests: Vec<(u64, Waiting)>,
    ids: u64,
    told: HostedWait,
    is_telling: bool,
}

impl Slow {
    /// What the overlay does not know yet, if anything.
    fn untold(&mut self) -> Option<HostedWait> {
        let mut now = HostedWait {
            revision: self.told.revision,
            ..HostedWait::default()
        };
        for (_, waiting) in &self.requests {
            match *waiting {
                Waiting::Speech(company) => _ = now.speech.get_or_insert(company),
                Waiting::Draft(slow) => _ = now.draft.get_or_insert(slow),
                Waiting::Final(slow) => _ = now.last.get_or_insert(slow),
            }
        }
        if now == self.told {
            return None;
        }
        now.revision += 1;
        self.told = now.clone();
        Some(now)
    }
}

struct Waits {
    publish: Box<dyn Fn(HostedWait) + Send + Sync>,
    slow: Mutex<Slow>,
}

impl Waits {
    fn slow(&self) -> MutexGuard<'_, Slow> {
        self.slow.lock().expect("hosted waits lock")
    }

    fn change(self: &Arc<Self>, runtime: &Handle, change: impl FnOnce(&mut Slow)) {
        let mut slow = self.slow();
        change(&mut slow);
        let is_telling = std::mem::replace(&mut slow.is_telling, true);
        drop(slow);
        if !is_telling {
            let waits = Arc::clone(self);
            runtime.spawn_blocking(move || waits.tell_all());
        }
    }

    fn tell_all(&self) {
        loop {
            let now = {
                let mut slow = self.slow();
                let Some(now) = slow.untold() else {
                    slow.is_telling = false;
                    return;
                };
                now
            };
            (self.publish)(now);
        }
    }
}

/// Where the requests of one job say that they are slow. The default tells nobody.
#[derive(Clone, Default)]
pub(crate) struct HostedWaits(Option<Arc<Waits>>);

impl HostedWaits {
    pub(crate) fn new(publish: impl Fn(HostedWait) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(Waits {
            publish: Box::new(publish),
            slow: Mutex::default(),
        })))
    }

    /// Says that a request is slow until the answer to this is dropped. Call it in the runtime.
    pub(crate) fn slow(&self, waiting: Waiting) -> SlowRequest {
        SlowRequest(self.0.as_ref().map(|waits| {
            let runtime = Handle::current();
            let mut id = 0;
            waits.change(&runtime, |slow| {
                slow.ids += 1;
                id = slow.ids;
                slow.requests.push((id, waiting));
            });
            (Arc::clone(waits), runtime, id)
        }))
    }

    /// Does `request`, which starts to leave now, and says that it is slow if it takes that long.
    /// Nobody waits for its answer any more once `superseded` resolves. That ends the warning and
    /// not the request.
    pub(crate) async fn watch<T>(
        &self,
        waiting: Waiting,
        superseded: Option<Superseded<'_>>,
        request: impl Future<Output = T>,
    ) -> T {
        if self.0.is_none() {
            return request.await;
        }
        let mut request = pin!(request);
        let mut superseded = superseded.unwrap_or_else(|| Box::pin(pending()));
        let mut late = pin!(sleep(HOSTED_WARNING));
        let mut warning = None;
        let mut is_watched = true;
        poll_fn(|context| {
            if let Poll::Ready(answer) = request.as_mut().poll(context) {
                return Poll::Ready(answer);
            }
            if is_watched && superseded.as_mut().poll(context).is_ready() {
                is_watched = false;
                warning = None;
            }
            if is_watched && warning.is_none() && late.as_mut().poll(context).is_ready() {
                warning = Some(self.slow(waiting));
            }
            Poll::Pending
        })
        .await
    }
}

/// Resolves once nobody waits for an answer any more.
pub(crate) type Superseded<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// A request that takes long. The overlay stops saying so when this is dropped.
pub(crate) struct SlowRequest(Option<(Arc<Waits>, Handle, u64)>);

impl Drop for SlowRequest {
    fn drop(&mut self) {
        if let Some((waits, runtime, id)) = self.0.take() {
            waits.change(&runtime, |slow| slow.requests.retain(|(own, _)| *own != id));
        }
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    /// What one recording tells the overlay about its slow requests.
    #[derive(Clone)]
    pub(crate) struct Told {
        pub waits: HostedWaits,
        all: Arc<Mutex<Vec<HostedWait>>>,
    }

    impl Default for Told {
        fn default() -> Self {
            let all = Arc::<Mutex<Vec<_>>>::default();
            let tells = all.clone();
            let waits = HostedWaits::new(move |now| tells.lock().unwrap().push(now));
            Self { waits, all }
        }
    }

    impl Told {
        /// Everything it was told by now, in order. It has come from another thread by then, and the
        /// clock of a test need not move for that.
        pub(crate) fn all(&self) -> Vec<Vec<Waiting>> {
            let limit = std::time::Instant::now() + Duration::from_secs(10);
            while self.waits.0.as_ref().unwrap().slow().is_telling {
                assert!(std::time::Instant::now() < limit, "it is still told");
                std::thread::sleep(Duration::from_micros(200));
            }
            let all = self.all.lock().unwrap();
            let revisions: Vec<_> = all.iter().map(|now| now.revision).collect();
            assert_eq!(revisions, (1..=all.len() as u64).collect::<Vec<_>>());
            let kinds = |now: &HostedWait| {
                let speech = now.speech.map(Waiting::Speech);
                let corrections = [now.draft.map(Waiting::Draft), now.last.map(Waiting::Final)];
                speech.into_iter().chain(corrections.into_iter().flatten())
            };
            all.iter().map(|now| kinds(now).collect()).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::Told;
    use super::*;
    use crate::services::dictation::live::tests::harness::{run, settle};
    use std::sync::mpsc;
    use tokio::sync::oneshot;
    use tokio::time::advance;

    const GROQ: Waiting = Waiting::Speech(KeyProvider::Groq);
    const OPENAI: Waiting = Waiting::Speech(KeyProvider::OpenAi);
    const ALMOST: Duration = Duration::from_millis(9_999);
    const MOMENT: Duration = Duration::from_millis(1);

    fn correction(company: KeyProvider) -> SlowCorrection {
        SlowCorrection {
            company,
            activation: 7,
        }
    }

    /// Starts to watch a request that ends when the answer to this is used or dropped.
    fn sent(
        told: &Told,
        waiting: Waiting,
        superseded: Option<Superseded<'static>>,
    ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<bool>) {
        let (answer, answered) = oneshot::channel();
        let waits = told.waits.clone();
        let watched = async move { waits.watch(waiting, superseded, answered).await.is_ok() };
        (answer, tokio::spawn(watched))
    }

    async fn pass(time: Duration) {
        settle().await;
        advance(time).await;
        settle().await;
    }

    // Keep: ten seconds are the whole rule. An answer that comes before that says nothing, and one that
    // comes later takes the warning back.
    #[test]
    fn a_request_is_slow_after_exactly_ten_seconds_and_until_it_ends() {
        run(async {
            assert_eq!(
                (HOSTED_WARNING, HOSTED_TIMEOUT.as_secs()),
                (ALMOST + MOMENT, 30)
            );
            for end in ["answer", "failure", "drop"] {
                let told = Told::default();
                let (quick, done) = sent(&told, GROQ, None);
                pass(ALMOST).await;
                quick.send(()).unwrap();
                assert!(done.await.unwrap());
                pass(HOSTED_TIMEOUT).await;
                assert!(told.all().is_empty(), "{end}");

                let (slow, done) = sent(&told, GROQ, None);
                pass(ALMOST).await;
                assert!(told.all().is_empty(), "{end}");
                pass(MOMENT).await;
                assert_eq!(told.all(), [vec![GROQ]], "{end}");
                match end {
                    "answer" => slow.send(()).unwrap(),
                    "failure" => drop(slow),
                    _ => done.abort(),
                }
                assert_eq!(done.await.ok(), (end != "drop").then_some(end == "answer"));
                assert_eq!(told.all(), [vec![GROQ], vec![]], "{end}");
            }
        });
    }

    // Keep: pieces of one recording are sent at the same time, and to more than one company when it is
    // corrected as well. The end of one request says nothing about another.
    #[test]
    fn requests_that_overlap_keep_their_own_warnings() {
        run(async {
            let told = Told::default();
            let last = Waiting::Final(correction(KeyProvider::Groq));
            let draft = Waiting::Draft(correction(KeyProvider::Anthropic));
            let (first, _one) = sent(&told, GROQ, None);
            pass(Duration::from_secs(2)).await;
            let (second, _two) = sent(&told, GROQ, None);
            let (other, _three) = sent(&told, OPENAI, None);
            let (drafted, _four) = sent(&told, draft, None);
            pass(Duration::from_secs(8)).await;
            assert_eq!(told.all(), [vec![GROQ]]);
            pass(Duration::from_secs(2)).await;
            assert_eq!(told.all().last(), Some(&vec![GROQ, draft]));
            let known = told.all().len();
            first.send(()).unwrap();
            pass(MOMENT).await;
            assert_eq!(told.all().len(), known, "the second one is as slow");
            second.send(()).unwrap();
            pass(MOMENT).await;
            assert_eq!(told.all().last(), Some(&vec![OPENAI, draft]));
            let warning = told.waits.slow(last);
            assert_eq!(told.all().last(), Some(&vec![OPENAI, draft, last]));
            drop((other, drafted));
            pass(MOMENT).await;
            assert_eq!(told.all().last(), Some(&vec![last]));
            drop(warning);
            assert_eq!(told.all().last(), Some(&vec![]));
        });
    }

    // Keep: a draft that newer words overtook may still be answered. Nobody waits for that.
    #[test]
    fn a_superseded_request_goes_on_without_its_warning() {
        run(async {
            for late in [false, true] {
                let told = Told::default();
                let (newer, overtaken) = oneshot::channel::<()>();
                let superseded: Superseded<'static> =
                    Box::pin(async move { drop(overtaken.await) });
                let (answer, done) = sent(&told, GROQ, Some(superseded));
                if late {
                    pass(HOSTED_WARNING).await;
                    assert_eq!(told.all(), [vec![GROQ]]);
                }
                newer.send(()).unwrap();
                pass(HOSTED_WARNING).await;
                let expected = [vec![GROQ], vec![]];
                assert_eq!(told.all(), &expected[..if late { 2 } else { 0 }]);
                answer.send(()).unwrap();
                assert!(done.await.unwrap(), "the request was ended");
                assert_eq!(told.all().len(), if late { 2 } else { 0 });
            }
        });
    }

    // Keep: an overlay that does not answer must hold up neither a request nor its end, and it gets
    // only what counts once it listens again.
    #[test]
    fn a_stalled_overlay_holds_up_nothing_and_misses_only_what_is_over() {
        run(async {
            let (entered, telling) = mpsc::channel();
            let (go_on, waits) = mpsc::channel::<()>();
            let waits = Mutex::new(waits);
            let all = Arc::<Mutex<Vec<_>>>::default();
            let tells = all.clone();
            let own = HostedWaits::new(move |now| {
                entered.send(()).unwrap();
                let _ = waits.lock().unwrap().recv_timeout(Duration::from_secs(10));
                tells.lock().unwrap().push((now.revision, now.speech));
            });
            let first = own.slow(GROQ);
            telling.recv_timeout(Duration::from_secs(10)).unwrap();
            drop(first);
            for _ in 0..100 {
                drop(own.slow(OPENAI));
            }
            let _last = own.slow(OPENAI);
            assert!(all.lock().unwrap().is_empty(), "nobody waited for it");
            drop(go_on);
            telling.recv_timeout(Duration::from_secs(10)).unwrap();
            while own.0.as_ref().unwrap().slow().is_telling {
                std::thread::sleep(MOMENT);
            }
            let expected = [(1, Some(KeyProvider::Groq)), (2, Some(KeyProvider::OpenAi))];
            assert_eq!(*all.lock().unwrap(), expected);
        });
    }
}
