//! Deferred dirty-page writeback (`synchronous_commit = off`) and coalesced dirty-page flushing
//! for [`Pager`].
use super::*;

impl Pager {
    /// Total encoded bytes currently buffered in `deferred` (excluding already in-flight pages).
    pub fn deferred_bytes(&self) -> u64 {
        self.deferred_bytes.load(Ordering::Acquire)
    }
    /// Number of pages currently pinned in memory awaiting disk writeback (`deferred + in_flight`).
    pub fn deferred_page_count(&self) -> usize {
        self.deferred_count.load(Ordering::Acquire) + self.in_flight_count.load(Ordering::Acquire)
    }
    /// Number of pages currently in the `in_flight` writeback map.
    pub fn in_flight_page_count(&self) -> usize {
        self.in_flight_count.load(Ordering::Acquire)
    }
    /// Pin committed deferred pages in memory without encoding or issuing `pwrite`.
    /// Callers must finish staging before publishing the superblock that references these pages.
    pub fn stage_deferred<S: std::hash::BuildHasher>(&self, pages: HashMap<u64, PageRef, S>) -> u64 {
        if pages.is_empty() {
            return self.deferred_bytes();
        }
        let ps = u64::from(self.page_size);
        let len = pages.len();
        if len <= 2 {
            for (id, page) in pages {
                let mut shard = self
                    .deferred_shard(PageId(id))
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if shard.insert(id, page).is_none() {
                    // Update counters inside the shard write lock so `take_deferred_to_in_flight`
                    // can never observe an entry before its count/byte accounting is added.
                    self.deferred_count.fetch_add(1, Ordering::Release);
                    self.deferred_bytes.fetch_add(ps, Ordering::Release);
                }
            }
            return self.deferred_bytes();
        }
        let mut grouped: Vec<(u64, PageRef)> = pages.into_iter().collect();
        grouped.sort_unstable_by_key(|(id, _)| (*id as usize) % DEFERRED_SHARDS);
        let mut iter = grouped.into_iter().peekable();
        while let Some((first_id, first_page)) = iter.next() {
            let s = (first_id as usize) % DEFERRED_SHARDS;
            let mut shard = self.deferred[s].write().unwrap_or_else(|e| e.into_inner());
            let mut added = usize::from(shard.insert(first_id, first_page).is_none());
            while let Some((id, _)) = iter.peek() {
                if (*id as usize) % DEFERRED_SHARDS != s {
                    break;
                }
                if let Some((id, page)) = iter.next()
                    && shard.insert(id, page).is_none()
                {
                    added += 1;
                }
            }
            if added > 0 {
                // Update counters inside the shard write lock so `take_deferred_to_in_flight`
                // can never observe an entry before its count/byte accounting is added.
                self.deferred_count.fetch_add(added, Ordering::Release);
                self.deferred_bytes
                    .fetch_add((added as u64).saturating_mul(ps), Ordering::Release);
            }
        }
        self.deferred_bytes()
    }
    /// Drain all currently buffered `deferred` pages into `in_flight` with zero cloning
    /// (swapping empty shards in O(1)) while keeping every page readable in memory.
    pub(super) fn take_deferred_to_in_flight(&self) -> usize {
        if self.deferred_count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let ps = u64::from(self.page_size);
        let mut total_moved = 0usize;
        for s in 0..DEFERRED_SHARDS {
            // Lock `in_flight[s]` before `deferred[s]` so a reader checking `deferred -> in_flight`
            // can never miss a page during the handoff.
            let mut inf = self.in_flight[s].write().unwrap_or_else(|e| e.into_inner());
            let mut def = self.deferred[s].write().unwrap_or_else(|e| e.into_inner());
            if def.is_empty() {
                continue;
            }
            let moved = def.len();
            let added = if inf.is_empty() {
                std::mem::swap(&mut *inf, &mut *def);
                moved
            } else {
                let mut n = 0usize;
                for (id, page) in def.drain() {
                    if inf.insert(id, page).is_none() {
                        n += 1;
                    }
                }
                n
            };
            // Increment `in_flight_count` BEFORE releasing `deferred` or decrementing `deferred_count`.
            if added > 0 {
                self.in_flight_count.fetch_add(added, Ordering::Release);
            }
            self.deferred_count.fetch_sub(moved, Ordering::Release);
            self.deferred_bytes
                .fetch_sub((moved as u64).saturating_mul(ps), Ordering::Release);
            total_moved += moved;
        }
        total_moved
    }
    /// Encode and write all pages currently in `in_flight` to disk (caller holds `write_mu`),
    /// removing them only after `write_all_at` succeeds for the whole batch.
    fn write_in_flight_locked(&self) -> Result<usize> {
        if self.in_flight_count.load(Ordering::Acquire) == 0 {
            return Ok(0);
        }
        let mut snapshot: Vec<(u64, PageRef)> = Vec::new();
        let mut touched = [false; DEFERRED_SHARDS];
        for (s, shard) in self.in_flight.iter().enumerate() {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                continue;
            }
            touched[s] = true;
            snapshot.reserve(guard.len());
            for (&id, page) in guard.iter() {
                snapshot.push((id, page.clone()));
            }
        }
        if snapshot.is_empty() {
            return Ok(0);
        }
        snapshot.sort_unstable_by_key(|(id, _)| *id);

