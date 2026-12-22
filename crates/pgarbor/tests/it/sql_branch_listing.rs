//! `pgarbor_current_branch()` and `pgarbor_branches()`: branches as seen from plain SQL.

use crate::support;

use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

const LIST: &str = "SELECT name, parent, fork_point IS NULL, size_bytes > 0, is_default, created IS NOT NULL \
                    FROM pgarbor_branches()";

fn row(name: &str, parent: Option<&str>, default: bool) -> Vec<Datum> {
    vec![
        text(name),
        parent.map_or(Datum::Null, text),
        Datum::Bool(parent.is_none()),
        Datum::Bool(true),
        Datum::Bool(default),
        Datum::Bool(true),
    ]
}

#[test]
fn sessions_see_their_branch_and_every_active_one() {
    let db = Database::in_memory().expect("create");
    let mut main = session(&db, "main");
    assert_eq!(rows(&mut main, LIST), vec![row("main", None, true)]);

    db.create_branch("dev", "main").expect("branch");
    db.create_branch("gone", "main").expect("branch");
    db.delete_branch("gone", false).expect("delete");
    let mut dev = session(&db, "dev");
    let current = "SELECT pgarbor_current_branch(), pg_catalog.pgarbor_current_branch()";
    assert_eq!(rows(&mut dev, current), vec![vec![text("dev"), text("dev")]]);
    assert_eq!(rows(&mut main, current), vec![vec![text("main"), text("main")]]);
    let both = vec![row("dev", Some("main"), false), row("main", None, true)];
    assert_eq!(rows(&mut main, LIST), both);
    assert_eq!(rows(&mut dev, LIST), both);

    // No privilege is needed to look.
    for sql in ["CREATE ROLE nobody_special", "SET ROLE nobody_special"] {
        execute(&mut main, sql);
    }
    assert_eq!(rows(&mut main, LIST), both);
    assert_eq!(rows(&mut main, current), vec![vec![text("main"), text("main")]]);
    execute(&mut main, "RESET ROLE");

    // A view keeps working, and a rename by someone else is visible to the session on the branch.
    execute(&mut dev, "CREATE VIEW here AS SELECT pgarbor_current_branch() AS b");
    db.rename_branch("dev", "feature").expect("rename");
    assert_eq!(rows(&mut dev, "SELECT b FROM here"), vec![vec![text("feature")]]);
    assert_eq!(
        rows(&mut main, "SELECT name FROM pgarbor_branches() WHERE parent = 'main'"),
        vec![vec![text("feature")]]
    );
}

#[test]
fn the_functions_are_not_in_pg_proc_and_survive_reopening() {
    let dir = std::env::temp_dir().join(format!("pgarbor-branch-list-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("db.pgarbor");
    {
        let db = Database::open_or_create(&path, OpenOptions::default()).expect("create");
        let mut s = session(&db, "main");
        execute(&mut s, "CREATE VIEW names AS SELECT name FROM pgarbor_branches()");
        db.create_branch("dev", "main").expect("branch");
    }
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    let mut s = session(&db, "main");
    assert_eq!(rows(&mut s, "SELECT name FROM names"), vec![vec![text("dev")], vec![text("main")]]);
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_proc WHERE proname LIKE 'pgarbor%'"),
        vec![vec![Datum::Int8(0)]]
    );
    drop(s);
    drop(db);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}
