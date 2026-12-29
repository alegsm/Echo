//! The engine is frozen per dictation and may be revoked up to the commit fence.
mod hosted;
mod instructions;
pub(crate) use instructions::{custom_capacity, custom_size, preview, Instructions, PromptPreview};
mod manager;
mod manifest;
pub(crate) use manager::{Action, Envelope, LiveConsent, Polish, WeakPolish};
pub(crate) use manifest::ModelId;
#[cfg(test)]
mod cases;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod files;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod owner;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use owner::run_if_owner;
mod policy;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod process;
mod selection;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::hosted::{Fixture as HostedFixture, HostedReply};
#[cfg(test)]
mod trial;
mod wire;

use std::{
    borrow::Cow,
    future::{poll_fn, Future},
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
    task::Poll,
};
use tokio::{sync::watch, time::Instant};

use policy::Input;
pub(crate) use policy::{words, Language, Skip, MIN_WORDS};
/// The longest text a local model takes at once, in bytes.
pub(crate) const MAX_BYTES: usize = selection::LOCAL.text;
use super::credentials::polish::Markers;
use super::dictation::hosted_wait::Superseded;
use super::dictation::usage::{Correcting, RecordingUsage};
use crate::storage::CorrectionPurpose;
// Only a local model needs it here.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use crate::storage::CorrectionReport;
#[cfg(test)]
use selection::experiment::{Access, Selection};
use selection::Route;
pub(crate) use selection::{Grant, HostedModel};

pub(crate) struct Dispatch<'a> {
    pub markers: Option<Markers>,
    pub fence: &'a (dyn Fn(&dyn Fn() -> bool) -> bool + Sync),
}

#[cfg(test)]
impl Dispatch<'_> {
    pub fn fixture() -> Self {
        Self {
            markers: None,
            fence: &|check| check(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Skipped(Skip),
    Revoked,
    Malformed,
    /// The provider says that the reply stopped at the output cap.
    Cut,
    /// The reply does not hold the text of every Replacement, in order.
    ReplacementChanged,
    ResponseFraming,
    WatchFailed,
    Cancelled,
    Timeout,
    Failed,
    Accepted,
    Unchanged,
}

struct Outcome<'a> {
    text: Option<Cow<'a, str>>,
    status: Status,
}

/// The body of a reply, and the attempt in the usage of the recording that brought it, if that is
/// measured.
struct Answer {
    body: Vec<u8>,
    attempt: Option<Correcting>,
}

#[cfg(test)]
impl From<Vec<u8>> for Answer {
    fn from(body: Vec<u8>) -> Self {
        Self {
            body,
            attempt: None,
        }
    }
}

#[derive(Default)]
struct Cancellation(watch::Sender<bool>);

impl Cancellation {
    /// Answers whether this call is the one that ended it.
    fn cancel(&self) -> bool {
        !self.0.send_replace(true)
    }

    fn cancelled(&self) -> bool {
        *self.0.borrow()
    }
}

/// Changes each time something that was taken is free again.
type Vacancy = watch::Receiver<()>;

struct Freed(watch::Sender<()>);

impl Drop for Freed {
    fn drop(&mut self) {
        self.0.send_replace(());
    }
}

/// What only one correction may have at a time. The fields are dropped in this order, so whoever
/// hears that it is free can take it.
struct Held<T> {
    held: T,
    _freed: Freed,
}

/// Tries once and never queues. The vacancy is watched from before the try, so a release right after
/// it is not missed.
fn hold<T>(
    freed: &watch::Sender<()>,
    take: impl FnOnce() -> Option<T>,
) -> Result<Held<T>, Vacancy> {
    let vacancy = freed.subscribe();
    let held = take().ok_or(vacancy)?;
    let _freed = Freed(freed.clone());
    Ok(Held { held, _freed })
}

#[cfg(test)]
async fn correct<'a>(
    input: &'a Input,
    selection: &Selection,
    access: &Access,
    cancel: &Cancellation,
    send: impl AsyncFnOnce(Route, Vec<u8>) -> Result<Vec<u8>, ()>,
) -> Outcome<'a> {
    let permit = access.permit(selection);
    let route = permit.map(|p| p.route);
    pass(
        input,
        route,
        Instant::now() + route.unwrap_or(Route::Onivo).limits().time,
        cancel,
        || access.permit(selection) == permit,
        async |route, body, _| {
            let body = send(route, body).await;
            body.map(Answer::from).map_err(|()| Status::Failed)
        },
    )
    .await
}

