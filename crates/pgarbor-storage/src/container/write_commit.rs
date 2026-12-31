//! Commit protocols (`commit` and `commit_deferred`) for `WriteTxn`.
use super::WriteTxn;
use crate::format::consts::FEATURE_ROW_PLACEMENT;
use crate::format::page::encode_page;
use crate::format::superblock::Superblock;
use pgarbor_common::{CommitSeq, PageId, Result};
use std::sync::atomic::Ordering;
use std::sync::Arc;

impl<'c> WriteTxn<'c> {
    /// Run the commit protocol described in the module docs. Consumes the txn (the writer mutex is
    /// released on return, success or failure).
    ///
    /// Always writes the new superblock into `1 - durable_slot` and syncs both this transaction's
    /// pages and any earlier deferred commits in one barrier. When this transaction has no dirty
    /// pages itself but earlier deferred commits are pending, flushes them durably.
    pub fn commit(mut self) -> Result<CommitSeq> {
        // Step 0: nothing to do (flush earlier deferred commits if any are pending).
        if self.dirty.is_empty()
            && self.spilled.is_empty()
            && self.directory_root == self.base.directory_root
            && self.new_wal_page_generation.is_none()
        {
            if self.inner.has_pending.load(Ordering::Acquire) {
                drop(self.guard);
                return self.inner.flush_durable_seq();
            }
            return Ok(self.base.commit_seq);
        }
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
        let new_features = self.base.feature_flags | FEATURE_ROW_PLACEMENT | self.required_features;
        if let Some((seq, wake)) = crate::wal::try_commit_wal(&mut self, page_count, new_features)? {
            drop(self.guard);
            if wake { self.inner.wake_checkpointer(); }
            return Ok(seq);
        }
        // Step 2: acquire `slot_sync` (`writer -> slot_sync -> write_mu`), write dirty + deferred.
        let dur = self.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.check_writable()?;
        self.inner.flush_requested.store(false, Ordering::Release);
        self.pager.flush_deferred_with_dirty(&self.dirty)?;

        // Step 3: barrier before superblock write (`sync_data()` follows in Step 5).
        if self.inner.syncing()
            && let Err(e) = self.pager.sync_barrier() {
                self.inner.poison(format!("fsync before superblock write failed: {}", e.message));
                return Err(e);
            }
        // Step 4: write new superblock into the inactive durable slot.
        let new_slot = {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&self.pager, &self.base, self.base_slot);
            1 - meta.durable_slot
        };
        let new_sb = Superblock {
            commit_seq: self.commit_seq,
            directory_root: self.directory_root,
            page_count,
            // A file of an older build gets the row placement feature on its first commit.
            feature_flags: self.base.feature_flags | FEATURE_ROW_PLACEMENT | self.required_features,
            ..self.base
        };
        let image = new_sb.encode()?;
        if let Err(e) = self.pager.write_slot(new_slot, &image) {
            self.inner.poison(format!("superblock write to slot {new_slot} failed: {}", e.message));
            return Err(e);
        }

        // Step 5: make the superblock durable.
        if self.inner.syncing()
            && let Err(e) = self.pager.sync_data() {
                self.inner.poison(format!("fsync after superblock write failed: {}", e.message));
                return Err(e);
            }

        // The superblock is the commit record: the log of the file.
        let synced = u64::from(self.inner.syncing());
        let grown = page_count.saturating_sub(self.base.page_count);
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += crate::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
            c.wal_syncs += synced;
            c.extends += grown;
            c.extend_bytes += grown * u64::from(ps);
        });

        // Step 6: publish and advance durable tracking.
        {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.durable_slot = new_slot;
            meta.durable_sb = new_sb;
            meta.durable_pager = Arc::downgrade(&self.pager);
            meta.pending_durable = None;
            self.inner.has_pending.store(false, Ordering::Release);
            self.inner.unlogged_deferred.store(false, Ordering::Release);
        }
        self.inner.publish(crate::container::handle::ContainerState {
            pager: self.pager.clone(), sb: new_sb, slot: new_slot,
        });
        if let Some(pg) = self.new_wal_page_generation {
            self.inner.wal_page_generation.store(pg, Ordering::Release);
        }
        if let Err(e) = crate::wal::reset_wal_locked(self.inner, new_sb.commit_seq, false) {
            self.inner.poison(format!("WAL reset after CoW commit failed: {}", e.message));
        }
        self.guard.commits += 1;
        drop(dur);
        let pager = self.pager.clone();
        let dirty = std::mem::take(&mut self.dirty);
        drop(self.guard);

        // Step 7: warm the cache; errors are irrelevant now.
        let _ = pager.cache().insert_refs(dirty.values());

        // Step 8.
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
    pub fn commit_deferred(mut self) -> Result<CommitSeq> {
        // Step 0: nothing to do.
        if self.dirty.is_empty() && self.spilled.is_empty() && self.directory_root == self.base.directory_root {
            return Ok(self.base.commit_seq);
        }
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

        // Steps 3-5 skipped intentionally: neither superblock slot is touched and no fsync runs.
        let new_sb = Superblock {
            commit_seq: self.commit_seq,
            directory_root: self.directory_root,
            page_count,
            feature_flags: self.base.feature_flags
                | FEATURE_ROW_PLACEMENT
                | self.required_features,
            ..self.base
        };

        let grown = page_count.saturating_sub(self.base.page_count);
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += crate::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
            c.extends += grown;
            c.extend_bytes += grown * u64::from(ps);
        });

        // Step 6: warm cache (sharing `Arc<Page>` handles) and pin pages in deferred map BEFORE
        // publishing `new_sb`, so any concurrent reader observing `new_sb` sees every page either
        // in memory or already on disk.
        let mut buffered_bytes = self.pager.deferred_bytes();
        if flushed_to_disk {
            let _ = self.pager.cache().insert_refs(dirty.values());
        } else if !dirty.is_empty() {
            let _ = self.pager.cache().insert_refs(dirty.values());
            buffered_bytes = self.pager.stage_deferred(dirty);
        }
        let target_slot = {
            let mut meta = self.inner.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.sync_after_compaction(&self.pager, &self.base, self.base_slot);
            meta.pending_durable = Some(new_sb);
            self.inner.unlogged_deferred.store(true, Ordering::Release);
            self.inner.has_pending.store(true, Ordering::Release);
            1 - meta.durable_slot
        };
        self.inner.publish(crate::container::handle::ContainerState {
            pager: self.pager.clone(),
            sb: new_sb,
            slot: target_slot,
        });
        self.guard.commits += 1;
        drop(self.guard);
        self.inner.maybe_wake_checkpointer(buffered_bytes);

        // Step 7.
        Ok(new_sb.commit_seq)
    }
}
