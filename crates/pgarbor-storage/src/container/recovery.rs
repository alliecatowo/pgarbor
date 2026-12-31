//! File initialization and crash recovery (STORE-01, STORE-02, STORE-11, STORE-12).
//! Lease STO-11 (sonnet).
//!
//! Recovery is deliberately trivial because the commit protocol never overwrites reachable pages:
//! the newest valid superblock IS the recovered state; everything past its `page_count` is an
//! unacknowledged tail. No log replay exists.
use crate::container::options::{CreateOptions, OpenOptions, RecoveryPolicy, RecoveryReport, SyncMode};
use crate::error;
use crate::format::consts::*;
use crate::format::superblock::{choose_slot, now_unix_ms, random_db_uuid, SlotChoice, SlotStatus, Superblock};
use crate::io::{parent_dir, sibling_path, FileIo, LockMode, OpenMode, Vfs};
use pgarbor_common::{PgError, Result};
use std::io;
use std::path::Path;

// CONTRACT
/// Suffix of the temporary file compaction writes next to the database before renaming it over.
pub const COMPACT_TEMP_SUFFIX: &str = ".compact-tmp";
// CONTRACT
/// Suffix of the temporary file `ExportBuilder` writes before renaming to the destination.
pub const EXPORT_TEMP_SUFFIX: &str = ".export-tmp";
/// Suffix of the temporary file `reidentify_encrypted` writes before renaming over the target.
pub const REIDENTIFY_TEMP_SUFFIX: &str = ".reidentify-tmp";
/// Suffix of the temporary file `MicroWal::reset` writes before renaming over `<path>.wal`.
pub const WAL_TEMP_SUFFIX: &str = ".wal.tmp";

fn open_create_new_private(vfs: &dyn Vfs, path: &Path) -> io::Result<Box<dyn FileIo>> {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    if let Some(host_path) = vfs.host_path(path) {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true).write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW)
            .open(&host_path)?;
        return Ok(Box::new(crate::io::OsFile::from_std(file, host_path, true)));
    }
    vfs.open(path, OpenMode::CreateNew)
}

/// Output of initialize/recover: a locked file handle and the adopted superblock.
#[derive(Debug)]
pub(crate) struct Recovered {
    pub(crate) file: Box<dyn FileIo>,
    pub(crate) choice: SlotChoice,
    pub(crate) report: RecoveryReport,
}

// CONTRACT
/// Read both superblock slots straight from a file (page size unknown yet): 4096 bytes at offsets
/// 0 and 4096, zero-filling anything beyond EOF, then `Superblock::decode` each. io errors →
/// `error::read_failed(path, e)`. Public for doctor (works on files `open` refuses).
pub fn read_slots(file: &dyn FileIo, path: &Path) -> Result<[SlotStatus; 2]> {
    let a = read_slot(file, path, 0)?;
    let b = read_slot(file, path, 1)?;
    Ok([a, b])
}

/// Read one 4096-byte slot, zero-filling whatever lies beyond EOF.
fn read_slot(file: &dyn FileIo, path: &Path, slot: usize) -> Result<SlotStatus> {
    let mut buf = vec![0u8; SUPERBLOCK_SLOT_SIZE];
    let base = slot_offset(slot);
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(base + done as u64, &mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(error::read_failed(path, &e)),
        }
    }
    Superblock::decode(&buf)
}

/// Take a lock, mapping contention to the PG-style "locked" error.
fn lock(file: &dyn FileIo, path: &Path, mode: LockMode) -> Result<()> {
    match file.try_lock(mode) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(error::locked(path)),
        Err(e) => Err(PgError::io(&format!("could not lock file \"{}\"", path.display()), &e)),
    }
}

