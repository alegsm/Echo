use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::services::dictation::replacements::Matcher;

use super::resample::{CHANNEL_COUNT, SAMPLE_RATE};
use super::types::{
    AudioArtifactLease, AudioArtifactMetadata, AudioCapturePolicy, CaptureError, CaptureErrorCode,
    NativeAudioArtifact, TrustedCaptureOwner,
};
use super::{AudioSegment, CapturePurpose};

pub(crate) struct BundleIdentity {
    pub(crate) route: Option<Arc<crate::services::dictation::FrozenJobSettings>>,
    pub(crate) replacements: Arc<Matcher>,
    pub(crate) owner: TrustedCaptureOwner,
    pub(crate) artifact_id: String,
    pub(crate) session_id: String,
    pub(crate) intent_id: String,
    pub(crate) purpose: CapturePurpose,
}

pub(crate) struct ArtifactRelease<'a> {
    pub(crate) owner: &'a TrustedCaptureOwner,
    pub(crate) artifact_id: &'a str,
    pub(crate) lease_id: &'a str,
    pub(crate) retain_until_idle_expiry: bool,
    pub(crate) now: Instant,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BundleState {
    Recording,
    Sealed,
    Abandoned,
}

struct StoredArtifact {
    route: Option<Arc<crate::services::dictation::FrozenJobSettings>>,
    replacements: Arc<Matcher>,
    stopped_at: Option<Instant>,
    owner: TrustedCaptureOwner,
    metadata: AudioArtifactMetadata,
    segments: Vec<AudioSegment>,
    expires_at: Instant,
    leases: HashMap<String, Instant>,
    is_available: bool,
    state: BundleState,
}

impl StoredArtifact {
    fn next_reap_at(&self) -> Option<Instant> {
        if self.state == BundleState::Recording {
            return None;
        }
        match self.leases.values().copied().max() {
            Some(last_lease_expires_at) if !self.is_available => Some(last_lease_expires_at),
            Some(last_lease_expires_at) => Some(self.expires_at.max(last_lease_expires_at)),
            None => Some(self.expires_at),
        }
    }
}

pub(crate) struct ArtifactStore {
    // Automatic stop is replayed by the overlay. Keep only the latest
    // refused seal's identity and metadata, never audio or a model pin.
    // A newer refusal supersedes the previous one. An older transcription
    // request then returns invalid_job instead of too_many_jobs.
    rejected: Option<(TrustedCaptureOwner, AudioArtifactMetadata, Instant)>,
    entries: HashMap<String, StoredArtifact>,
    maximum_count: usize,
    maximum_bundle_bytes: usize,
    maximum_total_bytes: usize,
    artifact_ttl: Duration,
    lease_ttl: Duration,
    release_ttl: Duration,
}

impl ArtifactStore {
    pub(crate) fn new(policy: &AudioCapturePolicy) -> Self {
        Self {
            rejected: None,
            entries: HashMap::new(),
            maximum_count: policy.maximum_artifact_count,
            maximum_bundle_bytes: policy.maximum_artifact_bytes,
            maximum_total_bytes: policy.maximum_total_artifact_bytes,
            artifact_ttl: policy.artifact_ttl,
            lease_ttl: policy.lease_ttl,
            release_ttl: policy.release_ttl,
        }
    }

    pub(crate) fn create(
        &mut self,
        identity: BundleIdentity,
        now: Instant,
    ) -> Result<(), CaptureError> {
        self.reap(now);
        self.make_capacity(1, self.maximum_bundle_bytes)?;
        let metadata = AudioArtifactMetadata {
            interrupted: false,
            artifact_id: identity.artifact_id.clone(),
            session_id: identity.session_id,
            intent_id: identity.intent_id,
            purpose: identity.purpose,
            mime_type: "audio/wav",
            byte_size: 0,
            duration_ms: 0,
            sample_rate: SAMPLE_RATE,
            channel_count: CHANNEL_COUNT,
        };
        self.entries.insert(
            identity.artifact_id,
            StoredArtifact {
                route: identity.route,
                replacements: identity.replacements,
                owner: identity.owner,
                metadata,
                segments: Vec::new(),
                expires_at: now + self.artifact_ttl,
                leases: HashMap::new(),
                is_available: true,
                state: BundleState::Recording,
                stopped_at: None,
            },
        );
        Ok(())
    }

    pub(crate) fn append(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
        segment: AudioSegment,
        now: Instant,
    ) -> Result<(), CaptureError> {
        self.reap(now);
        let incoming_bytes = segment.bytes.as_ref().map_or(0, |bytes| bytes.len());
        let maximum_bytes = self.maximum_bundle_bytes;
        let entry = self.entry_for_owner(owner, artifact_id, "segment_append")?;
        if entry.metadata.byte_size.saturating_add(incoming_bytes) > maximum_bytes {
            return Err(CaptureError::new(
                CaptureErrorCode::ArtifactSizeLimit,
                "segment_append",
            ));
        }
        entry.metadata.byte_size += incoming_bytes;
        entry.metadata.duration_ms += segment.duration_ms;
        entry.segments.push(segment);
        Ok(())
    }

