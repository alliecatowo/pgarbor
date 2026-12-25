//! Wave 5A integration tests: crash-safe `synchronous_commit = off` end-to-end,
//! sorted bulk B-tree index builds, fast bulk `DELETE`, and lazy `pg_proc LIMIT 1` scans.

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_catalog::vrel::rows_produced_on_this_thread;
use pgarbor_common::SqlState;
use pgarbor_storage::{FileIo, LockMode, OpenMode, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// In-memory VFS modeling durable bytes (updated only on `sync_data`) separately from buffered
/// OS writes, so tests can simulate a hard kill without `close()`/`Drop`.
#[derive(Clone, Default)]
struct CrashVfs {
    state: Arc<Mutex<CrashState>>,
}

#[derive(Default)]
struct CrashState {
    files: HashMap<PathBuf, CrashFileState>,
    sync_calls: u64,
    slot_writes: u64,
}

#[derive(Default)]
struct CrashFileState {
    durable: Vec<u8>,
    buffered: Vec<(u64, Vec<u8>)>,
    locked: bool,
}

impl std::fmt::Debug for CrashVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CrashVfs")
    }
}

impl CrashVfs {
    fn sync_calls(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).sync_calls
    }

    fn slot_writes(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).slot_writes
    }

    /// Snapshot only durable bytes into a fresh unlocked `CrashVfs`, simulating a hard power cut
    /// that discards every buffered write after the last `sync_data`.
    fn crash_snapshot(&self, path: &Path) -> CrashVfs {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let durable = st.files.get(path).map(|f| f.durable.clone()).unwrap_or_default();
        let mut files = HashMap::new();
        files.insert(path.to_path_buf(), CrashFileState { durable, buffered: Vec::new(), locked: false });
        CrashVfs { state: Arc::new(Mutex::new(CrashState { files, sync_calls: 0, slot_writes: 0 })) }
    }
}

struct CrashFile {
    path: PathBuf,
    state: Arc<Mutex<CrashState>>,
}

impl std::fmt::Debug for CrashFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrashFile").field("path", &self.path).finish()
    }
}

impl CrashFileState {
    fn materialized(&self) -> Vec<u8> {
        let mut out = self.durable.clone();
        for (off, data) in &self.buffered {
            let end = (*off as usize).saturating_add(data.len());
            if end > out.len() {
                out.resize(end, 0);
            }
            out[*off as usize..end].copy_from_slice(data);
        }
        out
    }

    fn flush(&mut self) {
        let pending = std::mem::take(&mut self.buffered);
        for (off, data) in pending {
            let end = (off as usize).saturating_add(data.len());
            if end > self.durable.len() {
                self.durable.resize(end, 0);
            }
            self.durable[off as usize..end].copy_from_slice(&data);
        }
    }
}

