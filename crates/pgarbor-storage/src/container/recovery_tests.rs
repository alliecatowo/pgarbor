use super::*;
use crate::io::MemVfs;
use pgarbor_common::CommitSeq;

fn copts() -> CreateOptions {
    CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() }
}
fn oopts() -> OpenOptions {
    OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() }
}
fn p() -> &'static Path {
    Path::new("t.pga")
}

#[test]
fn init_then_recover() {
    let vfs = MemVfs::new();
    let r = initialize(&vfs, p(), &copts()).unwrap();
    assert!(r.report.created);
    drop(r);
    let bytes = vfs.read_bytes(p()).unwrap();
    assert_eq!(bytes.len(), 8192);
    assert!(bytes[4096..].iter().all(|b| *b == 0));
    let r = recover(&vfs, p(), &oopts()).unwrap();
    assert_eq!(r.report.commit_seq, CommitSeq(1));
    assert_eq!(r.report.chosen_slot, 0);
    assert!(!r.report.created);
}

#[test]
fn invalid_page_size_and_existing() {
    let vfs = MemVfs::new();
    let o = CreateOptions { page_size: 1000, ..copts() };
    let e = initialize(&vfs, p(), &o).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
    assert!(vfs.paths().is_empty());
    drop(initialize(&vfs, p(), &copts()).unwrap());
    let e = initialize(&vfs, p(), &copts()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "58P02");
}

#[test]
fn garbage_file_rejected() {
    let vfs = MemVfs::new();
    vfs.write_bytes(p(), (0..10000u32).map(|i| (i * 7 + 3) as u8).collect());
    let e = recover(&vfs, p(), &oopts()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.contains("is not a PGArbor database"));
    vfs.write_bytes(p(), vec![1, 2, 3]);
    assert!(recover(&vfs, p(), &oopts()).is_err());
}

#[test]
fn second_exclusive_open_is_locked() {
    let vfs = MemVfs::new();
    let _held = initialize(&vfs, p(), &copts()).unwrap();
    let e = recover(&vfs, p(), &oopts()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "55006");
}

#[test]
fn tail_truncated_and_temp_removed() {
    let vfs = MemVfs::new();
    drop(initialize(&vfs, p(), &copts()).unwrap());
    let mut bytes = vfs.read_bytes(p()).unwrap();
    bytes.extend_from_slice(&[0xAB; 100]);
    vfs.write_bytes(p(), bytes.clone());
    let tmp = sibling_path(p(), COMPACT_TEMP_SUFFIX);
    vfs.write_bytes(&tmp, vec![1]);

    let ro = OpenOptions { read_only: true, ..oopts() };
    let r = recover(&vfs, p(), &ro).unwrap();
    assert_eq!(r.report.truncated_tail_bytes, 0);
    assert_eq!(vfs.read_bytes(p()).unwrap(), bytes);
    assert!(vfs.exists(&tmp).unwrap());
    drop(r);

    let r = recover(&vfs, p(), &oopts()).unwrap();
    assert_eq!(r.report.truncated_tail_bytes, 100);
    assert_eq!(r.report.file_len, 8292);
    assert_eq!(r.report.removed_temp_files, vec![tmp.clone()]);
    assert_eq!(vfs.read_bytes(p()).unwrap().len(), 8192);
    assert!(!vfs.exists(&tmp).unwrap());
}

fn with_newer_slot1(vfs: &MemVfs) {
    drop(initialize(vfs, p(), &copts()).unwrap());
    let mut bytes = vfs.read_bytes(p()).unwrap();
    let mut sb = *Superblock::decode(&bytes[..4096]).unwrap().valid().unwrap();
    sb.commit_seq = CommitSeq(2);
    sb.page_count = 3;
    bytes[4096..8192].copy_from_slice(&sb.encode().unwrap());
    vfs.write_bytes(p(), bytes);
}

#[test]
fn truncated_strict_vs_fallback() {
    let vfs = MemVfs::new();
    with_newer_slot1(&vfs);
    let e = recover(&vfs, p(), &oopts()).unwrap_err();
    assert_eq!(e.sqlstate.code(), "XX001");
    assert!(e.message.contains("is truncated"));
    let o = OpenOptions { recovery: RecoveryPolicy::FallbackToOlderSlot, ..oopts() };
    let r = recover(&vfs, p(), &o).unwrap();
    assert_eq!(r.report.chosen_slot, 0);
    assert_eq!(r.report.commit_seq, CommitSeq(1));
    assert!(r.report.fell_back_to_older_slot);
}

