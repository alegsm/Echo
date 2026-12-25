use std::future::Future;
use std::pin::Pin;

use crate::providers::live::LiveAdapter;
use crate::services::dictation::FrozenJobSettings;

/// Resolves once it is known whether the key press dictates. Until then the audio stays on this
/// device: no job is admitted, no key is read and no socket opens. `false` drops it.
pub(crate) type Confirmation = Pin<Box<dyn Future<Output = bool> + Send>>;

/// What one recording needs to be sent while the user speaks.
pub(crate) struct LiveStart {
    pub adapter: Box<dyn LiveAdapter>,
    /// Holds a recording back that the overlay has confirmed. The app has only that one answer.
    #[cfg(test)]
    pub confirmation: Confirmation,
}

type Make = dyn Fn(&FrozenJobSettings, &str) -> Option<LiveStart> + Send + Sync;

/// Decides for each Hosted recording, by its frozen settings and its intent, whether it is live.
/// The app holds none yet, so every recording is sent in finished pieces.
pub(crate) struct LiveFactory(Box<Make>);

impl LiveFactory {
    #[cfg_attr(not(test), allow(dead_code, reason = "awaiting Scribe Live adapter"))]
    pub(crate) fn new(
        make: impl Fn(&FrozenJobSettings, &str) -> Option<LiveStart> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(make))
    }

    pub(crate) fn start(&self, settings: &FrozenJobSettings, intent_id: &str) -> Option<LiveStart> {
        (self.0)(settings, intent_id)
    }
}
