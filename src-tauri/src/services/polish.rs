//! The engine is frozen per dictation and may be revoked up to the commit fence.
mod hosted;
mod manager;
mod manifest;
pub(crate) use manager::{Action, Envelope, Polish, WeakPolish};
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
pub(crate) use tests::hosted::Fixture as HostedFixture;
#[cfg(test)]
mod trial;
mod wire;

use std::{
    borrow::Cow,
    future::{poll_fn, Future},
    ops::Range,
    sync::Arc,
    task::Poll,
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

use policy::Input;
use policy::Language;
pub(crate) const MAX_BYTES: usize = policy::MAX_BYTES;
use super::credentials::polish::Markers;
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

const LIMIT: Duration = Duration::from_secs(1);

#[derive(PartialEq, Eq)]
enum Status {
    Skipped,
    Cancelled,
    Timeout,
    Failed,
    // Only the offline scorer examines a refused proposal. Never deliver it.
    Refused(#[cfg(test)] String),
    Accepted,
}

struct Outcome<'a> {
    skipped: Vec<usize>,
    text: Option<Cow<'a, str>>,
    status: Status,
}

#[derive(Default)]
struct Cancellation(watch::Sender<bool>);

impl Cancellation {
    fn cancel(&self) {
        self.0.send_replace(true);
    }

    fn cancelled(&self) -> bool {
        *self.0.borrow()
    }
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
    pass(
        input,
        permit.map(|p| p.route),
        cancel,
        || access.permit(selection) == permit,
        async |route, body, _| send(route, body).await,
    )
    .await
}

async fn pass<'a>(
    input: &'a Input,
    route: Option<Route>,
    cancel: &Cancellation,
    live: impl Fn() -> bool,
    send: impl AsyncFnOnce(Route, Vec<u8>, Instant) -> Result<Vec<u8>, ()>,
) -> Outcome<'a> {
    let deadline = Instant::now() + LIMIT;
    let fallback = |status| {
        if cancel.cancelled() {
            Outcome {
                skipped: Vec::new(),
                text: None,
                status: Status::Cancelled,
            }
        } else {
            Outcome {
                skipped: Vec::new(),
                text: Some(Cow::Borrowed(input.text.as_str())),
                status,
            }
        }
    };
    if cancel.cancelled() {
        return fallback(Status::Cancelled);
    }
    let Some(route) = route else {
        return fallback(Status::Skipped);
    };
    if (route == Route::S1 && !matches!(input.language, Language::English)) || !input.eligible() {
        return fallback(Status::Skipped);
    }
    let Some(body) = wire::request(route, &input.text) else {
        return fallback(Status::Skipped);
    };

    // Only credential lookup may outlive the future. Dropping it also
    // drops any outstanding send or response read.
    let result = {
        let mut stop = cancel.0.subscribe();
        let mut cancelled = std::pin::pin!(stop.wait_for(|v| *v));
        let mut pending = std::pin::pin!(async {
            let bytes = send(route, body, deadline).await.ok()?;
            let edit = wire::reply(route, &bytes)?;
            Some(if let Some(skipped) = input.validate(&edit) {
                Outcome {
                    skipped,
                    text: Some(Cow::Owned(edit)),
                    status: Status::Accepted,
                }
            } else {
                fallback(Status::Refused(
                    #[cfg(test)]
                    edit,
                ))
            })
        });
        tokio::time::timeout_at(
            deadline,
            poll_fn(|cx| {
                if cancelled.as_mut().poll(cx).is_ready() || Instant::now() >= deadline || !live() {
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
        fallback(Status::Skipped)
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

pub(crate) struct Ready {
    route: Route,
    cancel: Cancellation,
    request: tokio::sync::Mutex<Backend>,
}

#[derive(Clone)]
pub(crate) struct Edit {
    skipped: Vec<usize>,
    text: String,
    ready: Arc<Ready>,
}

impl std::fmt::Debug for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Edit")
    }
}

impl Edit {
    pub(crate) fn skipped(&self) -> &[usize] {
        &self.skipped
    }
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
    pub(crate) fn into_live_text(self) -> Option<String> {
        (!self.ready.cancel.cancelled()).then_some(self.text)
    }
}

impl Ready {
    #[cfg(test)]
    pub(crate) fn new(send: impl Fn(Vec<u8>) -> Reply + Send + Sync + 'static) -> Arc<Self> {
        Self::with_route(Route::Onivo, send)
    }

    #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
    fn with_route(
        route: Route,
        send: impl Fn(Vec<u8>) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            route,
            cancel: Cancellation::default(),
            request: tokio::sync::Mutex::new(Backend::Local(Box::new(send))),
        })
    }

    fn hosted(sender: hosted::Sender) -> Arc<Self> {
        Arc::new(Self {
            route: Route::Hosted(sender.grant.model_id),
            cancel: Cancellation::default(),
            request: tokio::sync::Mutex::new(Backend::Hosted(sender)),
        })
    }

    pub(crate) fn revoke(&self) {
        self.cancel.cancel();
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    async fn run<'a>(&self, input: &'a Input) -> Outcome<'a> {
        self.run_for(input, &Dispatch::fixture()).await
    }

    async fn run_for<'a>(&self, input: &'a Input, job: &Dispatch<'_>) -> Outcome<'a> {
        let Ok(request) = self.request.try_lock() else {
            return Outcome {
                skipped: Vec::new(),
                text: Some(Cow::Borrowed(&input.text)),
                status: Status::Skipped,
            };
        };
        pass(
            input,
            Some(self.route),
            &self.cancel,
            || (job.fence)(&|| true),
            async |_, body, deadline| match &*request {
                #[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
                Backend::Local(send) => send(body).await,
                Backend::Hosted(sender) => sender.send(self, job, deadline, body).await,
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

    pub(crate) async fn correct_for(
        self: &Arc<Self>,
        text: &str,
        protected: Vec<Range<usize>>,
        hint: Option<&str>,
        job: Dispatch<'_>,
    ) -> Option<Edit> {
        if text.len() > policy::MAX_BYTES || self.cancel.cancelled() {
            return None;
        }
        let language = match hint.map(|s| s.split('-').next().unwrap_or_default()) {
            None => Language::Mixed,
            Some(s) if s.eq_ignore_ascii_case("en") => Language::English,
            Some(s) if s.eq_ignore_ascii_case("es") => Language::Spanish,
            _ => Language::Unsupported,
        };
        let input = Input {
            text: text.to_owned(),
            protected,
            partial: false,
            language,
        };
        let outcome = self.run_for(&input, &job).await;
        match (outcome.status, outcome.text) {
            (Status::Accepted, Some(Cow::Owned(edit))) if edit != text => Some(Edit {
                skipped: outcome.skipped,
                text: edit,
                ready: self.clone(),
            }),
            _ => None,
        }
    }
}
