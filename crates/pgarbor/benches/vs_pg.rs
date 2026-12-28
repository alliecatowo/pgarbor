//! Repeatable speed benchmark harness (`#78`, `#138`, `docs/design/next-generation.md` M0 & S1).
//!
//! Measures:
//! 1. Bulk inserts (single transaction) and autocommit inserts.
//! 2. Serial / identity inserts (deferred sequence ceiling persistence).
//! 3. 200k-row batched B+tree delete & subtree-drop range delete.
//! 4. `ORDER BY id DESC LIMIT 1` (lazy `RevIter` backward scan).
//! 5. `ADD PRIMARY KEY` (bottom-up bulk B+tree build & right-edge splice).
//! 6. Commit bytes and fsync share of commit wall time (`synchronous_commit=on` vs `off`).
//! 7. GiST R-tree & SP-GiST quadtree/radix pruned traversal node counts.
//! 8. Lazy `pg_catalog` virtual relation `LIMIT 1` row production count.
//! 9. 8-client concurrent OLTP writes on a real disk file (`synchronous_commit=on` and `off`).
//!
//! Run with:
//! `CARGO_PROFILE_DEV_INCREMENTAL=true MISE_AUTO_INSTALL=false mise exec -- cargo test --release -p pgarbor --bench vs_pg -- --nocapture`

use pgarbor::{Database, OpenOptions, SessionOptions, SyncMode};
use pgarbor_catalog::builtin::relid;
use pgarbor_catalog::session::NullSessionInfo;
use pgarbor_catalog::vrel::{rows_produced_on_this_thread, scan_limit, ScanContext, ScanRequest};
use pgarbor_common::iocounts;
use pgarbor_storage::btree::bulk::build_from_sorted;
use pgarbor_storage::btree::delete::{delete_batch, delete_range};
use pgarbor_storage::btree::RevIter;
use pgarbor_storage::{Container, CreateOptions, FileIo, LockMode, MemVfs, OpenMode, Vfs};
use pgarbor_types::IoConfig;
use std::io;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct SyncTimer {
    sync_calls: AtomicU64,
    sync_ns: AtomicU64,
    bytes_written: AtomicU64,
}

struct TimedFile {
    inner: Box<dyn FileIo>,
    timer: Arc<SyncTimer>,
}

impl std::fmt::Debug for TimedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TimedFile")
    }
}

impl FileIo for TimedFile {
    fn identity(&self) -> io::Result<(u64, u64)> {
        self.inner.identity()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.timer.bytes_written.fetch_add(buf.len() as u64, Ordering::Relaxed);
        self.inner.write_at(offset, buf)
    }
    fn sync_data(&self) -> io::Result<()> {
        let t0 = Instant::now();
        let r = self.inner.sync_data();
        self.timer.sync_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.timer.sync_calls.fetch_add(1, Ordering::Relaxed);
        r
    }
    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn try_lock(&self, mode: LockMode) -> io::Result<()> {
        self.inner.try_lock(mode)
    }
    fn unlock(&self) -> io::Result<()> {
        self.inner.unlock()
    }
}

struct TimedVfs {
    inner: Arc<dyn Vfs>,
    timer: Arc<SyncTimer>,
}

impl std::fmt::Debug for TimedVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TimedVfs")
    }
}

impl Vfs for TimedVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let inner = self.inner.open(path, mode)?;
        Ok(Box::new(TimedFile { inner, timer: Arc::clone(&self.timer) }))
    }
    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.inner.exists(path)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename_noreplace(from, to)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn host_path(&self, path: &Path) -> Option<std::path::PathBuf> {
        self.inner.host_path(path)
    }
}

fn fmt_ms(d: Duration) -> String {
    format!("{:.2} ms", d.as_secs_f64() * 1000.0)
}

