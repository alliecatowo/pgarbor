//! Wave 4A integration tests: history directory entries, required feature bit fail-closed,
//! RootResolver preservation across compact/doctor, atomic root-carrying pins, mark-and-sweep
//! reclaim with grace and hole punching, retention floor, purge, disk reserve, and identity check.
use pgarbor_branches::history::{
    advance_head_with_history, commit_seq_to_lsn, format_lsn, format_unix_us_rfc3339,
    parse_timestamp_with_offset, trim_history, HistoryPolicy, HistoryTarget, TrimReason,
};
use pgarbor_branches::{
    directory, BranchRef, BranchRootResolver, CreateOptions, OpCtx, ResetOptions,
    POSTGRES_DATABASE_OID,
};
use pgarbor_common::{CommitSeq, DatabaseUuid, KvRead, PageId, SqlState};
use pgarbor_core::engine::{BranchAdminOptions, Engine};
use pgarbor_core::options::{EngineOptions, SessionRequest};
use pgarbor_core::types::TxnOptions;
use pgarbor_storage::format::consts::{
    page_offset, FEATURE_HISTORY_RECLAIM, FEATURE_ROW_PLACEMENT, PAGE_HEADER_LEN,
};
use pgarbor_storage::format::superblock::{choose_slot, SlotStatus, Superblock};
use pgarbor_storage::gc::reclaim::{reclaim_mark_at, reclaim_punch_at};
use pgarbor_storage::gc::{
    apparent_size_warning, check_file_identity_change, disk_usage_warning, DiskReserve,
    ReclaimConfig, ReclaimMode, WritePurpose, HISTORY_FLOOR_US, RECLAIM_GRACE_US,
};
use pgarbor_common::time::Instant;
use std::time::Duration;
use pgarbor_storage::{CompactOptions, MemVfs, SyncMode, VerifyLevel};
use std::path::Path;
use std::sync::Arc;

fn mem_opts(vfs: Arc<MemVfs>) -> EngineOptions {
    EngineOptions { vfs: Some(vfs), sync: SyncMode::Off, ..Default::default() }
}

fn commit_value(engine: &Engine, branch: &BranchRef, key: &[u8], value: &[u8], clock_us: u64) -> PageId {
    let rec = engine.branches().get(branch).unwrap();
    let mut w = engine.container().begin_write().unwrap();
    let new_data = w.put(rec.data_root, key, value).unwrap().root;
    let ctx = OpCtx { commit_seq: w.commit_seq(), now_unix_ms: clock_us / 1_000 };
    let dir = w.directory_root();
    let new_dir = {
        let mut t = w.tree(dir);
        advance_head_with_history(
            &mut t,
            &ctx,
            &rec.id,
            rec.generation,
            POSTGRES_DATABASE_OID,
            new_data,
            clock_us,
        )
        .unwrap();
        t.root()
    };
    w.require_feature(FEATURE_HISTORY_RECLAIM);
    w.set_directory_root(new_dir);
    w.commit().unwrap();
    new_data
}

#[test]
fn feature_bit_set_only_on_history_and_fails_closed() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/feat.pga");
    let engine = Engine::create(path, &mem_opts(vfs.clone())).unwrap();
    assert_eq!(engine.container().superblock().feature_flags & FEATURE_HISTORY_RECLAIM, 0);
    assert_eq!(engine.container().superblock().feature_flags, FEATURE_ROW_PLACEMENT);

    let main_ref = BranchRef::name("main");
    commit_value(&engine, &main_ref, b"k", b"v1", 1_700_000_000_000_000);
    let flags = engine.container().superblock().feature_flags;
    assert_ne!(flags & FEATURE_HISTORY_RECLAIM, 0);

    // CRC covers bytes 0..88; an unknown required bit in either slot fails closed.
    let raw = engine.container().superblock().encode().unwrap();
    let mut bad_magic = raw.clone();
    bad_magic[0] ^= 0xFF;
    assert_eq!(Superblock::decode(&bad_magic).unwrap(), SlotStatus::BadMagic);
    let mut bad_crc = raw;
    bad_crc[80] ^= 0x01;
    assert!(matches!(Superblock::decode(&bad_crc).unwrap(), SlotStatus::BadChecksum { .. }));
    let valid_old = SlotStatus::Valid(Superblock::new_empty(8192, DatabaseUuid([1; 16]), 0));
    let unknown = SlotStatus::UnsupportedFeatures(1u64 << 62);
    let err = choose_slot(path, &[valid_old, unknown]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
}