/// Create a brand-new container file. Steps (each failure → remove the partial file best-effort
/// with `vfs.remove_file` and return the error):
/// 1. `is_valid_page_size(opts.page_size)` else 22023 `invalid page size <n>` with detail
///    `Page size must be a power of two between 4096 and 65536.` (before touching the disk).
/// 2. `vfs.open(path, CreateNew)` (`error::open_failed`; exists → 58P02).
/// 3. `try_lock(Exclusive)` (WouldBlock → `error::locked`).
/// 4. sb = `Superblock::new_empty(page_size, opts.db_uuid or random_db_uuid(),
///    opts.created_unix_ms or now_unix_ms())`; write slot 0 = `sb.encode()`, slot 1 = 4096 zero
///    bytes (file length becomes exactly 8192).
/// 5. If `opts.sync == Full`: `sync_all` (`error::fsync_failed`) then
///    `vfs.sync_dir(parent_dir(path))` (`error::fsync_failed` with the dir path).
/// 6. Return `Recovered { choice: {slot 0, sb, other_valid false}, report: {chosen_slot 0,
///    commit_seq 1, slots [Valid(sb), Empty], file_len 8192, committed_len 8192, created: true,
///    ..zero/empty} }`.
pub(crate) fn initialize(vfs: &dyn Vfs, path: &Path, opts: &CreateOptions) -> Result<Recovered> {
    if !is_valid_page_size(opts.page_size) {
        return Err(PgError::new(
            pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid page size {}", opts.page_size),
        )
        .with_detail("Page size must be a power of two between 4096 and 65536."));
    }
    let file = vfs.open(path, OpenMode::CreateNew).map_err(|e| error::open_failed(path, &e))?;
    match initialize_inner(vfs, path, opts, file) {
        Ok(r) => Ok(r),
        Err(e) => {
            let _ = vfs.remove_file(path);
            Err(e)
        }
    }
}