    pub(crate) fn seal(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
        duration_ms: u64,
        stopped_at: Instant,
        interrupted: bool,
        now: Instant,
    ) -> Result<AudioArtifactMetadata, CaptureError> {
        let ttl = self.artifact_ttl;
        let entry = self.entry_for_owner(owner, artifact_id, "artifact_seal")?;
        entry.state = BundleState::Sealed;
        entry.metadata.interrupted = interrupted;
        entry.stopped_at = Some(stopped_at);
        entry.metadata.duration_ms = duration_ms;
        entry.expires_at = now + ttl;
        Ok(entry.metadata.clone())
    }

    pub(crate) fn reject_sealed(
        &mut self,
        owner: TrustedCaptureOwner,
        id: String,
        at_capacity: bool,
    ) {
        let Some(entry) = self.entries.get(&id) else {
            return;
        };
        if entry.owner != owner || entry.state != BundleState::Sealed {
            return;
        }
        if at_capacity {
            self.rejected = Some((owner.clone(), entry.metadata.clone(), entry.expires_at));
        }
        let _ = self.discard(&owner, &id);
    }

    pub(crate) fn rejected_session(
        &self,
        owner: &TrustedCaptureOwner,
        session_id: &str,
        intent_id: &str,
    ) -> Option<&AudioArtifactMetadata> {
        let (original, metadata, _) = self.rejected.as_ref()?;
        (original == owner && metadata.session_id == session_id && metadata.intent_id == intent_id)
            .then_some(metadata)
    }

    pub(crate) fn find_session(
        &self,
        owner: &TrustedCaptureOwner,
        session_id: &str,
        intent_id: &str,
    ) -> Option<AudioArtifactMetadata> {
        self.entries
            .values()
            .find(|entry| {
                entry.owner == *owner
                    && entry.metadata.session_id == session_id
                    && entry.metadata.intent_id == intent_id
                    && entry.state == BundleState::Sealed
                    && entry.is_available
            })
            .map(|entry| entry.metadata.clone())
            .or_else(|| self.rejected_session(owner, session_id, intent_id).cloned())
    }

    pub(crate) fn lease(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
        now: Instant,
    ) -> Result<AudioArtifactLease, CaptureError> {
        self.reap(now);
        let lease_ttl = self.lease_ttl;
        let entry = self.entry_for_owner(owner, artifact_id, "artifact_lease")?;
        if !entry.is_available {
            return Err(CaptureError::new(
                CaptureErrorCode::ArtifactExpired,
                "artifact_lease",
            ));
        }
        let lease_id = uuid::Uuid::new_v4().to_string();
        entry.leases.insert(lease_id.clone(), now + lease_ttl);
        Ok(AudioArtifactLease {
            lease_id,
            route: entry.route.clone(),
            replacements: entry.replacements.clone(),
        })
    }

    pub(crate) fn read(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
        lease_id: &str,
        now: Instant,
    ) -> Result<NativeAudioArtifact, CaptureError> {
        self.reap(now);
        let entry = self.entry_for_owner(owner, artifact_id, "artifact_read")?;
        let is_valid = entry
            .leases
            .get(lease_id)
            .is_some_and(|expires_at| *expires_at > now);
        if !is_valid {
            return Err(CaptureError::new(
                CaptureErrorCode::ArtifactExpired,
                "artifact_read",
            ));
        }
        Ok(NativeAudioArtifact {
            stopped_at: entry.stopped_at,
            is_complete: entry.state == BundleState::Sealed,
            metadata: entry.metadata.clone(),
            segments: Arc::from(entry.segments.as_slice()),
        })
    }

    pub(crate) fn release(&mut self, request: ArtifactRelease<'_>) -> Result<(), CaptureError> {
        let ArtifactRelease {
            owner,
            artifact_id,
            lease_id,
            retain_until_idle_expiry,
            now,
        } = request;
        let release_ttl = self.release_ttl;
        let entry = self.entry_for_owner(owner, artifact_id, "artifact_release")?;
        let is_valid = entry
            .leases
            .remove(lease_id)
            .is_some_and(|expires_at| expires_at > now);
        if !is_valid {
            return Err(CaptureError::new(
                CaptureErrorCode::ArtifactExpired,
                "artifact_release",
            ));
        }
        if retain_until_idle_expiry && entry.leases.is_empty() {
            entry.expires_at = now + release_ttl;
        }
        if !retain_until_idle_expiry {
            entry.is_available = false;
        }
        if entry.leases.is_empty() && !entry.is_available {
            self.entries.remove(artifact_id);
        }
        Ok(())
    }

