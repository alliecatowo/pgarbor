use super::*;
use crate::types::{MemVfs, SyncMode, Vfs};

/// A database built straight on the engine, without the catalog bootstrap (which lives in
/// API-05), so cancel and close paths can run on their own.
fn raw_db() -> Database {
    let opts = OpenOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..OpenOptions::default() };
    let path = PathBuf::from("/t/raw.pga");
    let engine = Engine::create(&path, &opts.to_engine_options()).unwrap();
    Database::from_engine(engine, opts, path)
}

#[test]
fn open_missing_file_is_58p01() {
    let opts = OpenOptions { vfs: Some(Arc::new(MemVfs::new())), sync: SyncMode::Off, ..OpenOptions::default() };
    let err = Database::open("/t/missing.pga", opts).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58P01");
}

#[test]
fn cancel_with_wrong_secret_returns_false() {
    let db = raw_db();
    assert!(!db.cancel_request(424242, &[1, 2, 3, 4]).unwrap());
}

#[test]
fn close_is_idempotent() {
    let db = raw_db();
    db.close().unwrap();
    db.close().unwrap();
    assert!(db.engine().is_closed());
}

#[test]
fn in_memory_session_main() {
    let db = Database::in_memory().unwrap();
    let _s = db.session("main", SessionOptions::default()).unwrap();
}

#[test]
fn create_over_existing_file_is_58p02() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let opts = OpenOptions { vfs: Some(vfs.clone()), sync: SyncMode::Off, ..OpenOptions::default() };
    Database::create("/t/dup.pga", opts.clone()).unwrap();
    let err = Database::create("/t/dup.pga", opts).unwrap_err();
    assert_eq!(err.sqlstate.code(), "58P02");
}

#[test]
fn open_after_create_and_close_sees_catalog() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let opts = OpenOptions { vfs: Some(vfs.clone()), sync: SyncMode::Off, ..OpenOptions::default() };
    let db = Database::create("/t/rt.pga", opts.clone()).unwrap();
    db.close().unwrap();
    drop(db);
    let db2 = Database::open("/t/rt.pga", opts).unwrap();
    let mut s = db2.session("main", SessionOptions::default()).unwrap();
    s.simple_query("SELECT 1").unwrap();
}

#[test]
fn ephemeral_branch_cleans_up_on_drop_and_isolates_writes() {
    let db = Database::in_memory().unwrap();
    {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE items(id int primary key)").unwrap();
    }
    let branch_name = {
        let scratch = db.ephemeral_branch("main").unwrap();
        assert!(scratch.name().starts_with("ephemeral-"));
        let name = scratch.name().to_string();
        {
            let mut s = scratch.open_session(SessionOptions::default()).unwrap();
            s.simple_query("INSERT INTO items VALUES (1)").unwrap();
            s.simple_query("CREATE TABLE scratch_only(x int)").unwrap();
        }
        let diff = scratch.diff(&pgarbor_branches::DiffBase::ForkPoint).unwrap();
        assert!(diff.schema.iter().any(|c| c.name == "public.scratch_only"));
        let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
        assert!(live.contains(&name));
        name
    };
    let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
    assert!(!live.contains(&branch_name));
    let mut main = db.session("main", SessionOptions::default()).unwrap();
    let out = main.simple_query("SELECT count(*) FROM items").unwrap();
    assert_eq!(out[0].result.rows().len(), 1);
    assert!(main.simple_query("SELECT * FROM scratch_only").is_err());
}

#[test]
fn ephemeral_branch_keep_preserves_branch() {
    let db = Database::in_memory().unwrap();
    let kept = {
        let scratch = db.ephemeral_branch("main").unwrap();
        scratch.keep()
    };
    let live: Vec<String> = db.list_branches(false).unwrap().into_iter().map(|b| b.name).collect();
    assert!(live.contains(&kept));
    db.delete_branch(&kept, false).unwrap();
}