fn initialize_inner(
    vfs: &dyn Vfs,
    path: &Path,
    opts: &CreateOptions,
    file: Box<dyn FileIo>,
) -> Result<Recovered> {
    lock(file.as_ref(), path, LockMode::Exclusive)?;
    let sb = Superblock::new_empty(
        opts.page_size,
        opts.db_uuid.unwrap_or_else(random_db_uuid),
        opts.created_unix_ms.unwrap_or_else(now_unix_ms),
    );
    let mut image = sb.encode()?;
    image.resize(2 * SUPERBLOCK_SLOT_SIZE, 0);
    file.write_all_at(0, &image).map_err(|e| error::write_failed(path, &e))?;
    if opts.sync == SyncMode::Full {
        file.sync_all().map_err(|e| error::fsync_failed(path, &e))?;
        let dir = parent_dir(path);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    let len = 2 * SUPERBLOCK_SLOT_SIZE as u64;
    let report = RecoveryReport {
        chosen_slot: 0,
        commit_seq: sb.commit_seq,
        slots: [SlotStatus::Valid(sb), SlotStatus::Empty],
        file_len: len,
        committed_len: len,
        truncated_tail_bytes: 0,
        removed_temp_files: Vec::new(),
        fell_back_to_older_slot: false,
        created: true,
    };
    Ok(Recovered { file, choice: SlotChoice { slot: 0, superblock: sb, other_valid: false }, report })
}

/// Open + recover an existing container. Steps:
/// 1. `vfs.open(path, ReadOnly|ReadWrite)` per `opts.read_only` (`error::open_failed`).
/// 2. `try_lock(Shared)` for read-only, `Exclusive` otherwise; WouldBlock → `error::locked(path)`.
/// 3. `read_slots`, `choose_slot(path, &slots)`.
/// 4. `file_len < sb.committed_len()`: Strict → XX001 `database file "<path>" is truncated:
///    commit <seq> needs <need> bytes but the file has <len>`; FallbackToOlderSlot → if the other
///    slot is Valid and fits, adopt it (`fell_back_to_older_slot = true`), else the same error.
/// 5. Writable only: if `file_len > committed_len` → `set_len(committed_len)` and (sync Full)
///    `sync_data`; record `truncated_tail_bytes`. Remove `<path>.compact-tmp` and
///    `<path>.export-tmp` if they exist (`vfs.remove_file`), record them in
///    `removed_temp_files`, and (sync Full) `sync_dir(parent)`. Read-only opens change nothing.
/// 6. Return the locked handle, the choice and the report.
///
/// Recovery invariant (verified by pgarbor-fault): after any crash, the adopted superblock is
/// either the last acknowledged commit or the single in-flight one; it never references a page
/// that was not durable before its own superblock write.
pub(crate) fn recover(vfs: &dyn Vfs, path: &Path, opts: &OpenOptions) -> Result<Recovered> {
    let mode = if opts.read_only { OpenMode::ReadOnly } else { OpenMode::ReadWrite };
    let mut attempts = 0;
    let file = loop {
        let candidate = vfs.open(path, mode).map_err(|e| error::open_failed(path, &e))?;
        let locked = lock(candidate.as_ref(), path, if opts.read_only { LockMode::Shared } else { LockMode::Exclusive });
        let current = vfs.is_current_file(path, candidate.as_ref()).map_err(|e| error::open_failed(path, &e))?;
        if current {
            locked?;
            break candidate;
        }
        // An opener paused before flock can hold a retired inode after compaction.
        // Drop it and retry the pathname; never read or truncate the retired file.
        attempts += 1;
        if attempts >= 16 { return Err(error::locked(path)); }
    };

    let slots = read_slots(file.as_ref(), path)?;
    let mut choice = choose_slot(path, &slots)?;
    let file_encrypted = (choice.superblock.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0;
    if file_encrypted && !vfs.is_encrypted() {
        return Err(error::corrupt(format!(
            "database file \"{}\" is encrypted; supply an encryption key to open it",
            path.display()
        ))
        .with_hint("Pass --key-env or --key-file (or OpenOptions::encryption_key)."));
    }
    if !file_encrypted && vfs.is_encrypted() {
        return Err(error::corrupt(format!(
            "database file \"{}\" is not encrypted; open it without an encryption key",
            path.display()
        )));
    }
    let file_len = file.len().map_err(|e| error::read_failed(path, &e))?;

    let mut fell_back = false;
    if file_len < choice.superblock.committed_len() {
        let err = error::corrupt(format!(
            "database file \"{}\" is truncated: commit {} needs {} bytes but the file has {}",
            path.display(),
            choice.superblock.commit_seq.0,
            choice.superblock.committed_len(),
            file_len
        ));
        if opts.recovery != RecoveryPolicy::FallbackToOlderSlot {
            return Err(err);
        }
        let other = 1 - choice.slot;
        match slots[other].valid() {
            Some(sb) if sb.committed_len() <= file_len => {
                choice = SlotChoice { slot: other, superblock: *sb, other_valid: false };
                fell_back = true;
            }
            _ => return Err(err),
        }
    }

    let committed_len = choice.superblock.committed_len();
    let mut truncated_tail_bytes = 0u64;
    let mut removed_temp_files = Vec::new();
    if !opts.read_only {
        if file_len > committed_len {
            file.set_len(committed_len).map_err(|e| error::truncate_failed(path, committed_len, &e))?;
            if opts.sync == SyncMode::Full {
                file.sync_data().map_err(|e| error::fsync_failed(path, &e))?;
            }
            truncated_tail_bytes = file_len - committed_len;
        }
        for suffix in [COMPACT_TEMP_SUFFIX, EXPORT_TEMP_SUFFIX, REIDENTIFY_TEMP_SUFFIX, WAL_TEMP_SUFFIX] {
            let tmp = sibling_path(path, suffix);
            let present = vfs
                .exists(&tmp)
                .map_err(|e| PgError::io(&format!("could not stat file \"{}\"", tmp.display()), &e))?;
            if !present {
                continue;
            }
            let temporary = match vfs.open(&tmp, OpenMode::ReadWrite) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(error::open_failed(&tmp, &e)),
            };
            match temporary.try_lock(LockMode::Exclusive) {
                Ok(()) => {},
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(error::open_failed(&tmp, &e)),
            }
            if !vfs.is_current_file(&tmp, temporary.as_ref()).map_err(|e| error::open_failed(&tmp, &e))? {
                continue;
            }
            drop(temporary);
            match vfs.remove_file(&tmp) {
                Ok(()) => removed_temp_files.push(tmp),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(PgError::io(&format!("could not remove file \"{}\"", tmp.display()), &e));
                }
            }
        }
        if !removed_temp_files.is_empty() && opts.sync == SyncMode::Full {
            let dir = parent_dir(path);
            vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
        }
    }

    let report = RecoveryReport {
        chosen_slot: choice.slot,
        commit_seq: choice.superblock.commit_seq,
        slots,
        file_len,
        committed_len,
        truncated_tail_bytes,
        removed_temp_files,
        fell_back_to_older_slot: fell_back,
        created: false,
    };
    Ok(Recovered { file, choice, report })
}