#[test]
fn torn_newest_slot0_falls_back_to_valid_slot1() {
    let vfs = MemVfs::new();
    drop(initialize(&vfs, p(), &copts()).unwrap());
    let mut bytes = vfs.read_bytes(p()).unwrap();
    let base_sb = *Superblock::decode(&bytes[..SUPERBLOCK_SLOT_SIZE]).unwrap().valid().unwrap();
    let mut sb_v2 = base_sb;
    sb_v2.commit_seq = CommitSeq(2);
    bytes[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]
        .copy_from_slice(&sb_v2.encode().unwrap());
    let mut sb_v3 = base_sb;
    sb_v3.commit_seq = CommitSeq(3);
    let mut torn_v3 = sb_v3.encode().unwrap();
    // Simulate a mid-write torn superblock in slot 0 (header prefix written, tail zeroed).
    torn_v3[40..92].fill(0);
    bytes[..SUPERBLOCK_SLOT_SIZE].copy_from_slice(&torn_v3);
    vfs.write_bytes(p(), bytes);

    for policy in [RecoveryPolicy::Strict, RecoveryPolicy::FallbackToOlderSlot] {
        let r = recover(&vfs, p(), &OpenOptions { recovery: policy, ..oopts() }).unwrap();
        assert_eq!(r.report.chosen_slot, 1);
        assert_eq!(r.report.commit_seq, CommitSeq(2));
        assert!(matches!(r.report.slots[0], SlotStatus::BadChecksum { .. }));
        assert_eq!(r.report.slots[1], SlotStatus::Valid(sb_v2));
        assert!(!r.report.fell_back_to_older_slot);
    }
}

#[test]
fn torn_slot1_falls_back_to_valid_slot0() {
    let vfs = MemVfs::new();
    drop(initialize(&vfs, p(), &copts()).unwrap());
    let mut bytes = vfs.read_bytes(p()).unwrap();
    let sb_v1 = *Superblock::decode(&bytes[..SUPERBLOCK_SLOT_SIZE]).unwrap().valid().unwrap();
    let mut sb_v2 = sb_v1;
    sb_v2.commit_seq = CommitSeq(2);
    let mut torn_v2 = sb_v2.encode().unwrap();
    // Flip a byte inside the encoded superblock body to simulate torn/bitrot slot 1.
    torn_v2[52] ^= 0x5A;
    bytes[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE].copy_from_slice(&torn_v2);
    vfs.write_bytes(p(), bytes);

    for policy in [RecoveryPolicy::Strict, RecoveryPolicy::FallbackToOlderSlot] {
        let r = recover(&vfs, p(), &OpenOptions { recovery: policy, ..oopts() }).unwrap();
        assert_eq!(r.report.chosen_slot, 0);
        assert_eq!(r.report.commit_seq, CommitSeq(1));
        assert_eq!(r.report.slots[0], SlotStatus::Valid(sb_v1));
        assert!(matches!(r.report.slots[1], SlotStatus::BadChecksum { .. }));
        assert!(!r.report.fell_back_to_older_slot);
    }
}

