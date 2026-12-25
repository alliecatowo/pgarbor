//! The single write transaction and the container commit protocol (STORE-09, STORE-10, STORE-18).
//! Lease STO-12 (opus): `read_page`, `alloc_page`, `write_page`, `release_page`, `spill`,
//! `commit`. Everything else here is implemented.
//!
//! # Page ownership inside a txn
//! - Committed pages: ids `1..=base.page_count`. Read through the shared pager/cache, never written.
//! - Private pages: ids `base.page_count+1 .. next_page`, allocated by this txn. Live versions are in
//!   `dirty` (in memory) or `spilled` (already written to the file past the committed end; read
//!   back uncached). Private pages may be overwritten in place and released for reuse
//!   (`free_private`). A private page is never inserted into the shared cache before commit.
//!
//! # Commit protocol (CONTRACT — ARCHITECTURE §5, byte order of operations matters)
//! 0. No dirty/spilled pages and `directory_root == base.directory_root` → return
//!    `Ok(base.commit_seq)` without any I/O.
//! 1. `page_count = max(base.page_count, highest id in dirty ∪ spilled)`. Released private ids above
//!    it are simply forgotten; released ids below it are unreachable holes (garbage).
//! 2. Encode every dirty page (`encode_page(ps, page)`; header commit_seq = `self.commit_seq`) and
//!    `pager.write_pages`. Failure → return the error; container NOT poisoned (the superblock is
//!    untouched, the pages are unreachable; a later txn reuses those ids).
//! 3. `sync_data` (SyncMode::Full only). Failure → poison (`inner.poison(msg)`), return error.
//!    (Conservative: after a failed fsync the kernel may have dropped dirty pages — PG treats
//!    this as PANIC, see src/backend/storage/file/fd.c `data_sync_elevel`.)
//! 4. `new_sb = Superblock{commit_seq: base+1, directory_root, page_count, ..base}`; write
//!    `new_sb.encode()` to slot `1 - base_slot`. Failure → poison, return error.
//! 5. `sync_data` (Full only). Failure → poison, return error. (The new superblock may or may not
//!    be durable; only recovery can tell, so no further writes are allowed in this process.)
//! 6. Publish `ContainerState{pager, sb: new_sb, slot: 1 - base_slot}`; `writer.commits += 1`.
//! 7. Insert the committed dirty pages into the pager cache (errors ignored: the commit is already
//!    durable and acknowledged-ready; the cache is an optimization).
//! 8. Return `Ok(new_sb.commit_seq)`. Only now may a caller acknowledge COMMIT to a client.
//!
//! Dropping a `WriteTxn` without `commit` aborts it: nothing is published, private pages become
//! garbage past the committed end (recovery truncates them; the next txn overwrites them).
use crate::batch::WriteBatch;
use crate::btree;
use crate::btree::long_key::{self, KeyIter};
use crate::container::handle::{ContainerInner, WriterState};
use crate::container::tree_writer::TreeWriter;
#[allow(unused_imports)]
use crate::error;
use crate::format::consts::{PageKind, FEATURE_ROW_PLACEMENT};
#[allow(unused_imports)]
use crate::format::page::{encode_page, Page, PageRef};
use crate::format::consts::max_page_count;
use crate::format::superblock::Superblock;
use crate::pager::{PageSink, PageSource, Pager};
use pgarbor_common::{CommitSeq, KvIter, PageId, PgError, Result};
use std::collections::{HashMap, HashSet};
use std::ops::Bound;
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard};

// CONTRACT
/// Saved boundary inside a [`WriteTxn`] after freezing earlier pages, allowing a failed member's
/// changes to be rolled back without disturbing earlier frozen members in the same write txn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteCheckpoint {
    directory_root: PageId,
    next_page: u64,
    frozen_page: u64,
    released_shared: u64,
    required_features: u64,
}

// CONTRACT
/// The container's single writer. Holds the writer mutex until committed or dropped. Not `Send`
/// (it holds a `MutexGuard`); use it on one thread.
pub struct WriteTxn<'c> {
    pub(crate) inner: &'c ContainerInner,
    pub(crate) guard: MutexGuard<'c, WriterState>,
    pub(crate) pager: Arc<Pager>,
    pub(crate) base: Superblock,
    /// Superblock slot holding `base`.
    pub(crate) base_slot: usize,
    /// `base.commit_seq + 1`; stamped into every page header this txn writes.
    pub(crate) commit_seq: CommitSeq,
    pub(crate) directory_root: PageId,
    /// Highest page id frozen against in-place CoW overwrite or reuse in this txn.
    /// Starts at `base.page_count`; advances on [`WriteTxn::freeze_private`] so later
    /// members in a group commit cannot overwrite an earlier member's pages.
    pub(crate) frozen_page: u64,
    /// Next never-allocated id (starts at `base.page_count + 1`).
    pub(crate) next_page: u64,
    pub(crate) dirty: HashMap<u64, PageRef>,
    pub(crate) spilled: HashSet<u64>,
    pub(crate) free_private: Vec<PageId>,
    /// Sum of `payload.len()` over `dirty`.
    pub(crate) dirty_bytes: usize,
    /// Committed pages released by CoW replacement (space accounting only).
    pub(crate) released_shared: u64,
    pub(crate) spill_threshold: usize,
    /// [`WriteTxn::require_feature`] bits.
    required_features: u64,
}

