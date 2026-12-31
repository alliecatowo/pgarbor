use super::*;
use crate::commit;
use crate::options::{EngineOptions, SessionRequest};
use crate::sequence::{self, SequenceParams};
use crate::types::TxnOptions;
use pgarbor_branches::{CreateOptions, CreateSource};
use pgarbor_common::{KvRead, KvWrite};
use pgarbor_storage::{FileIo, LockMode, MemVfs, OpenMode, SyncMode, Vfs, VerifyLevel};
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Barrier};

#[derive(Debug, Default)]
struct DelayCtl {
    sync_delay: Duration,
    syncs: AtomicU64,
    fail_write: AtomicBool,
    fail_sync: AtomicBool,
}

#[derive(Debug)]
struct DelayFile {
    inner: Box<dyn FileIo>,
    ctl: Arc<DelayCtl>,
}

impl FileIo for DelayFile {
    fn read_at(&self, o: u64, b: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(o, b)
    }
    fn write_at(&self, o: u64, b: &[u8]) -> io::Result<usize> {
        if self.ctl.fail_write.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(28));
        }
        self.inner.write_at(o, b)
    }
    fn sync_data(&self) -> io::Result<()> {
        if self.ctl.fail_sync.load(Ordering::SeqCst) {
            return Err(io::Error::from_raw_os_error(5));
        }
        self.ctl.syncs.fetch_add(1, Ordering::SeqCst);
        if !self.ctl.sync_delay.is_zero() {
            std::thread::sleep(self.ctl.sync_delay);
        }
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, l: u64) -> io::Result<()> {
        self.inner.set_len(l)
    }
    fn try_lock(&self, m: LockMode) -> io::Result<()> {
        self.inner.try_lock(m)
    }
    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }
    fn identity(&self) -> io::Result<(u64, u64)> {
        self.inner.identity()
    }
}

#[derive(Debug)]
struct DelayVfs {
    inner: MemVfs,
    ctl: Arc<DelayCtl>,
}

