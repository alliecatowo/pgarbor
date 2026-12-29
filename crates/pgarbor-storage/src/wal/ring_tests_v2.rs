use super::*;

#[test]
fn ring_recovers_from_slot_b_when_slot_a_magic_is_corrupt() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/slot_b_only.wal");
    let ring_bytes = 64 * 1024;
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(), path, sample_hdr(&sb, 0), ring_bytes, SyncMode::Full, WalSyncMethod::Fdatasync,
    ).unwrap();
    // Advance header so Slot B holds epoch=2, base_commit_seq=2, head_offset=8192.
    ring.advance_header(CommitSeq(2), 0, 8192).unwrap();
    ring.append_commit(&commit_frame(3, 1, 0x33)).unwrap();
    ring.append_commit(&commit_frame(4, 2, 0x44)).unwrap();
    drop(ring);

    // Corrupt Slot A bytes 0..8 while Slot B remains valid.
    let mut raw = mem.read_bytes(path).unwrap();
    raw[0..8].copy_from_slice(b"CORRUPT!");
    mem.write_bytes(path, raw.clone());

    let mut sb_after_adv = sb;
    sb_after_adv.commit_seq = CommitSeq(2);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let meta = peek_wal_ring_meta(f.as_ref(), path).unwrap().expect("must detect PGAWAL02 from Slot B");
    assert_eq!(meta.format, "PGAWAL02");
    assert_eq!(meta.wal_epoch, 2);
    assert_eq!(meta.ring_capacity, ring_bytes);
    assert_eq!(meta.head_offset, 8192);

    let rep = read_valid_frames(f.as_ref(), path, &sb_after_adv, 0).unwrap();
    assert!(!rep.truncated_tail);
    assert_eq!(rep.frames.iter().map(|fr| fr.commit_seq.0).collect::<Vec<_>>(), vec![3, 4]);
    assert_eq!(rep.ring_meta, Some(meta));
    assert_eq!(peek_wal_magic(f.as_ref(), path).unwrap(), WAL_V2_MAGIC);
    drop(f);

    // Corrupting Slot B magic as well must fail both entry points cleanly.
    raw[WAL_V2_SLOT_B_OFFSET as usize..WAL_V2_SLOT_B_OFFSET as usize + 8].copy_from_slice(b"BADSLTB!");
    mem.write_bytes(path, raw);
    let f2 = vfs.open(path, OpenMode::ReadOnly).unwrap();
    assert!(peek_wal_ring_meta(f2.as_ref(), path).is_err());
    assert!(read_valid_frames(f2.as_ref(), path, &sb_after_adv, 0).is_err());
}

#[test]
fn validate_v2_frame_len_and_append_encoded_batch_checks() {
    let valid = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    assert!(ring_codec::validate_v2_frame_len(&valid).is_ok());

    let mut bad_magic = valid.clone();
    bad_magic[0..4].copy_from_slice(b"BAD!");
    assert!(ring_codec::validate_v2_frame_len(&bad_magic).unwrap_err().message.contains("bad magic"));

    let mut bad_padded = valid.clone();
    bad_padded[64..72].copy_from_slice(&4096u64.to_le_bytes());
    assert!(ring_codec::validate_v2_frame_len(&bad_padded).unwrap_err().message.contains("padded_len"));

    let oversized = vec![0u8; (MAX_WAL_FRAME_BYTES + WAL_ALIGN) as usize];
    assert!(
        ring_codec::validate_v2_frame_len(&oversized)
            .unwrap_err()
            .message
            .contains("MAX_WAL_FRAME_BYTES")
    );

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/batch_validate.wal");
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        64 * 1024,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), bad_magic)])
            .unwrap_err()
            .message
            .contains("bad magic")
    );
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), bad_padded)])
            .unwrap_err()
            .message
            .contains("padded_len")
    );
    assert!(
        ring.append_encoded_batch(&mut [(CommitSeq(2), oversized)])
            .unwrap_err()
            .message
            .contains("MAX_WAL_FRAME_BYTES")
    );
}

