//! [`EncryptedFile`] and [`EncryptedVfs`] wrappers built on the primitives in `encrypted`.

use super::*;

#[derive(Clone, Debug)]
struct DerivedFileState {
    db_uuid: DatabaseUuid,
    page_size: u32,
    enc_key: KeyMaterial,
    mac_key: KeyMaterial,
}

impl DerivedFileState {
    fn derive(master_key: &EncryptionKey, db_uuid: DatabaseUuid, page_size: u32) -> Self {
        let (enc_key, mac_key) = derive_file_key_material(master_key, db_uuid);
        Self { db_uuid, page_size, enc_key, mac_key }
    }
}

fn read_fill_exact_or_eof(file: &dyn FileIo, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(offset + done as u64, &mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

fn stamp_encrypted_feature(slot: &mut [u8]) {
    let flags = u64::from_le_bytes([
        slot[16], slot[17], slot[18], slot[19], slot[20], slot[21], slot[22], slot[23],
    ]);
    if (flags & FEATURE_ENCRYPTED_PAGES) == 0 {
        let updated = flags | FEATURE_ENCRYPTED_PAGES;
        slot[16..24].copy_from_slice(&updated.to_le_bytes());
        let crc = crc32c::crc32c(&slot[0..88]);
        slot[88..92].copy_from_slice(&crc.to_le_bytes());
    }
}

fn meta_lock_err() -> io::Error {
    io::Error::other("EncryptedFile metadata lock poisoned")
}

/// Encrypted [`FileIo`] handle opened through [`EncryptedVfs`].
pub struct EncryptedFile {
    inner: Box<dyn FileIo>,
    key: Arc<EncryptionKey>,
    meta: RwLock<Option<DerivedFileState>>,
}

impl fmt::Debug for EncryptedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cached = self.meta.read().ok().and_then(|g| g.as_ref().map(|m| (m.db_uuid, m.page_size)));
        f.debug_struct("EncryptedFile")
            .field("inner", &self.inner)
            .field("meta", &cached)
            .finish_non_exhaustive()
    }
}

impl EncryptedFile {
    fn new(inner: Box<dyn FileIo>, key: Arc<EncryptionKey>) -> Self {
        Self { inner, key, meta: RwLock::new(None) }
    }

    fn load_meta_from_inner(&self, require_flag: bool) -> io::Result<DerivedFileState> {
        let mut slots = [SlotStatus::Empty, SlotStatus::Empty];
        for (i, slot) in slots.iter_mut().enumerate() {
            let mut buf = vec![0u8; SUPERBLOCK_SLOT_SIZE];
            let _ = read_fill_exact_or_eof(self.inner.as_ref(), slot_offset(i), &mut buf)?;
            *slot = Superblock::decode(&buf)
                .map_err(|e| io::Error::from(EncryptedPageError::InvalidSuperblock(e.message.clone())))?;
        }
        let choice = choose_slot(Path::new("<encrypted>"), &slots)
            .map_err(|e| io::Error::from(EncryptedPageError::InvalidSuperblock(e.message.clone())))?;
        let sb = choice.superblock;
        if require_flag && (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) == 0 {
            return Err(EncryptedPageError::MissingFeatureFlag.into());
        }
        Ok(DerivedFileState::derive(&self.key, sb.db_uuid, sb.page_size))
    }

    fn ensure_meta(&self, require_flag: bool) -> io::Result<DerivedFileState> {
        let cached = self.meta.read().map_err(|_| meta_lock_err())?.clone();
        if let Some(m) = cached {
            return Ok(m);
        }
        let loaded = self.load_meta_from_inner(require_flag)?;
        let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        *guard = Some(loaded.clone());
        Ok(loaded)
    }

    fn write_superblock_region(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let slot_size = SUPERBLOCK_SLOT_SIZE as u64;
        let is_slot_aligned = offset.is_multiple_of(slot_size)
            && (buf.len() as u64).is_multiple_of(slot_size)
            && end <= PAGES_OFFSET;
        if !is_slot_aligned {
            return Err(EncryptedPageError::UnalignedAccess { offset, len: buf.len(), page_size: SUPERBLOCK_SLOT_SIZE as u32 }.into());
        }

        let mut patched = buf.to_vec();
        let mut discovered: Option<(DatabaseUuid, u32)> = None;
        for s in 0..(patched.len() / SUPERBLOCK_SLOT_SIZE) {
            let start = s * SUPERBLOCK_SLOT_SIZE;
            let slot_slice = &mut patched[start..start + SUPERBLOCK_SLOT_SIZE];
            if let Ok(SlotStatus::Valid(sb)) = Superblock::decode(slot_slice) {
                if let Some((prev_uuid, prev_ps)) = discovered
                    && (prev_uuid != sb.db_uuid || prev_ps != sb.page_size)
                {
                    return Err(EncryptedPageError::IdentityMismatch.into());
                }
                discovered = Some((sb.db_uuid, sb.page_size));
                stamp_encrypted_feature(slot_slice);
            }
        }

        if let Some((uuid, ps)) = discovered {
            let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
            if let Some(existing) = guard.as_ref() {
                if existing.db_uuid != uuid || existing.page_size != ps {
                    return Err(EncryptedPageError::IdentityMismatch.into());
                }
            } else {
                *guard = Some(DerivedFileState::derive(&self.key, uuid, ps));
            }
        }

        self.inner.write_all_at(offset, &patched)?;
        Ok(buf.len())
    }