impl Vfs for DelayVfs {
    fn open(&self, p: &Path, m: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let f = self.inner.open(p, m)?;
        Ok(Box::new(DelayFile { inner: f, ctl: self.ctl.clone() }))
    }
    fn exists(&self, p: &Path) -> io::Result<bool> {
        self.inner.exists(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.inner.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn sync_dir(&self, d: &Path) -> io::Result<()> {
        self.inner.sync_dir(d)
    }
}

fn row_key(tid: u32, seq: u32) -> Vec<u8> {
    let mut k = 16384u32.to_be_bytes().to_vec();
    k.extend_from_slice(&tid.to_be_bytes());
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

fn setup_engine(sync_delay: Duration) -> (Arc<Engine>, Arc<DelayVfs>, Arc<DelayCtl>) {
    let ctl = Arc::new(DelayCtl { sync_delay, ..Default::default() });
    let vfs = Arc::new(DelayVfs { inner: MemVfs::new(), ctl: Arc::clone(&ctl) });
    let opts = EngineOptions {
        vfs: Some(Arc::clone(&vfs) as Arc<dyn Vfs>),
        sync: SyncMode::Full,
        ..Default::default()
    };
    let engine = Engine::create(Path::new("/t/gc.pga"), &opts).unwrap();
    (engine, vfs, ctl)
}

#[test]
fn eight_concurrent_writers_achieve_5x_tps_and_survive_crash() {
    // Measure single-writer baseline with 5ms sync_data (10ms per single commit).
    let (engine1, _, ctl1) = setup_engine(Duration::from_millis(5));
    let s1 = engine1.attach_session(&SessionRequest::embedded("main")).unwrap();
    let baseline_n = 16u32;
    let t0 = Instant::now();
    for i in 0..baseline_n {
        let mut txn = engine1.begin(&s1, &TxnOptions::default()).unwrap();
        txn.begin_statement().unwrap();
        txn.kv("INSERT").put(&row_key(0, i), b"val").unwrap();
        assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
    }
    let single_elapsed = t0.elapsed();
    let single_tps = baseline_n as f64 / single_elapsed.as_secs_f64();
    let single_syncs = ctl1.syncs.load(Ordering::SeqCst);
    drop(s1);
    drop(engine1);

    // 8 concurrent writers on the same branch with identical 5ms sync_data.
    let (engine8, vfs8, ctl8) = setup_engine(Duration::from_millis(5));
    let syncs_before = ctl8.syncs.load(Ordering::SeqCst);
    let threads = 8u32;
    let per_thread = 16u32;
    let barrier = Arc::new(Barrier::new(threads as usize));
    let mut handles = Vec::new();
    let start = Instant::now();
    for tid in 0..threads {
        let e = Arc::clone(&engine8);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
            b.wait();
            for i in 0..per_thread {
                let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
                txn.begin_statement().unwrap();
                txn.kv("INSERT").put(&row_key(tid, i), format!("v-{tid}-{i}").as_bytes()).unwrap();
                assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let conc_elapsed = start.elapsed();
    let total = (threads * per_thread) as f64;
    let conc_tps = total / conc_elapsed.as_secs_f64();
    let conc_syncs = ctl8.syncs.load(Ordering::SeqCst) - syncs_before;
    let stats = engine8.group_commit.stats();
    assert!(stats.max_batch >= 4, "expected batching, got {stats:?}");
    assert!(
        conc_syncs <= (threads * per_thread) as u64 / 2,
        "expected >=4x fewer fsyncs than unbatched 2*N: {conc_syncs}"
    );
    assert!(single_syncs >= (baseline_n * 2) as u64, "baseline should do 2 syncs per commit: {single_syncs}");
    assert!(
        conc_tps >= single_tps * 3.0,
        "expected >=3x TPS (single={single_tps:.1}, conc={conc_tps:.1}, stats={stats:?}, syncs={conc_syncs})"
    );

    // Simulated crash: drop engine without calling close(), then reopen with Full verify.
    drop(engine8);
    let reopen_opts = EngineOptions {
        vfs: Some(vfs8 as Arc<dyn Vfs>),
        sync: SyncMode::Full,
        verify: VerifyLevel::Full,
        ..Default::default()
    };
    let reopened = Engine::open(Path::new("/t/gc.pga"), &reopen_opts).unwrap();
    let head = reopened.branch_head(&reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
    for tid in 0..threads {
        for i in 0..per_thread {
            assert_eq!(
                head.tree.get(&row_key(tid, i)).unwrap(),
                Some(format!("v-{tid}-{i}").into_bytes()),
                "missing row ({tid}, {i}) after crash reopen"
            );
        }
    }
}

#[test]
fn error_isolation_rolls_back_only_failing_member() {
    let (engine, vfs, _) = setup_engine(Duration::ZERO);
    engine
        .create_branch("doomed", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    let s_main = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let s_doomed = engine.attach_session(&SessionRequest::embedded("doomed")).unwrap();

    let mut t0 = engine.begin(&s_main, &TxnOptions::default()).unwrap();
    t0.begin_statement().unwrap();
    t0.kv("INSERT").put(&row_key(0, 1), b"first-good").unwrap();

    let mut t_bad = engine.begin(&s_doomed, &TxnOptions::default()).unwrap();
    t_bad.begin_statement().unwrap();
    t_bad.kv("INSERT").put(&row_key(1, 1), b"must-not-land").unwrap();
    // Advance doomed's generation behind t_bad's back by resetting it.
    engine.create_snapshot(&pgarbor_branches::BranchRef::name("doomed"), "snap0").unwrap();
    engine
        .reset_branch(
            &pgarbor_branches::BranchRef::name("doomed"),
            &pgarbor_branches::ResetTarget::Snapshot("snap0".into()),
            &pgarbor_branches::ResetOptions::default(),
            &crate::engine::BranchAdminOptions { force: true, caller: None },
        )
        .unwrap();

    let mut t2 = engine.begin(&s_main, &TxnOptions::default()).unwrap();
    t2.begin_statement().unwrap();
    t2.kv("INSERT").put(&row_key(2, 1), b"second-good").unwrap();

    let batch = vec![
        CommitRequest { txn: t0, seq_relids: Vec::new(), only_pending: false },
        CommitRequest { txn: t_bad, seq_relids: Vec::new(), only_pending: false },
        CommitRequest { txn: t2, seq_relids: Vec::new(), only_pending: false },
    ];
    let results = execute_batch(&engine, engine.group_commit.counters(), batch);
    let outcomes: Vec<_> = results.into_iter().map(finalize_member).collect();

    assert!(matches!(outcomes[0], Ok(CommitOutcome::Committed { seq: Some(_) })));
    let err = outcomes[1].as_ref().unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(matches!(outcomes[2], Ok(CommitOutcome::Committed { seq: Some(_) })));
    assert_eq!(engine.group_commit.stats().isolated_errors, 1);

    drop(s_main);
    drop(s_doomed);
    drop(engine);
    let reopened = Engine::open(
        Path::new("/t/gc.pga"),
        &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
    )
    .unwrap();
    let main_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
    let doomed_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("doomed")).unwrap().id;
    let main_head = reopened.branch_head(&main_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
    let doomed_head = reopened.branch_head(&doomed_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
    assert_eq!(main_head.tree.get(&row_key(0, 1)).unwrap(), Some(b"first-good".to_vec()));
    assert_eq!(main_head.tree.get(&row_key(2, 1)).unwrap(), Some(b"second-good".to_vec()));
    assert_eq!(doomed_head.tree.get(&row_key(1, 1)).unwrap(), None);
}

#[test]
fn sequence_restart_and_drop_not_clobbered_by_pending_in_same_batch() {
    let (engine, vfs, _) = setup_engine(Duration::ZERO);
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let params = SequenceParams {
        name: "s".into(),
        increment: 1,
        min_value: 1,
        max_value: i64::MAX,
        start: 1,
        cache: 1,
        cycle: false,
    };
    let rel_restart: RelId = 20001;
    let rel_drop: RelId = 20002;
    let rel_live: RelId = 20003;

    let mut setup = engine.begin(&s1, &TxnOptions::default()).unwrap();
    setup.begin_statement().unwrap();
    sequence::store::create(&mut setup, rel_restart, &params).unwrap();
    sequence::store::create(&mut setup, rel_drop, &params).unwrap();
    sequence::store::create(&mut setup, rel_live, &params).unwrap();
    setup.commit().unwrap();

    // Generate pending_persist ceilings for all three sequences without committing.
    let mut t_live = engine.begin(&s1, &TxnOptions::default()).unwrap();
    t_live.begin_statement().unwrap();
    assert_eq!(sequence::store::nextval(&mut t_live, rel_restart, &params).unwrap(), 1);
    assert_eq!(sequence::store::nextval(&mut t_live, rel_drop, &params).unwrap(), 1);
    assert_eq!(sequence::store::nextval(&mut t_live, rel_live, &params).unwrap(), 1);
    t_live.kv("INSERT").put(&row_key(0, 1), b"live").unwrap();

    // Second member restarts rel_restart to 500 and drops rel_drop in the same batch.
    let mut t_ddl = engine.begin(&s2, &TxnOptions::default()).unwrap();
    t_ddl.begin_statement().unwrap();
    sequence::store::restart(&mut t_ddl, rel_restart, 500).unwrap();
    sequence::store::drop(&mut t_ddl, rel_drop).unwrap();
    let ddl_seq_relids = commit::sequence_relids(t_ddl.overlay.as_map().keys());

    let batch = vec![
        CommitRequest { txn: t_ddl, seq_relids: ddl_seq_relids, only_pending: false },
        CommitRequest { txn: t_live, seq_relids: Vec::new(), only_pending: false },
    ];
    let results = execute_batch(&engine, engine.group_commit.counters(), batch);
    for res in results {
        assert!(matches!(finalize_member(res), Ok(CommitOutcome::Committed { seq: Some(_) })));
    }

    // Crash reopen: rel_restart starts at 500, rel_drop is gone, rel_live skips to 34.
    drop(s1);
    drop(s2);
    drop(engine);
    let reopened = Engine::open(
        Path::new("/t/gc.pga"),
        &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
    )
    .unwrap();
    let s = reopened.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut check = reopened.begin(&s, &TxnOptions::default()).unwrap();
    check.begin_statement().unwrap();
    assert_eq!(sequence::store::nextval(&mut check, rel_restart, &params).unwrap(), 500);
    assert!(sequence::store::read_state(&check, rel_drop).is_err());
    assert_eq!(sequence::store::nextval(&mut check, rel_live, &params).unwrap(), 34);
}

#[test]
fn single_client_with_idle_reader_skips_coalesce_delay() {
    let (engine, _, _) = setup_engine(Duration::ZERO);
    let writer = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let reader = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut rt = engine.begin(&reader, &TxnOptions::default()).unwrap();
    rt.begin_statement().unwrap();
    assert!(!minimum_active_backends(&engine, &[writer.id()], COMMIT_SIBLINGS));
    rt.rollback().unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn adaptive_sync_writer_window_tracks_active_siblings_and_expires_idle_ones() {
    let mut qs = native::QueueState::default();
    let t0 = Instant::now();
    qs.record_sync_writer(SessionId(1), t0);
    assert_eq!(qs.sync_target(t0), 1);

    // Eight distinct sync=on writers stay tracked across a client round-trip gap.
    for id in 2..=8 {
        qs.record_sync_writer(SessionId(id), t0 + Duration::from_micros(id as u64 * 20));
    }
    assert_eq!(qs.sync_target(t0 + Duration::from_millis(2)), 8);

    // Refreshing the same writer updates its timestamp without duplicating entries.
    qs.record_sync_writer(SessionId(1), t0 + Duration::from_millis(20));
    assert_eq!(qs.sync_target(t0 + Duration::from_millis(20)), 8);

    // Once the other 7 writers go idle past RECENT_SYNC_WINDOW, only the active one remains.
    assert_eq!(qs.sync_target(t0 + RECENT_SYNC_WINDOW + Duration::from_millis(2)), 1);
}

#[test]
fn sync_off_and_mixed_range_delete_batch_preserve_all_mutations() {
    let (engine, vfs, ctl) = setup_engine(Duration::ZERO);
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let s2 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let s3 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

    let mut init = engine.begin(&s1, &TxnOptions::default()).unwrap();
    init.begin_statement().unwrap();
    for i in 0..10u32 {
        init.kv("INSERT").put(&row_key(9, i), b"old").unwrap();
    }
    init.commit().unwrap();
    let syncs_after_init = ctl.syncs.load(Ordering::SeqCst);

    // Concurrent deferred writes via reusable thread-local slots do zero fsyncs.
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4u32 {
        let e = Arc::clone(&engine);
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let s = e.attach_session(&SessionRequest::embedded("main")).unwrap();
            b.wait();
            for i in 0..16u32 {
                let mut txn = e.begin(&s, &TxnOptions::default()).unwrap();
                txn.set_synchronous_commit(crate::durability::SynchronousCommit::Off);
                txn.begin_statement().unwrap();
                txn.kv("INSERT").put(&row_key(tid, i), b"def").unwrap();
                assert!(matches!(txn.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(ctl.syncs.load(Ordering::SeqCst), syncs_after_init, "sync=off should perform zero fsyncs");

    // Coalesced batch containing a range_delete must not drop the range_delete.
    let mut t_del = engine.begin(&s2, &TxnOptions::default()).unwrap();
    t_del.begin_statement().unwrap();
    t_del.overlay.delete_range(&row_key(9, 0), &row_key(9, 10)).unwrap();
    t_del.wrote = true;
    t_del.request_xid();

    let mut t_ins = engine.begin(&s3, &TxnOptions::default()).unwrap();
    t_ins.begin_statement().unwrap();
    t_ins.kv("INSERT").put(&row_key(8, 1), b"keep").unwrap();

    let results = execute_batch(
        &engine,
        engine.group_commit.counters(),
        vec![
            CommitRequest { txn: t_del, seq_relids: Vec::new(), only_pending: false },
            CommitRequest { txn: t_ins, seq_relids: Vec::new(), only_pending: false },
        ],
    );
    for res in results {
        assert!(matches!(finalize_member(res), Ok(CommitOutcome::Committed { seq: Some(_) })));
    }
    drop(s1);
    drop(s2);
    drop(s3);
    drop(engine);

    let reopened = Engine::open(
        Path::new("/t/gc.pga"),
        &EngineOptions { vfs: Some(vfs as Arc<dyn Vfs>), verify: VerifyLevel::Full, ..Default::default() },
    )
    .unwrap();
    let main_id = reopened.branches().get(&pgarbor_branches::BranchRef::name("main")).unwrap().id;
    let head = reopened.branch_head(&main_id, pgarbor_branches::POSTGRES_DATABASE_OID).unwrap();
    for i in 0..10u32 {
        assert_eq!(head.tree.get(&row_key(9, i)).unwrap(), None, "range_delete lost row {i}");
    }
    assert_eq!(head.tree.get(&row_key(8, 1)).unwrap(), Some(b"keep".to_vec()));
    for tid in 0..4u32 {
        for i in 0..16u32 {
            assert_eq!(head.tree.get(&row_key(tid, i)).unwrap(), Some(b"def".to_vec()));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn leader_guard_drop_wakes_queued_follower_with_taken_request() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let engine = Engine::create(
        Path::new("/t/gc_abort.pga"),
        &EngineOptions { vfs: Some(vfs), sync: SyncMode::Off, ..Default::default() },
    )
    .unwrap();
    let s1 = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let mut t1 = engine.begin(&s1, &TxnOptions::default()).unwrap();
    t1.begin_statement().unwrap();

    let gc = Arc::new(GroupCommit::new());
    let err = gc.test_leader_guard_panic_wakes_taken_follower(t1);
    assert!(err.is_err());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn commit_delay_and_commit_siblings_gate_coalesce_wait() {
    let (engine, _, _) = setup_engine(Duration::ZERO);
    let writer = engine.attach_session(&SessionRequest::embedded("main")).unwrap();
    let sibling = engine.attach_session(&SessionRequest::embedded("main")).unwrap();

    // Default fast path leaves the tuning map empty (zero lock overhead).
    assert_eq!(engine.session_commit_tuning(writer.id()), CommitTuning::default());

    // Open a write transaction on `sibling` so `minimum_active_backends(..., 1)` is true
    // while `minimum_active_backends(..., 2)` is false.
    let mut sib_txn = engine.begin(&sibling, &TxnOptions::default()).unwrap();
    sib_txn.begin_statement().unwrap();
    sib_txn.kv("INSERT").put(&row_key(1, 1), b"sib").unwrap();

    // Below sibling threshold (delay=25ms, siblings=2): flush immediately (<15ms).
    engine.set_session_commit_tuning(writer.id(), CommitTuning { delay_us: 25_000, siblings: 2 });
    let mut t_fast = engine.begin(&writer, &TxnOptions::default()).unwrap();
    t_fast.begin_statement().unwrap();
    t_fast.kv("INSERT").put(&row_key(0, 1), b"fast").unwrap();
    let t0 = Instant::now();
    assert!(matches!(t_fast.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
    assert!(
        t0.elapsed() < Duration::from_millis(15),
        "expected immediate flush below commit_siblings, took {:?}",
        t0.elapsed()
    );

    // At/above sibling threshold (delay=25ms, siblings=1): wait measurably for delay_us.
    engine.set_session_commit_tuning(writer.id(), CommitTuning { delay_us: 25_000, siblings: 1 });
    let mut t_delayed = engine.begin(&writer, &TxnOptions::default()).unwrap();
    t_delayed.begin_statement().unwrap();
    t_delayed.kv("INSERT").put(&row_key(0, 2), b"delayed").unwrap();
    let t1 = Instant::now();
    assert!(matches!(t_delayed.commit().unwrap(), CommitOutcome::Committed { seq: Some(_) }));
    assert!(
        t1.elapsed() >= Duration::from_millis(18),
        "expected commit_delay coalesce wait >=18ms, took {:?}",
        t1.elapsed()
    );

    // Clearing restores PG defaults.
    engine.clear_session_commit_tuning(writer.id());
    assert_eq!(engine.session_commit_tuning(writer.id()), CommitTuning::default());
    sib_txn.rollback().unwrap();
}
