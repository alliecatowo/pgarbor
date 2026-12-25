//! Wave 7B integration tests: lazy filtered/unfiltered `pg_proc` streaming, bounded backward/forward
//! index scans (including stale leading entries), extended protocol plan-cache fast paths, and
//! concurrent group commit (`synchronous_commit = off` and `on`, plus bulk `range_deletes` safety).

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_catalog::vrel::rows_produced_on_this_thread;
use pgarbor_storage::{FileIo, LockMode, OpenMode, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};

#[derive(Clone, Default)]
struct CountingVfs {
    files: Arc<Mutex<HashMap<PathBuf, FileState>>>,
    slot_writes: Arc<AtomicU64>,
    sync_calls: Arc<AtomicU64>,
    sync_delay: std::time::Duration,
}

#[derive(Default)]
struct FileState {
    data: Vec<u8>,
    locked: bool,
}

impl std::fmt::Debug for CountingVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CountingVfs")
    }
}

struct CountingFile {
    path: PathBuf,
    vfs: CountingVfs,
    owns_lock: std::sync::atomic::AtomicBool,
}

impl Drop for CountingFile {
    fn drop(&mut self) {
        if self.owns_lock.swap(false, Ordering::Relaxed) {
            let mut files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = files.get_mut(&self.path) {
                f.locked = false;
            }
        }
    }
}

impl std::fmt::Debug for CountingFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CountingFile").field("path", &self.path).finish()
    }
}

