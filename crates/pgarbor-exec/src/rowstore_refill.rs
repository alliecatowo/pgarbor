//! `HeapCursor` batch refill, parallel sharing, and scalar fast-fold paths.
use std::ops::Bound;

use pgarbor_common::{PgError, Result, RowHeader};

use crate::row_order::StoredRow;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

use super::scan::{HeapCursor, MAX_SCAN_BATCH, MAX_SCAN_BATCH_BYTES};
use super::{decode_v1_single_scalar, row_key, rowid_of_key_arr, split_tuple_fast, SCAN_BATCH};

impl HeapCursor {
    /// Fast path for ungrouped scalar aggregates over an unshared sequential scan with no moved
    /// rows: folds rows directly from borrowed B+tree leaf slices in large batches without
    /// populating `raw_rowids` / `raw_scalars` / `Vec<Datum>`. Returns `Ok(None)` when the cursor
    /// cannot enter the fast path (no rows consumed); otherwise returns
    /// `Ok(Some((consumed, last_rowid, finished)))`. If `f` returns `Ok(false)` or a tuple is not
    /// plain v1 fixed-width scalar, that row is left unconsumed and `finished` is `false`.
    pub(crate) fn fold_plain_scalar(
        &mut self,
        ex: &Executor,
        td: &TableDesc,
        col: Option<usize>,
        f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, Option<u64>, bool)>> {
        if td.oid != self.relid {
            return Err(PgError::internal(format!(
                "heap cursor over relation {} used with table descriptor of relation {}",
                self.relid, td.oid
            )));
        }
        if self.share.is_some()
            || self.raw_pos < self.raw_count
            || !self.buf.is_empty()
            || self.last_rowid.is_some()
        {
            return Ok(None);
        }
        if self.exhausted {
            return Ok(Some((0, None, true)));
        }
        if let Some(moved) = &mut self.moved
            && !self.no_moved {
                if moved.peek(ex, self.relid, self.query)?.is_some() {
                    return Ok(None);
                }
                self.no_moved = true;
            }
        const FAST_FOLD_BATCH: usize = 16_384;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let upper: Bound<&[u8]> = match &next {
            Some(b) => Bound::Excluded(&b[..]),
            None => Bound::Unbounded,
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        let ncols = td.ncols();
        let mut total_consumed = 0u64;
        let mut last_rowid_seen: Option<u64> = None;
        let mut stopped = false;
        let mut callback_err: Option<PgError> = None;

        while !self.exhausted && !stopped {
            ex.check_interrupts()?;
            let lower: Bound<&[u8]> = match &self.last_key {
                Some(k) => Bound::Excluded(&k[..]),
                None => Bound::Included(&prefix[..]),
            };
            let mut batch_n = 0usize;
            let mut batch_last_rowid: Option<u64> = None;
            let mut batch_consumed = 0u64;
            match col {
                None => {
                    ex.cx.txn.visit_range_in_view(view, lower, upper, FAST_FOLD_BATCH, &mut |k, v| {
                        let rowid = Self::rowid_only(k)?;
                        let (moved, _tuple) = split_tuple_fast(rowid, v)?;
                        if !skip_moved || !moved {
                            match f(0x00, 0) {
                                Ok(true) => batch_consumed += 1,
                                Ok(false) => {
                                    stopped = true;
                                    return Ok(false);
                                }
                                Err(e) => {
                                    callback_err = Some(e);
                                    return Ok(false);
                                }
                            }
                        }
                        batch_last_rowid = Some(rowid);
                        batch_n += 1;
                        Ok(true)
                    })?;
                }
                Some(c) => {
                    ex.cx.txn.visit_range_in_view(view, lower, upper, FAST_FOLD_BATCH, &mut |k, v| {
                        let rowid = Self::rowid_only(k)?;
                        let (moved, tuple) = split_tuple_fast(rowid, v)?;
                        if !skip_moved || !moved {
                            let Some((tag, bits)) = decode_v1_single_scalar(tuple, ncols, c) else {
                                stopped = true;
                                return Ok(false);
                            };
                            match f(tag, bits) {
                                Ok(true) => batch_consumed += 1,
                                Ok(false) => {
                                    stopped = true;
                                    return Ok(false);
                                }
                                Err(e) => {
                                    callback_err = Some(e);
                                    return Ok(false);
                                }
                            }
                        }
                        batch_last_rowid = Some(rowid);
                        batch_n += 1;
                        Ok(true)
                    })?;
                }
            }
            if let Some(rowid) = batch_last_rowid {
                self.last_key = Some(row_key(self.relid, rowid));
                last_rowid_seen = Some(rowid);
            }
            total_consumed += batch_consumed;
            if let Some(e) = callback_err {
                return Err(e);
            }
            if !stopped && batch_n < FAST_FOLD_BATCH {
                self.exhausted = true;
            }
        }
        Ok(Some((total_consumed, last_rowid_seen, self.exhausted)))
    }

    /// Move the next `n` rows of this cursor, which other scans share, into the buffer of `to`. False at the end.
    pub(crate) fn hand_over(&mut self, ex: &Executor, to: &mut HeapCursor, n: usize) -> Result<bool> {
        for _ in 0..n {
            match self.next_stored(ex)? {
                Some(row) => to.buf.push_back(row),
                None => break,
            }
        }
        Ok(!to.buf.is_empty())
    }

    /// Read a part of a scan that several participants share.
    pub(crate) fn share(&mut self, share: crate::node_gather::Share) {
        self.share = Some(share);
        self.moved = None;
    }

    pub(super) fn next_stored(&mut self, ex: &Executor) -> Result<Option<StoredRow>> {
        if let Some(share) = &self.share {
            if self.buf.is_empty() && !self.exhausted {
                let share = share.clone();
                self.exhausted = !share.take(ex, self)?;
            }
            return Ok(self.buf.pop_front());
        }
        if self.moved.is_none() || self.no_moved {
            while self.buf.is_empty() && !self.exhausted {
                self.refill(ex)?;
            }
            return Ok(self.buf.pop_front());
        }
        let (relid, query) = (self.relid, self.query);
        loop {
            let Some(moved) = &mut self.moved else { return Ok(None) };
            let next = moved.peek(ex, relid, query)?.map(|row| row.version.slot);
            if next.is_none() {
                self.no_moved = true;
            }
            match (self.buf.front().map(|row| row.version.slot), next) {
                (Some(in_place), Some(slot)) if slot <= in_place => return Ok(moved.pop()),
                (Some(in_place), _) => {
                    moved.passed(in_place);
                    return Ok(self.buf.pop_front());
                }
                // Read on only if a row in place may come first.
                (None, Some(slot)) if self.exhausted || moved.none_in_place_below(ex, relid, query, slot)? => {
                    return Ok(moved.pop());
                }
                (None, None) if self.exhausted => return Ok(None),
                (None, _) => self.refill(ex)?,
            }
        }
    }

    /// Fetch the next batch of tuple bytes into a compact reusable SoA buffer (`raw_bytes` +
    /// `raw_ends` + `raw_rowids`, `raw_scalars` for single-scalar projections, and `raw_versions`
    /// only when `need_version == true`) with zero per-row `Vec<u8>` key/value heap allocations.
    pub(super) fn refill_raw(
        &mut self,
        ex: &Executor,
        ncols: usize,
        need_version: bool,
        need_tuple: bool,
        single_col: Option<usize>,
    ) -> Result<()> {
        ex.check_interrupts()?;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let last = self.last_rowid.map(|rowid| row_key(self.relid, rowid));
        let upper: Bound<&[u8]> = match (&last, &next) {
            (Some(k), _) => Bound::Included(&k[..]),
            (None, Some(b)) => Bound::Excluded(&b[..]),
            (None, None) => Bound::Unbounded,
        };
        let lower: Bound<&[u8]> = match &self.last_key {
            Some(k) => Bound::Excluded(&k[..]),
            None => Bound::Included(&prefix[..]),
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        self.raw_bytes.clear();
        self.raw_ends.clear();
        self.raw_rowids.clear();
        self.raw_versions.clear();
        self.raw_scalars.clear();
        self.raw_scalar_col = None;
        self.raw_count = 0;
        self.raw_pos = 0;

        if !need_version
            && let Some(col) = single_col
        {
            let limit = self.batch_limit.max(2048);
            let mut last_rowid_seen: Option<u64> = None;
            let mut n = 0usize;
            let mut fallback = false;
            let raw_rowids = &mut self.raw_rowids;
            let raw_scalars = &mut self.raw_scalars;
            ex.cx.txn.visit_range_in_view(view, lower, upper, limit, &mut |k, v| {
                let rowid = Self::rowid_only(k)?;
                let (moved, tuple) = split_tuple_fast(rowid, v)?;
                if !skip_moved || !moved {
                    let Some(sc) = decode_v1_single_scalar(tuple, ncols, col) else {
                        fallback = true;
                        return Ok(false);
                    };
                    raw_rowids.push(rowid);
                    raw_scalars.push(sc);
                }
                last_rowid_seen = Some(rowid);
                n += 1;
                Ok(true)
            })?;
            if !fallback || !self.raw_scalars.is_empty() {
                self.raw_scalar_col = Some(col);
                self.raw_count = self.raw_rowids.len();
                if let Some(rowid) = last_rowid_seen {
                    self.last_key = Some(row_key(self.relid, rowid));
                }
                if !fallback && n < limit {
                    self.exhausted = true;
                } else {
                    self.batch_limit = (self.batch_limit * 2).min(MAX_SCAN_BATCH);
                }
                return Ok(());
            }
            self.raw_rowids.clear();
            self.raw_scalars.clear();
        }

        let limit = if need_tuple { self.batch_limit } else { self.batch_limit.max(4096) };
        let mut last_rowid_seen: Option<u64> = None;
        let mut n = 0usize;
        let raw_bytes = &mut self.raw_bytes;
        let raw_ends = &mut self.raw_ends;
        let raw_rowids = &mut self.raw_rowids;
        let raw_versions = &mut self.raw_versions;
        let mut byte_capped = false;
        ex.cx.txn.visit_range_in_view(view, lower, upper, limit, &mut |k, v| {
            let rowid = Self::rowid_only(k)?;
            if need_version {
                let (version, tuple) = RowHeader::split(rowid, v)?;
                if !skip_moved || !version.moved {
                    raw_rowids.push(rowid);
                    raw_versions.push(version);
                    if need_tuple {
                        raw_bytes.extend_from_slice(tuple);
                        let end = u32::try_from(raw_bytes.len())
                            .map_err(|_| PgError::internal("scan batch buffer overflow"))?;
                        raw_ends.push(end);
                        if raw_bytes.len() >= MAX_SCAN_BATCH_BYTES {
                            last_rowid_seen = Some(rowid);
                            n += 1;
                            byte_capped = true;
                            return Ok(false);
                        }
                    }
                }
            } else {
                let (moved, tuple) = split_tuple_fast(rowid, v)?;
                if !skip_moved || !moved {
                    raw_rowids.push(rowid);
                    if need_tuple {
                        raw_bytes.extend_from_slice(tuple);
                        let end = u32::try_from(raw_bytes.len())
                            .map_err(|_| PgError::internal("scan batch buffer overflow"))?;
                        raw_ends.push(end);
                        if raw_bytes.len() >= MAX_SCAN_BATCH_BYTES {
                            last_rowid_seen = Some(rowid);
                            n += 1;
                            byte_capped = true;
                            return Ok(false);
                        }
                    }
                }
            }
            last_rowid_seen = Some(rowid);
            n += 1;
            Ok(true)
        })?;
        self.raw_count = self.raw_rowids.len();
        if let Some(rowid) = last_rowid_seen {
            self.last_key = Some(row_key(self.relid, rowid));
        }
        if n < limit && !byte_capped {
            self.exhausted = true;
        } else {
            self.batch_limit = (self.batch_limit * 2).min(MAX_SCAN_BATCH);
        }
        Ok(())
    }

    /// Fetch the next batch into `buf`.
    pub(super) fn refill(&mut self, ex: &Executor) -> Result<()> {
        ex.check_interrupts()?;
        let prefix = self.relid.to_be_bytes();
        let next = self.relid.checked_add(1).map(|r| r.to_be_bytes());
        let last = self.last_rowid.map(|rowid| row_key(self.relid, rowid));
        let upper: Bound<&[u8]> = match (&last, &next) {
            (Some(k), _) => Bound::Included(&k[..]),
            (None, Some(b)) => Bound::Excluded(&b[..]),
            (None, None) => Bound::Unbounded,
        };
        let lower: Bound<&[u8]> = match &self.last_key {
            Some(k) => Bound::Excluded(&k[..]),
            None => Bound::Included(&prefix[..]),
        };
        let view = ex.cx.stmt.view.as_ref().filter(|_| self.query);
        let skip_moved = self.moved.is_some();
        let mut last_key = self.last_key;
        let mut n = 0usize;
        let buf = &mut self.buf;
        ex.cx.txn.visit_range_in_view(view, lower, upper, SCAN_BATCH, &mut |k, v| {
            let (rowid, arr) = rowid_of_key_arr(k)?;
            let (version, _) = RowHeader::split(rowid, v)?;
            if !skip_moved || !version.moved {
                buf.push_back(StoredRow::new(rowid, v.to_vec())?);
            }
            last_key = Some(arr);
            n += 1;
            Ok(true)
        })?;
        self.last_key = last_key;
        if n < SCAN_BATCH {
            self.exhausted = true;
        }
        Ok(())
    }
}
