use std::future::Future;
use std::pin::Pin;

#[cfg(test)]
use crate::providers::live::LiveAdapter;
#[cfg(test)]
use crate::services::dictation::FrozenJobSettings;

/// Resolves once it is known whether the key press dictates. Until then the audio stays on this
/// device: no job is admitted, no key is read and no socket opens. `false` drops it.
pub(crate) type Confirmation = Pin<Box<dyn Future<Output = bool> + Send>>;

/// What a test gives one recording in place of the provider's own address.
#[cfg(test)]
pub(crate) struct LiveStart {
    pub adapter: Box<dyn LiveAdapter>,
    /// Holds a recording back that the overlay has confirmed. The app has only that one answer.
    pub confirmation: Confirmation,
}

#[cfg(test)]
type Make = dyn Fn(&FrozenJobSettings, &str) -> Option<LiveStart> + Send + Sync;

/// Decides in a test, by the frozen settings and the intent, whether a Hosted recording is live.
/// The app reads `FrozenJobSettings::live` instead.
#[cfg(test)]
pub(crate) struct LiveFactory(Box<Make>);

#[cfg(test)]
impl LiveFactory {
    pub(crate) fn new(
        make: impl Fn(&FrozenJobSettings, &str) -> Option<LiveStart> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(make))
    }

    pub(crate) fn start(&self, settings: &FrozenJobSettings, intent_id: &str) -> Option<LiveStart> {
        (self.0)(settings, intent_id)
    }
}