    pub(crate) fn discard(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
    ) -> Result<(), CaptureError> {
        let entry = self.entry_for_owner(owner, artifact_id, "artifact_discard")?;
        entry.is_available = false;
        if entry.state == BundleState::Recording {
            entry.state = BundleState::Abandoned;
        }
        if entry.leases.is_empty() {
            self.entries.remove(artifact_id);
        }
        Ok(())
    }

    pub(crate) fn discard_owner(&mut self, owner: &TrustedCaptureOwner) {
        self.entries.retain(|_, entry| entry.owner != *owner);
        self.rejected.take_if(|(original, _, _)| original == owner);
    }

    pub(crate) fn reap(&mut self, now: Instant) {
        self.rejected.take_if(|(_, _, expires)| *expires <= now);
        self.entries.retain(|_, entry| {
            entry.leases.retain(|_, expires_at| *expires_at > now);
            if entry.state == BundleState::Recording || !entry.leases.is_empty() {
                return true;
            }
            entry.is_available && entry.expires_at > now
        });
    }

    pub(crate) fn next_reap_at(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter_map(StoredArtifact::next_reap_at)
            .chain(self.rejected.as_ref().map(|(_, _, expires)| *expires))
            .min()
    }

    pub(crate) fn usage(&self) -> (usize, usize) {
        (
            self.entries.len(),
            self.entries
                .values()
                .map(|entry| entry.metadata.byte_size)
                .sum(),
        )
    }

    fn entry_for_owner(
        &mut self,
        owner: &TrustedCaptureOwner,
        artifact_id: &str,
        stage: &'static str,
    ) -> Result<&mut StoredArtifact, CaptureError> {
        let entry = self
            .entries
            .get_mut(artifact_id)
            .ok_or_else(|| CaptureError::new(CaptureErrorCode::ArtifactExpired, stage))?;
        if entry.owner != *owner {
            return Err(CaptureError::new(CaptureErrorCode::InvalidOwner, stage));
        }
        Ok(entry)
    }

    fn make_capacity(
        &mut self,
        incoming_count: usize,
        incoming_bytes: usize,
    ) -> Result<(), CaptureError> {
        while self.entries.len() + incoming_count > self.maximum_count
            || self
                .entries
                .values()
                .map(|entry| {
                    if entry.state == BundleState::Recording {
                        self.maximum_bundle_bytes
                    } else {
                        entry.metadata.byte_size
                    }
                })
                .sum::<usize>()
                .saturating_add(incoming_bytes)
                > self.maximum_total_bytes
        {
            let candidate = self
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.leases.is_empty()
                        && entry.state != BundleState::Recording
                        && !entry.metadata.interrupted
                })
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(id, _)| id.clone());
            let Some(artifact_id) = candidate else {
                return Err(CaptureError::new(
                    CaptureErrorCode::ArtifactCapacityReached,
                    "artifact_store",
                ));
            };
            self.entries.remove(&artifact_id);
        }
        Ok(())
    }
}

impl NativeAudioArtifact {
    pub(crate) fn whole_wav(&self) -> Arc<[u8]> {
        assemble_wav(&self.segments)
    }

    /// Select exactly two adjacent, encoded pieces, including during capture.
    pub(crate) fn pair_wav(&self, left: u32) -> Option<Arc<[u8]>> {
        let pair = self.segments.get(left as usize..left as usize + 2)?;
        if pair[0].ordinal != left || pair[1].ordinal != left + 1 {
            return None;
        }
        if pair
            .iter()
            .any(|piece| piece.bytes.as_ref().is_none_or(|bytes| bytes.len() <= 44))
        {
            return None;
        }
        Some(assemble_wav(pair))
    }
}

fn assemble_wav(segments: &[AudioSegment]) -> Arc<[u8]> {
    let mut pieces = segments
        .iter()
        .filter_map(|piece| Some((piece.bytes.as_ref()?, piece.protected_samples.as_ref())));
    let Some((first, first_range)) = pieces.next() else {
        return Arc::from([]);
    };
    let Some((_, last_range)) = pieces.clone().next_back() else {
        return Arc::clone(first);
    };
    let capacity = match (first_range, last_range) {
        (Some(first), Some(last)) => 44 + (last.end - first.start) * 2,
        _ => {
            first.len()
                + pieces
                    .clone()
                    .map(|(piece, _)| piece.len() - 44)
                    .sum::<usize>()
        }
    };
    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(first);
    for (piece, range) in pieces {
        if let (Some(origin), Some(current)) = (first_range, range) {
            // Restore both trimmed edges and entire silent ordinals, without
            // synthesizing any audio before the first or after the last word.
            bytes.resize(44 + (current.start - origin.start) * 2, 0);
        }
        bytes.extend_from_slice(&piece[44..]);
    }
    let data_length = (bytes.len() - 44) as u32;
    bytes[4..8].copy_from_slice(&(36 + data_length).to_le_bytes());
    bytes[40..44].copy_from_slice(&data_length.to_le_bytes());
    Arc::from(bytes)
}
