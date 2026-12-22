//! ANALYZE statistics are stored in the file and are private to the branch that collected them.
use crate::support;
use pgarbor::{Database, OpenOptions};
use support::*;

const STATS: &str = "SELECT attname, null_frac, n_distinct FROM pg_stats WHERE tablename = 't' ORDER BY attname";
const SIZE: &str = "SELECT reltuples, relpages FROM pg_class WHERE relname = 't'";

#[test]
fn statistics_survive_reopen_and_stay_on_their_branch() {
    let dir = std::env::temp_dir().join(format!("pgarbor-analyze-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut main = session(&db, "main");
    seed(&mut main);
    db.create_branch("child", "main").unwrap();

    execute(&mut main, "ANALYZE t");
    let stats = rows(&mut main, STATS);
    let size = rows(&mut main, SIZE);
    assert!(!stats.is_empty());
    assert!(rows(&mut session(&db, "child"), STATS).is_empty());

    execute(&mut session(&db, "child"), "INSERT INTO t VALUES (3)");
    execute(&mut session(&db, "child"), "ANALYZE t");
    assert_ne!(rows(&mut session(&db, "child"), SIZE), size);
    assert_eq!(rows(&mut main, SIZE), size);
    assert_eq!(rows(&mut main, STATS), stats);

    drop(main);
    db.close().unwrap();
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(rows(&mut session(&db, "main"), STATS), stats);
    assert_eq!(rows(&mut session(&db, "main"), SIZE), size);
    db.close().unwrap();
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