impl FileIo for CrashFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = st.files.get(&self.path) else { return Ok(0) };
        let img = f.materialized();
        let start = offset as usize;
        if start >= img.len() {
            return Ok(0);
        }
        let n = buf.len().min(img.len() - start);
        buf[..n].copy_from_slice(&img[start..start + n]);
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if offset < (2 * pgarbor_storage::format::consts::SUPERBLOCK_SLOT_SIZE as u64) {
            st.slot_writes += 1;
        }
        let f = st.files.entry(self.path.clone()).or_default();
        f.buffered.push((offset, buf.to_vec()));
        Ok(buf.len())
    }

    fn sync_data(&self) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sync_calls += 1;
        if let Some(f) = st.files.get_mut(&self.path) {
            f.flush();
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }

    fn len(&self) -> io::Result<u64> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = st.files.get(&self.path) else { return Ok(0) };
        let mut max_len = f.durable.len() as u64;
        for (off, data) in &f.buffered {
            max_len = max_len.max(off.saturating_add(data.len() as u64));
        }
        Ok(max_len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let f = st.files.entry(self.path.clone()).or_default();
        let mut img = f.materialized();
        img.resize(len as usize, 0);
        f.durable = img;
        f.buffered.clear();
        Ok(())
    }

    fn try_lock(&self, _mode: LockMode) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let f = st.files.entry(self.path.clone()).or_default();
        if f.locked {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "locked"));
        }
        f.locked = true;
        Ok(())
    }

    fn unlock(&self) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(f) = st.files.get_mut(&self.path) {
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

impl Vfs for CrashVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let exists = st.files.contains_key(path);
        match mode {
            OpenMode::CreateNew => {
                if exists {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
                }
                st.files.insert(path.to_path_buf(), CrashFileState::default());
            }
            OpenMode::CreateTruncate => {
                st.files.insert(path.to_path_buf(), CrashFileState::default());
            }
            OpenMode::ReadOnly | OpenMode::ReadWrite => {
                if !exists {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "missing"));
                }
            }
        }
        Ok(Box::new(CrashFile { path: path.to_path_buf(), state: Arc::clone(&self.state) }))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        Ok(self.state.lock().unwrap_or_else(|e| e.into_inner()).files.contains_key(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let f = st.files.remove(from).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
        st.files.insert(to.to_path_buf(), f);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).files.remove(path);
        Ok(())
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn synchronous_commit_off_deferred_checkpoint_and_crash_safety() {
    let vfs = CrashVfs::default();
    let path = Path::new("/sync_off.pga");
    let opts = OpenOptions {
        vfs: Some(Arc::new(vfs.clone())),
        sync: SyncMode::Full,
        ..OpenOptions::default()
    };
    let db = Database::create(path, opts).unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    s.simple_query("CREATE TABLE t (id int PRIMARY KEY);").unwrap();
    assert!(!db.engine().container().has_pending_durable());

    s.simple_query("SET synchronous_commit = off;").unwrap();
    let syncs_before = vfs.sync_calls();
    let slots_before = vfs.slot_writes();
    for i in 1..=20 {
        s.simple_query(&format!("INSERT INTO t VALUES ({i});")).unwrap();
    }
    // Deferred commits skipped BOTH sync_data and superblock slot writes!
    assert_eq!(vfs.sync_calls(), syncs_before);
    assert_eq!(vfs.slot_writes(), slots_before);
    assert!(db.engine().container().has_pending_durable());

    // In-process readers immediately see all 20 committed rows.
    let out = s.simple_query("SELECT count(*) FROM t;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(20));

    // Simulated hard crash before flush: durable file opens cleanly with full verification and 0 rows.
    let crashed_vfs = vfs.crash_snapshot(path);
    let crashed_db = Database::open(
        path,
        OpenOptions {
            vfs: Some(Arc::new(crashed_vfs)),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut cs = crashed_db.session("main", SessionOptions::default()).unwrap();
    let out = cs.simple_query("SELECT count(*) FROM t;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(0));
    drop(cs);
    crashed_db.close().unwrap();

    // CHECKPOINT flushes all 20 deferred commits in one barrier.
    s.simple_query("CHECKPOINT;").unwrap();
    assert!(!db.engine().container().has_pending_durable());
    assert!(vfs.sync_calls() >= syncs_before + 2);
    assert_eq!(vfs.slot_writes(), slots_before + 1);

    let after_cp_vfs = vfs.crash_snapshot(path);
    let after_cp_db = Database::open(
        path,
        OpenOptions {
            vfs: Some(Arc::new(after_cp_vfs)),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut as1 = after_cp_db.session("main", SessionOptions::default()).unwrap();
    let out = as1.simple_query("SELECT count(*) FROM t;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(20));
    drop(as1);
    after_cp_db.close().unwrap();

    // SET synchronous_commit = on -> SET LOCAL off inside a txn -> next normal commit flushes both!
    s.simple_query("SET synchronous_commit = on;").unwrap();
    let syncs_before = vfs.sync_calls();
    s.simple_query("BEGIN; SET LOCAL synchronous_commit = off; INSERT INTO t VALUES (21); COMMIT;").unwrap();
    assert_eq!(vfs.sync_calls(), syncs_before);
    assert!(db.engine().container().has_pending_durable());

    // Session default is still `on`, so the next write flushes row 21 and row 22 together.
    s.simple_query("INSERT INTO t VALUES (22);").unwrap();
    assert!(!db.engine().container().has_pending_durable());
    assert!(vfs.sync_calls() >= syncs_before + 2);

    // SET synchronous_commit = off rolled back leaves session default `on`.
    s.simple_query("BEGIN; SET synchronous_commit = off; INSERT INTO t VALUES (23); ROLLBACK;").unwrap();
    let shown = s.simple_query("SHOW synchronous_commit;").unwrap();
    assert_eq!(shown[0].result.rows()[0][0], Datum::Text("on".into()));
    let syncs_before = vfs.sync_calls();
    s.simple_query("INSERT INTO t VALUES (24);").unwrap();
    assert!(!db.engine().container().has_pending_durable());
    assert!(vfs.sync_calls() >= syncs_before + 2);

    let after_sync_vfs = vfs.crash_snapshot(path);
    let after_sync_db = Database::open(
        path,
        OpenOptions {
            vfs: Some(Arc::new(after_sync_vfs)),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut as2 = after_sync_db.session("main", SessionOptions::default()).unwrap();
    let out = as2.simple_query("SELECT count(*) FROM t;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(23));
    drop(as2);
    after_sync_db.close().unwrap();

    drop(s);
    db.close().unwrap();
}

#[test]
fn sorted_bulk_btree_index_build_and_physical_duplicate_order() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    s.simple_query(
        "CREATE TABLE t (id int, v int);
         INSERT INTO t SELECT 5001 - g, g FROM generate_series(1, 5000) g;
         ALTER TABLE t ADD PRIMARY KEY (id);",
    )
    .unwrap();

    let min_max = s
        .simple_query("SELECT min(id), max(id), count(*) FROM t;")
        .unwrap();
    assert_eq!(min_max[0].result.rows()[0], vec![Datum::Int4(1), Datum::Int4(5000), Datum::Int8(5000)]);

    let point = s.simple_query("SELECT v FROM t WHERE id = 2500;").unwrap();
    assert_eq!(point[0].result.rows()[0][0], Datum::Int4(2501));

    // Duplicate group (10) completes at physical row 3 before duplicate group (2) completes at row 4.
    s.simple_query(
        "CREATE TABLE dup_t (k int);
         INSERT INTO dup_t VALUES (10), (2), (10), (2);",
    )
    .unwrap();
    let err = s.simple_query("ALTER TABLE dup_t ADD PRIMARY KEY (k);").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
    assert_eq!(err.detail.as_deref(), Some("Key (k)=(10) is duplicated."));
}

#[test]
fn bulk_delete_indexes_triggers_fks_and_mvcc() {
    let db = Database::in_memory().unwrap();
    let mut s1 = db.session("main", SessionOptions::default()).unwrap();
    let mut s2 = db.session("main", SessionOptions::default()).unwrap();

    s1.simple_query(
        "CREATE TABLE parent (id int PRIMARY KEY, val int);
         CREATE INDEX parent_val_idx ON parent (val);
         CREATE TABLE child (id int PRIMARY KEY, pid int REFERENCES parent(id) ON DELETE CASCADE);
         INSERT INTO parent SELECT g, g * 10 FROM generate_series(1, 3000) g;
         INSERT INTO child SELECT g, g FROM generate_series(1, 200) g;",
    )
    .unwrap();

    // Concurrent REPEATABLE READ snapshot must still see all 3,000 rows after s1 deletes half.
    s2.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM parent;").unwrap();

    s1.simple_query("DELETE FROM parent WHERE id % 2 = 0;").unwrap();

    let cnt1 = s1.simple_query("SELECT count(*) FROM parent;").unwrap();
    assert_eq!(cnt1[0].result.rows()[0][0], Datum::Int8(1500));
    let child_cnt = s1.simple_query("SELECT count(*) FROM child;").unwrap();
    assert_eq!(child_cnt[0].result.rows()[0][0], Datum::Int8(100));
    let gone = s1.simple_query("SELECT count(*) FROM parent WHERE val = 200;").unwrap();
    assert_eq!(gone[0].result.rows()[0][0], Datum::Int8(0));
    let kept = s1.simple_query("SELECT id FROM parent WHERE val = 2010;").unwrap();
    assert_eq!(kept[0].result.rows()[0][0], Datum::Int4(201));

    let cnt2 = s2.simple_query("SELECT count(*) FROM parent;").unwrap();
    assert_eq!(cnt2[0].result.rows()[0][0], Datum::Int8(3000));
    s2.simple_query("COMMIT;").unwrap();

    // Second bulk DELETE on a table that already has heap_space records stays consistent.
    s1.simple_query("DELETE FROM parent WHERE id > 1000;").unwrap();
    let cnt3 = s1.simple_query("SELECT count(*) FROM parent;").unwrap();
    assert_eq!(cnt3[0].result.rows()[0][0], Datum::Int8(500));

    // BEFORE DELETE trigger must still fire and veto even rows.
    s1.simple_query(
        "CREATE TABLE guarded (id int PRIMARY KEY);
         INSERT INTO guarded SELECT g FROM generate_series(1, 10) g;
         CREATE FUNCTION keep_even() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF OLD.id % 2 = 0 THEN RETURN NULL; END IF;
             RETURN OLD;
         END $$;
         CREATE TRIGGER guarded_bd BEFORE DELETE ON guarded FOR EACH ROW EXECUTE FUNCTION keep_even();
         DELETE FROM guarded;",
    )
    .unwrap();
    let kept_guarded = s1.simple_query("SELECT count(*) FROM guarded;").unwrap();
    assert_eq!(kept_guarded[0].result.rows()[0][0], Datum::Int8(5));
}

#[test]
fn virtual_scan_pg_proc_limit_1_streams_one_row() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    let all = s.simple_query("SELECT * FROM pg_proc;").unwrap();
    assert!(all[0].result.rows().len() > 100);
    let expected_first = all[0].result.rows()[0].clone();

    let before = rows_produced_on_this_thread();
    let one = s.simple_query("SELECT * FROM pg_proc LIMIT 1;").unwrap();
    let produced = rows_produced_on_this_thread() - before;
    assert_eq!(produced, 1);
    assert_eq!(one[0].result.rows().len(), 1);
    assert_eq!(one[0].result.rows()[0], expected_first);

    let before = rows_produced_on_this_thread();
    let proj = s.simple_query("SELECT proname FROM pg_proc LIMIT 1;").unwrap();
    let produced = rows_produced_on_this_thread() - before;
    assert_eq!(produced, 1);
    assert_eq!(proj[0].result.rows().len(), 1);

    let before = rows_produced_on_this_thread();
    let zero = s.simple_query("SELECT * FROM pg_proc LIMIT 0;").unwrap();
    let produced = rows_produced_on_this_thread() - before;
    assert_eq!(produced, 0);
    assert!(zero[0].result.rows().is_empty());
}
