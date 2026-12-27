//! Wave 6B integration tests: in-memory deferred dirty-page writeback buffer under cache pressure,
//! real background checkpointer flushing on file-backed DBs, and bounded per-session LRU plan cache
//! hit/invalidation behavior for simple queries and unnamed extended statements.

use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_storage::{FileIo, LockMode, OpenMode, SyncMode, VerifyLevel, Vfs};
use pgarbor_types::Datum;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct TrackVfs {
    state: Arc<Mutex<TrackState>>,
}

#[derive(Default)]
struct TrackState {
    files: HashMap<PathBuf, TrackFileState>,
    page_writes: u64,
    slot_writes: u64,
    sync_calls: u64,
}

#[derive(Default)]
struct TrackFileState {
    durable: Vec<u8>,
    buffered: Vec<(u64, Vec<u8>)>,
    locked: bool,
}

impl std::fmt::Debug for TrackVfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrackVfs")
    }
}

impl TrackVfs {
    fn counts(&self) -> (u64, u64, u64) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.page_writes, st.slot_writes, st.sync_calls)
    }

    fn crash_snapshot(&self, path: &Path) -> TrackVfs {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let durable = st.files.get(path).map(|f| f.durable.clone()).unwrap_or_default();
        let mut files = HashMap::new();
        files.insert(
            path.to_path_buf(),
            TrackFileState { durable, buffered: Vec::new(), locked: false },
        );
        TrackVfs {
            state: Arc::new(Mutex::new(TrackState {
                files,
                page_writes: 0,
                slot_writes: 0,
                sync_calls: 0,
            })),
        }
    }
}

struct TrackFile {
    path: PathBuf,
    state: Arc<Mutex<TrackState>>,
}

impl std::fmt::Debug for TrackFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackFile").field("path", &self.path).finish()
    }
}