#[cfg(test)]
async fn pass<'a>(
    input: &'a Input,
    route: Option<Route>,
    deadline: Instant,
    cancel: &Cancellation,
    live: impl Fn() -> bool,
    send: impl AsyncFnOnce(Route, Vec<u8>, Instant) -> Result<Answer, Status>,
) -> Outcome<'a> {
    admitted_pass(input, route, deadline, cancel, (&live, &live), send).await
}

/// `start` is asked once, right before `send` first runs and only if nothing else keeps it from
/// running. `live` is asked every time after that.
async fn admitted_pass<'a>(
    input: &'a Input,
    route: Option<Route>,
    deadline: Instant,
    cancel: &Cancellation,
    (start, live): (impl Fn() -> bool, impl Fn() -> bool),
    send: impl AsyncFnOnce(Route, Vec<u8>, Instant) -> Result<Answer, Status>,
) -> Outcome<'a> {
    let fallback = |status| {
        if cancel.cancelled() {
            Outcome {
                text: None,
                status: Status::Cancelled,
            }
        } else {
            Outcome {
                text: Some(Cow::Borrowed(input.text.as_str())),
                status,
            }
        }
    };
    if cancel.cancelled() {
        return fallback(Status::Cancelled);
    }
    let Some(route) = route else {
        return fallback(Status::Skipped(Skip::Inactive));
    };
    if !instructions::supports(route, input.language) {
        return fallback(Status::Skipped(Skip::UnsupportedLanguage));
    }
    if let Err(reason) = input.eligible(route.limits().text) {
        return fallback(Status::Skipped(reason));
    }
    let Some(body) = wire::request(route, &input.text, input.language, &input.instructions) else {
        return fallback(Status::Skipped(Skip::RequestBudget));
    };

    // Only credential lookup may outlive the future. Dropping it also
    // drops any outstanding send or response read.
    let result = {
        let mut stop = cancel.0.subscribe();
        let mut cancelled = std::pin::pin!(stop.wait_for(|v| *v));
        let mut pending = std::pin::pin!(async {
            let Answer { body, attempt } = match send(route, body, deadline).await {
                Ok(answer) => answer,
                Err(status) => return Some(fallback(status)),
            };
            let (edit, reported) = wire::reply(route, &body);
            let edit = edit.and_then(|edit| {
                if route == Route::Onivo
                    && wire::response_frames(&edit) > wire::response_frames(&input.text)
                {
                    return Err(Status::ResponseFraming);
                }
                if matches!(route, Route::Hosted(_)) && !input.replacements_kept(&edit) {
                    return Err(Status::ReplacementChanged);
                }
                Ok(edit)
            });
            // Whatever ends the permission or the wait from here on, the provider has answered.
            if let Some(attempt) = attempt {
                let outcome = if edit.is_ok() { "succeeded" } else { "failed" };
                attempt.settle(outcome, reported);
            }
            Some(match edit {
                Ok(edit) => Outcome {
                    text: Some(Cow::Owned(edit)),
                    status: Status::Accepted,
                },
                Err(status) => fallback(status),
            })
        });
        let mut started = false;
        let mut permitted = || {
            if started {
                return live();
            }
            started = true;
            start()
        };
        tokio::time::timeout_at(
            deadline,
            poll_fn(|cx| {
                if cancelled.as_mut().poll(cx).is_ready()
                    || Instant::now() >= deadline
                    || !permitted()
                {
                    return Poll::Ready(None);
                }
                pending.as_mut().poll(cx)
            }),
        )
        .await
    };
    if cancel.cancelled() {
        fallback(Status::Cancelled)
    } else if result.is_err() || Instant::now() >= deadline {
        fallback(Status::Timeout)
    } else if !live() {
        fallback(Status::Revoked)
    } else {
        result
            .ok()
            .flatten()
            .unwrap_or_else(|| fallback(Status::Failed))
    }
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
type Reply = std::pin::Pin<Box<dyn Future<Output = Result<Vec<u8>, ()>> + Send>>;
enum Backend {
    #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
    Local(Box<dyn Fn(Vec<u8>) -> Reply + Send + Sync>),
    Hosted(hosted::Sender),
}