/// Assign a fresh identity to a closed, unpublished private file. A crash during
/// this operation may invalidate the private temporary; callers must not expose it.
pub fn reidentify(
    vfs: &dyn Vfs, path: &Path, new_uuid: pgarbor_common::DatabaseUuid, sync: SyncMode,
) -> Result<Superblock> {
    let wal_path = crate::wal::wal_path_for(path);
    if vfs.exists(&wal_path).map_err(|e| error::open_failed(&wal_path, &e))? {
        return Err(PgError::new(
            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("cannot reidentify database file \"{}\" while micro-WAL \"{}\" exists", path.display(), wal_path.display()),
        ));
    }
    let file = vfs.open(path, OpenMode::ReadWrite).map_err(|e| error::open_failed(path, &e))?;
    lock(file.as_ref(), path, LockMode::Exclusive)?;
    if !vfs.is_current_file(path, file.as_ref()).map_err(|e| error::open_failed(path, &e))? {
        return Err(error::locked(path));
    }
    let choice = choose_slot(path, &read_slots(file.as_ref(), path)?)?;
    let mut sb = choice.superblock;
    if vfs.is_encrypted() || (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(PgError::unimplemented(
            "STORAGE-REIDENTIFY-ENC",
            "reidentify is unsupported on encrypted databases",
        ));
    }
    sb.db_uuid = new_uuid;
    file.write_all_at(slot_offset(choice.slot), &sb.encode()?).map_err(|e| error::write_failed(path, &e))?;
    file.write_all_at(slot_offset(1-choice.slot), &[0; SUPERBLOCK_SLOT_SIZE])
        .map_err(|e| error::write_failed(path, &e))?;
    if sync == SyncMode::Full { file.sync_data().map_err(|e| error::fsync_failed(path, &e))?; }
    Ok(sb)
}

