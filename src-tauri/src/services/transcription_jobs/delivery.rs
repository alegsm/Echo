use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AttemptProof {
    pub intent_id: String,
    pub session_id: String,
    pub artifact_id: String,
    pub transcript_id: String,
}

pub(crate) struct DeliveryClaim {
    _activity: crate::services::local_engine::Activity,
    live: Arc<AtomicBool>,
    newest: Option<Newest>,
    expires: Instant,
}
impl DeliveryClaim {
    pub(crate) fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && is_newest(self.newest.as_ref())
            && self.expires > Instant::now()
    }
}

use std::time::{Duration, Instant};

use super::Newest;
use crate::services::dictation::ActiveJob;

const MAX_DELIVERY_PROOFS: usize = 32;
const DELIVERY_PROOF_TTL: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct DeliveryRegistry {
    proofs: HashMap<DeliveryKey, DeliveryProof>,
}

struct DeliveryProof {
    activity: Option<crate::services::local_engine::Activity>,
    session_id: String,
    transcript_id: String,
    record_revision: Option<u64>,
    artifact_id: String,
    digest: [u8; 32],
    policy: (bool, bool),
    live: Arc<AtomicBool>,
    newest: Option<Newest>,
    expires_at: Instant,
}

fn is_newest(newest: Option<&Newest>) -> bool {
    newest.is_none_or(|newest| newest())
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct DeliveryKey {
    owner: String,
    intent_id: String,
}

impl Drop for DeliveryProof {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

impl DeliveryRegistry {
    pub(super) fn pending(&self) -> bool {
        let now = Instant::now();
        self.proofs.values().any(|proof| {
            proof.expires_at > now && (proof.activity.is_some() || proof.record_revision.is_some())
        })
    }

    pub(super) fn revoke(&mut self, owner: &str, intent: &str, session: &str) {
        let key = DeliveryKey::new(owner, intent);
        if self
            .proofs
            .get(&key)
            .is_some_and(|p| p.session_id == session)
        {
            self.proofs.remove(&key);
        }
    }

    pub(super) fn claim(
        &mut self,
        owner: &str,
        id: &AttemptProof,
        text: &str,
        policy: (bool, bool),
    ) -> Option<DeliveryClaim> {
        let proof = self
            .proofs
            .get_mut(&DeliveryKey::new(owner, &id.intent_id))?;
        if proof.session_id != id.session_id
            || proof.artifact_id != id.artifact_id
            || proof.transcript_id != id.transcript_id
            || proof.policy != policy
            || proof.digest != <[u8; 32]>::from(Sha256::digest(text))
            || !is_newest(proof.newest.as_ref())
        {
            return None;
        }
        Some(DeliveryClaim {
            _activity: proof.activity.take()?,
            live: proof.live.clone(),
            newest: proof.newest.clone(),
            expires: proof.expires_at,
        })
    }

    pub(super) fn authorize(
        &mut self,
        job: &ActiveJob,
        transcript_id: &str,
        text: &str,
        record_revision: Option<u64>,
        newest: Option<Newest>,
    ) {
        if self.proofs.len() >= MAX_DELIVERY_PROOFS {
            if let Some(oldest) = self
                .proofs
                .iter()
                .min_by_key(|(_, proof)| proof.expires_at)
                .map(|(key, _)| key.to_owned())
            {
                self.proofs.remove(&oldest);
            }
        }
        let expires_at = Instant::now() + DELIVERY_PROOF_TTL;
        self.proofs.insert(
            DeliveryKey::new(&job.request.owner, &job.request.intent_id),
            DeliveryProof {
                session_id: job.request.session_id.clone(),
                transcript_id: transcript_id.to_owned(),
                record_revision,
                artifact_id: job.request.artifact_id.clone(),
                digest: Sha256::digest(text).into(),
                policy: (
                    job.settings.paste_after_transcription,
                    job.settings.restore_clipboard,
                ),
                live: Arc::new(AtomicBool::new(true)),
                newest,
                expires_at,
                activity: Some(job.settings.activity.delivery(expires_at)),
            },
        );
    }

    pub(super) fn revision(
        &self,
        owner: &str,
        intent_id: &str,
        session_id: &str,
        transcript_id: &str,
    ) -> Option<u64> {
        self.proofs
            .get(&DeliveryKey::new(owner, intent_id))
            .filter(|proof| proof.session_id == session_id && proof.transcript_id == transcript_id)
            .and_then(|proof| proof.record_revision)
    }

    pub(super) fn complete(&mut self, owner: &str, intent_id: &str) {
        self.proofs.remove(&DeliveryKey::new(owner, intent_id));
    }

    pub(super) fn remove_owner(&mut self, owner: &str) {
        self.proofs.retain(|key, _| key.owner != owner);
    }

    pub(super) fn reap(&mut self, now: Instant) {
        self.proofs
            .retain(|_, proof| proof.expires_at > now && is_newest(proof.newest.as_ref()));
    }
}

impl DeliveryKey {
    fn new(owner: &str, intent_id: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            intent_id: intent_id.to_owned(),
        }
    }
}