/// One Use of a hosted model. It never changes, so a recording that keeps its model keeps this too.
#[derive(Clone, Copy)]
struct Activation {
    /// Its place in the order of activations. It names no key, model or grant, so the overlay may
    /// know it.
    serial: u64,
    /// Whether the user also allowed the drafts of a recording, and not only its final text.
    drafts: bool,
}

pub(crate) struct Ready {
    route: Route,
    activation: Option<Activation>,
    cancel: Cancellation,
    request: tokio::sync::Mutex<Backend>,
    /// Told when `request` is free again.
    freed: watch::Sender<()>,
}

/// The model and the instructions that one recording keeps from its start, also through a retry or a
/// recovery. It lives in memory only.
#[derive(Clone)]
pub(crate) struct Correction {
    pub ready: Arc<Ready>,
    pub instructions: Instructions,
}

impl std::fmt::Debug for Correction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Correction")
    }
}

impl Correction {
    /// What a recording that starts now may use. While AI Correction is off, this reads no
    /// preferences and waits for nothing.
    pub(crate) fn at_start(
        polish: &Polish,
        preferences: impl FnOnce() -> Option<Instructions>,
    ) -> Option<Self> {
        let ready = polish.ready()?;
        let instructions = preferences()?;
        // The model can be switched off while the preferences are read.
        (!ready.revoked()).then_some(Self {
            ready,
            instructions,
        })
    }

    pub(crate) fn is_local(&self) -> bool {
        self.ready.route.local().is_some()
    }

    pub(crate) fn local(&self) -> Option<Local> {
        self.is_local()
            .then(|| Local(self.ready.clone(), self.instructions.clone()))
    }

    /// `ready` on Low, which is what a new installation starts with.
    #[cfg(test)]
    pub(crate) fn fixture(ready: Arc<Ready>) -> Self {
        Self {
            ready,
            instructions: Instructions::Low,
        }
    }
}

/// What the user is told when a hosted correction gave their text back for a reason of Echo's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Notice {
    Timeout,
    Skipped,
}

#[derive(Clone)]
pub(crate) struct Edit {
    text: String,
    ready: Arc<Ready>,
}

impl std::fmt::Debug for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Edit")
    }
}

impl Edit {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
    pub(crate) fn into_live_text(self) -> Option<String> {
        (!self.ready.cancel.cancelled()).then_some(self.text)
    }
}

/// A preview can only be planned with a frozen local route.
#[derive(Clone)]
pub(crate) struct Local(Arc<Ready>, Instructions);

/// Where a request to a local model is noted, and what it is for.
#[derive(Clone, Copy)]
pub(crate) struct Measured<'a> {
    pub usage: &'a RecordingUsage,
    /// When the release stops waiting, for a part of the final text. A draft has no release yet and
    /// keeps only the limit of its own request, also when the recording ends meanwhile.
    pub release: Option<Instant>,
}

impl Local {
    pub(crate) fn revoked(&self) -> bool {
        self.0.cancel.cancelled()
    }

    pub(crate) fn subscription(&self) -> watch::Receiver<bool> {
        self.0.cancel.0.subscribe()
    }

    pub(crate) fn fits(&self, text: &str, language: Language) -> bool {
        // Let the pass report unsupported languages without serializing them.
        text.len() <= self.0.route.limits().text
            && (!instructions::supports(self.0.route, language)
                || wire::request(self.0.route, text, language, &self.1).is_some())
    }

    pub(crate) fn edit(&self, text: String) -> Edit {
        Edit {
            text,
            ready: self.0.clone(),
        }
    }

