//! An activation contains no key. Only the final dictation future owns a send.
use super::{
    selection::Route, wire, Dispatch, Grant, HostedModel, Instructions, Language, Ready, Skip,
    Stage, Status,
};
use crate::services::credentials::polish::{Presence, Reader, ResolvedKey};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Client, Request, StatusCode,
};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::Instant};

#[cfg(test)]
type Response = Result<(StatusCode, Vec<bytes::Bytes>), ()>;
#[cfg(test)]
type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;
#[cfg(test)]
pub(crate) type SendRequest = Arc<dyn Fn(Request) -> Pending + Send + Sync>;
#[cfg(test)]
pub(super) type Mock = Arc<std::sync::OnceLock<SendRequest>>;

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
            post = post.header("anthropic-version", "2023-06-01");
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
                Ok(self.0.next())
            }
        }
        let (status, chunks) = self.mock.get().ok_or(())?(request).await?;
        Ok((status, Chunks(chunks.into_iter())))
    }
}

/// Sends one fixed sentence to `model` and answers whether the provider let this key use it.
/// `None` means the provider did not answer that. Nothing from the user is sent, and nothing is
/// sent again.
pub(super) async fn check_key(
    transport: Transport,
    model: HostedModel,
    key: &ResolvedKey,
) -> Option<bool> {
    let body = wire::request(
        Route::Hosted(model),
        "This is a test.",
        Language::English,
        &Instructions::Low,
    )?;
    let request = transport.request(model, key.as_str(), body).ok()?;
    let answer = tokio::time::timeout(CHECK_LIMIT, transport.execute(request)).await;
    match answer.ok()?.ok()?.0 {
        StatusCode::OK => Some(true),
        // A company also answers "not found" for a model this key may not use.
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Some(false),
        _ => None,
    }
}

pub(super) struct Sender {
    pub grant: Grant,
    reader: Reader,
    slot: Arc<Semaphore>,
    transport: Transport,
}

impl Sender {
    pub fn new(grant: Grant, reader: Reader, slot: Arc<Semaphore>, transport: Transport) -> Self {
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
        stage: &mut Stage,
    ) -> Result<Vec<u8>, Status> {
        let authorized = || (job.fence)(&|| self.reader.allows(&self.grant, ready, deadline));
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::Skipped(Skip::Busy))?;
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
        let (status, response) = self
            .transport
            .execute(request)
            .await
            .map_err(|()| Status::Failed)?;
        let denied = match status {
            StatusCode::OK => return wire::bounded(response).await.map_err(|()| Status::Failed),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => true,
            // OpenAI documents 404 as a model it does not find for this key.
            StatusCode::NOT_FOUND => self.grant.model_id == HostedModel::Luna,
            _ => false,
        };
        if denied && authorized() {
            self.reader.deny(&self.grant);
        }
        Err(Status::Failed)
    }
}