/// Assign a fresh identity to a closed, unpublished encrypted container file using `key`,
/// re-encrypting every committed page under the key derived from `(key, new_uuid)` into a sibling
/// temporary file and atomically renaming it into place. Requires an unencrypted raw `Vfs`.
pub fn reidentify_encrypted(
    vfs: &dyn Vfs,
    path: &Path,
    new_uuid: pgarbor_common::DatabaseUuid,
    key: &crate::io::EncryptionKey,
    sync: SyncMode,
) -> Result<Superblock> {
    use crate::io::encrypted::{
        decrypt_page_block, derive_file_keys_zeroizing, encrypt_page_block, logical_to_physical_len,
        PAGE_BLOCK_OVERHEAD,
    };
    if vfs.is_encrypted() {
        return Err(PgError::new(
            pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
            "reidentify_encrypted requires an unencrypted raw VFS handle",
        ));
    }
    let src_file = vfs.open(path, OpenMode::ReadWrite).map_err(|e| error::open_failed(path, &e))?;
    lock(src_file.as_ref(), path, LockMode::Exclusive)?;
    if !vfs.is_current_file(path, src_file.as_ref()).map_err(|e| error::open_failed(path, &e))? {
        return Err(error::locked(path));
    }
    let choice = choose_slot(path, &read_slots(src_file.as_ref(), path)?)?;
    let sb = choice.superblock;
    if (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) == 0 {
        return Err(PgError::new(
            pgarbor_common::SqlState::INVALID_PARAMETER_VALUE,
            format!("database file \"{}\" is not encrypted", path.display()),
        ));
    }
    let expected_len = logical_to_physical_len(sb.committed_len(), sb.page_size)
        .map_err(|e| error::corrupt(format!("invalid encrypted container size: {e}")))?;
    let actual_len = src_file.len().map_err(|e| error::read_failed(path, &e))?;
    if actual_len < expected_len {
        return Err(error::corrupt(format!(
            "database file \"{}\" is truncated: expected at least {expected_len} bytes, got {actual_len}",
            path.display()
        )));
    }
    let new_sb = Superblock { db_uuid: new_uuid, ..sb };
    let (old_enc, old_mac) = derive_file_keys_zeroizing(key, sb.db_uuid);
    let (new_enc, new_mac) = derive_file_keys_zeroizing(key, new_uuid);
    let ps = sb.page_size as usize;
    let phys_ps = ps.checked_add(PAGE_BLOCK_OVERHEAD).ok_or_else(|| error::corrupt("encrypted page size overflow"))?;

    let tmp_path = sibling_path(path, REIDENTIFY_TEMP_SUFFIX);
    if vfs.exists(&tmp_path).map_err(|e| error::open_failed(&tmp_path, &e))? {
        let _ = vfs.remove_file(&tmp_path);
    }
    let tmp_file = open_create_new_private(vfs, &tmp_path).map_err(|e| error::open_failed(&tmp_path, &e))?;
    let cleanup = |p: &Path| { let _ = vfs.remove_file(p); };
    let res = (|| -> Result<()> {
        lock(tmp_file.as_ref(), &tmp_path, LockMode::Exclusive)?;
        tmp_file.write_all_at(slot_offset(choice.slot), &new_sb.encode()?).map_err(|e| error::write_failed(&tmp_path, &e))?;
        tmp_file.write_all_at(slot_offset(1 - choice.slot), &[0; SUPERBLOCK_SLOT_SIZE]).map_err(|e| error::write_failed(&tmp_path, &e))?;
        let mut old_block = vec![0u8; phys_ps];
        let mut new_block = vec![0u8; phys_ps];
        let mut plain = vec![0u8; ps];
        for page_idx in 0..sb.page_count {
            let page_id = page_idx.checked_add(1).ok_or_else(|| error::corrupt("page id overflow"))?;
            let phys_off = page_idx.checked_mul(phys_ps as u64).and_then(|n| PAGES_OFFSET.checked_add(n))
                .ok_or_else(|| error::corrupt("encrypted file offset overflow"))?;
            src_file.read_exact_at(phys_off, &mut old_block).map_err(|e| error::read_failed(path, &e))?;
            decrypt_page_block(old_enc.as_bytes(), old_mac.as_bytes(), sb.db_uuid, page_id, &old_block, &mut plain)
                .map_err(|e| error::corrupt(format!("database file \"{}\": {e}", path.display())))?;
            let enc_res = encrypt_page_block(new_enc.as_bytes(), new_mac.as_bytes(), new_uuid, page_id, &plain, &mut new_block);
            crate::io::encrypted::zeroize_bytes(&mut plain);
            enc_res.map_err(|e| error::corrupt(format!("database file \"{}\": {e}", tmp_path.display())))?;
            tmp_file.write_all_at(phys_off, &new_block).map_err(|e| error::write_failed(&tmp_path, &e))?;
        }
        if sync == SyncMode::Full { tmp_file.sync_all().map_err(|e| error::fsync_failed(&tmp_path, &e))?; }
        Ok(())
    })();
    drop(tmp_file);
    drop(src_file);
    if let Err(e) = res { cleanup(&tmp_path); return Err(e); }
    if let Err(e) = vfs.rename(&tmp_path, path) { cleanup(&tmp_path); return Err(error::rename_failed(&tmp_path, path, &e)); }
    if sync == SyncMode::Full {
        let dir = parent_dir(path);
        vfs.sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
    }
    Ok(new_sb)
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;

