//! Online encryption key rotation and encryption status inspection (`FEATURE_ENCRYPTED_PAGES`).
//!
//! Protocol for [`rekey_container_with`]:
//! 1. Refuse an encrypted [`Vfs`] wrapper (must operate on raw ciphertext bytes).
//! 2. Open the target container read-write and take an exclusive advisory lock (`LockMode::Exclusive`)
//!    so concurrent writers cannot race the rotation swap; verify pathname identity.
//! 3. Read and decode both unencrypted superblock slots `[0, 8192)`. Refuse unencrypted containers
//!    cleanly (no silent no-op). Validate physical file length covers all committed pages.
//! 4. Create a sibling temp file (`<path>.rekey-tmp`, mode `0600` on Unix) with a drop guard that
//!    removes it on any error. Copy the 8192-byte superblock area unchanged.
//! 5. For each committed page `1..=page_count`: read the physical encrypted block, authenticate and
//!    decrypt with `old_key` into a zeroizing memory buffer, re-encrypt with `new_key` using a fresh
//!    per-write CSPRNG ChaCha20 nonce (`PGARBOR-TAG-V2`), and write only ciphertext to the temp
//!    file (zero plaintext ever touches disk).
//! 6. Verify the temp file length, decoded superblock identity, `FEATURE_ENCRYPTED_PAGES`, and
//!    HMAC-SHA256 authentication tag of every encrypted page under `new_key`.
//! 7. `sync_all()` the temp file, atomically `rename()` it over the target path, disarm cleanup,
//!    and `sync_dir()` the parent directory while holding the exclusive lock.

use crate::error;
use crate::format::consts::{FEATURE_ENCRYPTED_PAGES, PAGES_OFFSET, SUPERBLOCK_SLOT_SIZE};
use crate::format::superblock::{choose_slot, SlotStatus, Superblock};
use crate::io::encrypted::{
    decrypt_page_block, derive_file_keys_zeroizing, encrypt_page_block, logical_to_physical_len,
    EncryptedPageError, EncryptionKey, PAGE_BLOCK_OVERHEAD,
};
use crate::io::{parent_dir, sibling_path, FileIo, LockMode, OpenMode, Vfs};
use pgarbor_common::{PgError, Result, SqlState};
use serde::Serialize;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{compiler_fence, Ordering};

/// Suffix appended to a database path for the sibling temporary file during key rotation.
pub const REKEY_TEMP_SUFFIX: &str = ".rekey-tmp";

/// Authentication tag domain version matching `io::encrypted` (`PGARBOR-TAG-V2`).
pub const CIPHER_TAG_VERSION: &str = "PGARBOR-TAG-V2";

/// Summary returned after a successful encryption key rotation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RekeyReport {
    pub path: String,
    pub page_size: u32,
    pub page_count: u64,
    pub pages_rekeyed: u64,
    pub file_bytes: u64,
    pub cipher_tag_version: &'static str,
    pub commit_seq: u64,
}

/// Encryption metadata and optional key-check result reported by [`key_status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyStatusReport {
    pub path: String,
    pub encrypted: bool,
    pub page_size: u32,
    pub page_count: u64,
    pub cipher_tag_version: Option<&'static str>,
    pub file_bytes: u64,
    pub key_valid: Option<bool>,
}

/// Heap buffer that scrubs itself with zeros and a compiler fence on drop without `unsafe`.
struct ZeroizingBuf(Vec<u8>);

impl ZeroizingBuf {
    fn new(len: usize) -> Self {
        Self(vec![0u8; len])
    }

    fn clear(&mut self) {
        self.0.fill(0);
        std::hint::black_box(self.0.as_mut_slice());
        compiler_fence(Ordering::SeqCst);
    }
}

impl Drop for ZeroizingBuf {
    fn drop(&mut self) {
        self.clear();
    }
}

/// RAII guard removing the sibling temporary file if key rotation fails before rename succeeds.
struct TempCleanup<'a> {
    vfs: &'a dyn Vfs,
    path: PathBuf,
    armed: bool,
}

impl<'a> TempCleanup<'a> {
    fn new(vfs: &'a dyn Vfs, path: PathBuf) -> Self {
        Self { vfs, path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.vfs.remove_file(&self.path);
        }
    }
}

fn lock_file(file: &dyn FileIo, path: &Path, mode: LockMode) -> Result<()> {
    file.try_lock(mode).map_err(|e| {
        if e.kind() == io::ErrorKind::WouldBlock {
            error::locked(path)
        } else {
            PgError::io(&format!("could not lock database file \"{}\"", path.display()), &e)
        }
    })
}

