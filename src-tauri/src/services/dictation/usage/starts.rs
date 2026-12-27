//! Which corrections of a recording started. It fits into one atomic word, so it survives when a row
//! is lost, and the rows that are left can be held against it. The same rules admit a request and
//! check the rows of an entry.
use std::sync::atomic::{AtomicU32, Ordering};

use crate::audio::MAXIMUM_CAPTURE_DURATION;
use crate::services::polish::{HostedModel, ModelId};
use crate::storage::{CorrectionAttempt, CorrectionPurpose, CorrectionRequest};

/// The most drafts of one recording that are kept for a hosted model: one for every whole five
/// seconds of the longest recording. The final text has a place of its own.
pub(crate) const MAX_HOSTED_PREVIEWS: u8 = {
    let previews = MAXIMUM_CAPTURE_DURATION.as_secs() / 5;
    assert!(previews <= u8::MAX as u64);
    previews as u8
};

/// The first request fixes the model and, for a hosted one, whether drafts are sent. From then on
/// a value only moves forward.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CorrectionStarts {
    #[default]
    Nothing,
    /// A hosted model that only gets the final text got it.
    Final(HostedModel),
    /// A hosted model that also gets drafts. Nothing follows the final text.
    Live {
        model: HostedModel,
        previews: u8,
        ended: bool,
    },
    /// A local model gets drafts and parts of the final text in any number and order.
    Local { model: ModelId, drafted: bool },
}

impl CorrectionStarts {
    /// The same after `request` as well, or `None` when it does not belong to this recording.
    fn after(self, request: CorrectionRequest) -> Option<Self> {
        use CorrectionPurpose::{Final, Preview};
        use CorrectionRequest::{Hosted, HostedLive, Local};
        match (self, request) {
            (Self::Nothing, Hosted(model)) => Some(Self::Final(model)),
            (Self::Nothing, HostedLive(model, _)) => Self::Live {
                model,
                previews: 0,
                ended: false,
            }
            .after(request),
            (Self::Nothing, Local(model, purpose)) => Some(Self::Local {
                model,
                drafted: purpose == Preview,
            }),
            (
                Self::Live {
                    model,
                    previews,
                    ended: false,
                },
                HostedLive(same, purpose),
            ) if same == model => match purpose {
                Preview => (previews < MAX_HOSTED_PREVIEWS).then_some(Self::Live {
                    model,
                    previews: previews + 1,
                    ended: false,
                }),
                Final => Some(Self::Live {
                    model,
                    previews,
                    ended: true,
                }),
            },
            (Self::Local { model, drafted }, Local(same, purpose)) if same == model => {
                Some(Self::Local {
                    model,
                    drafted: drafted || purpose == Preview,
                })
            }
            _ => None,
        }
    }

    /// What `rows` alone say, or `None` when they cannot belong to one recording in this order.
    pub(crate) fn told_by(rows: &[CorrectionAttempt]) -> Option<Self> {
        let mut requests = rows.iter().map(|row| row.request);
        requests.try_fold(Self::Nothing, Self::after)
    }

    /// Whether `rows` leave out nothing that is known to have started.
    pub(crate) fn are_all_in(self, rows: &[CorrectionAttempt]) -> bool {
        Self::told_by(rows) == Some(self)
    }

    /// Whether `rows` can be what is left of these starts.
    pub(crate) fn explain(self, rows: &[CorrectionAttempt]) -> bool {
        let Some(left) = Self::told_by(rows) else {
            return false;
        };
        let [[kind, model, previews, once], all] = [left, self].map(|s| s.pack().to_le_bytes());
        self.can_have_happened()
            && (left == Self::Nothing
                || ([kind, model] == all[..2] && previews <= all[2] && once <= all[3]))
    }

    /// Whether requests can add up to this. A hosted model that gets drafts got one of them or the
    /// final text, and no more drafts than are kept.
    fn can_have_happened(self) -> bool {
        match self {
            Self::Live {
                previews, ended, ..
            } => previews <= MAX_HOSTED_PREVIEWS && (previews > 0 || ended),
            _ => true,
        }
    }

    /// Whether a local model got a draft. Its rows do not say that when the draft is lost.
    pub(crate) fn drafted_locally(self) -> bool {
        matches!(self, Self::Local { drafted: true, .. })
    }

    /// The kind, the model, the drafts and what else can happen once, one byte each. Zero means
    /// that nothing started.
    fn pack(self) -> u32 {
        u32::from_le_bytes(match self {
            Self::Nothing => [0; 4],
            Self::Final(model) => [1, model as u8, 0, 0],
            Self::Live {
                model,
                previews,
                ended,
            } => [2, model as u8, previews, ended.into()],
            Self::Local { model, drafted } => [3, model as u8, 0, drafted.into()],
        })
    }

    fn unpack(word: u32) -> Self {
        let [kind, model, previews, once] = word.to_le_bytes();
        let hosted = match model {
            0 => HostedModel::Gpt,
            1 => HostedModel::Haiku,
            _ => HostedModel::Luna,
        };
        let local = match model {
            0 => ModelId::Onivo,
            _ => ModelId::S1,
        };
        match kind {
            0 => Self::Nothing,
            1 => Self::Final(hosted),
            2 => Self::Live {
                model: hosted,
                previews,
                ended: once != 0,
            },
            _ => Self::Local {
                model: local,
                drafted: once != 0,
            },
        }
    }
}

/// The starts of a recording while it runs.
#[derive(Default)]
pub(super) struct Started(AtomicU32);

impl Started {
    pub(super) fn now(&self) -> CorrectionStarts {
        CorrectionStarts::unpack(self.0.load(Ordering::Acquire))
    }

    /// Adds `request`, and answers what has started with it. `None` changes nothing. It tries again
    /// only when another request was added meanwhile, and a value can move forward 121 times at
    /// most: once for each draft and once for the final text.
    pub(super) fn reserve(&self, request: CorrectionRequest) -> Option<CorrectionStarts> {
        let mut now = self.0.load(Ordering::Acquire);
        loop {
            let next = CorrectionStarts::unpack(now).after(request)?;
            let added =
                (self.0).compare_exchange(now, next.pack(), Ordering::AcqRel, Ordering::Acquire);
            match added {
                Ok(_) => return Some(next),
                Err(other) => now = other,
            }
        }
    }

    /// Whether the row of a request that made it `reserved` can still be added in its order. The
    /// rows of a local model have none. Ask with the list held.
    pub(super) fn is_in_turn(&self, reserved: CorrectionStarts) -> bool {
        matches!(reserved, CorrectionStarts::Local { .. }) || self.now() == reserved
    }
}
