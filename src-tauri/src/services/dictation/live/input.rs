use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::time::Instant;

use super::{LiveControl, LiveIngress};

/// The capture's end of a live dictation. Only the capture holds it, so a capture that goes away
/// without finishing leaves the session without audio, and the session fails.
#[derive(Clone)]
pub(crate) struct LiveInput {
    control: LiveControl,
    ingress: Arc<Mutex<LiveIngress>>,
    /// Runs the session. Its clock measures the drain.
    runtime: Handle,
}

impl LiveInput {
    pub(crate) fn new(control: LiveControl, ingress: LiveIngress, runtime: Handle) -> Self {
        Self {
            control,
            ingress: Arc::new(Mutex::new(ingress)),
            runtime,
        }
    }

    /// A dictation that is over takes no more audio, and says why itself.
    pub(crate) fn push(&self, samples: &[i16]) {
        let _ = self.ingress().push(samples);
    }

    /// The microphone starts now and records for `limit` at most. A start that is tried again counts
    /// from the last try.
    pub(crate) fn start(&self, limit: Duration) {
        let _clock = self.runtime.enter();
        let limit = Instant::now() + limit;
        let control = &self.control.0;
        control.signal(|signals| signals.capture_limit = Some(limit));
    }

    /// The user stopped. The rest of the recording follows, and then `finish`.
    pub(crate) fn stop(&self) {
        let _clock = self.runtime.enter();
        self.control.0.stop(Instant::now());
    }

    pub(crate) fn finish(&self) {
        let _clock = self.runtime.enter();
        self.ingress().finish();
    }

    /// The device delivered audio that the capture could not keep.
    pub(crate) fn lose(&self) {
        self.control.0.signal(|signals| signals.lost = true);
    }

    pub(crate) fn cancel(&self) {
        self.control.cancel();
    }

    /// Whether the dictation ended with an error and nothing else needs the recording.
    pub(crate) fn capture_over(&self) -> bool {
        self.control.0.signals().capture_over
    }

    /// The room for samples that no chunk holds yet.
    #[cfg(test)]
    pub(crate) fn filling(&self) -> usize {
        self.ingress().pending.capacity()
    }

    fn ingress(&self) -> MutexGuard<'_, LiveIngress> {
        self.ingress.lock().expect("live ingress")
    }
}

impl fmt::Debug for LiveInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("LiveInput(<redacted>)")
    }
}
