//! A reservation spans permission, capture, the sealed artifact and delivery.
//! A transition excludes new work while its owner performs I/O without this lock.
use super::*;
use std::sync::{Mutex, OnceLock, Weak};
use std::time::Instant;

#[derive(Debug, Default)]
struct Lease {
    retired: AtomicBool,
    expires: OnceLock<Instant>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Activity {
    lease: Arc<Lease>,
    pub epoch: u64,
}

impl Activity {
    pub fn retire(&self) {
        self.lease.retired.store(true, Ordering::Release);
    }
    pub fn delivery(&self, expires: Instant) -> Self {
        let _ = self.lease.expires.set(expires);
        self.clone()
    }
}

#[derive(Default)]
pub(super) struct Admission {
    epoch: u64,
    serial: u64,
    transitioning: bool,
    polish_setup: Weak<()>,
    pub closed: bool,
    work: Vec<Weak<Lease>>,
}

impl Admission {
    fn prune(&mut self) {
        let now = Instant::now();
        self.work.retain(|lease| {
            lease.upgrade().is_some_and(|l| {
                !l.retired.load(Ordering::Acquire) && l.expires.get().is_none_or(|t| *t > now)
            })
        });
    }
}

#[derive(Default)]
pub(crate) struct Supervisor {
    pub(super) admission: Mutex<Admission>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(super) process: process::Slot,
}

pub(crate) struct Transition<'a>(&'a Supervisor);
impl Drop for Transition<'_> {
    fn drop(&mut self) {
        self.0.admission.lock().unwrap().transitioning = false;
    }
}

impl Transition<'_> {
    pub fn serial(&self) -> u64 {
        self.0.admission.lock().unwrap().serial
    }

    pub fn advance(&self) -> u64 {
        let mut gate = self.0.admission.lock().unwrap();
        gate.epoch += 1;
        gate.epoch
    }
}

impl Supervisor {
    // The owner keeps only the lease while doing I/O. Reads and active inference
    // need no setup slot. Capture can still invalidate setup via the serial.
    pub fn reserve_polish_setup(&self) -> Result<Arc<()>, &'static str> {
        let mut gate = self.admission.lock().map_err(|_| "busy")?;
        if gate.closed || gate.polish_setup.upgrade().is_some() {
            return Err("busy");
        }
        let lease = Arc::new(());
        gate.polish_setup = Arc::downgrade(&lease);
        Ok(lease)
    }

    pub fn epoch(&self) -> u64 {
        self.admission.lock().unwrap().epoch
    }

    pub fn admit(&self, expected: Option<u64>) -> Result<Activity, SttJobError> {
        let mut gate = self.admission.lock().map_err(|_| SttJobError::invalid())?;
        if gate.closed || expected.is_some_and(|epoch| epoch != gate.epoch) {
            return Err(SttJobError::invalid());
        }
        if gate.transitioning {
            return Err(SttJobError::new(
                SttJobErrorCode::ArtifactBusy,
                SttJobStage::Local,
                true,
                "The engine is busy. Try again.",
            ));
        }
        gate.prune();
        let activity = Activity {
            epoch: gate.epoch,
            ..Default::default()
        };
        gate.serial += 1;
        gate.work.push(Arc::downgrade(&activity.lease));
        Ok(activity)
    }

    pub fn transition(&self) -> Result<Transition<'_>, &'static str> {
        let mut gate = self.admission.lock().map_err(|_| "source_unavailable")?;
        gate.prune();
        if gate.closed || gate.transitioning || !gate.work.is_empty() {
            return Err("dictation_busy");
        }
        gate.transitioning = true;
        Ok(Transition(self))
    }

    pub fn close_admission(&self) {
        self.admission.lock().unwrap().closed = true;
    }

    pub fn shutdown(&self) -> Result<(), &'static str> {
        self.close_admission();
        self.unload(None)
    }

    pub fn status(&self) -> Status {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return self.process.status();
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        Status::default()
    }

    pub fn unload(&self, proof: Option<(ModelId, u64)>) -> Result<(), &'static str> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return self.process.unload(proof);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        proof.is_none().then_some(()).ok_or("engine_unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_covers_both_orders_and_rejects_stale_epochs() {
        let supervisor = Supervisor::default();
        let capture = supervisor.admit(None).unwrap();
        assert!(supervisor.transition().is_err());
        let delivery = capture.delivery(Instant::now() + std::time::Duration::from_secs(60));
        drop(capture);
        assert!(supervisor.transition().is_err());
        drop(delivery);
        let switch = supervisor.transition().unwrap();
        assert!(supervisor.admit(None).is_err());
        assert!(supervisor.admit(Some(0)).unwrap_err().retryable);
        assert!(supervisor.transition().is_err());
        assert_eq!(switch.advance(), 1);
        drop(switch);
        assert!(!supervisor.admit(Some(0)).unwrap_err().retryable);
        let retry = supervisor.admit(Some(1)).unwrap();
        assert!(supervisor.transition().is_err());
        retry.retire();
        assert!(supervisor.transition().is_ok());
        supervisor.shutdown().unwrap();
        assert!(supervisor.admit(None).is_err());
    }
}