#[test]
fn ring_batch_bufs_shrink_after_oversized_batches() {
    fn raw_pgw2_frame(seq: u64, entry_count: u32) -> Vec<u8> {
        let entry_size = (ENTRY_ID_LEN + 4096) as u64;
        let payload_len = (entry_count as u64) * entry_size;
        let total_len = v2_frame_len_for(4096, entry_count as usize).unwrap() as usize;
        let mut buf = vec![0u8; total_len];
        ring_codec::write_v2_header_fields(
            &mut buf,
            &ring_codec::V2FrameFields {
                frame_kind: WAL_V2_FRAME_COMMIT,
                wal_epoch: 1,
                commit_seq: CommitSeq(seq),
                directory_root: PageId(1),
                page_count: (entry_count as u64).max(1),
                feature_flags: FEATURE_ROW_PLACEMENT,
                entry_count,
                payload_len,
                padded_len: total_len as u64,
            },
        );
        buf
    }

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/batch_shrink.wal");
    // 1277 entries of 4096-byte pages => 5 MiB aligned; 2043 entries => 8 MiB aligned.
    let five_mib_entries = 1277u32;
    let eight_mib_entries = 2043u32;
    assert_eq!(v2_frame_len_for(4096, five_mib_entries as usize), Some(5 * 1024 * 1024));
    assert_eq!(v2_frame_len_for(4096, eight_mib_entries as usize), Some(8 * 1024 * 1024));
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        WAL_V2_MIN_RING_BYTES,
        SyncMode::Off,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();

    // Unwrapped oversized batch grows batch_buf1 > 4 MiB, then shrinks back <= 4 MiB.
    let (accepted, res) = ring
        .append_encoded_batch(&mut [(CommitSeq(2), raw_pgw2_frame(2, five_mib_entries))])
        .unwrap();
    assert_eq!(accepted, 1);
    assert!(matches!(res, ring::RingAppendResult::Appended { last_seq: CommitSeq(2), .. }));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit");

    // Wrapped oversized batch grows batch_buf2 > 4 MiB, then shrinks back <= 4 MiB.
    ring.advance_header(CommitSeq(3), 0, 6 * 1024 * 1024).unwrap();
    let (accepted_fill, _) = ring
        .append_encoded_batch(&mut [(CommitSeq(4), raw_pgw2_frame(4, eight_mib_entries))])
        .unwrap();
    assert_eq!(accepted_fill, 1);
    assert_eq!(ring.write_cursor(), 14 * 1024 * 1024);

    let (accepted_wrap, res_wrap) = ring
        .append_encoded_batch(&mut [(CommitSeq(5), raw_pgw2_frame(5, five_mib_entries))])
        .unwrap();
    assert_eq!(accepted_wrap, 1);
    assert!(matches!(res_wrap, ring::RingAppendResult::Appended { last_seq: CommitSeq(5), .. }));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit");

    // Oversized frame followed by an invalid frame must still shrink batch_buf1 on early `?` error exit.
    ring.advance_header(CommitSeq(6), 0, 0).unwrap();
    let mut bad_seq = raw_pgw2_frame(7, 0);
    bad_seq[16..24].copy_from_slice(&999u64.to_le_bytes());
    let err = ring
        .append_encoded_batch(&mut [
            (CommitSeq(7), raw_pgw2_frame(7, five_mib_entries)),
            (CommitSeq(8), bad_seq),
        ])
        .unwrap_err();
    assert!(err.message.contains("commit_seq"));
    let (c1, c2) = ring.batch_buf_capacities();
    assert!(c1 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf1 cap {c1} exceeded retain limit after error");
    assert!(c2 <= ring::WAL_SCRATCH_RETAIN_BYTES, "batch_buf2 cap {c2} exceeded retain limit after error");
}

#[test]
fn validate_v2_commit_frame_buf_rejects_bad_kind_reserved_and_seq() {
    let valid = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    let crc_off = ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(2), 4096).unwrap();
    assert_eq!(crc_off, WAL_V2_FRAME_HEADER_LEN + ENTRY_ID_LEN + 4096);

    assert!(
        ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(2), 1234)
            .unwrap_err()
            .message
            .contains("page size")
    );

    let mut bad_kind = valid.clone();
    bad_kind[4..8].copy_from_slice(&WAL_V2_FRAME_WRAP_PAD.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_kind, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("frame_kind")
    );

    let mut bad_reserved = valid.clone();
    bad_reserved[52..56].copy_from_slice(&1u32.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_reserved, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("reserved")
    );

    assert!(
        ring_codec::validate_v2_commit_frame_buf(&valid, CommitSeq(9), 4096)
            .unwrap_err()
            .message
            .contains("commit_seq")
    );

    // A-4: reject entry_count/payload_len mismatch, align_up_4k != padded_len, and bad frame meta.
    let mut bad_entry_count = valid.clone();
    bad_entry_count[48..52].copy_from_slice(&2u32.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_entry_count, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("payload_len")
    );

    let mut bad_align_padded = vec![0u8; 8192];
    bad_align_padded[..valid.len()].copy_from_slice(&valid);
    // Keep payload_len for 1 entry (4104 -> aligned 8192) — valid; shrink to 0 entries in 8192 buf -> mismatch.
    bad_align_padded[48..52].copy_from_slice(&0u32.to_le_bytes());
    bad_align_padded[56..64].copy_from_slice(&0u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_align_padded, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("padded_len")
    );

    let mut bad_dir_root = valid.clone();
    bad_dir_root[24..32].copy_from_slice(&99u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_dir_root, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("directory_root")
    );

    let mut bad_encrypted = valid.clone();
    bad_encrypted[40..48].copy_from_slice(&crate::format::consts::FEATURE_ENCRYPTED_PAGES.to_le_bytes());
    assert_eq!(
        ring_codec::validate_v2_commit_frame_buf(&bad_encrypted, CommitSeq(2), 4096)
            .unwrap_err()
            .sqlstate
            .code(),
        "0A000"
    );

    let mut bad_page_size_frame = valid.clone();
    // Same frame buffer validated against a different valid page size (8192 != 4096).
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_page_size_frame, CommitSeq(2), 8192)
            .unwrap_err()
            .message
            .contains("payload_len")
    );
    bad_page_size_frame[56..64].copy_from_slice(&0u64.to_le_bytes());
    assert!(
        ring_codec::validate_v2_commit_frame_buf(&bad_page_size_frame, CommitSeq(2), 4096)
            .unwrap_err()
            .message
            .contains("payload_len")
    );

    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem));
    let sb = sample_sb();
    let path = Path::new("/commit_buf_validate.wal");
    let mut ring = WalRing::create_unchecked_min(
        vfs,
        path,
        sample_hdr(&sb, 0),
        64 * 1024,
        SyncMode::Off,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_kind)]).unwrap_err().message.contains("frame_kind"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_reserved)]).unwrap_err().message.contains("reserved"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_entry_count)]).unwrap_err().message.contains("payload_len"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_align_padded)]).unwrap_err().message.contains("padded_len"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(2), bad_dir_root)]).unwrap_err().message.contains("directory_root"));
    assert!(ring.append_encoded_batch(&mut [(CommitSeq(3), valid)]).unwrap_err().message.contains("commit_seq"));
}

