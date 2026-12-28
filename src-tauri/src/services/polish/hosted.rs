//! An activation contains no key. Only the future that waits for a correction owns its send.
use super::{
    hold,
    selection::{Route, HOSTED},
    wire, Answer, Dispatch, Evaluation, Grant, Held, HostedModel, Instructions, Language, Ready,
    Refusal, Skip, Stage, Status, Vacancy,
};
use crate::services::credentials::polish::{Presence, Reader, ResolvedKey};
use crate::services::dictation::hosted_wait::{SlowCorrection, Waiting};
use crate::storage::{CorrectionPurpose, CorrectionReport};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Client, Request, StatusCode,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

#[cfg(test)]
type Response = Result<(StatusCode, Vec<bytes::Bytes>), ()>;
#[cfg(test)]
type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;
#[cfg(test)]
pub(crate) type SendRequest = Arc<dyn Fn(Request) -> Pending + Send + Sync>;
#[cfg(test)]
pub(super) type Mock = Arc<std::sync::OnceLock<SendRequest>>;

/// The mock chunk that stands for a connection lost while Echo reads the body.
#[cfg(test)]
pub(super) const BROKEN: &[u8] = b"private-fixture: the connection broke";

/// The mock chunk that never comes, while the connection stays open.
#[cfg(test)]
pub(super) const STALLED: &[u8] = b"private-fixture: the body stalled";

/// How long a key check waits for the provider. Nobody's text depends on it, so it may take
/// longer than a correction.
const CHECK_LIMIT: Duration = Duration::from_secs(15);

pub(super) struct Transport {
    client: Client,
    #[cfg(test)]
    mock: Mock,
}

impl Transport {
    pub fn new(#[cfg(test)] mock: Mock) -> Result<Self, &'static str> {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .map_err(|_| "io_failed")?;
        Ok(Self {
            client,
            #[cfg(test)]
            mock,
        })
    }

    fn request(&self, model: HostedModel, key: &str, body: Vec<u8>) -> Result<Request, ()> {
        let (url, header, mut value) = match model {
            HostedModel::Gpt => (
                "https://api.groq.com/openai/v1/chat/completions",
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| ())?,
            ),
            HostedModel::Haiku => (
                "https://api.anthropic.com/v1/messages",
                reqwest::header::HeaderName::from_static("x-api-key"),
                HeaderValue::from_str(key).map_err(|_| ())?,
            ),
            HostedModel::Luna => (
                "https://api.openai.com/v1/responses",
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| ())?,
            ),
        };
        value.set_sensitive(true);
        let mut post = self
            .client
            .post(url)
            .header(header, value)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if model == HostedModel::Haiku {
            post = post.header("anthropic-version", "2026-10-21");
        }
        post.build().map_err(|_| ())
    }

    #[cfg(not(test))]
    async fn execute(&self, request: Request) -> Result<(StatusCode, impl wire::Reader), ()> {
        let response = self.client.execute(request).await.map_err(|_| ())?;
        Ok((response.status(), response))
    }

    #[cfg(test)]
    async fn execute(&self, request: Request) -> Result<(StatusCode, impl wire::Reader), ()> {
        struct Chunks(std::vec::IntoIter<bytes::Bytes>);
        impl wire::Reader for Chunks {
            async fn chunk(&mut self) -> Result<Option<bytes::Bytes>, ()> {
                match self.0.next() {
                    Some(chunk) if chunk == BROKEN => Err(()),
                    Some(chunk) if chunk == STALLED => std::future::pending().await,
                    chunk => Ok(chunk),
                }
            }
        }
        let (status, chunks) = self.mock.get().ok_or(())?(request).await?;
        Ok((status, Chunks(chunks.into_iter())))
    }
}

/// Sends one fixed sentence to `model` and answers whether the provider let this key use it.
/// `None` means the provider did not answer that. `check_limited` means the provider refused the
/// request for a limit or a billing problem of the account, which also says nothing about the key.
/// Nothing from the user is sent, and nothing is sent again.
pub(super) async fn check_key(
    transport: Transport,
    model: HostedModel,
    key: &ResolvedKey,
) -> Result<Option<bool>, &'static str> {
    let status = async {
        let body = wire::request(
            Route::Hosted(model),
            "This is a test.",
            Language::English,
            &Instructions::Low,
        )?;
        let request = transport.request(model, key.as_str(), body).ok()?;
        let answer = tokio::time::timeout(CHECK_LIMIT, transport.execute(request)).await;
        Some(answer.ok()?.ok()?.0)
    };
    match status.await {
        Some(StatusCode::OK) => Ok(Some(true)),
        Some(status) if refuses_key(model, status) => Ok(Some(false)),
        Some(StatusCode::TOO_MANY_REQUESTS) => Err("check_limited"),
        // Of the three providers, only Anthropic documents a 402. It means a billing problem.
        Some(StatusCode::PAYMENT_REQUIRED) if model == HostedModel::Haiku => Err("check_limited"),
        _ => Ok(None),
    }
}

/// Whether `status` means that this key may not use `model`. A correction and a key check both end
/// the permission for exactly these answers.
fn refuses_key(model: HostedModel, status: StatusCode) -> bool {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => true,
        // OpenAI documents 404 as "model not found". Anthropic says a 404 can also mean that the
        // key has no access to the model. Groq documents 403 for that, so its 404 says nothing
        // about the key.
        StatusCode::NOT_FOUND => matches!(model, HostedModel::Luna | HostedModel::Haiku),
        _ => false,
    }
}

