//! What one transaction records about the row versions it writes, ends and locks (amendment
//! `pgarbor-common-row-versions`): its command counter, the ids of its subtransactions, and the slot
//! numbers (`ctid`) of the tables it rewrote.
use crate::alloc;
use crate::locks::mode::LockMode;
use crate::rowmarks::{EndedRun, Replaced, StorageKey};
use crate::txn::Txn;
use crate::types::SubXactId;
use pgarbor_common::{CommitSeq, PgError, RelId, Result, RowHeader, SqlState};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

/// Tables whose rows this transaction moved to a new, empty storage (TRUNCATE, VACUUM FULL, a
/// rewrite), which numbers its slots from 1.
pub(crate) type Storages = BTreeMap<RelId, NewStorage>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NewStorage {
    /// Fill of the page of the last slot.
    pub(crate) fill: pgarbor_common::page::PageFill,
    pub(crate) id: u64,
    pub(crate) next: u64,
}

#[derive(Debug, Default)]
pub(crate) struct TxnVersions {
    /// PG `currentCommandId`.
    pub(crate) command: u32,
    pub(crate) command_used: bool,
    /// Ids of the subtransactions that wrote, by subxact.
    pub(crate) sub_xids: BTreeMap<u32, u64>,
    /// Every id this transaction stamped or marked rows with, rolled-back subtransactions included.
    pub(crate) own: BTreeSet<u64>,
    /// PG combo command ids: (inserting, deleting command) of versions this transaction both wrote and
    /// ended, which have room for one number only.
    pub(crate) combos: HashMap<(u32, u32), u32>,
    pub(crate) ended: Vec<EndedRun>,
    /// Row ids of rows this transaction moved to another partition.
    pub(crate) moved_away: Vec<EndedRun>,
    /// Row ids of rows this transaction gave a version that FOR KEY SHARE of an older one conflicts with.
    pub(crate) rekeyed: Vec<EndedRun>,
    pub(crate) storages: Storages,
    /// Ended versions that no index entry points to: their line pointers come free when pruned.
    pub(crate) heap_only: BTreeSet<(RelId, u64)>,
    /// Tables that hold slots their row ids do not tell.
    pub(crate) moved: BTreeSet<RelId>,
    /// `(table, block)` of the pages that are not to be pruned for now.
    pub(crate) pinned: Vec<(RelId, u64)>,
}

/// The end of a run list, which the next version ended may lengthen.
struct Tail(usize, Option<EndedRun>);

impl Tail {
    fn of(runs: &[EndedRun]) -> Tail {
        Tail(runs.len(), runs.last().copied())
    }
    fn restore(self, runs: &mut Vec<EndedRun>) {
        let Tail(len, last) = self;
        runs.truncate(len);
        if let (Some(slot), Some(last)) = (runs.last_mut(), last) {
            *slot = last;
        }
    }
}

/// [`Txn::versions_mark`].
pub(crate) struct VersionsMark {
    command: u32,
    command_used: bool,
    ended: Tail,
    moved_away: Tail,
    rekeyed: Tail,
    storages: Storages,
}

impl Txn {
    pub(crate) fn versions_mark(&self) -> VersionsMark {
        let v = &self.versions;
        VersionsMark {
            command: v.command,
            command_used: v.command_used,
            ended: Tail::of(&v.ended),
            moved_away: Tail::of(&v.moved_away),
            rekeyed: Tail::of(&v.rekeyed),
            storages: v.storages(),
        }
    }

    /// Forget the versions ended since the mark, and the command ids and table storages taken since.
    pub(crate) fn restore_versions(&mut self, mark: VersionsMark) {
        // The rows of a table that was given new storage are gone with it.
        self.rollback_versions(SubXactId(u32::MAX), mark.storages);
        let v = &mut self.versions;
        v.command = mark.command;
        v.command_used = mark.command_used;
        mark.ended.restore(&mut v.ended);
        mark.moved_away.restore(&mut v.moved_away);
        mark.rekeyed.restore(&mut v.rekeyed);
    }
}