    pub(crate) async fn evaluate(
        &self,
        text: &str,
        writes: Vec<Range<usize>>,
        language: Language,
        fence: &(dyn Fn(&dyn Fn() -> bool) -> bool + Sync),
        measured: Measured<'_>,
    ) -> (Option<String>, Report) {
        let mut evaluation = Evaluation::new(Some(&self.0), None);
        evaluation.local = Some(measured);
        let edit = self
            .0
            .evaluate_for(
                text,
                writes,
                language,
                &self.1,
                Dispatch {
                    markers: None,
                    fence,
                },
                &mut evaluation,
            )
            .await;
        (
            edit.map(|e| e.text),
            Report(evaluation.status, evaluation.stage),
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Report(Status, Stage);

impl Report {
    pub(crate) fn aborted(self) -> bool {
        self.0 == Status::Cancelled
    }

    pub(crate) fn busy(self) -> bool {
        self.0 == Status::Skipped(Skip::Busy)
    }
}

impl Ready {
    #[cfg(test)]
    pub(crate) fn new(send: impl Fn(Vec<u8>) -> Reply + Send + Sync + 'static) -> Arc<Self> {
        Self::with_route(Route::Onivo, send)
    }

    #[cfg(test)]
    pub(crate) fn s1_fixture(send: impl Fn(Vec<u8>) -> Reply + Send + Sync + 'static) -> Arc<Self> {
        Self::with_route(Route::S1, send)
    }

    #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
    fn with_route(
        route: Route,
        send: impl Fn(Vec<u8>) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            route,
            activation: None,
            cancel: Cancellation::default(),
            request: tokio::sync::Mutex::new(Backend::Local(Box::new(send))),
            freed: Default::default(),
        })
    }

    fn hosted(sender: hosted::Sender, activation: Activation) -> Arc<Self> {
        Arc::new(Self {
            route: Route::Hosted(sender.grant.model_id),
            activation: Some(activation),
            cancel: Cancellation::default(),
            request: tokio::sync::Mutex::new(Backend::Hosted(sender)),
            freed: Default::default(),
        })
    }

    pub(crate) fn revoke(&self) {
        self.cancel.cancel();
    }

    pub(crate) fn revoked(&self) -> bool {
        self.cancel.cancelled()
    }

    /// Resolves once the permission is over.
    pub(crate) async fn ended(&self) {
        let _ = self.cancel.0.subscribe().wait_for(|over| *over).await;
    }

    /// The longest text it takes, in bytes.
    pub(crate) fn text_limit(&self) -> usize {
        self.route.limits().text
    }

    pub(crate) fn activation(&self) -> Option<u64> {
        self.activation.map(|activation| activation.serial)
    }

    /// Whether the user allowed a hosted model to get drafts.
    pub(crate) fn gets_drafts(&self) -> bool {
        self.activation.is_some_and(|activation| activation.drafts)
    }

    /// Whether the permission of a hosted model covers a text for `purpose`.
    fn covers(&self, purpose: CorrectionPurpose) -> bool {
        purpose == CorrectionPurpose::Final || self.gets_drafts()
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    async fn run<'a>(&self, input: &'a Input) -> Outcome<'a> {
        let deadline = Instant::now() + self.route.limits().time;
        self.run_for(
            input,
            deadline,
            &Dispatch::fixture(),
            &mut Evaluation::new(Some(self), None),
        )
        .await
    }