#[test]
fn ring_checkpoint_into_skips_redundant_reset_on_stale_prior_epoch_at_head() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let db_path = Path::new("/stale_head_ckpt.pga");
    let wal_path = wal_path_for(db_path);
    let c = Container::create_with(
        vfs.clone(),
        db_path,
        &CreateOptions {
            page_size: 4096,
            sync: SyncMode::Full,
            micro_wal: true,
            wal_ring_bytes: WAL_V2_MIN_RING_BYTES,
            ..Default::default()
        },
    )
    .unwrap();
    let sb = c.superblock();
    let (mut ring, _) = WalRing::open(
        vfs.clone(),
        &wal_path,
        &sb,
        0,
        SyncMode::Full,
        WalSyncMethod::FsyncWritethrough,
    )
    .unwrap();
    ring.append_commit(&commit_frame(2, 1, 0x22)).unwrap();
    ring.advance_header(sb.commit_seq, 0, 0).unwrap();
    assert_eq!(ring.header().wal_epoch, 2);

    // Simulate a reordered power loss that left a stale prior-epoch frame directly at head_offset.
    let mut raw = mem.read_bytes(&wal_path).unwrap();
    let stale = encode_v2_commit_frame(&commit_frame(2, 1, 0x22), 4096, 1).unwrap();
    raw[WAL_V2_RING_OFFSET as usize..WAL_V2_RING_OFFSET as usize + stale.len()].copy_from_slice(&stale);
    mem.write_bytes(&wal_path, raw);

    vfs.reset_counts();
    assert_eq!(ring.checkpoint_into(&c, 0).unwrap(), None);
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 0, "must not perform redundant reset write");
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 0, "must not perform redundant reset sync");
    assert_eq!(ring.header().wal_epoch, 2);
}