impl TrackFileState {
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

impl FileIo for TrackFile {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(f) = st.files.get(&self.path) else {
            return Ok(0);
        };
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
        let sb_end = 2 * pgarbor_storage::format::consts::SUPERBLOCK_SLOT_SIZE as u64;
        if offset < sb_end {
            st.slot_writes += 1;
        } else {
            st.page_writes += 1;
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
        let Some(f) = st.files.get(&self.path) else {
            return Ok(0);
        };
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

impl Vfs for TrackVfs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let exists = st.files.contains_key(path);
        match mode {
            OpenMode::CreateNew => {
                if exists {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
                }
                st.files.insert(path.to_path_buf(), TrackFileState::default());
            }
            OpenMode::CreateTruncate => {
                st.files.insert(path.to_path_buf(), TrackFileState::default());
            }
            OpenMode::ReadOnly | OpenMode::ReadWrite => {
                if !exists {
                    return Err(io::Error::new(io::ErrorKind::NotFound, "missing"));
                }
            }
        }
        Ok(Box::new(TrackFile {
            path: path.to_path_buf(),
            state: Arc::clone(&self.state),
        }))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        Ok(self.state.lock().unwrap_or_else(|e| e.into_inner()).files.contains_key(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let f = st
            .files
            .remove(from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing"))?;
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
fn deferred_writeback_buffer_survives_cache_pressure_and_unflushed_reopen() {
    let vfs = TrackVfs::default();
    let path = Path::new("/deferred_buf.pga");
    // Tiny page cache forces heavy eviction while deferred pages remain pinned in memory.
    let opts = OpenOptions {
        vfs: Some(Arc::new(vfs.clone())),
        sync: SyncMode::Full,
        cache_pages: 4,
        ..OpenOptions::default()
    };
    let db = Database::create(path, opts).unwrap();
    let mut writer = db.session("main", SessionOptions::default()).unwrap();
    let mut reader = db.session("main", SessionOptions::default()).unwrap();

    writer
        .simple_query("CREATE TABLE items (id int PRIMARY KEY, payload text);")
        .unwrap();
    writer.simple_query("SET synchronous_commit = off;").unwrap();

    let (pw0, sw0, sc0) = vfs.counts();
    for i in 1..=60 {
        writer
            .simple_query(&format!(
                "INSERT INTO items VALUES ({i}, '{}');",
                "x".repeat(200)
            ))
            .unwrap();
    }
    let (pw1, sw1, sc1) = vfs.counts();
    // Deferred commits buffered dirty pages in memory: zero disk page writes, slot writes, or syncs.
    assert_eq!(pw1, pw0, "expected zero pwrite page writes before flush");
    assert_eq!(sw1, sw0, "expected zero superblock slot writes before flush");
    assert_eq!(sc1, sc0, "expected zero sync_data calls before flush");
    assert!(db.engine().container().has_pending_durable());
    assert!(db.engine().container().snapshot().pager().deferred_page_count() > 0);

    // Concurrent reader evicting the 4-page cache still reads every pinned deferred page cleanly.
    let out = reader.simple_query("SELECT count(*), max(id) FROM items;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(60));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int4(60));
    let out = reader
        .simple_query("SELECT id FROM items ORDER BY id DESC LIMIT 1;")
        .unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int4(60));

    // Simulated un-flushed crash reopen: durable superblock is clean and uncorrupted (0 rows).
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
    let out = cs.simple_query("SELECT count(*) FROM items;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(0));
    drop(cs);
    crashed_db.close().unwrap();

    // Flush via CHECKPOINT: writes deferred pages to disk, clears buffer, and persists all 60 rows.
    writer.simple_query("CHECKPOINT;").unwrap();
    let (pw2, sw2, sc2) = vfs.counts();
    assert!(pw2 > pw0, "expected deferred pages written on flush");
    assert_eq!(sw2, sw0 + 1, "expected one superblock slot write on flush");
    assert!(sc2 >= sc0 + 2, "expected page+superblock sync barrier on flush");
    assert!(!db.engine().container().has_pending_durable());
    assert_eq!(db.engine().container().snapshot().pager().deferred_page_count(), 0);

    let after_vfs = vfs.crash_snapshot(path);
    let after_db = Database::open(
        path,
        OpenOptions {
            vfs: Some(Arc::new(after_vfs)),
            sync: SyncMode::Full,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut as1 = after_db.session("main", SessionOptions::default()).unwrap();
    let out = as1.simple_query("SELECT count(*), max(id) FROM items;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(60));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int4(60));
    drop(as1);
    after_db.close().unwrap();

    drop(reader);
    drop(writer);
    db.close().unwrap();
}

#[test]
fn background_checkpointer_flushes_deferred_commits_durably_on_file_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ckpt.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    // Real checkpointer worker is registered in pg_stat_activity on file-backed DB.
    let cp = s
        .simple_query(
            "SELECT pid, backend_type FROM pg_stat_activity WHERE backend_type = 'checkpointer';",
        )
        .unwrap();
    assert_eq!(cp[0].result.rows().len(), 1);
    assert_eq!(cp[0].result.rows()[0][1], Datum::Text("checkpointer".into()));

    s.simple_query("CREATE TABLE bg_t (id int PRIMARY KEY, v int);").unwrap();
    s.simple_query("SET synchronous_commit = off;").unwrap();
    for i in 1..=25 {
        s.simple_query(&format!("INSERT INTO bg_t VALUES ({i}, {});", i * 10))
            .unwrap();
    }
    assert!(db.engine().container().has_pending_durable());

    // Wait up to 1s (typically <= 250ms) for the real background checkpointer to flush durably.
    let deadline = Instant::now() + Duration::from_secs(1);
    while db.engine().container().has_pending_durable() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !db.engine().container().has_pending_durable(),
        "background checkpointer did not flush pending deferred commits in time"
    );
    assert_eq!(db.engine().container().snapshot().pager().deferred_page_count(), 0);

    // Copy the flushed file while DB is still open to verify durability on disk without close().
    let copy_path = dir.path().join("ckpt_copy.pga");
    std::fs::copy(&path, &copy_path).unwrap();
    let reopened = Database::open(
        &copy_path,
        OpenOptions {
            read_only: true,
            verify: VerifyLevel::Full,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let mut rs = reopened.session("main", SessionOptions::default()).unwrap();
    let out = rs.simple_query("SELECT count(*), max(v) FROM bg_t;").unwrap();
    assert_eq!(out[0].result.rows()[0][0], Datum::Int8(25));
    assert_eq!(out[0].result.rows()[0][1], Datum::Int4(250));

    drop(rs);
    reopened.close().unwrap();
    drop(s);
    db.close().unwrap();
}

#[test]
fn session_plan_cache_hits_and_invalidates_on_ddl_and_gucs() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    s.simple_query(
        "CREATE TABLE pcache_t (id int PRIMARY KEY, v int);
         INSERT INTO pcache_t SELECT g, g FROM generate_series(1, 50) g;",
    )
    .unwrap();

    let q_max = "SELECT max(id) FROM pcache_t;";
    let q_desc = "SELECT id FROM pcache_t ORDER BY id DESC LIMIT 1;";
    let q_proc = "SELECT * FROM pg_proc LIMIT 1;";
    let q_upd = "UPDATE pcache_t SET v = v + 1 WHERE id = 1;";

    // Warm + hit repeated simple queries.
    let (h0, m0) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (h1, m1) = s.plan_cache_stats();
    assert_eq!(m1 - m0, 1, "first q_max should miss");
    assert_eq!(h1 - h0, 1, "second q_max should hit");

    assert_eq!(s.simple_query(q_desc).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    assert_eq!(s.simple_query(q_desc).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (h2, m2) = s.plan_cache_stats();
    assert_eq!(m2 - m1, 1);
    assert_eq!(h2 - h1, 1);

    assert_eq!(s.simple_query(q_proc).unwrap()[0].result.rows().len(), 1);
    assert_eq!(s.simple_query(q_proc).unwrap()[0].result.rows().len(), 1);
    let (h3, m3) = s.plan_cache_stats();
    assert_eq!(m3 - m2, 1);
    assert_eq!(h3 - h2, 1);

    s.simple_query(q_upd).unwrap();
    s.simple_query(q_upd).unwrap();
    let (h4, m4) = s.plan_cache_stats();
    assert_eq!(m4 - m3, 1);
    assert_eq!(h4 - h3, 1);
    assert_eq!(
        s.simple_query("SELECT v FROM pcache_t WHERE id = 1;").unwrap()[0].result.rows()[0][0],
        Datum::Int4(3)
    );

    // ALTER TABLE invalidates cached plan immediately.
    s.simple_query("ALTER TABLE pcache_t ADD COLUMN extra int DEFAULT 0;").unwrap();
    let (ha, ma) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (hb, mb) = s.plan_cache_stats();
    assert_eq!(mb - ma, 1, "ALTER TABLE must invalidate q_max");
    assert_eq!(hb, ha);

    // CREATE INDEX invalidates cached plan immediately.
    s.simple_query("CREATE INDEX pcache_t_v_idx ON pcache_t(v);").unwrap();
    let (hc, mc) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (hd, md) = s.plan_cache_stats();
    assert_eq!(md - mc, 1, "CREATE INDEX must invalidate q_max");
    assert_eq!(hd, hc);

    // Planner GUC change (`enable_indexscan = off`) invalidates cached plan immediately.
    s.simple_query("SET enable_indexscan = off;").unwrap();
    let (he, me) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (hf, mf) = s.plan_cache_stats();
    assert_eq!(mf - me, 1, "enable_indexscan=off must bypass/invalidate q_max");
    assert_eq!(hf, he);

    // SET search_path invalidates cached plan and resolves the new schema's table.
    s.simple_query(
        "RESET enable_indexscan;
         CREATE SCHEMA alt_s;
         CREATE TABLE alt_s.pcache_t (id int PRIMARY KEY);
         INSERT INTO alt_s.pcache_t VALUES (999);",
    )
    .unwrap();
    s.simple_query(q_max).unwrap();
    s.simple_query("SET search_path = alt_s, public;").unwrap();
    let (hg, mg) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(999));
    let (hh, mh) = s.plan_cache_stats();
    assert_eq!(mh - mg, 1, "SET search_path must invalidate q_max");
    assert_eq!(hh, hg);

    // DROP TABLE alt_s.pcache_t invalidates the cached alt_s plan (999) and re-resolves public (50).
    s.simple_query("DROP TABLE alt_s.pcache_t;").unwrap();
    let (hi, mi) = s.plan_cache_stats();
    assert_eq!(s.simple_query(q_max).unwrap()[0].result.rows()[0][0], Datum::Int4(50));
    let (hj, mj) = s.plan_cache_stats();
    assert_eq!(mj - mi, 1, "DROP TABLE must invalidate cached plan");
    assert_eq!(hj, hi);

    // Dropping a table with no fallback in search_path invalidates the cached plan and returns 42P01.
    s.simple_query("CREATE TABLE drop_me (id int PRIMARY KEY); INSERT INTO drop_me VALUES (1);").unwrap();
    let q_drop = "SELECT max(id) FROM drop_me;";
    assert_eq!(s.simple_query(q_drop).unwrap()[0].result.rows()[0][0], Datum::Int4(1));
    s.simple_query("DROP TABLE drop_me;").unwrap();
    let err = s.simple_query(q_drop).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");

    // Unnamed extended protocol statement hits plan cache too.
    s.simple_query("RESET search_path;").unwrap();
    let upd_sql = "UPDATE pcache_t SET v = v + 1 WHERE id = $1";
    let (eh0, em0) = s.plan_cache_stats();
    for _ in 0..3 {
        s.parse("", upd_sql, &[23]).unwrap();
        s.bind("", "", &[], &[Some(b"2".to_vec())], &[]).unwrap();
        s.execute("", 0).unwrap();
        s.sync().unwrap();
    }
    let (eh1, em1) = s.plan_cache_stats();
    assert_eq!(em1 - em0, 1, "first unnamed Parse should miss");
    assert_eq!(eh1 - eh0, 2, "subsequent unnamed Parses should hit");
    assert_eq!(
        s.simple_query("SELECT v FROM pcache_t WHERE id = 2;").unwrap()[0].result.rows()[0][0],
        Datum::Int4(5)
    );
}
