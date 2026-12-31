use super::*;

impl WalRing {
    /// Zero-allocation fast path encoding dirty pages directly into `self.scratch`.
    pub(crate) fn append_dirty_pages<S: std::hash::BuildHasher>(
        &mut self,
        commit_seq: CommitSeq,
        directory_root: PageId,
        page_count: u64,
        feature_flags: u64,
        dirty: &HashMap<u64, PageRef, S>,
    ) -> Result<RingAppendResult> {
        self.check_healthy()?;
        if commit_seq <= self.last_commit_seq {
            return Ok(RingAppendResult::NeedsCheckpoint);
        }
        validate_frame_meta(commit_seq, directory_root, page_count, feature_flags)?;
        let ps_u32 = self.header.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let entry_count = u32::try_from(dirty.len())
            .map_err(|_| PgError::internal("WAL frame has more than u32::MAX pages"))?;
        let Some(padded_len) = v2_frame_len_for(ps_u32, dirty.len()) else {
            return Ok(RingAppendResult::NeedsCheckpoint);
        };
        if padded_len > MAX_WAL_FRAME_BYTES {
            return Ok(RingAppendResult::NeedsCheckpoint);
        }
        let Some(needs_wrap) = self.can_fit(padded_len) else {
            return Ok(RingAppendResult::NeedsCheckpoint);
        };
        for (&id, page) in dirty {
            if id == 0 || id > page_count || page.id.0 != id {
                return Err(PgError::internal(format!(
                    "WAL page id {id} invalid or out of 1..={page_count}"
                )));
            }
            if page.payload.len() > cap {
                return Err(PgError::internal(format!(
                    "payload length {} exceeds page capacity {cap}",
                    page.payload.len()
                )));
            }
        }
        let payload_len = (entry_count as u64) * (ENTRY_ID_LEN as u64 + u64::from(ps_u32));
        let frame_usize = usize::try_from(padded_len).map_err(|_| PgError::internal("WAL frame too large"))?;
        let wrap_epoch = self.active_epoch;
        let commit_epoch = if needs_wrap {
            wrap_epoch.checked_add(1).ok_or_else(|| PgError::internal("wal_epoch overflow"))?
        } else {
            wrap_epoch
        };

        let buf = &mut self.scratch;
        if buf.len() < frame_usize {
            buf.resize(frame_usize, 0);
        }
        write_v2_header_fields(
            buf,
            &V2FrameFields {
                frame_kind: WAL_V2_FRAME_COMMIT,
                wal_epoch: commit_epoch,
                commit_seq,
                directory_root,
                page_count,
                feature_flags,
                entry_count,
                payload_len,
                padded_len,
            },
        );
        buf[52..56].fill(0);
        let mut pos = WAL_V2_FRAME_HEADER_LEN;
        for (&id, page) in dirty {
            buf[pos..pos + ENTRY_ID_LEN].copy_from_slice(&id.to_le_bytes());
            let slot = &mut buf[pos + ENTRY_ID_LEN..pos + ENTRY_ID_LEN + ps];
            let mut hdr = [0u8; PAGE_HEADER_LEN];
            hdr[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
            hdr[4] = page.kind.as_u8();
            hdr[8..16].copy_from_slice(&page.id.0.to_le_bytes());
            hdr[16..24].copy_from_slice(&page.commit_seq.0.to_le_bytes());
            hdr[28..32].copy_from_slice(&(page.payload.len() as u32).to_le_bytes());
            let p_crc = page_checksum(&hdr, &page.payload);
            hdr[24..28].copy_from_slice(&p_crc.to_le_bytes());
            slot[..PAGE_HEADER_LEN].copy_from_slice(&hdr);
            let pay_end = PAGE_HEADER_LEN + page.payload.len();
            slot[PAGE_HEADER_LEN..pay_end].copy_from_slice(&page.payload);
            slot[pay_end..].fill(0);
            pos += ENTRY_ID_LEN + ps;
        }
        let f_crc = crc32c::crc32c(&buf[..pos]);
        buf[pos..pos + WAL_V2_FRAME_CRC_LEN].copy_from_slice(&f_crc.to_le_bytes());
        buf[pos + WAL_V2_FRAME_CRC_LEN..frame_usize].fill(0);

        let file = self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })?;
        let write_res = if needs_wrap {
            let wrap_pad = encode_wrap_pad_frame(wrap_epoch, self.last_commit_seq);
            file.write_all_at(WAL_V2_RING_OFFSET + self.write_cursor, &wrap_pad)
                .map_err(|e| ("WAL WrapPad write failed", error::write_failed(&self.path, &e)))
                .and_then(|()| {
                    file.write_all_at(WAL_V2_RING_OFFSET, &buf[..frame_usize])
                        .map_err(|e| ("WAL wrapped append write failed", error::write_failed(&self.path, &e)))
                })
                .map(|()| padded_len)
        } else {
            file.write_all_at(WAL_V2_RING_OFFSET + self.write_cursor, &buf[..frame_usize])
                .map_err(|e| ("WAL append write failed", error::write_failed(&self.path, &e)))
                .map(|()| self.write_cursor + padded_len)
        };
        shrink_retain(&mut self.scratch);
        let next_cursor = match write_res {
            Ok(c) => c,
            Err((ctx, err)) => {
                self.poisoned = Some(format!("{ctx}: {}", err.message));
                return Err(err);
            }
        };
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("sync after WAL append failed: {}", e.message));
            return Err(e);
        }
        if needs_wrap {
            self.active_epoch = commit_epoch;
            self.wrapped = true;
        }
        self.write_cursor = next_cursor;
        self.last_commit_seq = commit_seq;
        self.uncheckpointed_bytes = self.uncheckpointed_bytes.saturating_add(padded_len);
        self.frames_written = self.frames_written.saturating_add(1);
        pgarbor_common::iocounts::note(|c| {
            c.wal_records += 1;
            c.wal_bytes += padded_len;
        });
        Ok(RingAppendResult::Appended {
            last_seq: commit_seq,
            wake_checkpoint: self.wake_needed(),
        })
    }

    /// Append a batch of pre-encoded `PGW2` commit frames in 1 contiguous `write_all_at`
    /// (2 if wrapping) + 1 `sync_with(method)`. Returns `(frames_accepted, outcome)`.
    pub(crate) fn append_encoded_batch(
        &mut self,
        batch: &mut [(CommitSeq, Vec<u8>)],
    ) -> Result<(usize, RingAppendResult)> {
        self.check_healthy()?;
        if batch.is_empty() {
            return Ok((
                0,
                RingAppendResult::Appended {
                    last_seq: self.last_commit_seq,
                    wake_checkpoint: self.wake_needed(),
                },
            ));
        }
        let start_cursor = self.write_cursor;
        let mut cursor = self.write_cursor;
        let mut epoch = self.active_epoch;
        let mut wrapped = self.wrapped;
        let mut last_seq = self.last_commit_seq;
        let mut added_bytes = 0u64;
        let mut did_wrap = false;
        let mut accepted = 0usize;

        self.batch_buf1.clear();
        self.batch_buf2.clear();
        let page_size = self.header.page_size;
        let res = (|| -> Result<(usize, RingAppendResult)> {
            for (seq, frame_buf) in batch.iter_mut() {
                let crc_off = validate_v2_commit_frame_buf(frame_buf, *seq, page_size)?;
                let flen = frame_buf.len() as u64;
                if *seq <= last_seq {
                    return Err(PgError::internal(format!(
                        "WAL commit_seq {} must be strictly greater than {}",
                        seq.0, last_seq.0
                    )));
                }
                let needs_wrap = if wrapped {
                    if flen <= self.header.head_offset.saturating_sub(cursor) {
                        false
                    } else {
                        break;
                    }
                } else {
                    let tail_avail = self
                        .header
                        .ring_capacity
                        .saturating_sub(cursor)
                        .saturating_sub(WAL_ALIGN);
                    if flen <= tail_avail {
                        false
                    } else if self.header.head_offset > 0 && flen <= self.header.head_offset {
                        true
                    } else {
                        break;
                    }
                };
                if needs_wrap {
                    let wrap_pad = encode_wrap_pad_frame(epoch, last_seq);
                    self.batch_buf1.extend_from_slice(&wrap_pad);
                    epoch = epoch.checked_add(1).ok_or_else(|| PgError::internal("wal_epoch overflow"))?;
                    cursor = 0;
                    wrapped = true;
                    did_wrap = true;
                }
                restamp_v2_frame_epoch(frame_buf, crc_off, epoch);
                if did_wrap {
                    self.batch_buf2.extend_from_slice(frame_buf);
                } else {
                    self.batch_buf1.extend_from_slice(frame_buf);
                }
                cursor += flen;
                added_bytes = added_bytes.saturating_add(flen);
                last_seq = *seq;
                accepted += 1;
            }

            if accepted == 0 {
                return Ok((0, RingAppendResult::NeedsCheckpoint));
            }

            let file = self.file.as_deref().ok_or_else(|| {
                PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
            })?;
            let write_res = if !self.batch_buf1.is_empty() {
                file.write_all_at(WAL_V2_RING_OFFSET + start_cursor, &self.batch_buf1)
                    .map_err(|e| ("WAL batch write failed", error::write_failed(&self.path, &e)))
            } else {
                Ok(())
            }
            .and_then(|()| {
                if !self.batch_buf2.is_empty() {
                    file.write_all_at(WAL_V2_RING_OFFSET, &self.batch_buf2)
                        .map_err(|e| ("WAL wrapped batch write failed", error::write_failed(&self.path, &e)))
                } else {
                    Ok(())
                }
            });
            if let Err((ctx, err)) = write_res {
                self.poisoned = Some(format!("{ctx}: {}", err.message));
                return Err(err);
            }
            if self.sync == SyncMode::Full
                && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
            {
                self.poisoned = Some(format!("sync after WAL batch write failed: {}", e.message));
                return Err(e);
            }
            self.write_cursor = cursor;
            self.active_epoch = epoch;
            self.wrapped = wrapped;
            self.last_commit_seq = last_seq;
            self.uncheckpointed_bytes = self.uncheckpointed_bytes.saturating_add(added_bytes);
            self.frames_written = self.frames_written.saturating_add(accepted as u64);
            pgarbor_common::iocounts::note(|c| {
                c.wal_records += accepted as u64;
                c.wal_bytes += added_bytes;
            });
            Ok((
                accepted,
                RingAppendResult::Appended {
                    last_seq,
                    wake_checkpoint: self.wake_needed(),
                },
            ))
        })();
        shrink_retain(&mut self.batch_buf1);
        shrink_retain(&mut self.batch_buf2);
        res
    }

    /// Zero-rename checkpoint header advance: zeroes the 4 KiB frame slot at `new_head` (with a
    /// `sync_with(method)` barrier under `SyncMode::Full`) and then writes the inactive 4 KiB
    /// header slot with `new_epoch = max(header.wal_epoch, active_epoch) + 1`, `base_commit_seq`,
    /// and `head_offset`, followed by a trailing `sync_with(method)`. No `.tmp`, `rename`,
    /// `reopen`, or `sync_dir`.
    pub fn advance_header(
        &mut self,
        base_commit_seq: CommitSeq,
        base_page_generation: u64,
        new_head: u64,
    ) -> Result<()> {
        self.check_healthy()?;
        if !new_head.is_multiple_of(WAL_ALIGN) || new_head >= self.header.ring_capacity {
            return Err(PgError::internal(format!(
                "invalid new head_offset {new_head} for ring_capacity {}",
                self.header.ring_capacity
            )));
        }
        let next_epoch = self
            .header
            .wal_epoch
            .max(self.active_epoch)
            .checked_add(1)
            .ok_or_else(|| PgError::internal("PGAWAL02 wal_epoch overflow"))?;
        let new_header = WalV2Header {
            db_uuid: self.header.db_uuid,
            page_size: self.header.page_size,
            ring_capacity: self.header.ring_capacity,
            wal_epoch: next_epoch,
            base_commit_seq,
            base_page_generation,
            head_offset: new_head,
            tail_offset: new_head,
        };
        let slot_bytes = new_header.encode_slot()?;
        let next_slot = 1 - self.active_slot;
        let file = self.file.as_deref().ok_or_else(|| {
            PgError::internal(format!("micro-WAL \"{}\" handle is closed", self.path.display()))
        })?;
        // Zero the 4 KiB frame header slot at `new_head` before flipping the ping-pong header
        // slot so a stale prior-epoch frame cannot linger and mask a bit-flip at `head_offset`.
        static ZERO_FRAME_SLOT: [u8; WAL_ALIGN as usize] = [0u8; WAL_ALIGN as usize];
        if let Err(e) = file.write_all_at(WAL_V2_RING_OFFSET + new_head, &ZERO_FRAME_SLOT) {
            let err = error::write_failed(&self.path, &e);
            self.poisoned = Some(format!("WAL new_head zeroing write failed: {}", err.message));
            return Err(err);
        }
        // Barrier under SyncMode::Full so power-loss reordering cannot persist the flipped
        // header slot before the zeroed frame slot at `new_head`.
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("WAL new_head zeroing sync failed: {}", e.message));
            return Err(e);
        }
        if let Err(e) = file.write_all_at(slot_offset(next_slot), &slot_bytes) {
            let err = error::write_failed(&self.path, &e);
            self.poisoned = Some(format!("WAL header slot advance write failed: {}", err.message));
            return Err(err);
        }
        if self.sync == SyncMode::Full
            && let Err(e) = sync_wal_file_with(file, &self.path, self.sync_method)
        {
            self.poisoned = Some(format!("WAL header slot advance sync failed: {}", e.message));
            return Err(e);
        }
        self.header = new_header;
        self.active_slot = next_slot;
        self.write_cursor = new_head;
        self.active_epoch = next_epoch;
        self.wrapped = false;
        self.last_commit_seq = base_commit_seq;
        self.uncheckpointed_bytes = 0;
        self.frames_written = 0;
        Ok(())
    }

    /// Reset after a full checkpoint or CoW commit, advancing `head_offset` cleanly via ping-pong slot.
    pub fn reset(&mut self, base_commit_seq: CommitSeq, base_page_generation: u64) -> Result<()> {
        let new_head = if self.write_cursor.saturating_add(WAL_ALIGN * 2) <= self.header.ring_capacity {
            self.write_cursor
        } else {
            0
        };
        self.advance_header(base_commit_seq, base_page_generation, new_head)
    }

    /// Fold all valid un-checkpointed `PGAWAL02` frames into `container` and advance header slot.
    pub fn checkpoint_into(
        &mut self,
        container: &Container,
        page_generation: u64,
    ) -> Result<Option<CommitSeq>> {
        self.check_healthy()?;
        container.inner.check_writable()?;
        let _writer = container.inner.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _slot_sync = container.inner.slot_sync.lock().unwrap_or_else(|e| e.into_inner());
        container.inner.check_writable()?;

        let st = container.inner.current();
        let sb = st.sb;
        reject_encrypted(container.vfs().as_ref(), sb.feature_flags)?;
        let (report, _) = read_v2_recovery(self.file_ref()?, &self.path, &sb, page_generation)?;
        if report.frames.is_empty() {
            if report.truncated_tail || self.header.base_commit_seq != sb.commit_seq {
                self.reset(sb.commit_seq, page_generation)?;
            }
            return Ok(None);
        }
        let new_seq = fold_and_apply_checkpoint(container, &st, &report.frames)?;
        self.reset(new_seq, page_generation)?;
        Ok(Some(new_seq))
    }
}