#[test]
fn unacknowledged_tail_past_page_count_is_reported_and_truncated() {
    let vfs = MemVfs::new();
    let page_size = 4096u32;
    drop(initialize(&vfs, p(), &CreateOptions { page_size, ..copts() }).unwrap());
    let mut bytes = vfs.read_bytes(p()).unwrap();
    let mut sb = *Superblock::decode(&bytes[..SUPERBLOCK_SLOT_SIZE]).unwrap().valid().unwrap();
    sb.commit_seq = CommitSeq(2);
    sb.page_count = 2;
    let committed_len = sb.committed_len();
    assert_eq!(committed_len, 2 * SUPERBLOCK_SLOT_SIZE as u64 + 2 * u64::from(page_size));
    bytes[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE]
        .copy_from_slice(&sb.encode().unwrap());
    bytes.resize(committed_len as usize + 512, 0xCD);
    vfs.write_bytes(p(), bytes.clone());

    // Read-only reopen must not modify the file or report truncation performed.
    let ro = recover(&vfs, p(), &OpenOptions { read_only: true, ..oopts() }).unwrap();
    assert_eq!(ro.report.chosen_slot, 1);
    assert_eq!(ro.report.committed_len, committed_len);
    assert_eq!(ro.report.file_len, committed_len + 512);
    assert_eq!(ro.report.truncated_tail_bytes, 0);
    assert_eq!(vfs.read_bytes(p()).unwrap().len(), committed_len as usize + 512);
    drop(ro);

    // Writable reopen reports and removes the exact unacknowledged tail past page_count.
    let rw = recover(&vfs, p(), &oopts()).unwrap();
    assert_eq!(rw.report.chosen_slot, 1);
    assert_eq!(rw.report.commit_seq, CommitSeq(2));
    assert_eq!(rw.report.committed_len, committed_len);
    assert_eq!(rw.report.file_len, committed_len + 512);
    assert_eq!(rw.report.truncated_tail_bytes, 512);
    assert_eq!(vfs.read_bytes(p()).unwrap().len(), committed_len as usize);
}

#[test]
fn both_slots_corrupted_fails_cleanly_with_corruption_error() {
    let vfs = MemVfs::new();
    drop(initialize(&vfs, p(), &copts()).unwrap());
    let orig = vfs.read_bytes(p()).unwrap();
    let sb_v1 = *Superblock::decode(&orig[..SUPERBLOCK_SLOT_SIZE]).unwrap().valid().unwrap();
    let mut corrupt_a = sb_v1.encode().unwrap();
    corrupt_a[40] ^= 0xFF;
    let mut corrupt_b = sb_v1.encode().unwrap();
    corrupt_b[48..92].fill(0);

    let mut both = orig.clone();
    both[..SUPERBLOCK_SLOT_SIZE].copy_from_slice(&corrupt_a);
    both[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE].copy_from_slice(&corrupt_b);
    vfs.write_bytes(p(), both);

    for policy in [RecoveryPolicy::Strict, RecoveryPolicy::FallbackToOlderSlot] {
        let err = recover(&vfs, p(), &OpenOptions { recovery: policy, ..oopts() }).unwrap_err();
        assert_eq!(err.sqlstate.code(), "XX001");
        assert!(err.message.contains("could not find a valid superblock"));
    }

    // One torn slot + one empty slot also fails closed with XX001.
    let mut one_torn_one_empty = orig;
    one_torn_one_empty[..SUPERBLOCK_SLOT_SIZE].copy_from_slice(&corrupt_a);
    one_torn_one_empty[SUPERBLOCK_SLOT_SIZE..2 * SUPERBLOCK_SLOT_SIZE].fill(0);
    vfs.write_bytes(p(), one_torn_one_empty);
    let err = recover(&vfs, p(), &oopts()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX001");
    assert!(err.message.contains("could not find a valid superblock"));
}

#[test]
fn encrypted_file_opened_without_key_fails_closed_and_preserves_bytes() {
    use crate::container::handle::Container;
    use crate::io::{EncryptedVfs, EncryptionKey};
    use std::sync::Arc;

    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x9Au8; 32]);
    let enc_vfs = Arc::new(EncryptedVfs::new(mem.clone(), key));
    let c = Container::create_with(enc_vfs, p(), &copts()).unwrap();
    let mut w = c.begin_write().unwrap();
    let nd = w.put(w.directory_root(), b"k", b"secret-value").unwrap().root;
    w.set_directory_root(nd);
    w.commit().unwrap();
    c.close().unwrap();

    let raw_before = mem.read_bytes(p()).unwrap();
    // Plain writable open must fail closed with XX001 and must NOT truncate trailing MAC bytes.
    let err = recover(&mem, p(), &oopts()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX001");
    assert!(err.message.contains("is encrypted"), "unexpected message: {}", err.message);
    assert_eq!(mem.read_bytes(p()).unwrap(), raw_before);
}

