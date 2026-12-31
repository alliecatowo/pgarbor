//! Connection admission counters (WIRE-10). Fully implemented, frozen (v1).
//!
//! Two gates protect the server:
//! * `threads`: every accepted socket that got a handler thread (including those still in startup).
//!   Capacity `max_connections * 2 + 16`; beyond it the accept loop closes the socket immediately
//!   without spawning anything (flood protection, no protocol reply).
//! * `sessions`: established sessions (after authentication). Capacity `max_connections`; beyond it the
//!   handler sends FATAL `53300 sorry, too many clients already` and closes. (The engine enforces
//!   `max_sessions` as well; its error is also sent as FATAL.)
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Counting gate with RAII permits.
#[derive(Debug)]
pub struct ConnGate {
    max: usize,
    active: AtomicUsize,
}

/// A held permit; released on drop.
#[derive(Debug)]
pub struct ConnGuard {
    gate: Arc<ConnGate>,
}

/// Privilege tier of an authenticated role for connection reservation checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnTier {
    Regular,
    Reserved,
    Superuser,
}

/// Reason a session slot could not be acquired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnReject {
    Full,
    ReservedOnly,
    SuperuserOnly,
}

impl ConnGate {
    pub fn new(max: usize) -> Arc<ConnGate> {
        Arc::new(ConnGate { max, active: AtomicUsize::new(0) })
    }
    /// Take a permit if fewer than `max` are held.
    pub fn try_acquire(self: &Arc<Self>) -> Option<ConnGuard> {
        self.try_acquire_with_tier(0, 0, ConnTier::Superuser).ok()
    }
    /// Take a permit enforcing `reserved_connections` and `superuser_reserved_connections` tiers.
    pub fn try_acquire_with_tier(
        self: &Arc<Self>,
        reserved: usize,
        superuser_reserved: usize,
        tier: ConnTier,
    ) -> std::result::Result<ConnGuard, ConnReject> {
        let mut cur = self.active.load(Ordering::Acquire);
        let su_floor = self.max.saturating_sub(superuser_reserved);
        let res_floor = su_floor.saturating_sub(reserved);
        loop {
            if cur >= self.max {
                return Err(ConnReject::Full);
            }
            if cur >= su_floor && tier != ConnTier::Superuser {
                return Err(ConnReject::SuperuserOnly);
            }
            if cur >= res_floor && tier == ConnTier::Regular {
                return Err(ConnReject::ReservedOnly);
            }
            match self.active.compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Ok(ConnGuard { gate: Arc::clone(self) }),
                Err(actual) => cur = actual,
            }
        }
    }
    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
    pub fn capacity(&self) -> usize {
        self.max
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.gate.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_tier_reservation_enforcement_and_drop() {
        let g = ConnGate::new(4);
        // max=4, superuser_reserved=2 (floor 2), reserved=1 (floor 1).
        let r1 = g.try_acquire_with_tier(1, 2, ConnTier::Regular).expect("slot 1 regular");
        assert_eq!(g.try_acquire_with_tier(1, 2, ConnTier::Regular).unwrap_err(), ConnReject::ReservedOnly);
        let res1 = g.try_acquire_with_tier(1, 2, ConnTier::Reserved).expect("slot 2 reserved");
        assert_eq!(g.try_acquire_with_tier(1, 2, ConnTier::Reserved).unwrap_err(), ConnReject::SuperuserOnly);
        assert_eq!(g.try_acquire_with_tier(1, 2, ConnTier::Regular).unwrap_err(), ConnReject::SuperuserOnly);
        let su1 = g.try_acquire_with_tier(1, 2, ConnTier::Superuser).expect("slot 3 su");
        let _su2 = g.try_acquire_with_tier(1, 2, ConnTier::Superuser).expect("slot 4 su");
        assert_eq!(g.try_acquire_with_tier(1, 2, ConnTier::Superuser).unwrap_err(), ConnReject::Full);
        drop(su1);
        assert_eq!(g.active(), 3);
        assert_eq!(g.try_acquire_with_tier(1, 2, ConnTier::Reserved).unwrap_err(), ConnReject::SuperuserOnly);
        drop(res1);
        drop(r1);
        assert_eq!(g.active(), 1);
        assert!(g.try_acquire_with_tier(1, 2, ConnTier::Reserved).is_ok());
    }

    #[test]
    fn permits_are_bounded_and_released() {
        let g = ConnGate::new(2);
        let a = g.try_acquire().unwrap();
        let _b = g.try_acquire().unwrap();
        assert!(g.try_acquire().is_none());
        drop(a);
        assert_eq!(g.active(), 1);
        assert!(g.try_acquire().is_some());
    }
}