impl std::fmt::Debug for WriteTxn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteTxn")
            .field("base_seq", &self.base.commit_seq)
            .field("directory_root", &self.directory_root)
            .field("frozen_page", &self.frozen_page)
            .field("next_page", &self.next_page)
            .field("dirty", &self.dirty.len())
            .field("spilled", &self.spilled.len())
            .finish()
    }
}

impl<'c> WriteTxn<'c> {
    /// Acquire the writer mutex (blocking) and snapshot the published state.
    pub(crate) fn begin(inner: &'c ContainerInner) -> Result<WriteTxn<'c>> {
        inner.check_writable()?;
        let guard = inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        // Another writer may have poisoned the container while we waited.
        inner.check_writable()?;
        let st = inner.writer_base();
        if st.sb.commit_seq.0 >= u64::MAX - 1 {
            return Err(error::corrupt("commit sequence exhausted"));
        }
        Ok(WriteTxn {
            inner,
            guard,
            pager: st.pager,
            base: st.sb,
            base_slot: st.slot,
            commit_seq: CommitSeq(st.sb.commit_seq.0 + 1),
            directory_root: st.sb.directory_root,
            frozen_page: st.sb.page_count,
            next_page: st.sb.page_count + 1,
            dirty: HashMap::new(),
            spilled: HashSet::new(),
            free_private: Vec::new(),
            dirty_bytes: 0,
            released_shared: 0,
            spill_threshold: inner.spill_threshold,
            required_features: 0,
        })
    }

    /// Commit this txn will publish.
    pub fn commit_seq(&self) -> CommitSeq {
        self.commit_seq
    }
    /// Durable commit this txn started from.
    pub fn base_seq(&self) -> CommitSeq {
        self.base.commit_seq
    }
    pub fn base_superblock(&self) -> &Superblock {
        &self.base
    }
    /// Directory root as of this txn (base, or the last `set_directory_root`).
    pub fn directory_root(&self) -> PageId {
        self.directory_root
    }
    /// Root to publish in the superblock at commit.
    pub fn set_directory_root(&mut self, root: PageId) {
        self.directory_root = root;
    }
    pub fn dirty_pages(&self) -> usize {
        self.dirty.len()
    }
    pub fn spilled_pages(&self) -> usize {
        self.spilled.len()
    }
    /// Highest page id currently frozen against in-place CoW overwrite or reuse.
    pub fn frozen_page(&self) -> u64 {
        self.frozen_page
    }
    /// Freeze all pages allocated so far in this txn so subsequent writes cannot overwrite or
    /// reuse them in place. Called between group-commit batch members.
    pub fn freeze_private(&mut self) {
        self.frozen_page = self.next_page.saturating_sub(1);
        self.free_private.clear();
    }
    /// Freeze any unfrozen private pages and capture a rollback checkpoint.
    pub fn checkpoint(&mut self) -> WriteCheckpoint {
        self.freeze_private();
        WriteCheckpoint {
            directory_root: self.directory_root,
            next_page: self.next_page,
            frozen_page: self.frozen_page,
            released_shared: self.released_shared,
            required_features: self.required_features,
        }
    }
    /// Restore the txn to `cp`, discarding dirty/spilled pages allocated at or above
    /// `cp.next_page` while preserving all committed and earlier frozen pages.
    pub fn rollback_to(&mut self, cp: WriteCheckpoint) {
        let cutoff = cp.next_page;
        let mut removed_bytes = 0usize;
        self.dirty.retain(|&id, page| {
            if id >= cutoff {
                removed_bytes += page.payload.len();
                false
            } else {
                true
            }
        });
        self.dirty_bytes = self.dirty_bytes.saturating_sub(removed_bytes);
        self.spilled.retain(|&id| id < cutoff);
        self.free_private.clear();
        self.directory_root = cp.directory_root;
        self.next_page = cp.next_page;
        self.frozen_page = cp.frozen_page;
        self.released_shared = cp.released_shared;
        self.required_features = cp.required_features;
    }

    /// This commit writes data that only builds knowing `bits` can read: mark the file with it.
    pub fn require_feature(&mut self, bits: u64) {
        self.required_features |= bits;
    }

    /// Point lookup in any tree visible to this txn (committed or built in this txn).
    pub fn get(&self, root: PageId, key: &[u8]) -> Result<Option<Vec<u8>>> {
        long_key::get(self, root, key)
    }
    /// Range scan in a tree visible to this txn.
    pub fn scan<'a>(&'a self, root: PageId, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(KeyIter::new(self, root, lower, upper)?))
    }
    /// Insert/replace; returns the tree's new root.
    pub fn put(&mut self, root: PageId, key: &[u8], value: &[u8]) -> Result<btree::PutResult> {
        let mut long = false;
        let r = long_key::put(self, root, key, value, &mut long)?;
        self.note_long_key(long);
        self.maybe_spill()?;
        Ok(r)
    }
    /// Delete; returns the tree's new root.
    pub fn delete(&mut self, root: PageId, key: &[u8]) -> Result<btree::DeleteResult> {
        let r = long_key::delete(self, root, key)?;
        self.maybe_spill()?;
        Ok(r)
    }
    /// Delete a key range (e.g. a dropped relation's prefix).
    pub fn delete_range(
        &mut self,
        root: PageId,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<btree::RangeDeleteResult> {
        let r = long_key::delete_range(self, root, lower, upper)?;
        self.maybe_spill()?;
        Ok(r)
    }
    /// Apply an overlay/batch to a tree (pgarbor-core commit path).
    /// Order: `range_deletes`, then `sorted_runs`, then point `ops`.
    pub fn apply(&mut self, root: PageId, batch: &WriteBatch) -> Result<PageId> {
        let mut root = root;
        for (start, end) in batch.range_deletes() {
            root = self
                .delete_range(root, Bound::Included(start.as_slice()), Bound::Excluded(end.as_slice()))?
                .root;
        }
        let mut long = false;
        let ps = self.pager.page_size();
        for run in batch.sorted_runs() {
            if run.is_empty() {
                continue;
            }
            if (0..run.len()).any(|i| long_key::is_long(ps, run.key_at(i))) {
                let mut tmp = WriteBatch::new();
                for i in 0..run.len() {
                    let (k, v) = run.entry_at(i);
                    tmp.put(k, v);
                }
                root = long_key::apply_batch(self, root, &tmp, &mut long)?;
            } else {
                root = btree::bulk::apply_sorted_run(self, root, run)?;
            }
        }
        if !batch.as_map().is_empty() {
            root = long_key::apply_batch(self, root, batch, &mut long)?;
        }
        self.note_long_key(long);
        self.maybe_spill()?;
        Ok(root)
    }
    /// Bulk-build a new tree from strictly ascending pairs (e.g. CREATE INDEX).
    pub fn build_tree(&mut self, items: &mut dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>) -> Result<PageId> {
        let mut long = false;
        let r = long_key::build(self, items, &mut long)?;
        self.note_long_key(long);
        self.maybe_spill()?;
        Ok(r)
    }
    /// `KvRead + KvWrite` view of one tree.
    pub fn tree<'t>(&'t mut self, root: PageId) -> TreeWriter<'t, 'c> {
        TreeWriter::new(self, root)
    }

    /// A build that does not know [`long_key`] must not open the file.
    fn note_long_key(&mut self, long: bool) {
        if long {
            self.require_feature(crate::format::consts::FEATURE_LONG_KEYS);
        }
    }

    fn maybe_spill(&mut self) -> Result<()> {
        if self.dirty_bytes > self.spill_threshold { self.spill() } else { Ok(()) }
    }

    /// Write every dirty page to the file (ids are private, past the committed end), move their
    /// ids to `spilled`, clear `dirty`, reset `dirty_bytes`. Pages are encoded with
    /// `self.commit_seq`. No sync. Write failure → error (txn should be dropped), no poison.
    pub(crate) fn spill(&mut self) -> Result<()> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        let ps = self.pager.page_size();
        let mut images: Vec<(PageId, Vec<u8>)> = Vec::with_capacity(self.dirty.len());
        for (id, page) in self.dirty.iter() {
            images.push((PageId(*id), encode_page(ps, page)?));
        }
        self.pager.write_pages(&mut images)?;
        // Only after the write succeeded do the pages change state.
        for (id, _) in images.iter() {
            self.spilled.insert(id.0);
        }
        self.dirty.clear();
        self.dirty_bytes = 0;
        Ok(())
    }

    /// Run the commit protocol described in the module docs. Consumes the txn (the writer mutex is
    /// released on return, success or failure).
    ///
    /// On a syncing container (`SyncMode::Full`), stages dirty pages into the pager's deferred map
    /// and releases `self.writer` immediately so concurrent writers can join the next batch, then
    /// waits on the `slot_sync` durability barrier (`ensure_durable(my_seq)`). If a prior leader
    /// already flushed `>= my_seq`, returns immediately without extra I/O. Unsynced staged commits
    /// are NOT published to `ContainerInner::state` until `pages -> sync_data -> write_slot ->
    /// sync_data` succeeds, keeping `commit_seq()` unchanged on ENOSPC or poisoned sync failures.
    pub fn commit(self) -> Result<CommitSeq> {
        // Step 0: nothing to do (flush earlier deferred/staged commits if any are pending).
        if self.dirty.is_empty() && self.spilled.is_empty() && self.directory_root == self.base.directory_root {
            if self.inner.has_pending.load(Ordering::Acquire) {
                drop(self.guard);
                return self.inner.flush_durable_seq();
            }
            return Ok(self.base.commit_seq);
        }
        if self.inner.syncing() {
            let inner = self.inner;
            let (my_seq, pager, dirty_refs) = self.stage_commit(false)?;
            inner.ensure_durable(my_seq)?;
            if !dirty_refs.is_empty() {
                let _ = pager.cache().insert_refs(dirty_refs.iter());
            }
            return Ok(my_seq);
        }
        self.commit_nosync()
    }

    /// Direct commit path for `SyncMode::Off` containers (writes pages + superblock slot with no
    /// `sync_data`, preserving immediate file visibility on reopen without poison on write error).
    fn commit_nosync(mut self) -> Result<CommitSeq> {
        // Step 1: final page count.
        let highest = self
            .dirty
            .keys()
            .copied()
            .chain(self.spilled.iter().copied())
            .max()
            .unwrap_or(0);
        let page_count = self.base.page_count.max(highest);
        let ps = self.pager.page_size();

        // Step 2: encode this txn's still-dirty pages, acquire `slot_sync` (lock order:
        // `writer -> slot_sync -> write_mu`), and write them together with ALL pending deferred
        // and in-flight pages. Failure does not poison and leaves unwritten pages readable.
        let mut images: Vec<(PageId, Vec<u8>)> = Vec::with_capacity(self.dirty.len());
        for (id, page) in self.dirty.iter() {
            images.push((PageId(*id), encode_page(ps, page)?));
        }
        let dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.check_writable()?;
        self.inner.flush_requested.store(false, Ordering::Release);
        self.pager.flush_deferred_with(&mut images)?;
        drop(images);

        // Step 3: write the new superblock into the inactive durable slot (never overwriting
        // `durable_slot`, even if earlier deferred commits advanced in-memory state).
        let new_slot = {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&self.pager, &self.base, self.base_slot);
            1 - meta.durable_slot
        };
        let new_sb = Superblock {
            commit_seq: self.commit_seq,
            directory_root: self.directory_root,
            page_count,
            feature_flags: self.base.feature_flags
                | FEATURE_ROW_PLACEMENT
                | self.required_features,
            ..self.base
        };
        let image = new_sb.encode()?;
        if let Err(e) = self.pager.write_slot(new_slot, &image) {
            self.inner.poison(format!("superblock write to slot {new_slot} failed: {}", e.message));
            return Err(e);
        }

        let grown = u64::from(page_count.saturating_sub(self.base.page_count));
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += crate::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
            c.extends += grown;
            c.extend_bytes += grown * u64::from(ps);
        });

        // Step 4: publish and advance durable tracking.
        {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.durable_slot = new_slot;
            meta.durable_sb = new_sb;
            meta.durable_pager = Arc::downgrade(&self.pager);
            meta.pending_durable = None;
            meta.staged_durable = None;
            self.inner.has_pending.store(false, Ordering::Release);
        }
        self.inner.publish(crate::container::handle::ContainerState {
            pager: self.pager.clone(),
            sb: new_sb,
            slot: new_slot,
        });
        let _ = self.inner.durable_seq.fetch_max(new_sb.commit_seq.0, Ordering::Release);
        self.guard.commits += 1;
        drop(dur);
        let pager = self.pager.clone();
        let dirty = std::mem::take(&mut self.dirty);
        drop(self.guard);

        // Step 5: warm the cache; errors are irrelevant now.
        let _ = pager.cache().insert_refs(dirty.values());
        Ok(new_sb.commit_seq)
    }

    /// Crash-safe deferred commit (`synchronous_commit = off`): buffers dirty pages in the pager's
    /// pinned in-memory deferred map (skipping CRC32C encoding and `pwrite` until buffered bytes
    /// exceed `DEFERRED_FLUSH_BYTES` or a durability barrier runs), warms the cache, updates the
    /// in-memory published `ContainerState` so in-process readers see the commit immediately,
    /// records `pending_durable`, wakes the checkpointer past `DEFERRED_WAKE_BYTES`, and skips BOTH
    /// `sync_data` calls AND `write_slot` (never acquiring `slot_sync`).
    ///
    /// On a hard crash before [`Container::flush_durable`] or a syncing [`WriteTxn::commit`],
    /// disk holds only `durable_sb` whose pages were already synced -> zero corruption.
    pub fn commit_deferred(self) -> Result<CommitSeq> {
        if self.dirty.is_empty() && self.spilled.is_empty() && self.directory_root == self.base.directory_root {
            return Ok(self.base.commit_seq);
        }
        let (seq, _, _) = self.stage_commit(true)?;
        Ok(seq)
    }

    /// Shared staging path for `commit_deferred` (`publish_now = true`) and group-commit durable
    /// `commit` (`publish_now = false`). Releases `self.guard` immediately after staging so
    /// concurrent writers never block behind `pwrite` or `F_FULLFSYNC` barriers.
    fn stage_commit(mut self, publish_now: bool) -> Result<(CommitSeq, Arc<Pager>, Vec<PageRef>)> {
        // Step 1: final page count (strictly monotonic so deferred writes never overlap durable pages).
        let highest = self
            .dirty
            .keys()
            .copied()
            .chain(self.spilled.iter().copied())
            .max()
            .unwrap_or(0);
        let page_count = self.base.page_count.max(highest);
        let ps = self.pager.page_size();

        // Step 2: pin dirty pages in memory, flushing deferred pages to disk only once the
        // buffered bytes would exceed `DEFERRED_FLUSH_BYTES` (64 MiB). Failure before staging
        // leaves the container unpoisoned and prior commits intact.
        let dirty = std::mem::take(&mut self.dirty);
        let incoming_bytes = (dirty.len() as u64).saturating_mul(u64::from(ps));
        let limit = crate::pager::pager::DEFERRED_FLUSH_BYTES as u64;
        let mut flushed_to_disk = false;
        if incoming_bytes > limit {
            let mut images: Vec<(PageId, Vec<u8>)> = Vec::with_capacity(dirty.len());
            for (id, page) in dirty.iter() {
                images.push((PageId(*id), encode_page(ps, page)?));
            }
            self.pager.flush_deferred_with(&mut images)?;
            flushed_to_disk = true;
        } else if !dirty.is_empty()
            && self.pager.deferred_bytes().saturating_add(incoming_bytes) > limit
        {
            self.pager.flush_deferred()?;
        }

        let new_sb = Superblock {
            commit_seq: self.commit_seq,
            directory_root: self.directory_root,
            page_count,
            feature_flags: self.base.feature_flags
                | FEATURE_ROW_PLACEMENT
                | self.required_features,
            ..self.base
        };

        let grown = u64::from(page_count.saturating_sub(self.base.page_count));
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += crate::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
            c.extends += grown;
            c.extend_bytes += grown * u64::from(ps);
        });

        // For `commit_deferred`, warm cache and publish immediately so readers see the commit.
        // For durable group commit, defer cache warming and `state` publication until the
        // durability barrier succeeds so ENOSPC / sync failures never expose uncommitted pages.
        let dirty_refs = if publish_now {
            if !dirty.is_empty() {
                let _ = self.pager.cache().insert_refs(dirty.values());
            }
            Vec::new()
        } else {
            dirty.values().cloned().collect()
        };
        let mut buffered_bytes = self.pager.deferred_bytes();
        if !flushed_to_disk && !dirty.is_empty() {
            buffered_bytes = self.pager.stage_deferred(dirty);
        }
        let target_slot = {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&self.pager, &self.base, self.base_slot);
            if publish_now {
                meta.pending_durable = Some(new_sb);
                if meta
                    .staged_durable
                    .is_some_and(|s| s.commit_seq <= new_sb.commit_seq)
                {
                    meta.staged_durable = None;
                }
            } else {
                meta.staged_durable = Some(new_sb);
            }
            self.inner.has_pending.store(meta.has_unsynced(), Ordering::Release);
            1 - meta.durable_slot
        };
        if publish_now {
            self.inner.publish(crate::container::handle::ContainerState {
                pager: self.pager.clone(),
                sb: new_sb,
                slot: target_slot,
            });
        }
        self.guard.commits += 1;
        let pager = self.pager.clone();
        drop(self.guard);
        if publish_now {
            self.inner.maybe_wake_checkpointer(buffered_bytes);
        }
        Ok((new_sb.commit_seq, pager, dirty_refs))
    }

    /// Abort explicitly (same as drop).
    pub fn abort(self) {}
}

