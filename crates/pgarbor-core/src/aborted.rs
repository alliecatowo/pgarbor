//! The ids of rolled-back transactions, so that `txid_status` can answer `aborted` (PostgreSQL
//! reads the commit log for this). An id is recorded when its transaction is rolled back after it
//! was given an id; ids that never got one are not transactions with an outcome and stay unknown.

use std::collections::BTreeSet;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub struct AbortedXids {
    ids: Mutex<BTreeSet<u64>>,
}

impl AbortedXids {
    pub fn new() -> AbortedXids {
        AbortedXids::default()
    }

    /// Record that the transaction `id` was rolled back.
    pub fn record(&self, id: u64) {
        // A poisoned lock still holds a complete set: the insert is a single step.
        self.ids.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id);
    }

    /// Whether the transaction `id` was rolled back.
    pub fn contains(&self, id: u64) -> bool {
        self.ids.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_the_rolled_back_ids() {
        let aborted = AbortedXids::new();
        assert!(!aborted.contains(1000));
        aborted.record(1000);
        assert!(aborted.contains(1000));
        assert!(!aborted.contains(1001));
    }
}
