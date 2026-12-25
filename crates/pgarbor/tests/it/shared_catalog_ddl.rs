//! Role changes made through a second database of a branch, against SQL sessions on `postgres`.
use pgarbor::{Database, Datum, Session, SessionOptions, StatementResult};
use pgarbor_branches::{directory, BranchRef, DatabaseRoot, POSTGRES_DATABASE_OID};
use pgarbor_catalog::cache::CatalogCache;
use pgarbor_catalog::ddl::spec::CreateRoleSpec;
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::CatalogTxn;
use pgarbor_common::{Oid, Result};
use pgarbor_core::options::SessionRequest;
use pgarbor_core::session::SessionHandle;
use pgarbor_core::types::TxnOptions;
use pgarbor_core::Txn;
use pgarbor_exec::ddl_driver::next_stamp;
use pgarbor_exec::txn::ExecCatalogStore;
use pgarbor_exec::ExecTxn;
use std::time::{Duration, Instant};

const OTHER: Oid = 90_000;

/// A database whose `main` branch has a second logical database, a copy of `postgres`.
fn two_databases() -> Database {
    let db = Database::in_memory().unwrap();
    let main = db.engine().branches().get(&BranchRef::name("main")).unwrap();
    db.engine()
        .branches()
        .write(|dir, _| {
            let mut record = directory::load_record(&*dir, &main.id)?.unwrap();
            record.extra_databases.push(DatabaseRoot { db_oid: OTHER, root: record.data_root });
            directory::store_record(dir, &record)
        })
        .unwrap();
    db
}

fn attach(db: &Database, database: Oid) -> SessionHandle {
    db.engine()
        .attach_session(&SessionRequest {
            branch: BranchRef::name("main"),
            database_oid: database,
            database_name: "d".into(),
            user: "postgres".into(),
            authenticated_role: 10,
            application_name: String::new(),
            client_addr: None,
            client_port: None,
            server_addr: None,
            server_port: None,
            cancel_key_len: 4,
            internal: false,
            autovacuum: false,
            ssl: None,
        })
        .unwrap()
}

fn begin(db: &Database, session: &SessionHandle) -> Txn {
    let mut txn = db.engine().begin(session, &TxnOptions::default()).unwrap();
    txn.begin_statement().unwrap();
    txn
}

fn create_role(txn: &mut Txn, name: &str) -> Result<()> {
    let stamp = next_stamp(txn.id().0);
    let mut kv = txn.kv("CREATE ROLE");
    kv.lock_ddl()?;
    let env = CatalogEnv::with_default_path(CatalogSnapshot::load(&kv)?);
    let mut store = ExecCatalogStore::new(&mut kv);
    let mut ddl = CatalogTxn::begin(&mut store, &env)?;
    ddl.create_role(&CreateRoleSpec::new(name))?;
    ddl.finish_statement(stamp).map(|_| ())
}

fn count(s: &mut Session, sql: &str) -> i64 {
    match &s.simple_query(sql).unwrap()[0].result {
        StatementResult::Rows { rows, .. } => match rows[0][0] {
            Datum::Int8(n) => n,
            ref other => panic!("not a count: {other:?}"),
        },
        other => panic!("not rows: {other:?}"),
    }
}

const ROLES: &str = "SELECT count(*) FROM pg_roles WHERE rolname = 'shared_one'";

#[test]
fn a_role_created_in_another_database_replaces_the_cached_catalog() {
    let db = two_databases();
    let cache = CatalogCache::default();
    let (main, other) = (attach(&db, POSTGRES_DATABASE_OID), attach(&db, OTHER));
    let mut sql = db.session("main", SessionOptions::default()).unwrap();
    assert_eq!(count(&mut sql, ROLES), 0);
    let before = cache.snapshot(&begin(&db, &main).kv("SELECT")).unwrap();

    let mut txn = begin(&db, &other);
    create_role(&mut txn, "shared_one").unwrap();
    assert_eq!(count(&mut sql, ROLES), 0);
    assert_eq!(cache.snapshot(&begin(&db, &main).kv("SELECT")).unwrap().version(), before.version());
    txn.commit().unwrap();

    assert_eq!(count(&mut sql, ROLES), 1);
    let after = cache.snapshot(&begin(&db, &main).kv("SELECT")).unwrap();
    assert_ne!(after.version(), before.version());
    assert!(after.role_by_name("shared_one").is_some());
}

#[test]
fn two_databases_cannot_create_the_same_role() {
    let db = two_databases();
    let other = attach(&db, OTHER);
    let mut first = begin(&db, &other);
    create_role(&mut first, "shared_one").unwrap();

    // Changes of local objects do not wait for the other database.
    let mut watcher = db.session("main", SessionOptions::default()).unwrap();
    watcher.simple_query("SET lock_timeout = '5s'").unwrap();
    watcher.simple_query("CREATE TABLE unrelated(a int)").unwrap();

    std::thread::scope(|scope| {
        let second = scope.spawn(|| {
            let mut s = db.session("main", SessionOptions::default()).unwrap();
            s.simple_query("CREATE ROLE shared_one").map(|_| ())
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while count(&mut watcher, "SELECT count(*) FROM pg_locks WHERE NOT granted") == 0 {
            assert!(Instant::now() < deadline && !second.is_finished(), "CREATE ROLE did not wait");
            std::thread::sleep(Duration::from_millis(5));
        }
        first.commit().unwrap();
        let error = second.join().unwrap().unwrap_err();
        assert_eq!(error.sqlstate.code(), "42710");
        assert_eq!(error.message, "role \"shared_one\" already exists");
    });
    assert_eq!(count(&mut watcher, ROLES), 1);
}
