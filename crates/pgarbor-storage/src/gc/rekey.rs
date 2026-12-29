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
    decrypt_page_block, derive_file_keys, encrypt_page_block, logical_to_physical_len,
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

fn derive_zeroizing(
    master_key: &EncryptionKey,
    db_uuid: pgarbor_common::DatabaseUuid,
) -> (EncryptionKey, EncryptionKey) {
    let (mut enc, mut mac) = derive_file_keys(master_key, db_uuid);
    let out = (EncryptionKey::from_raw(enc), EncryptionKey::from_raw(mac));
    enc.fill(0);
    mac.fill(0);
    std::hint::black_box(&mut enc);
    std::hint::black_box(&mut mac);
    compiler_fence(Ordering::SeqCst);
    out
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

    let (old_enc, old_mac) = derive_zeroizing(old_key, sb.db_uuid);
    let (new_enc, new_mac) = derive_zeroizing(new_key, sb.db_uuid);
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
                let (enc, mac) = derive_zeroizing(key, sb.db_uuid);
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
mod tests {
    use super::*;
    use crate::container::{Container, CreateOptions, OpenOptions, SyncMode, VerifyLevel};
    use crate::io::{EncryptedVfs, MemVfs, PAGE_NONCE_LEN};
    use pgarbor_common::{CommitSeq, KvRead, PageId};
    use std::sync::Arc;

    fn create_encrypted(mem: &MemVfs, path: &Path, key: &EncryptionKey, rows: u32) -> CommitSeq {
        let enc_vfs = Arc::new(EncryptedVfs::new(mem.clone(), key.clone()));
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(enc_vfs, path, &copts).expect("create encrypted");
        let mut w = c.begin_write().expect("begin write");
        let mut root = PageId::NONE;
        for i in 0..rows {
            let k = format!("secret-key-{i:04}");
            let v = format!("PLAINTEXT_SECRET_PAYLOAD_{i:04}_ABCDEFGH");
            root = w.put(root, k.as_bytes(), v.as_bytes()).expect("put").root;
        }
        let dir = w.put(w.directory_root(), b"Rmain", &root.0.to_le_bytes()).expect("dir put").root;
        w.set_directory_root(dir);
        let seq = w.commit().expect("commit");
        c.close().expect("close");
        seq
    }

    fn read_rows(mem: &MemVfs, path: &Path, key: &EncryptionKey, rows: u32) {
        let enc_vfs = Arc::new(EncryptedVfs::new(mem.clone(), key.clone()));
        let oopts = OpenOptions {
            read_only: true,
            verify: VerifyLevel::Full,
            sync: SyncMode::Off,
            ..OpenOptions::default()
        };
        let c = Container::open_with(enc_vfs, path, &oopts).expect("open encrypted");
        let snap = c.snapshot();
        let root_bytes = snap.directory().get(b"Rmain").expect("dir get").expect("Rmain present");
        let root = PageId(u64::from_le_bytes(root_bytes.try_into().expect("u64")));
        let tree = snap.tree(root).expect("tree");
        for i in 0..rows {
            let k = format!("secret-key-{i:04}");
            let v = format!("PLAINTEXT_SECRET_PAYLOAD_{i:04}_ABCDEFGH");
            assert_eq!(tree.get(k.as_bytes()).expect("get"), Some(v.into_bytes()));
        }
        c.close().expect("close");
    }

    #[test]
    fn rekey_roundtrip_fresh_nonces_and_old_key_rejected() {
        let mem = MemVfs::new();
        let path = Path::new("/rotate.pga");
        let old_key = EncryptionKey::from_raw([0x11u8; 32]);
        let new_key = EncryptionKey::from_raw([0x22u8; 32]);

        let seq = create_encrypted(&mem, path, &old_key, 24);
        let before_raw = mem.read_bytes(path).expect("before raw");

        let st_before = key_status_with(&mem, path, Some(&old_key)).expect("status before");
        assert!(st_before.encrypted);
        assert_eq!(st_before.page_size, 4096);
        assert_eq!(st_before.cipher_tag_version, Some(CIPHER_TAG_VERSION));
        assert_eq!(st_before.key_valid, Some(true));
        assert_eq!(st_before.file_bytes, before_raw.len() as u64);

        let rep = rekey_container_with(&mem, path, &old_key, &new_key).expect("rekey");
        assert_eq!(rep.page_size, 4096);
        assert_eq!(rep.pages_rekeyed, rep.page_count);
        assert_eq!(rep.commit_seq, seq.0);
        assert_eq!(rep.cipher_tag_version, CIPHER_TAG_VERSION);
        assert!(!mem.exists(&sibling_path(path, REKEY_TEMP_SUFFIX)).expect("tmp check"));

        let after_raw = mem.read_bytes(path).expect("after raw");
        assert_eq!(after_raw.len(), before_raw.len());
        assert_ne!(after_raw, before_raw);
        // Header stays identical; every page nonce changed.
        assert_eq!(&after_raw[..PAGES_OFFSET as usize], &before_raw[..PAGES_OFFSET as usize]);
        let phys_ps = 4096 + PAGE_BLOCK_OVERHEAD;
        for idx in 0..rep.page_count as usize {
            let off = PAGES_OFFSET as usize + idx * phys_ps;
            assert_ne!(&after_raw[off..off + PAGE_NONCE_LEN], &before_raw[off..off + PAGE_NONCE_LEN]);
        }
        // Zero plaintext leaked.
        assert!(!after_raw.windows(16).any(|w| w == b"PLAINTEXT_SECRET"));

        // Reopen with new key succeeds and preserves all rows.
        read_rows(&mem, path, &new_key, 24);

        // Old key fails authentication on both open and key_status.
        let old_vfs = Arc::new(EncryptedVfs::new(mem.clone(), old_key.clone()));
        let oopts = OpenOptions {
            read_only: true,
            verify: VerifyLevel::Full,
            sync: SyncMode::Off,
            ..OpenOptions::default()
        };
        assert!(Container::open_with(old_vfs, path, &oopts).is_err());
        let st_old = key_status_with(&mem, path, Some(&old_key)).expect("status old key");
        assert_eq!(st_old.key_valid, Some(false));
        let st_new = key_status_with(&mem, path, Some(&new_key)).expect("status new key");
        assert_eq!(st_new.key_valid, Some(true));
    }

    #[test]
    fn rekey_wrong_old_key_leaves_original_untouched_and_cleans_temp() {
        let mem = MemVfs::new();
        let path = Path::new("/wrong.pga");
        let real_key = EncryptionKey::from_raw([0x33u8; 32]);
        let wrong_key = EncryptionKey::from_raw([0x44u8; 32]);
        let new_key = EncryptionKey::from_raw([0x55u8; 32]);

        create_encrypted(&mem, path, &real_key, 8);
        let original = mem.read_bytes(path).expect("original raw");

        let err = rekey_container_with(&mem, path, &wrong_key, &new_key).expect_err("wrong key must fail");
        assert!(err.message.contains("authentication"), "{err:?}");
        assert_eq!(mem.read_bytes(path).expect("after fail"), original);
        assert!(!mem.exists(&sibling_path(path, REKEY_TEMP_SUFFIX)).expect("tmp cleaned"));
        read_rows(&mem, path, &real_key, 8);
    }

    #[test]
    fn rekey_refuses_unencrypted_container_and_status_reports_false() {
        let mem = Arc::new(MemVfs::new());
        let path = Path::new("/plain.pga");
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        let c = Container::create_with(mem.clone(), path, &copts).expect("create plain");
        c.close().expect("close plain");
        let original = mem.read_bytes(path).expect("plain raw");

        let st = key_status_with(mem.as_ref(), path, None).expect("status plain");
        assert!(!st.encrypted);
        assert_eq!(st.cipher_tag_version, None);
        assert_eq!(st.key_valid, None);

        let k1 = EncryptionKey::from_raw([0xAAu8; 32]);
        let k2 = EncryptionKey::from_raw([0xBBu8; 32]);
        let err = rekey_container_with(mem.as_ref(), path, &k1, &k2).expect_err("unencrypted refused");
        assert!(err.message.contains("not encrypted"), "{err:?}");
        assert_eq!(mem.read_bytes(path).expect("plain untouched"), original);
    }

    #[test]
    fn rekey_fails_when_container_is_locked() {
        let mem = MemVfs::new();
        let path = Path::new("/locked.pga");
        let old_key = EncryptionKey::from_raw([0x66u8; 32]);
        let new_key = EncryptionKey::from_raw([0x77u8; 32]);
        create_encrypted(&mem, path, &old_key, 4);

        let enc_vfs = Arc::new(EncryptedVfs::new(mem.clone(), old_key.clone()));
        let held = Container::open_with(
            enc_vfs,
            path,
            &OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() },
        )
        .expect("hold exclusive lock");

        let err = rekey_container_with(&mem, path, &old_key, &new_key).expect_err("locked must fail");
        assert_eq!(err.sqlstate, SqlState::OBJECT_IN_USE);
        assert!(!mem.exists(&sibling_path(path, REKEY_TEMP_SUFFIX)).expect("no tmp"));
        held.close().expect("close");
    }

    #[test]
    fn rekey_refuses_encrypted_vfs_wrapper() {
        let mem = MemVfs::new();
        let k1 = EncryptionKey::from_raw([0x01u8; 32]);
        let k2 = EncryptionKey::from_raw([0x02u8; 32]);
        let enc_vfs = EncryptedVfs::new(mem, k1.clone());
        let err = rekey_container_with(&enc_vfs, Path::new("/x.pga"), &k1, &k2).expect_err("wrapped vfs");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert!(key_status_with(&enc_vfs, Path::new("/x.pga"), None).is_err());
    }

    #[cfg(all(unix, not(target_arch = "wasm32")))]
    #[test]
    fn os_rekey_sets_0600_temp_and_roundtrips() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("os_rot.pga");
        let old_key = EncryptionKey::from_raw([0x12u8; 32]);
        let new_key = EncryptionKey::from_raw([0x34u8; 32]);

        let enc_vfs = Arc::new(EncryptedVfs::new(crate::io::OsVfs, old_key.clone()));
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Full, ..CreateOptions::default() };
        let c = Container::create_with(enc_vfs, &path, &copts).expect("create");
        let mut w = c.begin_write().expect("begin");
        let d = w.put(w.directory_root(), b"k", b"OS_SECRET_VALUE").expect("put").root;
        w.set_directory_root(d);
        w.commit().expect("commit");
        c.close().expect("close");

        let st_before = key_status(&path).expect("status");
        assert!(st_before.encrypted);
        assert_eq!(st_before.key_valid, None);

        let rep = rekey_container(&path, &old_key, &new_key).expect("os rekey");
        assert!(rep.pages_rekeyed >= 1);
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "rotated file must stay owner-only, got {mode:o}");

        let st_new = key_status_with_key(&path, Some(&new_key)).expect("status new");
        assert_eq!(st_new.key_valid, Some(true));
        let st_old = key_status_with_key(&path, Some(&old_key)).expect("status old");
        assert_eq!(st_old.key_valid, Some(false));
    }

    #[test]
    fn key_status_none_detects_truncated_encrypted_file() {
        let mem = MemVfs::new();
        let path = Path::new("/trunc.pga");
        let key = EncryptionKey::from_raw([0x7Au8; 32]);
        create_encrypted(&mem, path, &key, 4);
        let raw = mem.read_bytes(path).unwrap();
        let truncated = raw[..raw.len() - 10].to_vec();
        let f = mem.open(path, OpenMode::ReadWrite).unwrap();
        f.set_len(truncated.len() as u64).unwrap();
        f.write_all_at(0, &truncated).unwrap();
        drop(f);
        let err = key_status_with(&mem, path, None).unwrap_err();
        assert!(err.message.contains("truncated"), "{err:?}");
    }

    #[cfg(all(unix, not(target_arch = "wasm32")))]
    #[test]
    fn rekey_and_status_reject_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.pga");
        let link = dir.path().join("link.pga");
        let key = EncryptionKey::from_raw([0x19u8; 32]);
        let enc_vfs = Arc::new(EncryptedVfs::new(crate::io::OsVfs, key.clone()));
        let copts = CreateOptions { page_size: 4096, sync: SyncMode::Off, ..CreateOptions::default() };
        Container::create_with(enc_vfs, &real, &copts).unwrap().close().unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(key_status(&link).unwrap_err().message.contains("symlink"));
        assert!(rekey_container(&link, &key, &key).unwrap_err().message.contains("symlink"));
        let tmp = sibling_path(&real, REKEY_TEMP_SUFFIX);
        std::os::unix::fs::symlink(&real, &tmp).unwrap();
        assert!(rekey_container(&real, &key, &key).unwrap_err().message.contains("symlink"));
    }
}
