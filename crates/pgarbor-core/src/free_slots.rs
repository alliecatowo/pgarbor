//! Slots of a table that VACUUM found empty and that new row versions fill before the table grows
//! (amendment `exec-row-order`): PostgreSQL's free line pointers and free space map.
//!
//! Like the slot counters, the slots handed out are not transactional: a slot taken by a transaction that
//! rolls back stays empty until the next VACUUM. The list VACUUM made is also stored in the branch
//! (`rowver::positions_key`). A process that opens the file takes from it the slots that rows have since
//! filled; each of those rows has a position record.
use crate::rowmarks::RowMarks;
use crate::txn::Txn;
use pgarbor_common::rowver::{decode_free_slots, position_key, positions_key, split_position};
use pgarbor_common::{KvRead, RelId, Result};
use std::collections::BTreeMap;
use std::ops::{Bound, Range};

/// Runs of free slots: first -> end (exclusive).
#[derive(Clone, Debug, Default)]
pub(crate) struct FreeSlots(BTreeMap<u64, u64>);

impl FreeSlots {
    pub(crate) fn new(runs: &[Range<u64>]) -> FreeSlots {
        FreeSlots(runs.iter().filter(|r| !r.is_empty()).map(|r| (r.start, r.end)).collect())
    }

    /// What is left of the list stored for `relid` in `tree`.
    pub(crate) fn load(tree: &dyn KvRead, relid: RelId) -> Result<FreeSlots> {
        let Some(value) = tree.get(&positions_key(relid))? else { return Ok(FreeSlots::default()) };
        let mut free = FreeSlots::new(&decode_free_slots(&value)?);
        let Some(end) = free.0.values().next_back().copied() else { return Ok(free) };
        let (from, to) = (position_key(relid, 0), position_key(relid, end));
        for entry in tree.scan(Bound::Included(&from), Bound::Excluded(&to))? {
            let (key, value) = entry?;
            free.remove(split_position(&key, &value)?.0);
        }
        Ok(free)
    }

    /// The first free slot in `within`, which is not free any more.
    pub(crate) fn take(&mut self, within: Range<u64>) -> Option<u64> {
        let before = self.0.range(..=within.start).next_back().filter(|(_, end)| **end > within.start);
        let (&start, _) = before.or_else(|| self.0.range(within.start..).next())?;
        let slot = start.max(within.start);
        if slot >= within.end {
            return None;
        }
        self.remove(slot);
        Some(slot)
    }

    fn remove(&mut self, slot: u64) {
        let Some((&start, &end)) = self.0.range(..=slot).next_back().filter(|(_, end)| **end > slot) else { return };
        self.0.remove(&start);
        if start < slot {
            self.0.insert(start, slot);
        }
        if slot + 1 < end {
            self.0.insert(slot + 1, end);
        }
    }
}

impl Txn {
    /// Before VACUUM looks for empty slots of `relid`, whose writers it has locked out for the moment: the
    /// first slot no version has had, and the slots that were free. Versions written from now on get that slot
    /// or later ones. `None`: another transaction is open, so it may still see versions that have ended, and
    /// none can make room yet.
    pub fn begin_free_slots(&mut self, relid: RelId) -> Result<Option<(u64, Vec<Range<u64>>)>> {
        let own = self.session.id;
        if self.engine.transaction_sessions().iter().any(|s| s.id != own && s.activity().txn.is_some()) {
            return Ok(None);
        }
        // Nobody can see the ended versions, whose marks would outlive the next use of their slots.
        self.engine.row_marks().prune(|| u64::MAX);
        let next = self.next_slot(relid)?;
        let free = self.engine.ids().set_free_slots(&(self.branch, self.database, relid), FreeSlots::default());
        Ok(Some((next, free.0.into_iter().map(|(start, end)| start..end).collect())))
    }

    /// No version of `relid` is in `runs`, which [`Txn::begin_free_slots`] was asked for: fill them first.
    pub fn free_slots(&mut self, relid: RelId, runs: &[Range<u64>]) {
        let key = self.storage_key(relid);
        let marks: &RowMarks = self.engine.row_marks();
        runs.iter().filter(|r| !r.is_empty()).for_each(|r| marks.forget_slots(&key, r.start, r.end - 1));
        self.engine.ids().set_free_slots(&(self.branch, self.database, relid), FreeSlots::new(runs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::rowver::{encode_free_slots, position_value};
    use pgarbor_common::{KvWrite, MemKv};

    #[test]
    fn slots_are_taken_from_the_first_on() {
        let mut free = FreeSlots::new(&[2..4, 7..8, 10..20]);
        assert_eq!([free.take(0..u64::MAX), free.take(12..15), free.take(4..7), free.take(0..u64::MAX)], [Some(2), Some(12), None, Some(3)]);
        assert_eq!([free.take(0..u64::MAX), free.take(11..14), free.take(11..14), free.take(11..14)], [Some(7), Some(11), Some(13), None]);
        assert_eq!(free.0.into_iter().collect::<Vec<_>>(), [(10, 11), (14, 20)]);
    }

    #[test]
    fn a_stored_list_leaves_out_the_slots_filled_since() -> Result<()> {
        let mut kv = MemKv::default();
        kv.put(&positions_key(16384), &encode_free_slots(&[2..4, 9..10]))?;
        kv.put(&position_key(16384, 3), &position_value(70))?;
        kv.put(&position_key(16384, 12), &position_value(5))?;
        kv.put(&position_key(16385, 2), &position_value(1))?;
        assert_eq!(FreeSlots::load(&kv, 16384)?.0.into_iter().collect::<Vec<_>>(), [(2, 3), (9, 10)]);
        assert!(FreeSlots::load(&kv, 16385)?.0.is_empty());
        Ok(())
    }
}
