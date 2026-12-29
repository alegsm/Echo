use super::manifest::ModelId;
use crate::providers::keys::KeyProvider;
use crate::services::dictation::hosted_wait::HOSTED_TIMEOUT;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HostedModel {
    Gpt,
    Haiku,
    Luna,
}

impl HostedModel {
    pub fn provider(self) -> KeyProvider {
        match self {
            Self::Gpt => KeyProvider::Groq,
            Self::Haiku => KeyProvider::Anthropic,
            Self::Luna => KeyProvider::OpenAi,
        }
    }

    /// The company as usage names it.
    pub fn provider_name(self) -> &'static str {
        match self {
            Self::Gpt => "groq",
            Self::Haiku => "anthropic",
            Self::Luna => "openai",
        }
    }

    /// The model as its provider names it.
    pub fn id(self) -> &'static str {
        Route::Hosted(self).id()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    pub model_id: HostedModel,
    pub provider: KeyProvider,
    pub credential_generation: String,
    pub grant_id: String,
    pub active: bool,
    /// Whether the model may also get drafts while the user speaks.
    pub drafts: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Onivo,
    S1,
    Hosted(HostedModel),
}

/// What one correction may take and spend. Sizes are in bytes.
pub(super) struct Limits {
    /// From the check of the text to the decoded reply.
    pub time: Duration,
    pub text: usize,
    /// The serialized request, both layers of escaping included.
    pub request: usize,
    pub reply: usize,
}

/// The local models share a context of 2,048 tokens between the runtime, the request and the reply.
pub(super) const LOCAL: Limits = Limits {
    time: Duration::from_secs(1),
    text: 384,
    request: 2048 - 512 - super::wire::LOCAL_TOKENS,
    reply: 16 * 1024,
};

/// Limits of Echo, not of any provider.
pub(super) const HOSTED: Limits = Limits {
    time: HOSTED_TIMEOUT,
    // `{"dictation":""}` takes 16 bytes. With them, the longest text without an escape has 8 KiB,
    // the most that `wire` can leave an eighth more for.
    text: 8 * 1024 - 16,
    request: 32 * 1024,
    reply: 64 * 1024,
};

impl Route {
    pub(super) const fn limits(self) -> &'static Limits {
        match self {
            Self::Onivo | Self::S1 => &LOCAL,
            Self::Hosted(_) => &HOSTED,
        }
    }

    pub(super) const fn local(self) -> Option<ModelId> {
        match self {
            Self::Onivo => Some(ModelId::Onivo),
            Self::S1 => Some(ModelId::S1),
            Self::Hosted(_) => None,
        }
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Onivo => "cleanup.fast",
            Self::S1 => "s1-mini",
            Self::Hosted(HostedModel::Gpt) => "openai/gpt-oss-20b",
            Self::Hosted(HostedModel::Haiku) => "claude-haiku-5-5",
            Self::Hosted(HostedModel::Luna) => "gpt-6-luna",
        }
    }
}

impl ModelId {
    /// The model as a request to it names it.
    pub fn id(self) -> &'static str {
        Route::from(self).id()
    }
}

impl From<ModelId> for Route {
    fn from(value: ModelId) -> Self {
        match value {
            ModelId::Onivo => Self::Onivo,
            ModelId::S1 => Self::S1,
        }
    }
}

#[cfg(test)]
pub(super) mod experiment {
    use super::Route;
    use std::cell::Cell;
    // Retain unknown IDs verbatim, including whitespace. None means Off.
    #[derive(Default, serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    pub(crate) struct Selection(pub Option<String>);

    #[derive(Default)]
    pub(crate) struct Access {
        pub local_ready: bool,
        key_ready: Cell<bool>,
        consent: Cell<bool>,
        generation: Cell<u64>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Permit {
        pub route: Route,
        generation: u64,
    }

    impl Access {
        pub(crate) fn key_ready(&self, ready: bool) {
            if self.key_ready.replace(ready) != ready {
                self.revoke();
            }
        }

        pub(crate) fn consent(&self) {
            self.consent.set(self.key_ready.get());
        }

        pub(crate) fn revoke(&self) {
            self.consent.set(false);
            self.generation.set(self.generation.get() + 1);
        }

        pub(crate) fn permit(&self, choice: &Selection) -> Option<Permit> {
            let id = choice.0.as_deref()?;
            if id == Route::Onivo.id() && self.local_ready {
                Some(Permit {
                    route: Route::Onivo,
                    generation: 0,
                })
            } else if id == Route::Hosted(super::HostedModel::Gpt).id()
                && self.key_ready.get()
                && self.consent.get()
            {
                Some(Permit {
                    route: Route::Hosted(super::HostedModel::Gpt),
                    generation: self.generation.get(),
                })
            } else {
                None
            }
        }
    }
}
