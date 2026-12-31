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