#[test]
fn history_roots_survive_compact_branch_at_and_reset_at() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/hist.pga");
    let engine = Engine::create(path, &mem_opts(vfs)).unwrap();
    let main_ref = BranchRef::name("main");
    let t0 = parse_timestamp_with_offset("2026-12-23 10:00:00+00").unwrap();

    commit_value(&engine, &main_ref, b"row", b"v1", t0);
    // Deliberately move clock backwards; entry timestamp must still advance by +1us.
    commit_value(&engine, &main_ref, b"row", b"v2", t0 - 1_000);
    commit_value(&engine, &main_ref, b"row", b"v3", t0 + 10_000);

    let main_rec = engine.branches().get(&main_ref).unwrap();
    let entries = directory::list_history(&engine.container().snapshot().directory(), &main_rec.id).unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[1].time_us, t0 + 1);

    // Compact must preserve and remap every history entry's root.
    engine.compact(&CompactOptions::default()).unwrap();
    let doc = engine.branches().verify(VerifyLevel::Full).unwrap();
    assert!(doc.is_ok(), "{:?}", doc.issues);

    // Timestamp before oldest retained entry errors naming the oldest time.
    let err = engine
        .create_branch_at(
            "too-old",
            &main_ref,
            &HistoryTarget::TimeUs(t0 - 1),
            &CreateOptions::default(),
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains(&format_unix_us_rfc3339(t0)), "{}", err.message);

    // Create branch at commit 1's timestamp.
    let (look, _) = engine
        .create_branch_at(
            "look",
            &main_ref,
            &HistoryTarget::TimeUs(t0),
            &CreateOptions::default(),
        )
        .unwrap();
    let snap = engine.container().snapshot();
    assert_eq!(snap.tree(look.data_root).unwrap().get(b"row").unwrap(), Some(b"v1".to_vec()));

    // Reset main to second history entry via LSN, preserving old head as recovery snapshot.
    let lsn2 = commit_seq_to_lsn(entries[1].commit_seq);
    assert_eq!(format_lsn(lsn2), format!("0/{:X}", entries[1].commit_seq.0 * 4096));
    let (rep, _) = engine
        .reset_branch_at(
            &main_ref,
            &HistoryTarget::Lsn(lsn2),
            &ResetOptions { recovery_snapshot: Some("pre-reset".into()) },
            &BranchAdminOptions::default(),
            t0 + 20_000,
        )
        .unwrap();
    assert_eq!(rep.recovery_snapshot.as_deref(), Some("pre-reset"));
    let snap2 = engine.container().snapshot();
    assert_eq!(snap2.tree(rep.new_root).unwrap().get(b"row").unwrap(), Some(b"v2".to_vec()));
    assert_eq!(snap2.tree(rep.previous_root).unwrap().get(b"row").unwrap(), Some(b"v3".to_vec()));
}