impl TxnVersions {
    /// PG `CommandCounterIncrement`: a command id no command used is not consumed.
    pub(crate) fn end_command(&mut self) -> Result<()> {
        if std::mem::take(&mut self.command_used) {
            self.command = self.command.checked_add(1).filter(|c| *c != u32::MAX).ok_or_else(|| {
                PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "cannot have more than 2^32-2 commands in a transaction",
                )
            })?;
        }
        Ok(())
    }

    /// The current command changes the catalog.
    pub(crate) fn use_command(&mut self) {
        self.command_used = true;
    }

    pub(crate) fn storages(&self) -> Storages {
        self.storages.clone()
    }

    fn combo(&mut self, cmin: u32, cmax: u32) -> u32 {
        let next = self.combos.len() as u32;
        *self.combos.entry((cmin, cmax)).or_insert(next)
    }

}

/// Add `n` (a slot or a row id) to `runs`.
fn extend(runs: &mut Vec<EndedRun>, xid: u64, key: StorageKey, n: u64) {
    if let Some(run) = runs.last_mut().filter(|r| r.xid == xid && r.key == key) {
        if run.last.checked_add(1) == Some(n) {
            run.last = n;
            return;
        }
    }
    runs.push(EndedRun { xid, key, first: n, last: n });
}

/// Row ids and slots of new rows: the first ones fill slots VACUUM freed, which places them before rows
/// with lower row ids, the others follow each other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRows {
    /// Row id, slot, and whether the row id does not tell its place.
    pub rows: Vec<(u64, u64, bool)>,
}

/// Slots reserved beyond the last one used when the counter is saved, so that a table's updates do not
/// write it with every commit. None for a table under 1024 slots: there the counter is exact.
fn reserve(next: u64) -> u64 {
    next.saturating_add(next / 1024)
}

impl Txn {
    /// Id that stamps the rows written now: that of the innermost subtransaction, assigned on first
    /// use after its parents' (PG `GetCurrentTransactionId`).
    pub fn write_xid(&mut self) -> u64 {
        // The id that `txid_current()` reports, so a row's `xmin` and `xmax` compare equal to it.
        let top = self.request_xid().0;
        self.versions.own.insert(top);
        if self.current_subxact() == SubXactId::TOP {
            return top;
        }
        let mut xid = top;
        for level in &self.savepoints {
            xid = *self.versions.sub_xids.entry(level.subxact.0).or_insert_with(|| self.engine.next_txn_id().0);
            self.versions.own.insert(xid);
        }
        xid
    }

    /// Whether `xid` is this transaction or a subtransaction of it (PG `TransactionIdIsCurrentTransactionId`). A row
    /// version with the id of a rolled-back subtransaction is not one that can be seen.
    pub fn is_own_xid(&self, xid: u64) -> bool {
        self.versions.own.contains(&xid)
    }

    /// Command id for a statement that writes or locks rows. Each caller gets its own: a statement
    /// nested in another (a trigger's, a function's) comes after it.
    pub fn next_command(&mut self) -> Result<u32> {
        self.versions.end_command()?;
        self.versions.command_used = true;
        Ok(self.versions.command)
    }

    pub(crate) fn storage_key(&self, relid: RelId) -> StorageKey {
        let storage = match self.versions.storages.get(&relid) {
            Some(new) => new.id,
            None => self.engine.ids().storage_of(&(self.branch, self.database, relid)),
        };
        StorageKey { branch: self.branch, database: self.database, relid, storage }
    }

