//! An activation contains no key. Only the final dictation future owns a send.
use super::{wire, Dispatch, Grant, Ready, Skip, Stage, Status};
use crate::services::credentials::polish::{Presence, Provider, Reader};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Client, Request, StatusCode,
};
use std::sync::Arc;
use tokio::{sync::Semaphore, time::Instant};

#[cfg(test)]
type Response = Result<(StatusCode, Vec<bytes::Bytes>), ()>;
#[cfg(test)]
type Pending = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;
#[cfg(test)]
pub(crate) type SendRequest = Arc<dyn Fn(Request) -> Pending + Send + Sync>;
#[cfg(test)]
pub(super) type Mock = Arc<std::sync::OnceLock<SendRequest>>;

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

    fn request(&self, provider: Provider, key: &str, body: Vec<u8>) -> Result<Request, ()> {
        let (url, header, mut value) = match provider {
            Provider::Groq | Provider::Mistral => (
                if provider == Provider::Groq {
                    "https://api.groq.com/openai/v1/chat/completions"
                } else {
                    "https://api.mistral.ai/v1/chat/completions"
                },
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| ())?,
            ),
            Provider::Anthropic => (
                "https://api.anthropic.com/v1/messages",
                reqwest::header::HeaderName::from_static("x-api-key"),
                HeaderValue::from_str(key).map_err(|_| ())?,
            ),
        };
        value.set_sensitive(true);
        let mut post = self
            .client
            .post(url)
            .header(header, value)
            .header(CONTENT_TYPE, "application/json")
            .body(body);
        if provider == Provider::Anthropic {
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
            .request(self.grant.provider, &key, body)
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
        match status {
            StatusCode::OK => wire::bounded(response).await.map_err(|()| Status::Failed),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                reject(Presence::Invalid);
                Err(Status::Failed)
            }
            _ => Err(Status::Failed),
        }
    }
}