    async fn run_for<'a>(
        &self,
        input: &'a Input,
        deadline: Instant,
        job: &Dispatch<'_>,
        evaluation: &mut Evaluation<'_>,
    ) -> Outcome<'a> {
        let request = match hold(&self.freed, || self.request.try_lock().ok()) {
            Ok(request) => request,
            Err(vacancy) => {
                evaluation.vacancy = Some(vacancy);
                return Outcome {
                    text: Some(Cow::Borrowed(&input.text)),
                    status: Status::Skipped(Skip::Busy),
                };
            }
        };
        let local = evaluation.local_request(deadline);
        let noted = Mutex::new(None);
        let start = || {
            (job.fence)(&|| {
                if let (Some(note), Ok(mut noted)) = (&local, noted.lock()) {
                    *noted = Some(note());
                }
                true
            })
        };
        admitted_pass(
            input,
            Some(self.route),
            deadline,
            &self.cancel,
            (start, || (job.fence)(&|| true)),
            async |_, body, deadline| match &*request.held {
                #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
                Backend::Local(send) => {
                    evaluation.stage = Stage::TransportInvoked;
                    let attempt = noted.lock().ok().and_then(|mut noted| noted.take());
                    match send(body).await {
                        Ok(body) => Ok(Answer { body, attempt }),
                        Err(()) => {
                            if let Some(attempt) = attempt {
                                attempt.settle("failed", CorrectionReport::default());
                            }
                            Err(Status::Failed)
                        }
                    }
                }
                Backend::Hosted(sender) => sender.send(self, job, deadline, body, evaluation).await,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn correct(
        self: &Arc<Self>,
        text: &str,
        protected: Vec<Range<usize>>,
        hint: Option<&str>,
    ) -> Option<Edit> {
        self.correct_for(text, protected, hint, Dispatch::fixture())
            .await
    }

    #[cfg(test)]
    pub(crate) async fn correct_for(
        self: &Arc<Self>,
        text: &str,
        protected: Vec<Range<usize>>,
        hint: Option<&str>,
        job: Dispatch<'_>,
    ) -> Option<Edit> {
        self.evaluate_for(
            text,
            protected,
            Language::from_hint(hint),
            &Instructions::Low,
            job,
            &mut Evaluation::new(Some(self), None),
        )
        .await
    }

    pub(crate) async fn evaluate_for(
        self: &Arc<Self>,
        text: &str,
        protected: Vec<Range<usize>>,
        language: Language,
        instructions: &Instructions,
        job: Dispatch<'_>,
        evaluation: &mut Evaluation<'_>,
    ) -> Option<Edit> {
        let limits = self.route.limits();
        // One limit for the checks, the key, the request and the reply together.
        let deadline = Instant::now() + limits.time;
        if self.cancel.cancelled() {
            evaluation.status = Status::Revoked;
            return None;
        }
        // Before the slot, so a draft that nobody allowed cannot keep the final text from it.
        if !self.covers(evaluation.purpose) {
            evaluation.skip(Skip::Inactive);
            return None;
        }
        if text.len() > limits.text {
            evaluation.skip(Skip::TooLong);
            return None;
        }
        let input = Input {
            text: text.to_owned(),
            instructions: instructions.clone(),
            protected,
            partial: false,
            language,
        };
        let outcome = self.run_for(&input, deadline, &job, evaluation).await;
        evaluation.status = if self.cancel.cancelled() {
            Status::Revoked
        } else if outcome.status == Status::Revoked && !(job.fence)(&|| true) {
            // The job can lose its fence inside a poll, before the outer
            // cancellation watcher gets another turn.
            Status::Cancelled
        } else {
            outcome.status
        };
        match (&evaluation.status, outcome.text) {
            (Status::Accepted, Some(Cow::Owned(edit))) if edit != text => Some(Edit {
                text: edit,
                ready: self.clone(),
            }),
            (Status::Accepted, _) => {
                evaluation.status = Status::Unchanged;
                None
            }
            _ => None,
        }
    }
}

pub(crate) struct Diagnostics {
    runtime: super::runtime::EchoRuntime,
    #[cfg(test)]
    records: Option<Records>,
}

impl Diagnostics {
    pub(crate) fn new(
        runtime: super::runtime::EchoRuntime,
        #[cfg(test)] records: Option<Records>,
    ) -> Self {
        Self {
            runtime,
            #[cfg(test)]
            records,
        }
    }
}

/// Why a hosted request brought no answer to read. The Debug log prints these words and nothing
/// the provider sent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Http400,
    Http401,
    Http403,
    Http404,
    Http429,
    Http5xx,
    /// Every other status except 200, redirects included.
    HttpOther,
    /// No HTTP answer came, or its body broke off.
    Transport,
    ReplyTooLarge,
}

impl Refusal {
    fn reason(self) -> &'static str {
        match self {
            Self::Http400 => "http_400",
            Self::Http401 => "http_401",
            Self::Http403 => "http_403",
            Self::Http404 => "http_404",
            Self::Http429 => "http_429",
            Self::Http5xx => "http_5xx",
            Self::HttpOther => "http_other",
            Self::Transport => "transport",
            Self::ReplyTooLarge => "reply_too_large",
        }
    }
}

#[derive(Clone, Copy)]
enum Stage {
    NotStarted,
    BackendAttempted,
    TransportInvoked,
    /// The hosted request failed. It lives here because a revocation replaces the status.
    Refused(Refusal),
    /// The same, and this answer is what ended the permission.
    Denied(Refusal),
}

