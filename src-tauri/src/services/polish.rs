//! Offline experiment only. The caller supplies final, post-Replacements text.
mod cases;
mod policy;
mod selection;
mod tests;
mod trial;
mod wire;

use std::{
    borrow::Cow,
    future::{poll_fn, Future},
    task::Poll,
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

use policy::Input;
use selection::{Access, Route, Selection};

const LIMIT: Duration = Duration::from_secs(1);

#[derive(PartialEq, Eq)]
enum Status {
    Skipped,
    Cancelled,
    Timeout,
    Failed,
    // Only the offline scorer examines a refused proposal. Never deliver it.
    Refused(String),
    Accepted,
}

struct Outcome<'a> {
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

async fn correct<'a>(
    input: &'a Input,
    selection: &Selection,
    access: &Access,
    cancel: &Cancellation,
    send: impl AsyncFnOnce(Route, Vec<u8>) -> Result<Vec<u8>, ()>,
) -> Outcome<'a> {
    let deadline = Instant::now() + LIMIT;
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
    let Some(permit) = access.permit(selection) else {
        return fallback(Status::Skipped);
    };
    if !input.eligible() {
        return fallback(Status::Skipped);
    }
    let Some(body) = wire::request(permit.route, &input.text) else {
        return fallback(Status::Skipped);
    };

    // No spawned task or background publication. Dropping the future also
    // drops any outstanding send or response read.
    let result = {
        let mut stop = cancel.0.subscribe();
        let mut cancelled = std::pin::pin!(stop.wait_for(|v| *v));
        let mut pending = std::pin::pin!(async {
            let bytes = send(permit.route, body).await.ok()?;
            let edit = wire::reply(&bytes)?;
            Some(if input.accepts(&edit) {
                Outcome {
                    text: Some(Cow::Owned(edit)),
                    status: Status::Accepted,
                }
            } else {
                fallback(Status::Refused(edit))
            })
        });
        tokio::time::timeout_at(
            deadline,
            poll_fn(|cx| {
                if cancelled.as_mut().poll(cx).is_ready()
                    || Instant::now() >= deadline
                    || access.permit(selection) != Some(permit)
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
    } else if access.permit(selection) != Some(permit) {
        fallback(Status::Skipped)
    } else {
        result
            .ok()
            .flatten()
            .unwrap_or_else(|| fallback(Status::Failed))
    }
}
