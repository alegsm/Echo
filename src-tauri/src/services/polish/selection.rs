use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Onivo,
    Groq,
}

impl Route {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Onivo => "cleanup.fast",
            Self::Groq => "qwen/qwen3.8-27b",
        }
    }
}

// Retain unknown IDs verbatim, including whitespace. None means Off.
#[derive(Default, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub(super) struct Selection(pub Option<String>);

#[derive(Default)]
pub(super) struct Access {
    pub local_ready: bool,
    key_ready: Cell<bool>,
    consent: Cell<bool>,
    generation: Cell<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Permit {
    pub route: Route,
    generation: u64,
}

impl Access {
    pub(super) fn key_ready(&self, ready: bool) {
        if self.key_ready.replace(ready) != ready {
            self.revoke();
        }
    }

    pub(super) fn consent(&self) {
        self.consent.set(self.key_ready.get());
    }

    pub(super) fn revoke(&self) {
        self.consent.set(false);
        self.generation.set(self.generation.get() + 1);
    }

    pub(super) fn permit(&self, choice: &Selection) -> Option<Permit> {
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