/// Owned by final release. A dropped pass leaves the default cancelled outcome.
/// This guard never receives transcript, request or response bytes in production.
pub(crate) struct Evaluation<'a> {
    diagnostics: Option<&'a Diagnostics>,
    /// What a hosted model is asked for, measured or not. Its permission must cover that.
    purpose: CorrectionPurpose,
    /// Where the request to a hosted model is noted.
    usage: Option<&'a RecordingUsage>,
    /// Where one request to a local model is noted, and what it is for.
    local: Option<Measured<'a>>,
    route: Option<Route>,
    stage: Stage,
    status: Status,
    response_framing: bool,
    start: std::time::Instant,
    /// Gets the moment at which a request to a hosted model starts, whatever comes of it.
    invoked: Option<&'a OnceLock<Instant>>,
    /// Ends the warning that the request is slow, and not the request.
    superseded: Option<Superseded<'a>>,
    /// Set when something was taken, for that alone.
    vacancy: Option<Vacancy>,
}

impl<'a> Evaluation<'a> {
    pub(crate) fn new(ready: Option<&Ready>, diagnostics: Option<&'a Diagnostics>) -> Self {
        Self {
            diagnostics,
            purpose: CorrectionPurpose::Final,
            usage: None,
            local: None,
            route: ready.map(|r| r.route),
            stage: Stage::NotStarted,
            status: Status::Cancelled,
            response_framing: false,
            start: std::time::Instant::now(),
            invoked: None,
            superseded: None,
            vacancy: None,
        }
    }

    /// Notes the request in `usage` if a hosted model is asked. The requests to a local model are
    /// noted one by one in `Local::evaluate`.
    pub(crate) fn measure(&mut self, usage: &'a RecordingUsage) {
        self.usage = Some(usage);
    }

    /// Asks a hosted model to correct a draft. That gives no permission for one.
    pub(crate) fn preview(&mut self) {
        self.purpose = CorrectionPurpose::Preview;
    }

    /// Sets `invoked` in the same step that notes the request to a hosted model. It stays empty when
    /// nothing was sent.
    pub(crate) fn time(&mut self, invoked: &'a OnceLock<Instant>) {
        self.invoked = Some(invoked);
    }

    /// Nobody waits for the answer any more once `superseded` resolves. The request goes on, and the
    /// overlay no longer says that it is slow.
    pub(crate) fn warn_until(&mut self, superseded: impl Future<Output = ()> + Send + 'a) {
        self.superseded = Some(Box::pin(superseded));
    }

    /// What to wait for before another try, if the correction found something taken.
    pub(crate) fn vacancy(&mut self) -> Option<Vacancy> {
        self.vacancy.take()
    }

    /// Whether the model gave a valid answer that is the same text.
    pub(crate) fn unchanged(&self) -> bool {
        self.status == Status::Unchanged
    }

    /// Takes the valid answer to the draft that has exactly this text. Nothing is sent for it.
    pub(crate) fn reuse(&mut self, is_changed: bool) {
        self.status = if is_changed {
            Status::Accepted
        } else {
            Status::Unchanged
        };
    }

    /// What notes the request to a local model, for the moment it is permitted to start. The request
    /// has until `deadline`, or less when the release ends first.
    fn local_request(&self, deadline: Instant) -> Option<impl Fn() -> Correcting + 'a> {
        let Measured { usage, release } = self.local?;
        let model = self.route?.local()?;
        let (purpose, deadline) = match release {
            None => (CorrectionPurpose::Preview, deadline),
            Some(release) => (CorrectionPurpose::Final, deadline.min(release)),
        };
        Some(move || usage.correcting_locally(model, purpose, deadline))
    }

    pub(crate) fn skip(&mut self, reason: Skip) {
        self.status = Status::Skipped(reason);
    }

    pub(crate) fn include(&mut self, Report(status, stage): Report) {
        self.response_framing |= status == Status::ResponseFraming;
        if matches!(stage, Stage::TransportInvoked) {
            self.stage = stage;
        }
        if !matches!(self.status, Status::Accepted)
            && (!matches!(status, Status::Skipped(_)) || matches!(self.status, Status::Skipped(_)))
        {
            self.status = status;
        }
    }

    pub(crate) fn revoked(&mut self) {
        self.status = Status::Revoked;
    }

    pub(crate) fn timed_out(&mut self) {
        self.include(Report(Status::Timeout, Stage::TransportInvoked));
    }

    pub(crate) fn watch_failed(&mut self) {
        self.status = Status::WatchFailed;
    }

    /// Only a permitted hosted model that ran out of time or was not asked gives one. It does not
    /// depend on the Debug log.
    pub(crate) fn notice(&self) -> Option<Notice> {
        match (self.route?, self.status) {
            (Route::Hosted(_), Status::Timeout) => Some(Notice::Timeout),
            (Route::Hosted(_), Status::Skipped(reason)) if reason != Skip::Inactive => {
                Some(Notice::Skipped)
            }
            _ => None,
        }
    }
}