#[test]
fn reclaim_report_only_respects_pins_grace_and_punches_unmarked() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/reclaim.pga");
    let engine = Engine::create(path, &mem_opts(vfs.clone())).unwrap();
    let main_ref = BranchRef::name("main");
    let t0 = 1_700_000_000_000_000u64;
    let r1 = commit_value(&engine, &main_ref, b"k", b"old", t0);
    commit_value(&engine, &main_ref, b"k", b"mid", t0 + 1_000_000);
    commit_value(&engine, &main_ref, b"k", b"new", t0 + 2_000_000);

    // Purge history entries before latest, then advance one more commit so the pre-purge
    // directory leaves the inactive superblock slot and r1 becomes unreachable from both slots.
    let purge = engine.purge_history_before(None, t0 + 2_000_000, t0 + 2_000_000).unwrap();
    assert!(purge.bypassed_floor);
    assert!(purge.warning.contains("bypassed the 10-minute floor"));
    commit_value(&engine, &main_ref, b"k", b"newest", t0 + 2_500_000);

    // Hold a live transaction snapshot pinning r1's commit via Engine::branch_head.
    let sess = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut txn = engine.begin(&sess, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    let _pinned = engine.reclaim_coordinator().pins().pin_roots(
        CommitSeq(2),
        PageId::NONE,
        vec![r1],
        engine.container().snapshot().pager().file().identity().ok(),
    );

    let rep = engine.reclaim_report(t0 + 3_000_000).unwrap();
    let cmp = rep.doctor_comparison.unwrap();
    assert!(cmp.agrees, "false candidates: {:?}", cmp.false_candidates);

    let cands = engine.reclaim_coordinator().candidates().unwrap();
    assert!(!cands.candidates.contains(&r1), "pinned PageId root must not be a candidate");
    drop(_pinned);
    drop(txn);

    // Re-mark without the pin, enforce 10-minute grace (wall + monotonic), then punch.
    let mono_t0 = Instant::now();
    let grace_dur = Duration::from_micros(RECLAIM_GRACE_US);
    reclaim_mark_at(engine.container(), &BranchRootResolver, engine.reclaim_coordinator(), 0, t0 + 4_000_000, mono_t0).unwrap();
    let cfg = ReclaimConfig { mode: ReclaimMode::Punch, ..Default::default() };
    let early = reclaim_punch_at(
        engine.container(),
        engine.reclaim_coordinator(),
        &cfg,
        t0 + 4_000_000 + RECLAIM_GRACE_US - 1,
        mono_t0 + grace_dur - Duration::from_micros(1),
    ).unwrap();
    assert_eq!(early.punched_pages, 0);
    assert_eq!(early.grace_remaining_us, 1);

    let punched = reclaim_punch_at(
        engine.container(),
        engine.reclaim_coordinator(),
        &cfg,
        t0 + 4_000_000 + RECLAIM_GRACE_US,
        mono_t0 + grace_dur,
    ).unwrap();
    assert!(punched.punched_pages > 0);
    assert!(punched.punch_supported);

    let bytes = vfs.read_bytes(path).unwrap();
    let off = page_offset(engine.container().page_size(), r1) as usize;
    assert!(bytes[off..off + PAGE_HEADER_LEN].iter().all(|&b| b == 0));
    assert!(engine.branches().verify(VerifyLevel::Full).unwrap().is_ok());
}

#[test]
fn retention_reserve_warnings_and_identity_change() {
    let vfs = Arc::new(MemVfs::new());
    let path = Path::new("/ret.pga");
    let engine = Engine::create(path, &mem_opts(vfs)).unwrap();
    let main_ref = BranchRef::name("main");
    let now = 300_000_000_000u64;
    let hour = 3_600_000_000u64;
    commit_value(&engine, &main_ref, b"a", b"1", now - 25 * hour);
    commit_value(&engine, &main_ref, b"a", b"2", now - 2 * 60 * 1_000_000);
    commit_value(&engine, &main_ref, b"a", b"3", now);

    let policy = HistoryPolicy { window_us: 24 * hour, max_size_bytes: 1_000, floor_us: 10, enabled: true };
    assert_eq!(policy.effective_floor_us(), HISTORY_FLOOR_US);
    let rep = engine
        .branches()
        .write(|dir, _| trim_history(dir, &policy, now, 950, true))
        .unwrap()
        .0;
    assert_eq!(rep.reason, TrimReason::Time);
    assert_eq!(rep.removed_entries, 1);
    assert_eq!(rep.floor_protected_entries, 2);

    let reserve = DiskReserve::default();
    assert_eq!(
        reserve.allow_write(1024, 8192, WritePurpose::Normal).unwrap_err().sqlstate,
        SqlState::DISK_FULL
    );
    assert!(reserve.allow_write(1024, 8192, WritePurpose::HistoryTrim).is_ok());
    assert!(reserve.allow_write(0, 8192, WritePurpose::DropOrTruncate).is_ok());
    assert!(disk_usage_warning(80, 100, "history").is_some());
    assert!(apparent_size_warning(400, 1000).is_some());
    assert!(check_file_identity_change(Some((1, 2)), Some((1, 3))));
    assert!(!check_file_identity_change(Some((1, 2)), Some((1, 2))));
}