    /// Row ids and slots of new rows with tuples of `sizes` bytes, on pages that keep `reserve` bytes free.
    pub fn alloc_rows(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<NewRows> {
        if sizes.is_empty() {
            return Ok(NewRows { rows: Vec::new() });
        }
        let own_storage = self.versions.storages.contains_key(&relid);
        let mut new = self.versions.storages.get(&relid).map(|s| (s.next, s.fill));
        let storage = new.as_mut().map(|(next, fill)| (next, fill));
        let (rows, saved) = alloc::place_rows(self, relid, sizes, reserve, storage)?;
        self.forget_reused(relid, rows.iter().filter(|r| r.2).map(|r| r.1));
        if let (Some((next, fill)), Some(storage)) = (new, self.versions.storages.get_mut(&relid)) {
            (storage.next, storage.fill) = (next, fill);
        }
        if saved || own_storage || rows.iter().any(|(rowid, slot, moved)| *moved || rowid != slot) {
            self.versions.moved.insert(relid);
        }
        Ok(NewRows { rows })
    }

    /// Slots in the table's new storage for the versions of `sizes` bytes that are rewritten into it.
    pub fn alloc_placed_slots(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<Vec<u64>> {
        if let Some(new) = self.versions.storages.get_mut(&relid) {
            let mut slots = Vec::with_capacity(sizes.len());
            for size in sizes {
                let slot = new.fill.place(new.next, *size, reserve);
                new.next = slot.checked_add(1).ok_or_else(|| alloc::exhausted_rowids(relid))?;
                slots.push(slot);
            }
            return Ok(slots);
        }
        self.versions.moved.insert(relid);
        sizes.iter().map(|size| alloc::place_slot(self, relid, *size, reserve)).collect()
    }

    /// The first slot of `relid` that no version has had.
    pub(crate) fn next_slot(&self, relid: RelId) -> Result<u64> {
        let (_, slots, _) = alloc::next_rows(self, relid, 0, 0)?;
        Ok(self.versions.storages.get(&relid).map_or(slots.start, |new| new.next))
    }

    /// The slot of the new version of an existing row: on the page of the old one, whose slots are `page`, if
    /// there is room, after pruning it if need be, else wherever a new row would go.
    pub fn alloc_slot_near(&mut self, relid: RelId, page: Range<u64>, size: u32, reserve: u32) -> Result<u64> {
        if !self.versions.storages.contains_key(&relid) {
            let block = pgarbor_common::page::block_of(page.start);
            // PG `heap_page_prune_opt` gives up on a page that is pinned elsewhere; pass horizon 0
            // immediately so pinned pages do not acquire the table lock twice.
            let initial_horizon = self.versions.pinned.contains(&(relid, block)).then_some(0);
            let (mut slot, mut freed, due) =
                alloc::place_on_page_or_append(self, relid, block, size, reserve, initial_horizon)?;
            if due {
                let horizon = self.removable_before(false);
                (slot, freed, _) =
                    alloc::place_on_page_or_append(self, relid, block, size, reserve, Some(horizon))?;
            }
            if !freed.is_empty() {
                self.stats.pruned(relid, freed.len());
                self.forget_reused(relid, freed.into_iter());
            }
            if let Some(slot) = slot {
                self.versions.moved.insert(relid);
                return Ok(slot);
            }
        }
        let slot = self.alloc_placed_slots(relid, &[size], reserve)?;
        slot.first().copied().ok_or_else(|| alloc::exhausted_rowids(relid))
    }

    /// The pages of `slots` of `relid` cannot be pruned until [`Txn::unpin_pages`] is given the mark
    /// returned here (PG buffer pins).
    pub fn pin_pages(&mut self, relid: RelId, slots: [Option<u64>; 2]) -> usize {
        let mark = self.versions.pinned.len();
        let pages = slots.into_iter().flatten().map(|slot| (relid, pgarbor_common::page::block_of(slot)));
        self.versions.pinned.extend(pages);
        mark
    }

    pub fn unpin_pages(&mut self, mark: usize) {
        self.versions.pinned.truncate(mark);
    }

    /// Nobody sees the versions these slots held: their marks must not stay for the next ones.
    fn forget_reused(&self, relid: RelId, slots: impl Iterator<Item = u64>) {
        let key = self.storage_key(relid);
        slots.for_each(|slot| self.engine.row_marks().forget_slots(&key, slot, slot));
    }

    /// Tell the page space which versions this committed transaction ended.
    fn record_dead(&self, ended: &[EndedRun], heap_only: &BTreeSet<(RelId, u64)>) {
        for run in ended.iter().filter(|run| run.key.storage == self.engine.ids().storage_of(&(self.branch, self.database, run.key.relid))) {
            let slots = (run.first..=run.last).map(|slot| (slot, run.xid, heap_only.contains(&(run.key.relid, slot))));
            self.engine.ids().versions_ended(&(self.branch, self.database, run.key.relid), slots);
        }
    }

    /// Rows ever inserted into `relid`, by any transaction, and row versions written to its storage. Rows
    /// that were rolled back or deleted count too, as their pages do in PostgreSQL.
    pub fn rows_written(&self, relid: RelId) -> Result<(u64, u64)> {
        let (rowids, ..) = alloc::next_rows(self, relid, 0, 0)?;
        Ok((rowids.start.saturating_sub(1), self.next_slot(relid)?.saturating_sub(1)))
    }

    /// Whether a row of `relid` can have another slot than its row id. A slot is taken from the counter before its row
    /// is written, so one counter is ahead of the other as soon as a row differs, or the commit saved the counter.
    pub fn rows_moved(&self, relid: RelId) -> Result<bool> {
        let (rowids, slots, saved) = alloc::next_rows(self, relid, 0, 0)?;
        let own = self.versions.moved.contains(&relid) || self.versions.storages.contains_key(&relid);
        Ok(saved || own || rowids.start != slots.start)
    }

    /// Slots for the new versions of `n` existing rows.
    pub fn alloc_slots(&mut self, relid: RelId, n: u64) -> Result<Range<u64>> {
        if let Some(new) = self.versions.storages.get_mut(&relid) {
            let start = new.next;
            new.next = start.checked_add(n).ok_or_else(|| alloc::exhausted_rowids(relid))?;
            return Ok(start..new.next);
        }
        self.versions.moved.insert(relid);
        Ok(alloc::next_rows(self, relid, 0, n)?.1)
    }

    /// The table gets a new, empty storage: slots start at 1 again if this transaction commits.
    pub fn new_storage(&mut self, relid: RelId) {
        let id = self.engine.ids().new_storage_id();
        self.versions.storages.insert(relid, NewStorage { id, next: 1, fill: Default::default() });
    }

    /// This transaction locked the row version `v` (PG `heap_lock_tuple`).
    pub fn lock_version(&mut self, relid: RelId, v: &RowHeader, mode: LockMode) {
        let xid = self.write_xid();
        let key = self.storage_key(relid);
        let own = |x: u64| self.versions.own.contains(&x);
        self.engine.row_marks().lock_version(key, v.slot, v.xmax, xid, &own, mode);
    }

    /// Command `cid` deletes or replaces the row version `v`, which takes the row lock `mode`
    /// (`ForNoKeyUpdate` if the replacement has the same key). Returns the `xmax` a replacement is
    /// written with.
    pub fn end_version(&mut self, relid: RelId, v: &RowHeader, cid: u32, mode: LockMode) -> u64 {
        let xid = self.write_xid();
        let key = self.storage_key(relid);
        let cid = if self.versions.own.contains(&v.xmin) { self.versions.combo(v.cid, cid) } else { cid };
        extend(&mut self.versions.ended, xid, key, v.slot);
        if v.root != v.slot {
            self.versions.heap_only.insert((relid, v.slot));
        }
        self.engine.row_marks().end_version(key, v.slot, v.xmax, xid, cid, mode)
    }

    /// How the row version `v` was replaced, `None` if it was not ([`crate::rowmarks::RowMarks::replaced`]).
    pub fn version_replaced(&self, relid: RelId, v: &RowHeader) -> Option<Replaced> {
        self.engine.row_marks().replaced(&self.storage_key(relid), v.slot)
    }

    /// The version `old` of row `rowid` was replaced by this transaction. If that took FOR UPDATE, because the key
    /// changed or the version was locked so before, whoever read this version or an older one learns it from
    /// [`Txn::rekeyed_since_snapshot`].
    pub fn note_replaced(&mut self, relid: RelId, rowid: u64, old: &RowHeader) {
        if self.version_replaced(relid, old).is_some_and(|r| !r.key_kept) {
            let xid = self.write_xid();
            let key = self.storage_key(relid);
            extend(&mut self.versions.rekeyed, xid, key, rowid);
        }
    }

    /// Whether a transaction that the snapshot does not see replaced a version of row `rowid` in a way that FOR KEY
    /// SHARE conflicts with. PG `heap_lock_updated_tuple` finds that on the way to the newest version.
    pub fn rekeyed_since_snapshot(&self, relid: RelId, rowid: u64) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else { return false };
        self.engine.row_marks().rekeyed_after(&self.storage_key(relid), rowid, snapshot.commit_seq)
    }

    /// This transaction deletes row `rowid` to store it in another partition.
    pub fn move_row_away(&mut self, relid: RelId, rowid: u64) {
        let xid = self.write_xid();
        let key = self.storage_key(relid);
        extend(&mut self.versions.moved_away, xid, key, rowid);
    }

    /// Whether a transaction that this one overlapped committed the move of row `rowid` to another partition.
    pub fn row_moved_away(&self, relid: RelId, rowid: u64) -> bool {
        self.engine.row_marks().moved_away(&self.storage_key(relid), rowid)
    }

    /// `xmax` and `cmin`/`cmax` of the row version `v` as of now. PostgreSQL stores one command id per
    /// version, so `cmin` and `cmax` read the same.
    pub fn version_state(&self, relid: RelId, v: &RowHeader) -> (u64, u32) {
        match self.engine.row_marks().get(&self.storage_key(relid), v.slot) {
            Some(mark) => (mark.xmax, mark.cid.unwrap_or(v.cid)),
            None => (v.xmax, v.cid),
        }
    }

    /// Whether another transaction that is still running deleted or replaced the row version `v`.
    pub fn ended_by_other(&self, relid: RelId, v: &RowHeader) -> bool {
        let own = |x: u64| self.versions.own.contains(&x);
        self.engine.row_marks().being_ended(&self.storage_key(relid), v.slot, &own)
    }

    /// `ROLLBACK TO`: the subtransactions from `from` on are over. Commands and slots stay consumed.
    pub(crate) fn rollback_versions(&mut self, from: SubXactId, storages: Storages) {
        let aborted: Vec<u64> = self.versions.sub_xids.range(from.0..).map(|(_, x)| *x).collect();
        let undone = std::mem::replace(&mut self.versions.storages, storages);
        for (relid, new) in undone {
            match self.versions.storages.get_mut(&relid) {
                Some(kept) if kept.id == new.id => kept.next = new.next,
                _ => {
                    let key = StorageKey { branch: self.branch, database: self.database, relid, storage: new.id };
                    self.engine.row_marks().forget_storage(&key);
                }
            }
        }
        if !aborted.is_empty() {
            self.versions.ended.retain(|run| !aborted.contains(&run.xid));
            self.versions.moved_away.retain(|run| !aborted.contains(&run.xid));
            self.versions.rekeyed.retain(|run| !aborted.contains(&run.xid));
            self.engine.row_marks().finish(&aborted, 0, Vec::new());
        }
    }

    /// Add the slot counters this commit must save to its writes. Runs inside the storage writer, so
    /// that a later commit never saves a smaller counter. Returns what [`Txn::slot_counters_saved`]
    /// records once the commit is durable.
    pub(crate) fn save_slot_counters(&mut self) -> Result<Vec<(RelId, u64)>> {
        let mut saved = Vec::new();
        for (relid, new) in self.versions.storages() {
            if new.next == 1 {
                self.overlay.delete(&pgarbor_common::rowver::slot_counter_key(relid))?;
            } else {
                saved.push((relid, reserve(new.next)));
            }
        }
        for relid in &self.versions.moved {
            if !self.versions.storages.contains_key(relid)
                && let Some(next) = self.engine.ids().unsaved_slots(&(self.branch, self.database, *relid))
            {
                saved.push((*relid, reserve(next)));
            }
        }
        // Scans in physical order pass over these without looking for rows in place.
        for relid in &self.versions.moved {
            for gap in self.engine.ids().take_gaps(&(self.branch, self.database, *relid)) {
                self.overlay.put(&pgarbor_common::rowver::vacated_key(*relid, gap.start), &gap.end.to_be_bytes())?;
            }
        }
        for (relid, next) in &saved {
            self.overlay.put(&pgarbor_common::rowver::slot_counter_key(*relid), &next.to_be_bytes())?;
        }
        Ok(saved)
    }

    /// The commit that wrote `saved` is durable. The tables' locks are still held.
    pub(crate) fn slot_counters_saved(&mut self, saved: &[(RelId, u64)]) {
        let of = |relid: RelId| (self.branch, self.database, relid);
        for (relid, new) in &self.versions.storages {
            let old = self.engine.ids().install_storage(&of(*relid), new.id, new.next);
            let key = StorageKey { branch: self.branch, database: self.database, relid: *relid, storage: old };
            self.engine.row_marks().forget_storage(&key);
        }
        for (relid, next) in saved {
            self.engine.ids().slots_saved(&of(*relid), *next);
        }
    }

    /// The transaction ended, `seq` tells with which commit: other transactions stop seeing it as a holder of
    /// rows. Idempotent.
    pub(crate) fn finish_versions(&mut self, seq: Option<CommitSeq>) {
        self.versions_finished = true;
        let committed = seq.is_some();
        let versions = std::mem::take(&mut self.versions);
        let marks = self.engine.row_marks();
        if !committed {
            for (relid, new) in &versions.storages {
                let key = StorageKey { branch: self.branch, database: self.database, relid: *relid, storage: new.id };
                marks.forget_storage(&key);
            }
        }
        if !versions.own.is_empty() {
            let horizon = self.engine.peek_next_txn_id();
            if let Some(seq) = seq {
                if !versions.moved_away.is_empty() {
                    marks.rows_moved(horizon, versions.moved_away);
                }
                if !versions.rekeyed.is_empty() {
                    marks.rows_rekeyed(horizon, seq, versions.rekeyed);
                }
            }
            if committed && !versions.ended.is_empty() {
                self.record_dead(&versions.ended, &versions.heap_only);
            }
            let ended = if committed { versions.ended } else { Vec::new() };
            // Avoid heap allocation on the dominant single-xid transaction path.
            if versions.own.len() == 1 {
                if let Some(&only) = versions.own.iter().next() {
                    marks.finish(&[only], horizon, ended);
                }
            } else {
                let own: Vec<u64> = versions.own.into_iter().collect();
                marks.finish(&own, horizon, ended);
            }
        }
        // Check lock-free atomics first and compute `oldest` outside all RowMarks locks so
        // SessionRegistry contention never happens inside row-mark critical sections.
        marks.prune(|| {
            // Read first: an importer is listed before the exporter it copies is dropped.
            let imported = self.engine.exported.horizon().unwrap_or(u64::MAX);
            let mut oldest = imported;
            let own_id = self.session.id;
            self.engine.for_each_transaction_session(|s| {
                if s.id != own_id
                    && let Some(x) = s.current_txn()
                {
                    oldest = oldest.min(x.0);
                }
            });
            oldest
        });
    }
}