impl Drop for Evaluation<'_> {
    fn drop(&mut self) {
        let Some(diagnostics) = self.diagnostics.filter(|d| d.runtime.detailed_logging()) else {
            return;
        };
        let route = match self.route {
            None => "none",
            Some(Route::Onivo) => "onivo",
            Some(Route::S1) => "s1",
            Some(Route::Hosted(HostedModel::Gpt)) => "hosted model=gpt",
            Some(Route::Hosted(HostedModel::Haiku)) => "hosted model=haiku",
            Some(Route::Hosted(HostedModel::Luna)) => "hosted model=luna",
        };
        let stage = match self.stage {
            Stage::NotStarted => "not_started",
            Stage::BackendAttempted => "backend_attempted",
            Stage::TransportInvoked | Stage::Refused(_) | Stage::Denied(_) => "transport_invoked",
        };
        let (outcome, reason) = match self.status {
            Status::Accepted => ("accepted", "none"),
            Status::Unchanged => ("unchanged", "none"),
            Status::Cancelled => ("cancelled", "none"),
            Status::Timeout => ("timeout", "none"),
            Status::Revoked => match self.stage {
                Stage::Denied(refusal) => ("revoked", refusal.reason()),
                _ => ("revoked", "none"),
            },
            Status::Failed => match self.stage {
                Stage::Refused(refusal) => ("failed", refusal.reason()),
                _ => ("failed", "backend"),
            },
            Status::WatchFailed => ("failed", "watch"),
            Status::Malformed => ("failed", "malformed_reply"),
            Status::Cut => ("failed", "reply_cut"),
            Status::ReplacementChanged => ("failed", "replacement_changed"),
            Status::ResponseFraming => ("failed", "response_framing"),
            Status::Skipped(reason) => (
                "skipped",
                match reason {
                    Skip::Inactive => "inactive",
                    Skip::Busy => "busy",
                    Skip::MissingSpeech => "missing_speech",
                    Skip::Partial => "partial",
                    Skip::Gaps => "gaps",
                    Skip::ProtectionUnavailable => "protection_unavailable",
                    Skip::UnsupportedLanguage => "unsupported_language",
                    Skip::TooLong => "too_long",
                    Skip::Controls => "controls",
                    Skip::TooShort => "too_short",
                    Skip::InvalidRange => "invalid_range",
                    Skip::RequestBudget => "request_budget",
                },
            ),
        };
        let reason = if self.response_framing
            && !matches!(self.status, Status::Cancelled | Status::Revoked)
        {
            "response_framing"
        } else {
            reason
        };
        let elapsed_ms = self.start.elapsed().as_millis().min(u32::MAX as u128);
        let line = format!("polish route={route} stage={stage} outcome={outcome} reason={reason} elapsed_ms={elapsed_ms}");
        diagnostics.write(line);
    }
}

impl Diagnostics {
    fn write(&self, line: String) {
        #[cfg(test)]
        if let Some(records) = &self.records {
            records.0.lock().unwrap().push(line);
            return;
        }
        log::info!("{line}");
    }
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct Records(Arc<std::sync::Mutex<Vec<String>>>);

#[cfg(test)]
impl Records {
    /// A hosted `route` names its model too, as in "hosted model=luna". Alone, "hosted" stands for
    /// GPT-OSS 20B, the only hosted model of the recovery test.
    pub(crate) fn expect(&self, route: &str, stage: &str, outcome: &str, reason: &str) {
        let route = match route {
            "hosted" => "hosted model=gpt",
            route => route,
        };
        let records = self.0.lock().unwrap();
        assert_eq!(records.len(), 1);
        let (fields, millis) = records[0].split_once(" elapsed_ms=").unwrap();
        assert_eq!(
            fields,
            format!("polish route={route} stage={stage} outcome={outcome} reason={reason}")
        );
        assert!(millis.parse::<u32>().is_ok());
    }
    pub(crate) fn expect_empty(&self) {
        assert!(self.0.lock().unwrap().is_empty());
    }
}