        let ps_u32 = self.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let max_run_pages = (MAX_WRITE_RUN_BYTES / ps).max(1);
        let mut run_buf: Vec<u8> = Vec::with_capacity(snapshot.len().min(max_run_pages) * ps);
        let mut start = 0usize;
        while start < snapshot.len() {
            let mut end = start + 1;
            while end < snapshot.len()
                && end - start < max_run_pages
                && snapshot[end].0 == snapshot[end - 1].0 + 1
            {
                end += 1;
            }
            let count = end - start;
            let total_bytes = count * ps;
            run_buf.clear();
            run_buf.resize(total_bytes, 0);
            for (slot, (id, page)) in snapshot[start..end].iter().enumerate() {
                let base = slot * ps;
                encode_page_into_slot(&mut run_buf[base..base + ps], *id, page, cap)?;
            }
            let offset = page_offset(ps_u32, PageId(snapshot[start].0));
            let started = pgarbor_common::time::Instant::now();
            self.file
                .write_all_at(offset, &run_buf)
                .map_err(|e| error::write_failed(&self.path, &e))?;
            pgarbor_common::iocounts::note(|c| {
                (c.writes, c.write_bytes) =
                    (c.writes + count as u64, c.write_bytes + total_bytes as u64);
                c.write_ns += started.elapsed().as_nanos() as u64;
            });
            self.page_writes.fetch_add(count as u64, Ordering::Relaxed);
            self.bytes_written
                .fetch_add(total_bytes as u64, Ordering::Relaxed);
            start = end;
        }
        // Only remove after all in-flight pages are written, grouping removals per shard
        // (at most `DEFERRED_SHARDS` write locks instead of one per page).
        let mut total_removed = 0usize;
        for (s, was_touched) in touched.into_iter().enumerate() {
            if !was_touched {
                continue;
            }
            let mut guard = self.in_flight[s].write().unwrap_or_else(|e| e.into_inner());
            let mut removed = 0usize;
            for (id, page) in &snapshot {
                if (*id as usize) % DEFERRED_SHARDS == s
                    && guard.get(id).is_some_and(|cur| Arc::ptr_eq(cur, page))
                {
                    guard.remove(id);
                    removed += 1;
                }
            }
            if removed > 0 {
                self.in_flight_count.fetch_sub(removed, Ordering::Release);
                total_removed += removed;
            }
        }
        Ok(total_removed)
    }
    /// Drain currently deferred pages into `in_flight`, encode, and write them outside the
    /// container's writer mutex. Does not call `sync_data()`.
    pub(crate) fn flush_deferred_detached(&self) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        self.write_in_flight_locked()
    }
    /// Encode and write all pinned deferred pages to disk, clearing them only after `write_pages`
    /// succeeds. Does not call `sync_data()`. Safe to call when empty or under writer lock.
    pub fn flush_deferred(&self) -> Result<usize> {
        self.flush_deferred_detached()
    }
    /// Encode and write `dirty` pages directly into coalesced run buffers (no per-page `Vec<u8>`
    /// allocation or intermediate copy). Validates every page before issuing any write.
    pub(crate) fn write_dirty_pages(&self, dirty: &HashMap<u64, PageRef, U64BuildHasher>) -> Result<()> {
        if dirty.is_empty() {
            return Ok(());
        }
        let ps_u32 = self.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let mut sorted: Vec<(u64, &Page)> = Vec::with_capacity(dirty.len());
        for (&id, page) in dirty {
            if id == 0 || page.id.is_none() || page.id.0 != id {
                return Err(PgError::internal(format!(
                    "cannot write page with invalid or mismatched id (key {id}, header {})",
                    page.id.0
                )));
            }
            if page.payload.len() > cap {
                return Err(PgError::internal(format!(
                    "payload length {} exceeds page capacity {cap}",
                    page.payload.len()
                )));
            }
            sorted.push((id, page.as_ref()));
        }
        if sorted.len() > 1 {
            sorted.sort_unstable_by_key(|(id, _)| *id);
        }
        let max_run_pages = (MAX_WRITE_RUN_BYTES / ps).max(1);
        let mut run_buf: Vec<u8> = Vec::with_capacity(sorted.len().min(max_run_pages) * ps);
        let mut start = 0usize;
        while start < sorted.len() {
            let mut end = start + 1;
            while end < sorted.len()
                && end - start < max_run_pages
                && sorted[end].0 == sorted[end - 1].0 + 1
            {
                end += 1;
            }
            let count = end - start;
            let total_bytes = count * ps;
            run_buf.clear();
            run_buf.resize(total_bytes, 0);
            for (slot, (id, page)) in sorted[start..end].iter().enumerate() {
                let base = slot * ps;
                encode_page_into_slot(&mut run_buf[base..base + ps], *id, page, cap)?;
            }
            let offset = page_offset(ps_u32, PageId(sorted[start].0));
            let started = pgarbor_common::time::Instant::now();
            self.file
                .write_all_at(offset, &run_buf)
                .map_err(|e| error::write_failed(&self.path, &e))?;
            pgarbor_common::iocounts::note(|c| {
                (c.writes, c.write_bytes) =
                    (c.writes + count as u64, c.write_bytes + total_bytes as u64);
                c.write_ns += started.elapsed().as_nanos() as u64;
            });
            self.page_writes.fetch_add(count as u64, Ordering::Relaxed);
            self.bytes_written
                .fetch_add(total_bytes as u64, Ordering::Relaxed);
            start = end;
        }
        Ok(())
    }
    /// Encode and write all pinned deferred/in-flight pages together with `dirty` pages using
    /// single-buffer coalesced encoding.
    pub(crate) fn flush_deferred_with_dirty(&self, dirty: &HashMap<u64, PageRef, U64BuildHasher>) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        let removed = self.write_in_flight_locked()?;
        if !dirty.is_empty() {
            self.write_dirty_pages(dirty)?;
        }
        Ok(removed)
    }
    /// Encode and write all pinned deferred/in-flight pages together with caller-provided `images`.
    /// On write failure, unwritten pages stay in `in_flight` so already-published in-memory
    /// commits remain readable and a subsequent flush retries them.
    pub fn flush_deferred_with(&self, images: &mut [(PageId, Vec<u8>)]) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        let removed = self.write_in_flight_locked()?;
        // Caller-provided dirty pages are strictly past deferred page ids (no overlap).
        if !images.is_empty() {
            self.write_pages(images)?;
        }
        Ok(removed)
    }
}