impl PageSource for WriteTxn<'_> {
    fn page_size(&self) -> u32 {
        self.pager.page_size()
    }
    /// `id` in `1..=base.page_count` → `pager.read_page(id)` and reject header commit_seq >
    /// `base.commit_seq` (as `Snapshot` does). Private live id → `dirty` entry, or for `spilled`
    /// ids `pager.read_page_uncached(id)` (must have commit_seq == `self.commit_seq`, wrapped in
    /// `Arc`). NONE, released, or never-allocated ids → `error::page_out_of_range(id,
    /// next_page - 1)`.
    fn read_page(&self, id: PageId) -> Result<PageRef> {
        if id.0 >= 1 && id.0 <= self.base.page_count {
            let page = self.pager.read_page(id)?;
            if page.commit_seq > self.base.commit_seq {
                return Err(error::invalid_page(
                    id,
                    format!(
                        "page written by commit {}, newer than snapshot commit {}",
                        page.commit_seq.0, self.base.commit_seq.0
                    ),
                ));
            }
            return Ok(page);
        }
        if id.0 > self.base.page_count && id.0 < self.next_page {
            if let Some(p) = self.dirty.get(&id.0) {
                return Ok(p.clone());
            }
            if self.spilled.contains(&id.0) {
                let page = self.pager.read_page_uncached(id)?;
                if page.commit_seq != self.commit_seq {
                    return Err(error::invalid_page(
                        id,
                        format!(
                            "spilled page written by commit {}, expected commit {}",
                            page.commit_seq.0, self.commit_seq.0
                        ),
                    ));
                }
                return Ok(Arc::new(page));
            }
        }
        Err(error::page_out_of_range(id, self.next_page - 1))
    }
}

