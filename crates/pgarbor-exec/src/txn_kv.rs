use std::ops::Range;

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_common::rowver::PageRoom;
use pgarbor_common::{KvRead, Oid, RelId, Result, RowHeader, TxnId};
use pgarbor_core::attempt::AttemptMark;
use pgarbor_core::later::StorageChange;
use pgarbor_core::locks::{AdvisoryKey, AdvisoryMode, AdvisoryScope, LockMode, UnlockResult};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::sequence::{store as seqstore, SequenceParams, SequenceState};
use pgarbor_core::ssi::{IndexItem, IndexItems};
use pgarbor_core::txn::{DatabaseSource, OuterSnapshot, TxnSnapshot};
use pgarbor_core::versions::NewRows;
use pgarbor_core::{FrozenView, IsolationLevel, Replaced, TxnKv, WaitPolicy};

#[path = "txn_kv_locks.rs"]
mod locks;

pub use self::locks::catalog_change_concerns;
use super::txn_reader::Inner;
use super::{ExecTxn, FreeSlots, LatestRead};

impl ExecTxn for TxnKv<'_> {
    read_methods!();

    fn set_named_before_restart(&mut self, named: Option<(String, u32)>) {
        self.txn_mut().set_named_before_restart(named);
    }

    fn take_named_before_restart(&mut self) -> Option<(String, u32)> {
        self.txn_mut().take_named_before_restart()
    }

    fn output_left(&self) -> bool {
        self.txn().output_left()
    }

    fn set_output_left(&mut self, left: bool) -> bool {
        self.txn_mut().set_output_left(left)
    }

    fn check_interrupts(&self) -> Result<()> {
        self.txn().check_interrupts()
    }

    fn parallel_reader(&self) -> Option<&pgarbor_core::txn::Txn> {
        Some(self.txn())
    }

    fn put_no_key_update(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_no_key_update(self, key, value)
    }
    fn request_xid(&mut self) -> u64 {
        self.txn_mut().request_xid().0
    }
    fn note_long_values(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_LONG_VALUES);
    }
    fn note_builtin_family_members(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_BUILTIN_FAMILY_MEMBERS);
    }
    fn note_composite_versions(&mut self) {
        self.txn_mut().require_feature(pgarbor_core::FEATURE_COMPOSITE_VERSIONS);
    }
    fn end_and_restart(
        &mut self,
        commit: bool,
        after_end: &mut dyn FnMut(bool) -> Result<Option<pgarbor_core::types::TxnOptions>>,
    ) -> Result<()> {
        self.txn_mut().end_and_restart(commit, after_end)
    }
    fn set_transaction_modes(&mut self, modes: &pgarbor_sql::ir::TxnModes, no_query_yet: bool) -> Result<()> {
        use pgarbor_sql::ir::IsolationLevel as Sql;
        let txn = self.txn_mut();
        if no_query_yet {
            txn.release_snapshot();
        }
        let set = (|| {
            if let Some(level) = modes.isolation {
                txn.set_isolation(match level {
                    Sql::ReadUncommitted => IsolationLevel::ReadUncommitted,
                    Sql::ReadCommitted => IsolationLevel::ReadCommitted,
                    Sql::RepeatableRead => IsolationLevel::RepeatableRead,
                    Sql::Serializable => IsolationLevel::Serializable,
                })?;
            }
            if let Some(read_only) = modes.read_only {
                txn.set_read_only(read_only)?;
            }
            modes.deferrable.map_or(Ok(()), |deferrable| txn.set_deferrable(deferrable))
        })();
        txn.begin_statement()?;
        set
    }
    fn set_temp_writes(&mut self, on: bool) -> bool {
        self.txn_mut().set_temp_writes(on)
    }

    fn alloc_rowids(&mut self, relid: RelId, n: u64) -> Result<Range<u64>> {
        pgarbor_core::alloc::next_rowids(self.txn(), relid, n)
    }
    fn alloc_rows(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<NewRows> {
        self.txn_mut().alloc_rows(relid, sizes, reserve)
    }
    fn alloc_placed_slots(&mut self, relid: RelId, sizes: &[u32], reserve: u32) -> Result<Vec<u64>> {
        self.txn_mut().alloc_placed_slots(relid, sizes, reserve)
    }
    fn alloc_slot_near(&mut self, relid: RelId, page: Range<u64>, size: u32, reserve: u32) -> Result<u64> {
        self.txn_mut().alloc_slot_near(relid, page, size, reserve)
    }
    fn pin_pages(&mut self, relid: RelId, slots: [Option<u64>; 2]) -> usize {
        self.txn_mut().pin_pages(relid, slots)
    }
    fn unpin_pages(&mut self, mark: usize) {
        self.txn_mut().unpin_pages(mark);
    }
    fn begin_free_slots(&mut self, relid: RelId) -> Result<Option<FreeSlots>> {
        self.txn_mut().begin_free_slots(relid).map(Some)
    }

    fn has_restored_prepared(&self) -> bool {
        self.txn().has_restored_prepared()
    }
    fn free_slots(&mut self, relid: RelId, end: u64, runs: &[Range<u64>], rooms: &[PageRoom]) {
        self.txn_mut().free_slots(relid, end, runs, rooms);
    }
    fn alloc_slots(&mut self, relid: RelId, n: u64) -> Result<Range<u64>> {
        self.txn_mut().alloc_slots(relid, n)
    }
    fn new_storage(&mut self, relid: RelId) {
        self.txn_mut().new_storage(relid);
    }
    fn write_xid(&mut self) -> u64 {
        self.txn_mut().write_xid()
    }
    fn next_command(&mut self) -> Result<u32> {
        self.txn_mut().next_command()
    }
    fn lock_version(&mut self, relid: RelId, v: &RowHeader, mode: LockMode) {
        self.txn_mut().lock_version(relid, v, mode);
    }
    fn end_version(&mut self, relid: RelId, v: &RowHeader, cid: u32, mode: LockMode) -> u64 {
        self.txn_mut().end_version(relid, v, cid, mode)
    }
    fn export_snapshot(&mut self) -> Result<String> {
        self.txn_mut().export_snapshot()
    }

    fn note_replaced(&mut self, relid: RelId, rowid: u64, old: &RowHeader) {
        self.txn_mut().note_replaced(relid, rowid, old);
    }
    fn delete_fresh(&mut self, key: &[u8]) -> Result<()> {
        TxnKv::delete_fresh(self, key)
    }
    fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_fresh(self, key, value)
    }
    fn delete_without_existence_read(&mut self, key: &[u8]) -> Result<()> {
        TxnKv::delete_without_existence_read(self, key)
    }
    fn can_bulk_write(&mut self) -> bool {
        TxnKv::can_bulk_write(self)
    }
    fn can_bulk_insert(&mut self) -> bool {
        TxnKv::can_bulk_insert(self)
    }
    fn has_other_key_locks_with_prefixes(&self, prefixes: &[&[u8]]) -> bool {
        TxnKv::has_other_key_locks_with_prefixes(self, prefixes)
    }
    fn delete_range(&mut self, start: &[u8], end: &[u8]) -> Result<()> {
        TxnKv::delete_range(self, start, end)
    }
    fn put_sorted_fresh(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        TxnKv::put_sorted_fresh(self, entries)
    }
    fn put_sorted_fixed(&mut self, key_len: usize, val_len: usize, bytes: Vec<u8>) -> Result<()> {
        TxnKv::put_sorted_fixed(self, key_len, val_len, bytes)
    }
    fn put_sorted_packed(
        &mut self,
        key_offsets: Vec<u32>,
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    ) -> Result<()> {
        TxnKv::put_sorted_packed(self, key_offsets, val_offsets, keys, vals)
    }
    fn visit_prefix_raw(
        &self,
        start: &[u8],
        end: &[u8],
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        TxnKv::visit_prefix_raw(self, start, end, f)
    }
    fn count_prefix_range(&self, start: &[u8], end: &[u8]) -> Result<u64> {
        TxnKv::count_prefix_range(self, start, end)
    }
    fn reserve_sequence_batch(
        &mut self,
        relid: RelId,
        params: &SequenceParams,
        count: usize,
    ) -> Result<Option<Vec<i64>>> {
        TxnKv::reserve_sequence_batch(self, relid, params, count)
    }

    fn open_read_view(&mut self) -> Option<ReadView> {
        Some(TxnKv::open_read_view(self))
    }
    fn open_pinned_view(&mut self) -> Result<Option<ReadView>> {
        TxnKv::open_pinned_view(self).map(Some)
    }
    fn freeze(&mut self) -> Result<Option<FrozenView>> {
        TxnKv::freeze(self).map(Some)
    }

    fn begin_latest_read(&mut self) -> Result<Option<TxnSnapshot>> {
        self.txn_mut().begin_latest_read()
    }
    fn end_latest_read(&mut self, prior: TxnSnapshot) {
        self.txn_mut().end_latest_read(prior);
    }

    fn announce(&mut self, key: &[u8], item: u64, value: Vec<u8>) {
        self.txn_mut().announce(key, item, value);
    }

    fn release_key(&mut self, key: &[u8]) -> Result<()> {
        self.txn_mut().release_key(key)
    }

    fn move_row_away(&mut self, relid: RelId, rowid: u64) {
        self.txn_mut().move_row_away(relid, rowid);
    }

    fn wait_for_key(&mut self, key: &[u8], policy: WaitPolicy) -> Result<bool> {
        self.txn_mut().wait_for_key(key, policy)
    }

    fn wait_for_inplace_update(&mut self, key: &[u8]) -> Result<bool> {
        self.txn_mut().wait_for_inplace_update(key)
    }

    fn speculative_begin(&mut self) -> Result<()> {
        self.txn_mut().speculative_begin()
    }

    fn speculative_end(&mut self, keep: bool) -> Result<()> {
        self.txn_mut().speculative_end(keep)
    }

    fn speculative_row(&mut self, key: &[u8], rowid: u64, row: Vec<u8>) {
        self.txn_mut().speculative_row(key, rowid, row);
    }

    fn wait_for_speculative(&mut self, key: &[u8]) -> Result<bool> {
        self.txn_mut().wait_for_speculative(key)
    }

    fn rows_behind_key(&self, key: &[u8]) -> Vec<(u64, std::sync::Arc<[u8]>)> {
        self.txn().rows_behind_key(key)
    }

    fn lock_current(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LatestRead> {
        locks::lock_current(self, key, mode, policy)
    }

    fn set_untracked_reads(&mut self, on: bool) -> bool {
        self.txn_mut().set_untracked_reads(on)
    }

    fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        TxnKv::put_private(self, key, value)
    }

    fn unlock_relation(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().unlock_relation(relid, mode)
    }

    fn relation_locks_taken(&self) -> u64 {
        self.txn().relation_locks_taken()
    }

    fn note_schema_lock(&mut self, relid: RelId, mode: LockMode) {
        self.txn_mut().note_schema_lock(relid, mode);
    }

    fn lock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().lock_relation_session(relid, mode, WaitPolicy::Block)?;
        Ok(())
    }

    fn unlock_relation_session(&mut self, relid: RelId, mode: LockMode) -> Result<()> {
        self.txn_mut().unlock_relation_session(relid, mode)
    }

    fn lock_more(&mut self, relid: RelId, mode: LockMode) -> Result<bool> {
        locks::lock_more(self, relid, mode)
    }

    fn lock_named_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
        self.txn().check_not_failed()?;
        Ok(self.txn_mut().lock_relation(relid, mode, policy)? != pgarbor_core::AcquireResult::NotAvailable)
    }

    fn lock_relation(&mut self, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
        locks::lock_relation(self, relid, mode, policy)
    }


    fn storage_replaced(&self, relid: RelId) -> bool {
        !self.txn().storage_matches_head(relid)
    }

    fn catalog_change_concerns(&self, relid: RelId) -> Result<bool> {
        catalog_change_concerns(self, relid)
    }

    fn mark_attempt(&mut self) -> Result<Option<AttemptMark>> {
        self.txn_mut().mark_attempt().map(Some)
    }
    fn end_attempt(&mut self, mark: Option<AttemptMark>, abandoned: bool) -> Result<()> {
        match mark {
            Some(mark) if abandoned => self.txn_mut().abandon_attempt(mark),
            Some(mark) => self.txn_mut().keep_attempt(mark),
            None => Ok(()),
        }
    }

    fn pin_snapshot(&mut self) {
        self.txn_mut().pin_snapshot();
    }

    fn exchange_pinned_snapshot(&mut self) -> bool {
        self.txn_mut().exchange_pinned_snapshot()
    }

    fn unpin_snapshot(&mut self) {
        self.txn_mut().unpin_snapshot();
    }

    fn ensure_rewrite_snapshot(&mut self, tables: &[RelId]) -> Result<()> {
        locks::ensure_rewrite_snapshot(self, tables)
    }

    fn begin_table_read(&mut self, tables: &[RelId]) -> Result<Option<TxnSnapshot>> {
        locks::begin_table_read(self, tables)
    }

    fn refresh_snapshot(&mut self) -> Result<()> {
        self.txn_mut().begin_statement()
    }

    fn push_statement_snapshot(&mut self) -> Result<Option<OuterSnapshot>> {
        self.txn_mut().push_statement_snapshot()
    }

    fn pop_statement_snapshot(&mut self, outer: OuterSnapshot) -> Result<()> {
        let ddl_key = pgarbor_catalog::ddl_lock_key();
        let shared_key = pgarbor_catalog::shared_ddl_lock_key();
        let keys = [ddl_key.as_slice(), shared_key.as_slice()];
        self.txn_mut().pop_statement_snapshot(outer, &keys)
    }

    fn hide_snapshot(&mut self) {
        self.txn_mut().hide_snapshot();
    }

    fn wait_for_lockers(&mut self, relids: &[RelId], mode: LockMode) -> Result<()> {
        self.txn_mut().wait_for_lockers(relids, mode)
    }

    fn wait_for_readers_as_of(&mut self, limit: &TxnSnapshot) -> Result<()> {
        self.txn_mut().wait_for_readers_as_of(limit.commit_seq)
    }

    fn wait_for_older_snapshots(&mut self, limit: &TxnSnapshot) -> Result<()> {
        self.txn_mut().wait_for_older_snapshots(limit.commit_seq)
    }

    fn write_if_unchanged(&mut self, key: &[u8], value: Option<&[u8]>, unchanged: &[&[u8]]) -> Result<()> {
        self.txn_mut().write_if_unchanged(key, value, unchanged)
    }

    fn set_parallel_ddl(&mut self, on: bool) -> bool {
        self.txn_mut().set_parallel_ddl(on)
    }

    fn parallel_ddl(&self) -> bool {
        self.txn().parallel_ddl()
    }

    fn lock_object_name(&mut self, namespace: Oid, name: &str) -> Result<()> {
        locks::lock_object_name(self, namespace, name)
    }

    fn lock_ddl(&mut self) -> Result<()> {
        locks::lock_ddl(self)
    }

    fn lock_ddl_if_free(&mut self) -> Result<bool> {
        locks::lock_ddl_if_free(self)
    }

    fn try_lock_ddl(&mut self, shared_catalogs: bool) -> Result<bool> {
        locks::try_lock_ddl(self, shared_catalogs)
    }

    fn create_database(&mut self, oid: Oid, source: DatabaseSource) -> Result<()> {
        self.txn_mut().create_database(oid, source)
    }

    fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> {
        self.txn_mut().drop_database(oid, name, force)
    }

    fn lock_shared_ddl(&mut self) -> Result<()> {
        locks::lock_shared_ddl(self)
    }

    fn advisory_lock(&mut self, key: AdvisoryKey, mode: AdvisoryMode, scope: AdvisoryScope, wait: bool) -> Result<bool> {
        pgarbor_core::locks::advisory::lock(self.txn(), key, mode, scope, wait)
    }
    fn advisory_unlock(&mut self, key: AdvisoryKey, mode: AdvisoryMode) -> Result<UnlockResult> {
        pgarbor_core::locks::advisory::unlock(self.txn(), key, mode)
    }
    fn advisory_unlock_all(&mut self) -> Result<()> {
        pgarbor_core::locks::advisory::unlock_all(self.txn())
    }

    fn alloc_oid(&mut self, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
        pgarbor_core::alloc::next_oid(self.txn(), seed)
    }
    fn next_attribute_version(&mut self, above: u64) -> Result<u64> {
        self.txn().engine().next_attribute_version(above)
    }
    fn seq_nextval(&mut self, relid: RelId, params: &SequenceParams) -> Result<i64> {
        locks::lock_sequence(self, relid)?;
        seqstore::nextval(self.txn_mut(), relid, params)
    }
    fn seq_setval(&mut self, relid: RelId, params: &SequenceParams, value: i64, is_called: bool) -> Result<i64> {
        locks::lock_sequence(self, relid)?;
        seqstore::setval(self.txn_mut(), relid, params, value, is_called)
    }
    fn seq_create(&mut self, relid: RelId, params: &SequenceParams) -> Result<()> {
        seqstore::create(self.txn_mut(), relid, params)
    }
    fn seq_restart(&mut self, relid: RelId, value: i64) -> Result<()> {
        seqstore::restart(self.txn_mut(), relid, value)
    }
    fn seq_drop(&mut self, relid: RelId) -> Result<()> {
        seqstore::drop(self.txn_mut(), relid)
    }
    fn note_temp_drop(&mut self) {
        self.txn_mut().note_temp_drop();
    }
    fn keep_frozen_contents(&mut self, relation: RelId) -> Result<()> {
        self.txn_mut().keep_frozen_contents(relation)
    }
    fn note_storage_change(&mut self, relation: RelId, change: StorageChange) {
        self.txn_mut().note_storage_change(relation, change);
    }
    fn note_new_storage(&mut self, table: RelId, created: bool) {
        self.txn_mut().note_new_storage(table, created);
    }
    fn subxact_begin(&mut self) -> Result<usize> {
        self.txn_mut().begin_subxact()
    }
    fn subxact_release(&mut self, token: usize) -> Result<()> {
        self.txn_mut().release_subxact(token)
    }
    fn subxact_rollback(&mut self, token: usize) -> Result<()> {
        self.txn_mut().rollback_subxact(token)
    }
}