/// The class of an answer that is not 200. Nothing else the provider sent is kept.
fn classify(status: StatusCode) -> Refusal {
    match status {
        StatusCode::BAD_REQUEST => Refusal::Http400,
        StatusCode::UNAUTHORIZED => Refusal::Http401,
        StatusCode::FORBIDDEN => Refusal::Http403,
        StatusCode::NOT_FOUND => Refusal::Http404,
        StatusCode::TOO_MANY_REQUESTS => Refusal::Http429,
        status if status.is_server_error() => Refusal::Http5xx,
        _ => Refusal::HttpOther,
    }
}

/// The one place for a hosted correction. A lookup keeps it until the OS answers, also when nobody
/// waits for the key any more.
#[derive(Clone)]
pub(super) struct Slot {
    place: Arc<Semaphore>,
    /// Told when the place is free again.
    freed: watch::Sender<()>,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            place: Arc::new(Semaphore::new(1)),
            freed: Default::default(),
        }
    }
}

impl Slot {
    fn take(&self) -> Result<Held<OwnedSemaphorePermit>, Vacancy> {
        hold(&self.freed, || self.place.clone().try_acquire_owned().ok())
    }
}

pub(super) struct Sender {
    pub grant: Grant,
    reader: Reader,
    slot: Slot,
    transport: Transport,
}

impl Sender {
    pub fn new(grant: Grant, reader: Reader, slot: Slot, transport: Transport) -> Self {
        Self {
            grant,
            reader,
            slot,
            transport,
        }
    }

    pub async fn send(
        &self,
        ready: &Ready,
        job: &Dispatch<'_>,
        deadline: Instant,
        body: Vec<u8>,
        evaluation: &mut Evaluation<'_>,
    ) -> Result<Answer, Status> {
        let (stage, usage) = (&mut evaluation.stage, evaluation.usage);
        let (purpose, invoked) = (evaluation.purpose, evaluation.invoked);
        let superseded = evaluation.superseded.take();
        let authorized = || {
            (job.fence)(&|| {
                ready.covers(purpose) && self.reader.allows(&self.grant, ready, deadline)
            })
        };
        let permit = self.slot.take().map_err(|vacancy| {
            evaluation.vacancy = Some(vacancy);
            Status::Skipped(Skip::Busy)
        })?;
        if !authorized() {
            return Err(Status::Revoked);
        }
        let grant = self.grant.clone();
        let reader = self.reader.clone();
        let markers = job.markers.clone();
        let stop = ready.cancel.0.subscribe();
        // Dropping this future closes the receiver. A queued lookup may no
        // longer start, and a stalled lookup keeps the slot until it returns.
        let (owner, _pending) = tokio::sync::oneshot::channel::<()>();
        *stage = Stage::BackendAttempted;
        let (_permit, result) = tokio::task::spawn_blocking(move || {
            let live = || !owner.is_closed() && !*stop.borrow() && Instant::now() < deadline;
            (permit, reader.lookup(&grant, markers, live))
        })
        .await
        .map_err(|_| Status::Failed)?;
        let reject = |reason| {
            if authorized() {
                self.reader.reject(&self.grant, reason);
            }
            Status::Failed
        };
        let key = result.map_err(reject)?;
        let request = self
            .transport
            .request(self.grant.model_id, &key, body)
            .map_err(|_| reject(Presence::Invalid))?;
        drop(key);
        // Linearization point. No state lock crosses transport I/O.
        if !authorized() {
            return Err(Status::Revoked);
        }
        *stage = Stage::TransportInvoked;
        let model = self.grant.model_id;
        if let Some(invoked) = invoked {
            let _ = invoked.set(Instant::now());
        }
        // The permission decides how the request is noted, also when no draft came before it.
        let mut attempt = usage.map(|usage| {
            if ready.gets_drafts() {
                usage.correcting_live(model, purpose, deadline)
            } else {
                usage.correcting(model, deadline)
            }
        });
        let mut refused = |refusal| {
            *stage = Stage::Refused(refusal);
            if let Some(attempt) = attempt.take() {
                attempt.settle("failed", CorrectionReport::default());
            }
            Status::Failed
        };
        let answered = async {
            let sent = self.transport.execute(request).await;
            let (status, response) = sent.map_err(|()| Refusal::Transport)?;
            if status != StatusCode::OK {
                return Ok(Err(status));
            }
            wire::bounded(response, HOSTED.reply).await.map(Ok)
        };
        let answer = match usage.zip(ready.activation()) {
            Some((usage, activation)) => {
                let company = model.provider();
                let slow = SlowCorrection {
                    company,
                    activation,
                };
                let waiting = match purpose {
                    CorrectionPurpose::Preview => Waiting::Draft(slow),
                    CorrectionPurpose::Final => Waiting::Final(slow),
                };
                usage.waits.watch(waiting, superseded, answered).await
            }
            None => answered.await,
        };
        let status = match answer.map_err(&mut refused)? {
            Ok(body) => return Ok(Answer { body, attempt }),
            Err(status) => status,
        };
        let class = classify(status);
        let failed = refused(class);
        if refuses_key(self.grant.model_id, status) && authorized() {
            // Whoever ends the permission first names the reason. The user may have ended it since
            // that check.
            if ready.cancel.cancel() {
                *stage = Stage::Denied(class);
            }
            self.reader.deny(&self.grant);
        }
        Err(failed)
    }
}