impl PageSink for WriteTxn<'_> {
    /// Pop `free_private` if non-empty, else `next_page++`.
    fn alloc_page(&mut self) -> Result<PageId> {
        if let Some(id) = self.free_private.pop() {
            return Ok(id);
        }
        if self.next_page >= max_page_count(self.base.page_size) {
            return Err(error::corrupt("page allocation limit reached"));
        }
        let id = PageId(self.next_page);
        self.next_page += 1;
        Ok(id)
    }
    /// Private ids only (else `PgError::internal("write to non-private page <id>")`); payload
    /// within `payload_capacity` (else internal). Insert `Arc<Page{id, kind, commit_seq:
    /// self.commit_seq, payload}>` into `dirty` (replacing; adjust `dirty_bytes`), remove from
    /// `spilled` if present (the dirty version supersedes the spilled bytes).
    fn write_page(&mut self, id: PageId, kind: PageKind, payload: Vec<u8>) -> Result<()> {
        if !self.is_private(id) {
            return Err(PgError::internal(format!("write to non-private page {}", id.0)));
        }
        let cap = crate::format::consts::payload_capacity(self.pager.page_size());
        if payload.len() > cap {
            return Err(PgError::internal(format!(
                "payload of {} bytes exceeds page capacity {} (page {})",
                payload.len(),
                cap,
                id.0
            )));
        }
        self.dirty_bytes += payload.len();
        let page = Arc::new(Page { id, kind, commit_seq: self.commit_seq, payload });
        if let Some(old) = self.dirty.insert(id.0, page) {
            self.dirty_bytes = self.dirty_bytes.saturating_sub(old.payload.len());
        }
        self.spilled.remove(&id.0);
        Ok(())
    }
    fn is_private(&self, id: PageId) -> bool {
        id.0 > self.frozen_page && id.0 < self.next_page
    }
    /// Private → remove from `dirty`/`spilled`, push onto `free_private`
    /// (`PgError::internal` on double release). Shared → `released_shared += 1`.
    fn release_page(&mut self, id: PageId) -> Result<()> {
        if self.is_private(id) {
            let mut was_live = false;
            if let Some(old) = self.dirty.remove(&id.0) {
                self.dirty_bytes = self.dirty_bytes.saturating_sub(old.payload.len());
                was_live = true;
            }
            if self.spilled.remove(&id.0) {
                was_live = true;
            }
            // A live (written) page cannot be on the free list; only scan otherwise.
            if !was_live && self.free_private.contains(&id) {
                return Err(PgError::internal(format!("double release of private page {}", id.0)));
            }
            self.free_private.push(id);
            Ok(())
        } else if id.is_none() || id.0 >= self.next_page {
            Err(PgError::internal(format!("release of invalid page {}", id.0)))
        } else {
            self.released_shared += 1;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::handle::Container;
    use crate::container::options::{CreateOptions, SyncMode};
    use crate::io::{FileIo, LockMode, MemVfs, OpenMode, Vfs};
    use pgarbor_common::KvRead;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Debug, Default)]
    struct Ctl {
        writes: AtomicU64,
        syncs: AtomicU64,
        fail_write: AtomicBool,
        fail_sync: AtomicBool,
    }

    #[derive(Debug)]
    struct CountFile {
        inner: Box<dyn FileIo>,
        ctl: Arc<Ctl>,
    }
    impl FileIo for CountFile {
        fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> {
            self.inner.read_at(o, b)
        }
        fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> {
            if self.ctl.fail_write.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(28));
            }
            self.ctl.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.write_at(o, b)
        }
        fn sync_data(&self) -> io::Result<()> {
            if self.ctl.fail_sync.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(5));
            }
            self.ctl.syncs.fetch_add(1, Ordering::SeqCst);
            self.inner.sync_data()
        }
        fn sync_all(&self) -> io::Result<()> {
            self.sync_data()
        }
        fn len(&self) -> io::Result<u64> {
            self.inner.len()
        }
        fn set_len(&self, l: u64) -> io::Result<()> {
            self.inner.set_len(l)
        }
        fn try_lock(&self, m: LockMode) -> io::Result<()> {
            self.inner.try_lock(m)
        }
        fn unlock(&self) -> io::Result<()> {
            self.inner.unlock()
        }
    }

    #[derive(Debug)]
    struct CountVfs {
        inner: MemVfs,
        ctl: Arc<Ctl>,
    }
    impl Vfs for CountVfs {
        fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
            let f = self.inner.open(p, m)?;
            Ok(Box::new(CountFile { inner: f, ctl: self.ctl.clone() }))
        }
        fn exists(&self, p: &Path) -> io::Result<bool> {
            self.inner.exists(p)
        }
        fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
            self.inner.rename(a, b)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_file(p)
        }
        fn sync_dir(&self, d: &Path) -> io::Result<()> {
            self.inner.sync_dir(d)
        }
    }

    fn make(spill: usize) -> (Container, Arc<Ctl>) {
        let ctl = Arc::new(Ctl::default());
        let vfs: Arc<dyn Vfs> = Arc::new(CountVfs { inner: MemVfs::new(), ctl: ctl.clone() });
        let opts = CreateOptions { spill_threshold_bytes: spill, sync: SyncMode::Full, ..CreateOptions::default() };
        let c = Container::create_with(vfs, Path::new("t.pga"), &opts).unwrap();
        (c, ctl)
    }

    fn put_commit(c: &Container, k: &[u8], v: &[u8]) -> Result<CommitSeq> {
        let mut w = c.begin_write()?;
        let root = w.put(PageId::NONE, k, v)?.root;
        w.set_directory_root(root);
        w.commit()
    }

    #[test]
    fn commit_then_snapshot_sees_data() {
        let (c, _) = make(64 << 20);
        let seq = put_commit(&c, b"k", b"v").unwrap();
        assert_eq!(seq, c.commit_seq());
        assert_eq!(seq.0, 2);
        let snap = c.snapshot();
        assert_eq!(snap.directory().get(b"k").unwrap(), Some(b"v".to_vec()));
    }

    #[test]
    fn drop_without_commit_publishes_nothing() {
        let (c, _) = make(64 << 20);
        let before = c.commit_seq();
        {
            let mut w = c.begin_write().unwrap();
            let r = w.put(PageId::NONE, b"k", b"v").unwrap().root;
            w.set_directory_root(r);
        }
        assert_eq!(c.commit_seq(), before);
        assert_eq!(c.snapshot().directory_root(), PageId::NONE);
        assert!(!c.is_poisoned());
    }

    #[test]
    fn empty_commit_does_no_io() {
        let (c, ctl) = make(64 << 20);
        let w0 = ctl.writes.load(Ordering::SeqCst);
        let s0 = ctl.syncs.load(Ordering::SeqCst);
        let w = c.begin_write().unwrap();
        let seq = w.commit().unwrap();
        assert_eq!(seq, c.commit_seq());
        assert_eq!(ctl.writes.load(Ordering::SeqCst), w0);
        assert_eq!(ctl.syncs.load(Ordering::SeqCst), s0);
    }

    #[test]
    fn tiny_spill_threshold_still_correct() {
        let (c, _) = make(1);
        let mut w = c.begin_write().unwrap();
        let mut root = PageId::NONE;
        for i in 0..300u32 {
            let k = i.to_be_bytes();
            root = w.put(root, &k, &[i as u8; 200]).unwrap().root;
        }
        for i in 0..300u32 {
            assert_eq!(w.get(root, &i.to_be_bytes()).unwrap(), Some(vec![i as u8; 200]));
        }
        w.set_directory_root(root);
        w.commit().unwrap();
        let snap = c.snapshot();
        for i in 0..300u32 {
            assert_eq!(snap.directory().get(&i.to_be_bytes()).unwrap(), Some(vec![i as u8; 200]));
        }
    }

    #[test]
    fn page_write_failure_does_not_poison() {
        let (c, ctl) = make(64 << 20);
        put_commit(&c, b"a", b"1").unwrap();
        ctl.fail_write.store(true, Ordering::SeqCst);
        let err = put_commit(&c, b"b", b"2").unwrap_err();
        assert_eq!(err.sqlstate.code(), "53100");
        assert!(!c.is_poisoned());
        assert_eq!(c.commit_seq().0, 2);
        ctl.fail_write.store(false, Ordering::SeqCst);
        put_commit(&c, b"b", b"2").unwrap();
        assert_eq!(c.commit_seq().0, 3);
    }

    #[test]
    fn sync_failure_poisons() {
        let (c, ctl) = make(64 << 20);
        ctl.fail_sync.store(true, Ordering::SeqCst);
        assert!(put_commit(&c, b"a", b"1").is_err());
        assert!(c.is_poisoned());
        ctl.fail_sync.store(false, Ordering::SeqCst);
        let e = c.begin_write().unwrap_err();
        assert_eq!(e.sqlstate.code(), "58030");
        assert_eq!(c.commit_seq().0, 1);
    }

    #[test]
    fn release_and_reuse_private_pages() {
        let (c, _) = make(64 << 20);
        let mut w = c.begin_write().unwrap();
        let a = w.alloc_page().unwrap();
        assert!(w.is_private(a));
        w.write_page(a, PageKind::Leaf, vec![1, 2, 3]).unwrap();
        w.release_page(a).unwrap();
        assert!(w.release_page(a).is_err());
        assert!(w.read_page(a).is_err());
        assert_eq!(w.alloc_page().unwrap(), a);
        assert!(w.write_page(PageId(0), PageKind::Leaf, vec![]).is_err());
    }

    #[test]
    fn freeze_private_prevents_in_place_overwrite_and_reuse() {
        let (c, _) = make(64 << 20);
        let mut w = c.begin_write().unwrap();
        let r1 = w.put(PageId::NONE, b"k1", b"v1").unwrap().root;
        let released = w.alloc_page().unwrap();
        w.write_page(released, PageKind::Leaf, vec![9; 16]).unwrap();
        w.release_page(released).unwrap();

        let cp = w.checkpoint();
        assert!(!w.is_private(r1));
        assert!(!w.is_private(released));
        assert!(w.write_page(r1, PageKind::Leaf, vec![0; 16]).is_err());
        assert_eq!(w.get(r1, b"k1").unwrap(), Some(b"v1".to_vec()));

        // Released id from before freeze is never reused; modifying the tree copies on write.
        let r2 = w.put(r1, b"k2", b"v2").unwrap().root;
        assert_ne!(r2, r1);
        assert!(r2.0 >= cp.next_page);
        assert_eq!(w.get(r1, b"k2").unwrap(), None);
        assert_eq!(w.get(r2, b"k1").unwrap(), Some(b"v1".to_vec()));
        assert_eq!(w.get(r2, b"k2").unwrap(), Some(b"v2".to_vec()));

        // Releasing a frozen page is accounting-only and leaves it readable.
        w.release_page(r1).unwrap();
        assert_eq!(w.get(r1, b"k1").unwrap(), Some(b"v1".to_vec()));
    }

    #[test]
    fn rollback_to_discards_only_failed_member_pages() {
        let (c, _) = make(1);
        let mut w = c.begin_write().unwrap();
        let mut r1 = PageId::NONE;
        for i in 0..10u32 {
            r1 = w.put(r1, &i.to_be_bytes(), b"good").unwrap().root;
        }
        w.set_directory_root(r1);
        let cp = w.checkpoint();
        assert!(w.spilled_pages() > 0 || w.dirty_pages() > 0);

        // Second member mutates (spilling pages past cp.next_page) then rolls back.
        let mut r2 = r1;
        for i in 10..40u32 {
            r2 = w.put(r2, &i.to_be_bytes(), &[i as u8; 128]).unwrap().root;
        }
        w.set_directory_root(r2);
        w.rollback_to(cp);
        assert_eq!(w.directory_root(), r1);
        assert_eq!(w.next_page, cp.next_page);
        assert_eq!(w.frozen_page(), cp.frozen_page);
        assert_eq!(w.get(r1, &0u32.to_be_bytes()).unwrap(), Some(b"good".to_vec()));
        assert_eq!(w.get(r1, &25u32.to_be_bytes()).unwrap(), None);

        // Third member applies cleanly on top of member 1's frozen root.
        let r3 = w.put(r1, &99u32.to_be_bytes(), b"after").unwrap().root;
        w.set_directory_root(r3);
        w.commit().unwrap();
        let snap = c.snapshot();
        assert_eq!(snap.directory().get(&0u32.to_be_bytes()).unwrap(), Some(b"good".to_vec()));
        assert_eq!(snap.directory().get(&25u32.to_be_bytes()).unwrap(), None);
        assert_eq!(snap.directory().get(&99u32.to_be_bytes()).unwrap(), Some(b"after".to_vec()));
    }
}
