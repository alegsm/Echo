use crate::services::credentials::polish::{Provider, Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum HostedModel {
    Qwen,
    Gpt,
    Ministral,
    Haiku,
    Sonnet,
}

impl HostedModel {
    pub fn provider(self) -> Provider {
        match self {
            Self::Qwen | Self::Gpt => Provider::Groq,
            Self::Ministral => Provider::Mistral,
            Self::Haiku | Self::Sonnet => Provider::Anthropic,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Grant {
    pub model_id: HostedModel,
    pub provider: Provider,
    pub source: Source,
    pub credential_generation: String,
    pub grant_id: String,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Onivo,
    S1,
    Hosted(HostedModel),
}

impl Route {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Onivo => "cleanup.fast",
            Self::S1 => "s1-mini",
            Self::Hosted(HostedModel::Qwen) => "qwen/qwen3.8-27b",
            Self::Hosted(HostedModel::Gpt) => "openai/gpt-oss-20b",
            Self::Hosted(HostedModel::Ministral) => "ministral-3b-2512",
            Self::Hosted(HostedModel::Haiku) => "claude-haiku-5-5",
            Self::Hosted(HostedModel::Sonnet) => "claude-sonnet-5-5",
        }
    }
}

impl From<super::manifest::ModelId> for Route {
    fn from(value: super::manifest::ModelId) -> Self {
        match value {
            super::manifest::ModelId::Onivo => Self::Onivo,
            super::manifest::ModelId::S1 => Self::S1,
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
            } else if id == Route::Hosted(super::HostedModel::Qwen).id()
                && self.key_ready.get()
                && self.consent.get()
            {
                Some(Permit {
                    route: Route::Hosted(super::HostedModel::Qwen),
                    generation: self.generation.get(),
                })
            } else {
                None
            }
        }
    }
}
