use super::{
    catalog::Model,
    files::{Inventory, Opened, Paths, Stamp},
    Active, Error, ModelFiles, Phase, Publish, Result, State, CHUNK,
};
use sha2::{Digest, Sha256};
use std::{
    future::{poll_fn, Future},
    io::{Read, Seek},
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) struct Operation {
    pub manager: Arc<ModelFiles>,
    pub id: Uuid,
    pub paths: Paths,
    pub model: Model,
    pub publish: Publish,
}

impl Operation {
    pub fn run(self, files: Inventory) {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match files.installed {
                Some(stamp) => self.verify(stamp),
                None => self.download(files.partial),
            }))
            .unwrap_or(Err(Error::Worker));
        let mut state = self.manager.lock();
        if state.active.as_ref().is_none_or(|a| a.id != self.id) {
            return;
        }
        state.active = None;
        self.manager.idle.notify_all();
        // Only an idle observation can authorize removal. Verification can
        // leave the file unchanged, so also expire the busy generation.
        state.observed = None;
        state.refresh(&self.paths);
        state.error = match result {
            Ok(()) | Err(Error::Cancelled | Error::Interrupted) => None,
            Err(error) => Some(error),
        };
        let reply = state.snapshot(self.model);
        drop(state);
        (self.publish)(reply);
    }

    fn active<'a>(&self, state: &'a mut State) -> Result<&'a mut Active> {
        let active = state
            .active
            .as_mut()
            .filter(|a| a.id == self.id)
            .ok_or(Error::Conflict)?;
        if let Some(stop) = active.stop {
            return Err(stop);
        }
        Ok(active)
    }

    pub fn check(&self) -> Result<()> {
        self.active(&mut self.manager.lock()).map(|_| ())
    }

    pub fn progress(&self, bytes: u64) -> Result<()> {
        let mut state = self.manager.lock();
        let active = self.active(&mut state)?;
        let emit = bytes < active.bytes
            || bytes == self.model.bytes
            || active.last_progress.elapsed() >= Duration::from_millis(200);
        if active.bytes == bytes {
            return Ok(());
        }
        active.bytes = bytes;
        state.sequence += 1;
        if emit {
            self.active(&mut state)?.last_progress = Instant::now();
            self.emit(state);
        }
        Ok(())
    }

    fn emit(&self, state: std::sync::MutexGuard<'_, State>) {
        let reply = state.snapshot(self.model);
        drop(state);
        (self.publish)(reply);
    }

    // Poll and cancellation acceptance share the lock. A request cannot
    // start in the gap between checking cancellation and its first poll.
    pub async fn wait<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        let mut future = std::pin::pin!(future);
        poll_fn(|cx| {
            let mut state = self.manager.lock();
            let active = self.active(&mut state)?;
            match future.as_mut().poll(cx) {
                Poll::Pending => {
                    active.waiting = Some(cx.waker().clone());
                    Poll::Pending
                }
                Poll::Ready(out) => {
                    active.waiting = None;
                    Poll::Ready(out)
                }
            }
        })
        .await
    }

    fn hash(&self, opened: &mut Opened, partial: bool) -> Result<()> {
        let mut state = self.manager.lock();
        self.active(&mut state)?.phase = Phase::Verifying;
        state.sequence += 1;
        self.emit(state);
        hash_model(
            &self.paths,
            self.model,
            opened,
            partial,
            || self.check(),
            || {
                #[cfg(test)]
                self.manager.reach(super::Point::Hash)?;
                Ok(())
            },
        )
    }

    fn verify(&self, stamp: Stamp) -> Result<()> {
        let mut opened = self.paths.installed(stamp)?;
        let result = self.hash(&mut opened, false);
        let mut state = self.manager.lock();
        self.active(&mut state)?.sealed = true;
        if matches!(result, Ok(()) | Err(Error::Checksum)) {
            state.checked = Some((stamp, result.is_ok()));
        }
        result
    }

    fn transfer(&self, opened: &mut Opened) -> Result<()> {
        if opened.stamp.bytes < self.model.bytes {
            self.check()?;
            #[cfg(not(test))]
            let download = super::transport::Download::new(Duration::from_secs(30))?;
            #[cfg(test)]
            let download = self.manager.fixture.download()?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(download.stream(self, &self.paths, opened));
            runtime.shutdown_background();
            result?;
        }
        self.check()?;
        self.paths.check(opened, true)?;
        self.paths.sync(opened, |file| {
            #[cfg(test)]
            if self.manager.fixture.sync_fails {
                return Err(std::io::ErrorKind::StorageFull.into());
            }
            file.sync_all()
        })?;
        self.hash(opened, true)?;
        #[cfg(test)]
        self.manager.reach(super::Point::BeforePublish)?;
        Ok(())
    }

    fn download(&self, expected: Option<Stamp>) -> Result<()> {
        let mut opened = self.paths.prepare(expected)?;
        let result = self.transfer(&mut opened);
        // Admission, cancellation and the commit point share one lock. Keep
        // ownership until handles close, including on cancellation or failure.
        let mut state = self.manager.lock();
        let result = match self.active(&mut state) {
            Ok(active) => {
                active.sealed = true;
                state.sequence += 1;
                self.emit(state);
                result
            }
            Err(stop) => {
                drop(state);
                Err(stop)
            }
        };
        match result {
            Ok(()) => {
                #[cfg(test)]
                self.manager.reach(super::Point::Publishing)?;
                let stamp = self.paths.publish(&opened)?;
                self.manager.lock().checked = Some((stamp, true));
            }
            Err(Error::Cancelled | Error::Checksum | Error::Overflow) => {
                self.paths.discard(opened)?
            }
            Err(_) => {}
        }
        result
    }
}

pub(super) fn hash_model(
    paths: &Paths,
    model: Model,
    opened: &mut Opened,
    partial: bool,
    check: impl Fn() -> Result<()>,
    progress: impl Fn() -> Result<()>,
) -> Result<()> {
    paths.check(opened, partial)?;
    if opened.stamp.bytes != model.bytes {
        return Err(Error::Checksum);
    }
    opened.file.rewind()?;
    let mut digest = Sha256::new();
    let mut buffer = [0; CHUNK];
    let mut count = 0;
    loop {
        check()?;
        let n = opened.file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if count > model.bytes {
            return Err(Error::Checksum);
        }
        digest.update(&buffer[..n]);
        progress()?;
    }
    paths.check(opened, partial)?;
    if count != model.bytes || format!("{:x}", digest.finalize()) != model.sha256 {
        return Err(Error::Checksum);
    }
    opened.file.rewind()?;
    Ok(())
}