    fn read_data_region(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let _ = end;
        let physical_len = self.inner.len()?;
        if physical_len <= PAGES_OFFSET {
            return Ok(0);
        }
        let state = self.ensure_meta(true)?;
        let ps_u32 = state.page_size;
        let ps = ps_u32 as usize;
        let phys_ps = ps
            .checked_add(PAGE_BLOCK_OVERHEAD)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let phys_ps_u64 = phys_ps as u64;

        let mut phys_buf = vec![0u8; phys_ps];
        let mut plain_buf = vec![0u8; ps];
        let mut copied = 0usize;
        let mut logical_pos = offset;

        while copied < buf.len() {
            let rel = logical_pos - PAGES_OFFSET;
            let idx = rel / ps as u64;
            let in_page = (rel % ps as u64) as usize;
            let take = (ps - in_page).min(buf.len() - copied);
            let page_id = idx
                .checked_add(1)
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
            let phys_off = idx
                .checked_mul(phys_ps_u64)
                .and_then(|n| PAGES_OFFSET.checked_add(n))
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;

            let read = read_fill_exact_or_eof(self.inner.as_ref(), phys_off, &mut phys_buf)?;
            if read == 0 {
                break;
            }
            if read < phys_ps {
                zeroize_bytes(&mut plain_buf);
                return Err(EncryptedPageError::TruncatedPage {
                    page_id,
                    expected: phys_ps,
                    actual: read,
                }
                .into());
            }
            if let Err(err) = decrypt_page_block(
                state.enc_key.as_bytes(),
                state.mac_key.as_bytes(),
                state.db_uuid,
                page_id,
                &phys_buf,
                &mut plain_buf,
            ) {
                zeroize_bytes(&mut plain_buf);
                return Err(err.into());
            }
            buf[copied..copied + take].copy_from_slice(&plain_buf[in_page..in_page + take]);
            copied += take;
            logical_pos = logical_pos
                .checked_add(take as u64)
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        }
        zeroize_bytes(&mut plain_buf);
        Ok(copied)
    }

    fn write_data_region(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let state = self.ensure_meta(false)?;
        let ps_u32 = state.page_size;
        let ps = ps_u32 as usize;
        let phys_ps = ps
            .checked_add(PAGE_BLOCK_OVERHEAD)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let rel = offset - PAGES_OFFSET;
        if !rel.is_multiple_of(ps as u64) || !buf.len().is_multiple_of(ps) {
            return Err(EncryptedPageError::UnalignedAccess {
                offset,
                len: buf.len(),
                page_size: ps_u32,
            }
            .into());
        }

        let start_idx = rel / ps as u64;
        let page_count = buf.len() / ps;
        let phys_off = start_idx
            .checked_mul(phys_ps as u64)
            .and_then(|n| PAGES_OFFSET.checked_add(n))
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let total_phys = page_count
            .checked_mul(phys_ps)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        let mut phys_buf = vec![0u8; total_phys];

        for i in 0..page_count {
            let page_id = start_idx
                .checked_add(i as u64)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
            let src = &buf[i * ps..(i + 1) * ps];
            let dst = &mut phys_buf[i * phys_ps..(i + 1) * phys_ps];
            encrypt_page_block(
                state.enc_key.as_bytes(),
                state.mac_key.as_bytes(),
                state.db_uuid,
                page_id,
                src,
                dst,
            )?;
        }

        self.inner.write_all_at(phys_off, &phys_buf)?;
        Ok(buf.len())
    }
}

