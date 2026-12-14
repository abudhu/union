//! Monotonic, time-checked input ownership and injected-input ledger.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const LEASE_TIMEOUT_MS: u64 = 1000;
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub scan: u16,
    pub extended: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HeldInput {
    Key(Key),
    Button(MouseButton),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseError {
    WrongId,
    Dead,
    Expired,
    ClockRegressed,
    TimeOverflow,
}
#[derive(Debug)]
pub struct Lease {
    id: u64,
    deadline_ms: Option<u64>,
    last_now_ms: u64,
    held: BTreeSet<HeldInput>,
}
impl Lease {
    /// Check before native up: never release an input absent from this ledger.
    pub fn is_held(&self, input: HeldInput) -> bool {
        self.held.contains(&input)
    }
    /// The host assigns strictly increasing IDs within one authenticated session.
    pub fn new(id: u64, now_ms: u64) -> Result<Self, LeaseError> {
        let deadline = now_ms
            .checked_add(LEASE_TIMEOUT_MS)
            .ok_or(LeaseError::TimeOverflow)?;
        Ok(Self {
            id,
            deadline_ms: Some(deadline),
            last_now_ms: now_ms,
            held: BTreeSet::new(),
        })
    }
    /// Rejecting an event never discards the cleanup ledger. After any error,
    /// the host must call `expire(now_ms)` (or local `release_all`) and inject it.
    pub fn validate(&mut self, id: u64, now_ms: u64) -> Result<(), LeaseError> {
        if id != self.id {
            return Err(LeaseError::WrongId);
        }
        self.check_time(now_ms)
    }
    fn check_time(&mut self, now_ms: u64) -> Result<(), LeaseError> {
        let deadline = self.deadline_ms.ok_or(LeaseError::Dead)?;
        if now_ms < self.last_now_ms {
            self.deadline_ms = None;
            return Err(LeaseError::ClockRegressed);
        }
        self.last_now_ms = now_ms;
        if now_ms >= deadline {
            self.deadline_ms = None;
            return Err(LeaseError::Expired);
        }
        Ok(())
    }
    /// Only a live, correctly addressed heartbeat can renew a lease.
    pub fn heartbeat(&mut self, id: u64, now_ms: u64) -> Result<(), LeaseError> {
        self.validate(id, now_ms)?;
        match now_ms.checked_add(LEASE_TIMEOUT_MS) {
            Some(deadline) => {
                self.deadline_ms = Some(deadline);
                Ok(())
            }
            None => {
                self.deadline_ms = None;
                Err(LeaseError::TimeOverflow)
            }
        }
    }
    /// Record a successful injected down, not a local/physical input. Returns
    /// false for a repeat. Serialize validate → native injection → record on
    /// the host worker using the same monotonic timestamp; see protocol docs.
    pub fn press(&mut self, id: u64, now_ms: u64, input: HeldInput) -> Result<bool, LeaseError> {
        self.validate(id, now_ms)?;
        Ok(self.held.insert(input))
    }
    /// Remove only after successful native up; a missing entry is a no-op.
    pub fn release(&mut self, id: u64, now_ms: u64, input: HeldInput) -> Result<bool, LeaseError> {
        self.validate(id, now_ms)?;
        Ok(self.held.remove(&input))
    }
    /// Poll on a dedicated watchdog and after event rejection. Closing due to
    /// regression, expiry or an earlier error returns pending native ups once.
    #[must_use = "inject all returned releases, retaining any native failures for retry"]
    pub fn expire(&mut self, now_ms: u64) -> Vec<HeldInput> {
        if self.check_time(now_ms).is_err() {
            self.release_all()
        } else {
            Vec::new()
        }
    }
    /// Local unconditional revoke. A remote request must validate its ID first.
    #[must_use = "inject all returned releases, retaining any native failures for retry"]
    pub fn release_all(&mut self) -> Vec<HeldInput> {
        self.deadline_ms = None;
        std::mem::take(&mut self.held).into_iter().collect()
    }
}