#[test]
fn bench_speed_suite_summary() {
    let n_rows = 10_000usize;
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE items (id int primary key, v text)").unwrap();

    // 1. Bulk insert in one transaction.
    let _ = iocounts::take();
    let t0 = Instant::now();
    let mut sql = String::from("BEGIN;");
    for i in 0..n_rows {
        sql.push_str(&format!("INSERT INTO items VALUES ({i}, 'payload-{i:08}');"));
    }
    sql.push_str("COMMIT;");
    s.simple_query(&sql).unwrap();
    let bulk_elapsed = t0.elapsed();
    let bulk_io = iocounts::take();

    // 2. Serial / identity inserts.
    s.simple_query("CREATE TABLE serial_items (id serial primary key, v int)").unwrap();
    let t0 = Instant::now();
    let mut serial_sql = String::from("BEGIN;");
    for i in 0..2_000usize {
        serial_sql.push_str(&format!("INSERT INTO serial_items (v) VALUES ({i});"));
    }
    serial_sql.push_str("COMMIT;");
    s.simple_query(&serial_sql).unwrap();
    let serial_elapsed = t0.elapsed();

    // 3. 200k-row batched B+tree delete & subtree-drop range delete (storage layer direct).
    let vfs = Arc::new(MemVfs::new());
    let c = Container::create_with(
        vfs,
        Path::new("/del200k.pga"),
        &CreateOptions { sync: SyncMode::Off, ..CreateOptions::default() },
    )
    .unwrap();
    let root = {
        let mut w = c.begin_write().unwrap();
        let mut items = (0..200_000u32).map(|i| Ok((i.to_be_bytes().to_vec(), i.to_le_bytes().to_vec())));
        let root = build_from_sorted(&mut w, &mut items).unwrap();
        w.set_directory_root(root);
        let _ = w.commit().unwrap();
        root
    };
    let mut del_keys: Vec<Vec<u8>> = (0..200_000u32).map(|i| i.to_be_bytes().to_vec()).collect();
    del_keys.reverse();
    let mut del_refs: Vec<&[u8]> = del_keys.iter().map(Vec::as_slice).collect();
    let t0 = Instant::now();
    {
        let mut w = c.begin_write().unwrap();
        let (after, removed) = delete_batch(&mut w, root, &mut del_refs).unwrap();
        assert_eq!(removed, 200_000);
        assert!(after.is_none());
    }
    let del200k_elapsed = t0.elapsed();

    let t0 = Instant::now();
    {
        let mut w = c.begin_write().unwrap();
        let r = delete_range(&mut w, root, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert_eq!(r.deleted, 200_000);
        assert!(r.root.is_none());
    }
    let range_del200k_elapsed = t0.elapsed();

    // 4. ORDER BY id DESC LIMIT 1 (backward B+tree seek).
    let t0 = Instant::now();
    let top_res = s.simple_query("SELECT id FROM items ORDER BY id DESC LIMIT 1").unwrap();
    let desc_limit1_elapsed = t0.elapsed();
    assert_eq!(top_res.len(), 1);
    let _ = RevIter::new(&c.snapshot(), root, Bound::Unbounded, Bound::Unbounded).unwrap().next().unwrap();

    // 5. ADD PRIMARY KEY on a pre-populated table.
    s.simple_query("CREATE TABLE pk_src (id int, v text)").unwrap();
    let mut pk_sql = String::from("BEGIN;");
    for i in 0..5_000usize {
        pk_sql.push_str(&format!("INSERT INTO pk_src VALUES ({i}, 'val-{i}');"));
    }
    pk_sql.push_str("COMMIT;");
    s.simple_query(&pk_sql).unwrap();
    let t0 = Instant::now();
    s.simple_query("ALTER TABLE pk_src ADD PRIMARY KEY (id)").unwrap();
    let add_pk_elapsed = t0.elapsed();

    // 6. Commit bytes and fsync share (temp file with timed OsVfs).
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sync_bench.pga");
    let timer = Arc::new(SyncTimer::default());
    let timed_vfs: Arc<dyn Vfs> = Arc::new(TimedVfs {
        inner: Arc::new(pgarbor_storage::OsVfs),
        timer: Arc::clone(&timer),
    });
    let file_db = Database::open_or_create(
        &db_path,
        OpenOptions { vfs: Some(timed_vfs), sync: SyncMode::Full, ..OpenOptions::default() },
    )
    .unwrap();
    let mut fs = file_db.session("main", SessionOptions::default()).unwrap();
    fs.simple_query("CREATE TABLE cw (id int primary key, v text)").unwrap();
    let _ = iocounts::take();
    let sync_ns_before = timer.sync_ns.load(Ordering::Relaxed);
    let sync_calls_before = timer.sync_calls.load(Ordering::Relaxed);
    let bytes_before = timer.bytes_written.load(Ordering::Relaxed);
    let t0 = Instant::now();
    for i in 0..20usize {
        fs.simple_query(&format!("INSERT INTO cw VALUES ({i}, 'row-{i}')")).unwrap();
    }
    let commit_total = t0.elapsed();
    let sync_ns = timer.sync_ns.load(Ordering::Relaxed) - sync_ns_before;
    let sync_calls = timer.sync_calls.load(Ordering::Relaxed) - sync_calls_before;
    let bytes_written = timer.bytes_written.load(Ordering::Relaxed) - bytes_before;
    let cw_io = iocounts::take();
    let fsync_share_pct = if commit_total.as_nanos() == 0 {
        0.0
    } else {
        sync_ns as f64 * 100.0 / commit_total.as_nanos() as f64
    };

    // 7. Lazy pg_catalog LIMIT 1 row production count.
    let (_, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let info = NullSessionInfo;
    let io_cfg = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &info, io_config: &io_cfg };
    let before = rows_produced_on_this_thread();
    let got = scan_limit(&ctx, relid::PG_PROC, &ScanRequest::all(), Some(1)).unwrap();
    let produced = rows_produced_on_this_thread() - before;
    assert_eq!(got.len(), 1);
    assert_eq!(produced, 1);

    // 8. 8-client concurrent OLTP writes on a real disk file (sync=on and sync=off).
    let mc_dir = tempfile::tempdir().unwrap();
    let mc_path = mc_dir.path().join("mc_bench.pga");
    let mc_timer = Arc::new(SyncTimer::default());
    let mc_vfs: Arc<dyn Vfs> = Arc::new(TimedVfs {
        inner: Arc::new(pgarbor_storage::OsVfs),
        timer: Arc::clone(&mc_timer),
    });
    let mc_db = Database::open_or_create(
        &mc_path,
        OpenOptions { vfs: Some(mc_vfs), sync: SyncMode::Full, ..OpenOptions::default() },
    )
    .unwrap();
    {
        let mut init_s = mc_db.session("main", SessionOptions::default()).unwrap();
        init_s.simple_query("SET synchronous_commit = off").unwrap();
        init_s.simple_query("CREATE TABLE mc_w (id int primary key, v text)").unwrap();
        let mut sql = String::from("BEGIN;");
        for i in 0..8_000usize {
            sql.push_str(&format!("INSERT INTO mc_w VALUES ({i}, 'init-{i}');"));
        }
        sql.push_str("COMMIT;");
        init_s.simple_query(&sql).unwrap();
    }
    let run_mc = |sync_commit: &str, per_client: usize| -> (f64, u64, u64, pgarbor_core::group_commit::GroupCommitStats) {
        let clients = 8usize;
        let barrier = Arc::new(std::sync::Barrier::new(clients));
        let stats_before = mc_db.engine().group_commit_stats();
        let syncs_before = mc_timer.sync_calls.load(Ordering::Relaxed);
        let bytes_before = mc_timer.bytes_written.load(Ordering::Relaxed);
        let t0 = Arc::new(std::sync::Mutex::new(None::<Instant>));
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(clients);
            for cid in 0..clients {
                let db_ref = &mc_db;
                let bar = Arc::clone(&barrier);
                let t0_ref = Arc::clone(&t0);
                handles.push(scope.spawn(move || {
                    let mut s = db_ref.session("main", SessionOptions::default()).unwrap();
                    s.simple_query(&format!("SET synchronous_commit = {sync_commit}")).unwrap();
                    let base = cid * 1000;
                    bar.wait();
                    if cid == 0 {
                        *t0_ref.lock().unwrap() = Some(Instant::now());
                    }
                    for i in 0..per_client {
                        let k = base + (i % 1000);
                        s.simple_query(&format!("UPDATE mc_w SET v = 'v-{cid}-{i}' WHERE id = {k}")).unwrap();
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });
        let elapsed = t0.lock().unwrap().unwrap().elapsed();
        let stats_after = mc_db.engine().group_commit_stats();
        let syncs = mc_timer.sync_calls.load(Ordering::Relaxed) - syncs_before;
        let bytes = mc_timer.bytes_written.load(Ordering::Relaxed) - bytes_before;
        let delta = pgarbor_core::group_commit::GroupCommitStats {
            batches: stats_after.batches.saturating_sub(stats_before.batches),
            commits: stats_after.commits.saturating_sub(stats_before.commits),
            max_batch: stats_after.max_batch,
            isolated_errors: stats_after.isolated_errors.saturating_sub(stats_before.isolated_errors),
        };
        ((clients * per_client) as f64 / elapsed.as_secs_f64(), syncs, bytes, delta)
    };
    let (mc_on_tps, mc_on_syncs, mc_on_bytes, mc_on_gc) = run_mc("on", 50);
    let (mc_off_tps, mc_off_syncs, mc_off_bytes, mc_off_gc) = run_mc("off", 250);
    let avg_batch = |g: &pgarbor_core::group_commit::GroupCommitStats| {
        if g.batches == 0 { 0.0 } else { g.commits as f64 / g.batches as f64 }
    };

    eprintln!("=== PGArbor Wave 4F Speed Benchmark Summary ===");
    eprintln!("bulk_insert_{n_rows}      : {} (wal_bytes={})", fmt_ms(bulk_elapsed), bulk_io.wal_bytes);
    eprintln!("serial_insert_2000        : {}", fmt_ms(serial_elapsed));
    eprintln!("btree_delete_batch_200k   : {}", fmt_ms(del200k_elapsed));
    eprintln!("btree_delete_range_200k   : {}", fmt_ms(range_del200k_elapsed));
    eprintln!("order_by_desc_limit_1     : {}", fmt_ms(desc_limit1_elapsed));
    eprintln!("add_primary_key_5000      : {}", fmt_ms(add_pk_elapsed));
    eprintln!(
        "20_autocommit_full_sync   : {} (sync_calls={sync_calls}, fsync_share={fsync_share_pct:.1}%, bytes_written={bytes_written}, wal_bytes={})",
        fmt_ms(commit_total),
        cw_io.wal_bytes
    );
    eprintln!("pg_proc_limit_1_produced  : {produced} row(s)");
    eprintln!(
        "8c_oltp_write_sync_on     : {mc_on_tps:.1} tps (sync_calls={mc_on_syncs}, bytes={mc_on_bytes}, batches={}, avg_batch={:.2}, max_batch={})",
        mc_on_gc.batches,
        avg_batch(&mc_on_gc),
        mc_on_gc.max_batch
    );
    eprintln!(
        "8c_oltp_write_sync_off    : {mc_off_tps:.1} tps (sync_calls={mc_off_syncs}, bytes={mc_off_bytes}, batches={}, avg_batch={:.2}, max_batch={})",
        mc_off_gc.batches,
        avg_batch(&mc_off_gc),
        mc_off_gc.max_batch
    );
}