impl FileIo for EncryptedFile {
    fn identity(&self) -> io::Result<(u64, u64)> {
        self.inner.identity()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        if end <= PAGES_OFFSET {
            return self.inner.read_at(offset, buf);
        }
        if offset >= PAGES_OFFSET {
            return self.read_data_region(offset, buf);
        }
        let prefix_len = (PAGES_OFFSET - offset) as usize;
        let n = read_fill_exact_or_eof(self.inner.as_ref(), offset, &mut buf[..prefix_len])?;
        if n < prefix_len {
            return Ok(n);
        }
        let m = self.read_data_region(PAGES_OFFSET, &mut buf[prefix_len..])?;
        Ok(n + m)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::from(EncryptedPageError::OffsetOverflow))?;
        if end <= PAGES_OFFSET {
            return self.write_superblock_region(offset, buf);
        }
        if offset >= PAGES_OFFSET {
            return self.write_data_region(offset, buf);
        }
        let prefix_len = (PAGES_OFFSET - offset) as usize;
        // Resolve crypto identity from cached meta, from a valid superblock inside `buf[..prefix_len]`
        // (for brand-new files), or from disk, and validate data-region alignment BEFORE mutating.
        let cached = self.meta.read().map_err(|_| meta_lock_err())?.clone();
        let state = match cached {
            Some(m) => m,
            None => {
                let slot_size = SUPERBLOCK_SLOT_SIZE as u64;
                let mut from_buf: Option<(DatabaseUuid, u32)> = None;
                if offset.is_multiple_of(slot_size) && (prefix_len as u64).is_multiple_of(slot_size) {
                    for s in 0..(prefix_len / SUPERBLOCK_SLOT_SIZE) {
                        let start = s * SUPERBLOCK_SLOT_SIZE;
                        if let Ok(SlotStatus::Valid(sb)) =
                            Superblock::decode(&buf[start..start + SUPERBLOCK_SLOT_SIZE])
                        {
                            if let Some((prev_uuid, prev_ps)) = from_buf
                                && (prev_uuid != sb.db_uuid || prev_ps != sb.page_size)
                            {
                                return Err(EncryptedPageError::IdentityMismatch.into());
                            }
                            from_buf = Some((sb.db_uuid, sb.page_size));
                        }
                    }
                }
                match from_buf {
                    Some((uuid, ps)) => DerivedFileState::derive(&self.key, uuid, ps),
                    None => self.ensure_meta(false)?,
                }
            }
        };
        let suffix_len = buf.len() - prefix_len;
        if !suffix_len.is_multiple_of(state.page_size as usize) {
            return Err(EncryptedPageError::UnalignedAccess {
                offset: PAGES_OFFSET,
                len: suffix_len,
                page_size: state.page_size,
            }
            .into());
        }
        let written_prefix = self.write_superblock_region(offset, &buf[..prefix_len])?;
        if written_prefix < prefix_len {
            return Ok(written_prefix);
        }
        let written_suffix = self.write_data_region(PAGES_OFFSET, &buf[prefix_len..])?;
        Ok(written_prefix + written_suffix)
    }

    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }

    fn sync_barrier(&self) -> io::Result<()> {
        self.inner.sync_barrier()
    }

    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }

    fn sync_with(&self, method: crate::io::file_io::WalSyncMethod) -> io::Result<()> {
        self.inner.sync_with(method)
    }

    fn len(&self) -> io::Result<u64> {
        let physical_len = self.inner.len()?;
        if physical_len <= PAGES_OFFSET {
            return Ok(physical_len);
        }
        let state = self.ensure_meta(true)?;
        Ok(physical_to_logical_len(physical_len, state.page_size)?)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if len <= PAGES_OFFSET {
            self.inner.set_len(len)?;
            if len == 0 {
                *self.meta.write().map_err(|_| meta_lock_err())? = None;
            }
            return Ok(());
        }
        let state = self.ensure_meta(false)?;
        let phys_len = logical_to_physical_len(len, state.page_size)?;
        self.inner.set_len(phys_len)
    }

    fn try_lock(&self, mode: LockMode) -> io::Result<()> {
        self.inner.try_lock(mode)
    }

    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }

    fn set_crypto_identity(&self, db_uuid: DatabaseUuid, page_size: u32) -> io::Result<()> {
        if !is_valid_page_size(page_size) {
            return Err(EncryptedPageError::InvalidParameters("invalid page size").into());
        }
        let mut guard = self.meta.write().map_err(|_| meta_lock_err())?;
        if let Some(existing) = guard.as_ref() {
            if existing.db_uuid != db_uuid || existing.page_size != page_size {
                return Err(EncryptedPageError::IdentityMismatch.into());
            }
        } else {
            *guard = Some(DerivedFileState::derive(&self.key, db_uuid, page_size));
        }
        Ok(())
    }
}

/// [`Vfs`] wrapper that transparently encrypts and authenticates data pages at rest.
///
/// Dual superblock slots `[0, 8192)` remain unencrypted (carrying `FEATURE_ENCRYPTED_PAGES`) so
/// crash recovery and older-binary feature gating work without exposing data pages.
#[derive(Clone)]
pub struct EncryptedVfs<V: Vfs> {
    inner: V,
    key: Arc<EncryptionKey>,
}

impl<V: Vfs> EncryptedVfs<V> {
    /// Wrap `inner` using `key` as the 256-bit master encryption key.
    pub fn new(inner: V, key: EncryptionKey) -> Self {
        Self { inner, key: Arc::new(key) }
    }

    /// Borrow the underlying VFS (for tests and raw-byte inspection).
    pub fn inner(&self) -> &V {
        &self.inner
    }
}

impl<V: Vfs> fmt::Debug for EncryptedVfs<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptedVfs")
            .field("inner", &self.inner)
            .field("key", &self.key)
            .finish()
    }
}

impl<V: Vfs> Vfs for EncryptedVfs<V> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let file = self.inner.open(path, mode)?;
        Ok(Box::new(EncryptedFile::new(file, self.key.clone())))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.inner.exists(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }

    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_noreplace(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }

    fn host_path(&self, path: &Path) -> Option<PathBuf> {
        self.inner.host_path(path)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.inner.sync_dir(dir)
    }

    fn is_encrypted(&self) -> bool {
        true
    }

    fn supports_wal_sidecar(&self) -> bool {
        self.inner.supports_wal_sidecar()
    }
}