fn read_header(file: &dyn FileIo, path: &Path) -> Result<(Vec<u8>, [SlotStatus; 2])> {
    let mut header = vec![0u8; PAGES_OFFSET as usize];
    let mut done = 0usize;
    while done < header.len() {
        match file.read_at(done as u64, &mut header[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(error::read_failed(path, &e)),
        }
    }
    let slot0 = Superblock::decode(&header[..SUPERBLOCK_SLOT_SIZE])?;
    let slot1 = Superblock::decode(&header[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE])?;
    Ok((header, [slot0, slot1]))
}

fn unencrypted_error(path: &Path) -> PgError {
    PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("database file \"{}\" is not encrypted", path.display()),
    )
    .with_hint("Key rotation applies only to containers created with encryption at rest.")
}

fn encrypted_page_err(path: &Path, err: EncryptedPageError) -> PgError {
    match err {
        EncryptedPageError::AuthenticationFailed { page_id } => error::corrupt(format!(
            "encryption authentication failed for page {page_id} of database file \"{}\"",
            path.display()
        ))
        .with_hint("Verify that the supplied encryption key matches this database file."),
        other => error::corrupt(format!("database file \"{}\": {other}", path.display())),
    }
}

fn reject_symlink(vfs: &dyn Vfs, path: &Path) -> Result<()> {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    if let Some(host_path) = vfs.host_path(path) {
        match std::fs::symlink_metadata(&host_path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("refusing to follow symlink \"{}\"", path.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(error::open_failed(path, &e)),
        }
    }
    #[cfg(not(all(unix, not(target_arch = "wasm32"))))]
    let _ = (vfs, path);
    Ok(())
}

fn open_nofollow(vfs: &dyn Vfs, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    if let Some(host_path) = vfs.host_path(path) {
        use std::os::unix::fs::OpenOptionsExt;
        let writable = mode != OpenMode::ReadOnly;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(writable).custom_flags(libc::O_NOFOLLOW);
        if mode == OpenMode::CreateNew {
            opts.create_new(true).mode(0o600);
        }
        let file = opts.open(&host_path)?;
        return Ok(Box::new(crate::io::OsFile::from_std(file, host_path, writable)));
    }
    vfs.open(path, mode)
}

fn physical_page_len(page_size: u32) -> Result<usize> {
    (page_size as usize)
        .checked_add(PAGE_BLOCK_OVERHEAD)
        .ok_or_else(|| error::corrupt("encrypted page size overflow"))
}

fn physical_page_offset(page_idx: u64, phys_ps: usize) -> Result<u64> {
    page_idx
        .checked_mul(phys_ps as u64)
        .and_then(|n| PAGES_OFFSET.checked_add(n))
        .ok_or_else(|| error::corrupt("encrypted file offset overflow"))
}

fn expected_physical_len(sb: &Superblock) -> Result<u64> {
    logical_to_physical_len(sb.committed_len(), sb.page_size)
        .map_err(|e| error::corrupt(format!("invalid encrypted container size: {e}")))
}

fn verify_all_pages(
    file: &dyn FileIo,
    path: &Path,
    sb: &Superblock,
    enc_key: &EncryptionKey,
    mac_key: &EncryptionKey,
) -> std::result::Result<(), EncryptedPageError> {
    let ps = sb.page_size as usize;
    let phys_ps = ps
        .checked_add(PAGE_BLOCK_OVERHEAD)
        .ok_or(EncryptedPageError::OffsetOverflow)?;
    let mut block = vec![0u8; phys_ps];
    let mut plain = ZeroizingBuf::new(ps);
    for page_idx in 0..sb.page_count {
        let page_id = page_idx
            .checked_add(1)
            .ok_or(EncryptedPageError::OffsetOverflow)?;
        let phys_off = page_idx
            .checked_mul(phys_ps as u64)
            .and_then(|n| PAGES_OFFSET.checked_add(n))
            .ok_or(EncryptedPageError::OffsetOverflow)?;
        file.read_exact_at(phys_off, &mut block)
            .map_err(|e| EncryptedPageError::InvalidSuperblock(format!("read page {page_id} of \"{}\": {e}", path.display())))?;
        decrypt_page_block(enc_key.as_bytes(), mac_key.as_bytes(), sb.db_uuid, page_id, &block, &mut plain.0)?;
        plain.clear();
    }
    Ok(())
}

fn create_temp_file(vfs: &dyn Vfs, tmp: &Path) -> io::Result<Box<dyn FileIo>> {
    open_nofollow(vfs, tmp, OpenMode::CreateNew)
}

/// Rotate the master encryption key of an encrypted container through an explicit raw [`Vfs`].
pub fn rekey_container_with(
    vfs: &dyn Vfs,
    path: &Path,
    old_key: &EncryptionKey,
    new_key: &EncryptionKey,
) -> Result<RekeyReport> {
    if vfs.is_encrypted() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "rekey requires an unencrypted raw VFS handle",
        ));
    }

    reject_symlink(vfs, path)?;
    let src_file = open_nofollow(vfs, path, OpenMode::ReadWrite)
        .map_err(|e| error::open_failed(path, &e))?;
    lock_file(src_file.as_ref(), path, LockMode::Exclusive)?;

    match vfs.is_current_file(path, src_file.as_ref()) {
        Ok(true) => {}
        Ok(false) => {
            return Err(error::corrupt(format!(
                "database file \"{}\" was replaced while opening for key rotation",
                path.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
        Err(e) => return Err(error::open_failed(path, &e)),
    }

    let (header, slots) = read_header(src_file.as_ref(), path)?;
    let choice = choose_slot(path, &slots)?;
    let sb = choice.superblock;
    if (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) == 0 {
        return Err(unencrypted_error(path));
    }

    let expected_len = expected_physical_len(&sb)?;
    let actual_len = src_file.len().map_err(|e| error::read_failed(path, &e))?;
    if actual_len < expected_len {
        return Err(error::corrupt(format!(
            "database file \"{}\" is truncated: expected at least {expected_len} bytes, got {actual_len}",
            path.display()
        )));
    }

    let (old_enc, old_mac) = derive_file_keys_zeroizing(old_key, sb.db_uuid);
    let (new_enc, new_mac) = derive_file_keys_zeroizing(new_key, sb.db_uuid);
    let ps = sb.page_size as usize;
    let phys_ps = physical_page_len(sb.page_size)?;

    let tmp_path = sibling_path(path, REKEY_TEMP_SUFFIX);
    reject_symlink(vfs, &tmp_path)?;
    let tmp_file = create_temp_file(vfs, &tmp_path).map_err(|e| error::open_failed(&tmp_path, &e))?;
    let mut cleanup = TempCleanup::new(vfs, tmp_path.clone());
    lock_file(tmp_file.as_ref(), &tmp_path, LockMode::Exclusive)?;

    // Copy dual unencrypted superblock slots verbatim to preserve identity and commit metadata.
    tmp_file
        .write_all_at(0, &header)
        .map_err(|e| error::write_failed(&tmp_path, &e))?;

    let mut old_block = vec![0u8; phys_ps];
    let mut new_block = vec![0u8; phys_ps];
    let mut plain = ZeroizingBuf::new(ps);

    for page_idx in 0..sb.page_count {
        let page_id = page_idx
            .checked_add(1)
            .ok_or_else(|| error::corrupt("page id overflow during key rotation"))?;
        let phys_off = physical_page_offset(page_idx, phys_ps)?;

        src_file
            .read_exact_at(phys_off, &mut old_block)
            .map_err(|e| error::read_failed(path, &e))?;
        decrypt_page_block(
            old_enc.as_bytes(),
            old_mac.as_bytes(),
            sb.db_uuid,
            page_id,
            &old_block,
            &mut plain.0,
        )
        .map_err(|e| encrypted_page_err(path, e))?;
        encrypt_page_block(
            new_enc.as_bytes(),
            new_mac.as_bytes(),
            sb.db_uuid,
            page_id,
            &plain.0,
            &mut new_block,
        )
        .map_err(|e| encrypted_page_err(&tmp_path, e))?;
        plain.clear();
        tmp_file
            .write_all_at(phys_off, &new_block)
            .map_err(|e| error::write_failed(&tmp_path, &e))?;
    }

    // Verify the complete re-encrypted temporary file before durability barrier and atomic swap.
    let tmp_len = tmp_file.len().map_err(|e| error::read_failed(&tmp_path, &e))?;
    if tmp_len != expected_len {
        return Err(error::corrupt(format!(
            "re-encrypted temporary file \"{}\" has unexpected size {tmp_len} (expected {expected_len})",
            tmp_path.display()
        )));
    }
    let (_, tmp_slots) = read_header(tmp_file.as_ref(), &tmp_path)?;
    let tmp_choice = choose_slot(&tmp_path, &tmp_slots)?;
    if tmp_choice.superblock != sb || (tmp_choice.superblock.feature_flags & FEATURE_ENCRYPTED_PAGES) == 0 {
        return Err(error::corrupt(format!(
            "re-encrypted temporary file \"{}\" superblock verification failed",
            tmp_path.display()
        )));
    }
    verify_all_pages(tmp_file.as_ref(), &tmp_path, &sb, &new_enc, &new_mac)
        .map_err(|e| encrypted_page_err(&tmp_path, e))?;

    tmp_file.sync_all().map_err(|e| error::fsync_failed(&tmp_path, &e))?;
    vfs.rename(&tmp_path, path)
        .map_err(|e| error::rename_failed(&tmp_path, path, &e))?;
    cleanup.disarm();

    let dir = parent_dir(path);
    vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;

    // Release locks only after the renamed file and parent directory are durable.
    drop(tmp_file);
    drop(src_file);

    Ok(RekeyReport {
        path: path.to_string_lossy().into_owned(),
        page_size: sb.page_size,
        page_count: sb.page_count,
        pages_rekeyed: sb.page_count,
        file_bytes: expected_len,
        cipher_tag_version: CIPHER_TAG_VERSION,
        commit_seq: sb.commit_seq.0,
    })
}

/// Inspect encryption metadata (and optionally test whether `probe_key` unlocks all pages) via `vfs`.
pub fn key_status_with(
    vfs: &dyn Vfs,
    path: &Path,
    probe_key: Option<&EncryptionKey>,
) -> Result<KeyStatusReport> {
    if vfs.is_encrypted() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "key status requires an unencrypted raw VFS handle",
        ));
    }

    reject_symlink(vfs, path)?;
    let file = open_nofollow(vfs, path, OpenMode::ReadOnly)
        .map_err(|e| error::open_failed(path, &e))?;
    lock_file(file.as_ref(), path, LockMode::Shared)?;

    let file_bytes = file.len().map_err(|e| error::read_failed(path, &e))?;
    let (_, slots) = read_header(file.as_ref(), path)?;
    let choice = choose_slot(path, &slots)?;
    let sb = choice.superblock;
    let encrypted = (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0;

    let key_valid = if encrypted {
        let expected_len = expected_physical_len(&sb)?;
        if file_bytes < expected_len {
            return Err(error::corrupt(format!(
                "database file \"{}\" is truncated: expected at least {expected_len} bytes, got {file_bytes}",
                path.display()
            )));
        }
        match probe_key {
            None => None,
            Some(key) => {
                let (enc, mac) = derive_file_keys_zeroizing(key, sb.db_uuid);
                match verify_all_pages(file.as_ref(), path, &sb, &enc, &mac) {
                    Ok(()) => Some(true),
                    Err(EncryptedPageError::AuthenticationFailed { .. }) => Some(false),
                    Err(e) => return Err(encrypted_page_err(path, e)),
                }
            }
        }
    } else {
        None
    };

    Ok(KeyStatusReport {
        path: path.to_string_lossy().into_owned(),
        encrypted,
        page_size: sb.page_size,
        page_count: sb.page_count,
        cipher_tag_version: encrypted.then_some(CIPHER_TAG_VERSION),
        file_bytes,
        key_valid,
    })
}

/// Rotate the master encryption key of an encrypted on-disk container file.
#[cfg(not(target_arch = "wasm32"))]
pub fn rekey_container(
    path: &Path,
    old_key: &EncryptionKey,
    new_key: &EncryptionKey,
) -> Result<RekeyReport> {
    rekey_container_with(&crate::io::OsVfs, path, old_key, new_key)
}

/// Inspect encryption metadata of an on-disk container file without testing a key.
#[cfg(not(target_arch = "wasm32"))]
pub fn key_status(path: &Path) -> Result<KeyStatusReport> {
    key_status_with(&crate::io::OsVfs, path, None)
}

/// Inspect encryption metadata of an on-disk container file, optionally verifying `probe_key`.
#[cfg(not(target_arch = "wasm32"))]
pub fn key_status_with_key(path: &Path, probe_key: Option<&EncryptionKey>) -> Result<KeyStatusReport> {
    key_status_with(&crate::io::OsVfs, path, probe_key)
}

#[cfg(test)]
#[path = "rekey_tests.rs"]
mod tests;