#[test]
fn plain_file_opened_with_key_fails_closed() {
    use crate::io::{EncryptedVfs, EncryptionKey};

    let mem = MemVfs::new();
    drop(initialize(&mem, p(), &copts()).unwrap());
    let raw_before = mem.read_bytes(p()).unwrap();
    let key = EncryptionKey::from_raw([0x4Du8; 32]);
    let enc_vfs = EncryptedVfs::new(mem.clone(), key);
    let err = recover(&enc_vfs, p(), &oopts()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX001");
    assert!(err.message.contains("is not encrypted"), "unexpected message: {}", err.message);
    assert_eq!(mem.read_bytes(p()).unwrap(), raw_before);
}

#[test]
fn reidentify_fails_closed_on_encrypted_file() {
    use crate::container::handle::Container;
    use crate::io::{EncryptedVfs, EncryptionKey};
    use pgarbor_common::DatabaseUuid;
    use std::sync::Arc;

    let mem = MemVfs::new();
    let enc_vfs = EncryptedVfs::new(mem.clone(), EncryptionKey::from_raw([0x7Au8; 32]));
    let c = Container::create_with(Arc::new(enc_vfs.clone()), p(), &copts()).unwrap();
    c.close().unwrap();

    let err_enc = reidentify(&enc_vfs, p(), DatabaseUuid([1u8; 16]), SyncMode::Off).unwrap_err();
    assert_eq!(err_enc.sqlstate.code(), "0A000");
    let err_plain = reidentify(&mem, p(), DatabaseUuid([1u8; 16]), SyncMode::Off).unwrap_err();
    assert_eq!(err_plain.sqlstate.code(), "0A000");
}

#[test]
fn reidentify_encrypted_rotates_uuid_and_reencrypts_pages() {
    use crate::container::handle::Container;
    use crate::io::{EncryptedVfs, EncryptionKey};
    use pgarbor_common::{DatabaseUuid, KvRead};
    use std::sync::Arc;

    let mem = MemVfs::new();
    let key = EncryptionKey::from_raw([0x55u8; 32]);
    let wrong_key = EncryptionKey::from_raw([0x66u8; 32]);
    let enc_vfs = EncryptedVfs::new(mem.clone(), key.clone());
    let c = Container::create_with(Arc::new(enc_vfs.clone()), p(), &copts()).unwrap();
    let orig_uuid = c.db_uuid();
    let mut w = c.begin_write().unwrap();
    let nd = w.put(w.directory_root(), b"k", b"secret-reid").unwrap().root;
    w.set_directory_root(nd);
    w.commit().unwrap();
    c.close().unwrap();

    let new_uuid = DatabaseUuid([0xABu8; 16]);
    assert_ne!(orig_uuid, new_uuid);
    let raw_before = mem.read_bytes(p()).unwrap();

    // Keyless reidentify still refuses with 0A000; wrong key fails without modifying file.
    assert_eq!(reidentify(&mem, p(), new_uuid, SyncMode::Off).unwrap_err().sqlstate.code(), "0A000");
    assert_eq!(reidentify_encrypted(&enc_vfs, p(), new_uuid, &key, SyncMode::Off).unwrap_err().sqlstate.code(), "22023");
    assert_eq!(reidentify_encrypted(&mem, p(), new_uuid, &wrong_key, SyncMode::Off).unwrap_err().sqlstate.code(), "XX001");
    assert_eq!(mem.read_bytes(p()).unwrap(), raw_before);

    // Correct key re-identifies and re-encrypts every page atomically.
    let sb = reidentify_encrypted(&mem, p(), new_uuid, &key, SyncMode::Full).unwrap();
    assert_eq!(sb.db_uuid, new_uuid);
    let reopened = Container::open_with(Arc::new(enc_vfs), p(), &oopts()).unwrap();
    assert_eq!(reopened.db_uuid(), new_uuid);
    assert_eq!(reopened.snapshot().directory().get(b"k").unwrap(), Some(b"secret-reid".to_vec()));
    reopened.close().unwrap();

    // Plain file is rejected with 22023.
    let plain_path = Path::new("plain_reid.pga");
    drop(initialize(&mem, plain_path, &copts()).unwrap());
    assert_eq!(reidentify_encrypted(&mem, plain_path, new_uuid, &key, SyncMode::Off).unwrap_err().sqlstate.code(), "22023");
}