#[test]
fn ring_advance_header_zeroes_new_head_slot_and_poisons_on_write_failure() {
    let mem = MemVfs::new();
    let vfs = Arc::new(RingCountVfs::new(mem.clone()));
    let sb = sample_sb();
    let path = Path::new("/zero_head.wal");
    let ring_bytes = 64 * 1024;
    let mut ring = WalRing::create_unchecked_min(
        vfs.clone(),
        path,
        sample_hdr(&sb, 0),
        ring_bytes,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();

    // Populate offsets [0..8192] and [8192..16384] with epoch=1 frames.
    ring.append_commit(&commit_frame(2, 1, 0x22)).unwrap();
    ring.append_commit(&commit_frame(3, 2, 0x33)).unwrap();

    // Advance to new_head = 0: the 4 KiB header slot at ring offset 0 must be completely zeroed
    // and synced before flipping the ping-pong header slot (2 writes, 2 sync_with barriers).
    vfs.reset_counts();
    ring.advance_header(CommitSeq(3), 0, 0).unwrap();
    assert_eq!(vfs.c.writes.load(Ordering::Relaxed), 2);
    assert_eq!(vfs.c.sync_withs.load(Ordering::Relaxed), 2);
    let raw = mem.read_bytes(path).unwrap();
    let head0 = &raw[WAL_V2_RING_OFFSET as usize..(WAL_V2_RING_OFFSET + WAL_ALIGN) as usize];
    assert!(head0.iter().all(|&b| b == 0), "new_head=0 4 KiB slot must be zeroed");

    // Advance to non-zero new_head = 8192: the 4 KiB header slot at ring offset 8192 must be zeroed.
    ring.advance_header(CommitSeq(3), 0, 8192).unwrap();
    let raw2 = mem.read_bytes(path).unwrap();
    let head8k = &raw2[(WAL_V2_RING_OFFSET + 8192) as usize..(WAL_V2_RING_OFFSET + 8192 + WAL_ALIGN) as usize];
    assert!(head8k.iter().all(|&b| b == 0), "new_head=8192 4 KiB slot must be zeroed");

    // Verify recovery sees clean zeroed end with zero frames and no truncated_tail.
    let mut sb_after = sb;
    sb_after.commit_seq = CommitSeq(3);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    let rep = read_valid_frames(f.as_ref(), path, &sb_after, 0).unwrap();
    assert!(rep.frames.is_empty());
    assert!(!rep.truncated_tail);
    assert!(rep.stop_reason.is_none());
    drop(f);

    // Inject write failure on the very next write (the zeroing write of new_head).
    vfs.reset_counts();
    vfs.c.fail_write_after.store(1, Ordering::Release);
    assert!(ring.advance_header(CommitSeq(4), 0, 16384).is_err());
    assert!(ring.is_poisoned());
    assert_eq!(ring.header().wal_epoch, 3, "header must not advance when zeroing fails");
    assert_eq!(ring.header().head_offset, 8192);

    // Inject sync failure on the intermediate barrier after zeroing `new_head`:
    // the flipped header slot write must not execute.
    let vfs2 = Arc::new(RingCountVfs::new(MemVfs::new()));
    let mut ring2 = WalRing::create_unchecked_min(
        vfs2.clone(),
        Path::new("/zero_head_sync_fail.wal"),
        sample_hdr(&sb, 0),
        ring_bytes,
        SyncMode::Full,
        WalSyncMethod::Fdatasync,
    )
    .unwrap();
    vfs2.reset_counts();
    vfs2.c.fail_sync_with.store(true, Ordering::Release);
    assert!(ring2.advance_header(CommitSeq(2), 0, 8192).is_err());
    assert!(ring2.is_poisoned());
    assert_eq!(vfs2.c.writes.load(Ordering::Relaxed), 1, "header slot must not be written before zeroing sync completes");
    assert_eq!(vfs2.c.sync_withs.load(Ordering::Relaxed), 1);
    assert_eq!(ring2.header().wal_epoch, 1);
    assert_eq!(ring2.header().head_offset, 0);
}
