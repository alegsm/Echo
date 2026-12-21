//! Only the bounded Unix client is shared with dictation jobs.
use super::{
    files::{Identity, Result, Store},
    owner::Owner,
    wire, Cancellation, Ready,
};
use std::future::{poll_fn, Future};
use std::{os::unix::fs::FileTypeExt, sync::Arc, time::Duration};

const START: &str = "start_failed";
const TICK: Duration = Duration::from_millis(20);

pub(super) struct Engine(Owner);

impl Engine {
    pub fn start(
        store: &Store,
        expected: &Identity,
        cancel: &Cancellation,
        admit: impl FnOnce() -> Result<()>,
    ) -> Result<(Self, Arc<Ready>)> {
        let (owner, socket) = Owner::start(store, expected, cancel, admit)?;
        let mut engine = Self(owner);
        let client = wire::client(&socket).map_err(|_| START)?;
        tauri::async_runtime::block_on(async {
            let mut stop = cancel.0.subscribe();
            let mut stopped = std::pin::pin!(stop.wait_for(|v| *v));
            let mut startup = std::pin::pin!(async {
                loop {
                    if !engine.running() {
                        return Err(START);
                    }
                    if socket
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_socket())
                        && client
                            .get("http://localhost/health")
                            .timeout(Duration::from_millis(500))
                            .send()
                            .await
                            .is_ok_and(|r| r.status() == reqwest::StatusCode::OK)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                wire::warmup_route(&client, store.key.into())
                    .await
                    .map_err(|_| START)?;
                Ok(())
            });
            tokio::time::timeout(
                Duration::from_secs(45),
                poll_fn(|cx| {
                    if stopped.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(Err(START));
                    }
                    startup.as_mut().poll(cx)
                }),
            )
            .await
            .map_err(|_| START)?
        })?;
        if !engine.running() || cancel.cancelled() {
            return Err(START);
        }
        Ok((
            engine,
            Ready::with_route(store.key.into(), move |body| {
                Box::pin(wire::send(client.clone(), body))
            }),
        ))
    }

    fn running(&mut self) -> bool {
        self.0.running()
    }
    pub fn monitor(&mut self, cancel: &Cancellation) {
        while !cancel.cancelled() && self.running() {
            std::thread::sleep(TICK);
        }
    }
    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        self.0.pid
    }
}