impl FileIo for CountingFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = files.get(&self.path) else {
            return Ok(0);
        };
        let start = offset as usize;
        if start >= f.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(f.data.len() - start);
        buf[..n].copy_from_slice(&f.data[start..start + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let sb_end = 2 * pgarbor_storage::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
        if offset < sb_end {
            self.vfs.slot_writes.fetch_add(1, Ordering::Relaxed);
        }
        let mut files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        let f = files.entry(self.path.clone()).or_default();
        let end = (offset as usize).saturating_add(buf.len());
        if end > f.data.len() {
            f.data.resize(end, 0);
        }
        f.data[offset as usize..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn sync_data(&self) -> io::Result<()> {
        self.vfs.sync_calls.fetch_add(1, Ordering::Relaxed);
        if !self.vfs.sync_delay.is_zero() {
            std::thread::sleep(self.vfs.sync_delay);
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }

    fn len(&self) -> io::Result<u64> {
        let files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        Ok(files.get(&self.path).map_or(0, |f| f.data.len() as u64))
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        let f = files.entry(self.path.clone()).or_default();
        f.data.resize(len as usize, 0);
        Ok(())
    }

    fn try_lock(&self, _mode: LockMode) -> io::Result<()> {
        let mut files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        let f = files.entry(self.path.clone()).or_default();
        if f.locked {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "locked"));
        }
        f.locked = true;
        self.owns_lock.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn unlock(&self) -> io::Result<()> {
        self.owns_lock.store(false, Ordering::Relaxed);
        let mut files = self.vfs.files.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = files.get_mut(&self.path) {
            f.locked = false;
        }
        Ok(())
    }

    fn identity(&self) -> io::Result<(u64, u64)> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.path.hash(&mut h);
        Ok((1, h.finish()))
    }
}

impl Vfs for CountingVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let exists = files.contains_key(path);
        match mode {
            OpenMode::CreateNew => {
                if exists {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
                }
                files.insert(path.to_path_buf(), FileState::default());
            }
            OpenMode::CreateTruncate => {
                files.insert(path.to_path_buf(), FileState::default());
            }
            OpenMode::ReadOnly | OpenMode::ReadWrite => {
                if !exists {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "missing"));
                }
            }
        }
        Ok(Box::new(CountingFile {
            path: path.to_path_buf(),
            vfs: self.clone(),
            owns_lock: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        Ok(self.files.lock().unwrap_or_else(|e| e.into_inner()).contains_key(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let f = files
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
        files.insert(to.to_path_buf(), f);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        Ok(())
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn pg_proc_filtered_and_unfiltered_limit_one_stream_lazily() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    let all = s.simple_query("SELECT * FROM pg_proc;").unwrap();
    let all_rows = all[0].result.rows();
    assert!(all_rows.len() > 1000);

    let before = rows_produced_on_this_thread();
    let first = s.simple_query("SELECT * FROM pg_proc LIMIT 1;").unwrap();
    assert_eq!(rows_produced_on_this_thread() - before, 1);
    assert_eq!(first[0].result.rows()[0], all_rows[0]);

    let before = rows_produced_on_this_thread();
    let filtered = s.simple_query("SELECT * FROM pg_proc WHERE prorettype = 23 LIMIT 1;").unwrap();
    let produced = rows_produced_on_this_thread() - before;
    assert!(
        produced < (all_rows.len() as u64) / 2,
        "expected early stop on filtered pg_proc LIMIT 1, produced {produced} of {}",
        all_rows.len()
    );
    let expected = all_rows
        .iter()
        .find(|r| matches!(r[18], Datum::Oid(23)))
        .expect("at least one int4-returning proc");
    assert_eq!(&filtered[0].result.rows()[0], expected);

    let before = rows_produced_on_this_thread();
    let zero = s.simple_query("SELECT * FROM pg_proc WHERE prorettype = 23 LIMIT 0;").unwrap();
    assert_eq!(rows_produced_on_this_thread() - before, 0);
    assert!(zero[0].result.rows().is_empty());
}

#[test]
fn bounded_index_scans_handle_max_desc_asc_and_deleted_tail() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE pts (id int PRIMARY KEY, v int);
         INSERT INTO pts SELECT g, g * 10 FROM generate_series(1, 500) g;",
    )
    .unwrap();

    assert_eq!(s.simple_query("SELECT max(id) FROM pts;").unwrap()[0].result.rows()[0][0], Datum::Int4(500));
    assert_eq!(s.simple_query("SELECT min(id) FROM pts;").unwrap()[0].result.rows()[0][0], Datum::Int4(1));
    assert_eq!(
        s.simple_query("SELECT id FROM pts ORDER BY id DESC LIMIT 1;").unwrap()[0].result.rows()[0][0],
        Datum::Int4(500)
    );
    assert_eq!(
        s.simple_query("SELECT id FROM pts ORDER BY id ASC LIMIT 1;").unwrap()[0].result.rows()[0][0],
        Datum::Int4(1)
    );

    // Delete the tail so any stale index entries must be skipped cleanly across bounded re-seeks.
    s.simple_query("DELETE FROM pts WHERE id > 480;").unwrap();
    assert_eq!(s.simple_query("SELECT max(id) FROM pts;").unwrap()[0].result.rows()[0][0], Datum::Int4(480));
    assert_eq!(
        s.simple_query("SELECT id FROM pts ORDER BY id DESC LIMIT 1;").unwrap()[0].result.rows()[0][0],
        Datum::Int4(480)
    );
    let top3 = s.simple_query("SELECT id FROM pts ORDER BY id DESC LIMIT 3;").unwrap();
    assert_eq!(
        top3[0].result.rows(),
        &[vec![Datum::Int4(480)], vec![Datum::Int4(479)], vec![Datum::Int4(478)]]
    );
}

#[test]
fn extended_protocol_fast_path_reuses_plan_and_invalidates_on_ddl_and_search_path() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE ext_t (id int PRIMARY KEY, v int);
         INSERT INTO ext_t SELECT g, g FROM generate_series(1, 100) g;",
    )
    .unwrap();

    let (h0, m0) = s.plan_cache_stats();
    for _ in 0..4 {
        s.parse("", "SELECT max(id) FROM ext_t", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"100".to_vec())]]);
        s.sync().unwrap();
    }
    let (h1, m1) = s.plan_cache_stats();
    assert_eq!(m1 - m0, 1);
    assert_eq!(h1 - h0, 3);

    // Unrelated GUC change does not break correctness; search_path switch invalidates immediately.
    s.simple_query(
        "CREATE SCHEMA ext_alt;
         CREATE TABLE ext_alt.ext_t (id int PRIMARY KEY);
         INSERT INTO ext_alt.ext_t VALUES (777);
         SET search_path = ext_alt, public;",
    )
    .unwrap();
    s.parse("", "SELECT max(id) FROM ext_t", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    let out = s.execute("", 0).unwrap();
    assert_eq!(out.rows, vec![vec![Some(b"777".to_vec())]]);
    s.sync().unwrap();

    // Dropping the resolved table invalidates the cached statement and reports 42P01.
    s.simple_query("DROP TABLE ext_alt.ext_t;").unwrap();
    s.simple_query("CREATE TABLE ext_drop (id int PRIMARY KEY);").unwrap();
    s.parse("", "SELECT max(id) FROM ext_drop", &[]).unwrap();
    s.bind("", "", &[], &[], &[]).unwrap();
    s.execute("", 0).unwrap();
    s.sync().unwrap();
    s.simple_query("DROP TABLE ext_drop;").unwrap();
    let err = s.parse("", "SELECT max(id) FROM ext_drop", &[]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");
}

#[test]
fn group_commit_coalesces_eight_sync_on_writers_and_preserves_sync_off_mixed_range_deletes() {
    let vfs = CountingVfs { sync_delay: std::time::Duration::from_millis(2), ..Default::default() };
    let path = Path::new("/wave7_gc.pga");
    let db = Database::create(
        path,
        OpenOptions {
            vfs: Some(Arc::new(vfs.clone())),
            sync: SyncMode::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut setup = db.session("main", SessionOptions::default()).unwrap();
    setup
        .simple_query(
            "CREATE TABLE gc_t (id int PRIMARY KEY, v int);
             CREATE TABLE gc_del (id int PRIMARY KEY, v int);
             INSERT INTO gc_del SELECT g, g FROM generate_series(1, 200) g;",
        )
        .unwrap();
    drop(setup);

    let slots_before = vfs.slot_writes.load(Ordering::Relaxed);
    let syncs_before = vfs.sync_calls.load(Ordering::Relaxed);
    let threads = 8usize;
    let per_thread = 10usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let db = db.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            barrier.wait();
            for i in 0..per_thread {
                let id = tid * 1000 + i;
                s.simple_query(&format!("INSERT INTO gc_t VALUES ({id}, {tid});")).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let slots = vfs.slot_writes.load(Ordering::Relaxed) - slots_before;
    let syncs = vfs.sync_calls.load(Ordering::Relaxed) - syncs_before;
    assert!(slots < (threads * per_thread) as u64 / 2, "expected fewer superblock slot writes: {slots}");
    assert!(syncs < (threads * per_thread) as u64, "expected fewer fsyncs: {syncs}");

    // Mixed sync=off concurrent INSERT + bulk DELETE (`range_deletes`) must never drop deletions.
    let barrier = Arc::new(Barrier::new(2));
    let db_ins = db.clone();
    let b1 = Arc::clone(&barrier);
    let h_ins = std::thread::spawn(move || {
        let mut s = db_ins.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SET synchronous_commit = off;").unwrap();
        b1.wait();
        for i in 1..=20 {
            s.simple_query(&format!("INSERT INTO gc_t VALUES ({}, 99);", 90_000 + i)).unwrap();
        }
    });
    let db_del = db.clone();
    let b2 = Arc::clone(&barrier);
    let h_del = std::thread::spawn(move || {
        let mut s = db_del.session("main", SessionOptions::default()).unwrap();
        s.simple_query("SET synchronous_commit = off;").unwrap();
        b2.wait();
        s.simple_query("DELETE FROM gc_del;").unwrap();
    });
    h_ins.join().unwrap();
    h_del.join().unwrap();

    let mut verify = db.session("main", SessionOptions::default()).unwrap();
    assert_eq!(verify.simple_query("SELECT count(*) FROM gc_del;").unwrap()[0].result.rows()[0][0], Datum::Int8(0));
    assert_eq!(
        verify.simple_query("SELECT count(*) FROM gc_t;").unwrap()[0].result.rows()[0][0],
        Datum::Int8((threads * per_thread + 20) as i64)
    );
    drop(verify);
    db.close().unwrap();
    drop(db);

    let reopened = Database::open(
        path,
        OpenOptions {
            vfs: Some(Arc::new(vfs)),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut rs = reopened.session("main", SessionOptions::default()).unwrap();
    assert_eq!(rs.simple_query("SELECT count(*) FROM gc_del;").unwrap()[0].result.rows()[0][0], Datum::Int8(0));
    assert_eq!(
        rs.simple_query("SELECT count(*) FROM gc_t;").unwrap()[0].result.rows()[0][0],
        Datum::Int8((threads * per_thread + 20) as i64)
    );
    drop(rs);
    reopened.close().unwrap();
}
