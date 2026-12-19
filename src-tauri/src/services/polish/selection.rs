#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Onivo,
    S1,
    #[cfg(test)]
    Groq,
}

impl Route {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Onivo => "cleanup.fast",
            Self::S1 => "s1-mini",
            #[cfg(test)]
            Self::Groq => "qwen/qwen3.8-27b",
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
            } else if id == Route::Groq.id() && self.key_ready.get() && self.consent.get() {
                Some(Permit {
                    route: Route::Groq,
                    generation: self.generation.get(),
                })
            } else {
                None
            }
        }
    }
}
