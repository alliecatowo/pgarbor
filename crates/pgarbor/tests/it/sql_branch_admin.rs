//! `pgarbor_create_branch()` and friends: administering branches from plain SQL.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn ids(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT id FROM t ORDER BY id")
}

fn want(values: &[i32]) -> Vec<Vec<Datum>> {
    values.iter().map(|v| vec![Datum::Int4(*v)]).collect()
}

fn names(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT name FROM pgarbor_branches()")
}

fn text_rows(values: &[&str]) -> Vec<Vec<Datum>> {
    values.iter().map(|v| vec![Datum::Text((*v).into())]).collect()
}

use crate::support::assert_fails as fails;

#[test]
fn create_snapshot_reset_rename_delete_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pgarbor-branch-admin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("db.pgarbor");
    {
        let db = Database::open_or_create(&path, OpenOptions::default()).expect("create");
        let mut main = session(&db, "main");
        execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY)");
        execute(&mut main, "INSERT INTO t VALUES (1)");
        assert_eq!(rows(&mut main, "SELECT pgarbor_create_branch('dev')"), text_rows(&["dev"]));
        execute(&mut main, "SELECT pgarbor_create_snapshot('dev', 'one')");
        let mut dev = session(&db, "dev");
        execute(&mut dev, "INSERT INTO t VALUES (2)");
        drop(dev);
        execute(&mut main, "SELECT pgarbor_create_branch('two', 'dev')");
        execute(&mut main, "SELECT pgarbor_create_branch('old', 'dev', 'one')");
        assert_eq!(ids(&mut session(&db, "two")), want(&[1, 2]));
        assert_eq!(ids(&mut session(&db, "old")), want(&[1]));

        execute(&mut main, "SELECT pgarbor_reset_branch_to_snapshot('dev', 'one')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1]));
        execute(&mut main, "SELECT pgarbor_reset_branch('dev', 'two')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1, 2]));
        execute(&mut main, "SELECT pgarbor_reset_branch('dev')");
        assert_eq!(ids(&mut session(&db, "dev")), want(&[1]));

        assert_eq!(rows(&mut main, "SELECT pgarbor_rename_branch('two', 'kept')"), text_rows(&["kept"]));
        execute(&mut main, "SELECT pgarbor_delete_branch('old')");
        assert_eq!(names(&mut main), text_rows(&["dev", "kept", "main"]));
        // NULL is a no-op, as for any strict function.
        execute(&mut main, "SELECT pgarbor_delete_branch(NULL)");
    }
    let db = Database::open(&path, OpenOptions::default()).expect("reopen");
    assert_eq!(names(&mut session(&db, "main")), text_rows(&["dev", "kept", "main"]));
    assert_eq!(ids(&mut session(&db, "kept")), want(&[1, 2]));
    drop(db);
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn refusals_leave_every_branch_alone() {
    let (db, mut main) = crate::support::open_main();
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    let mut dev = session(&db, "dev");

    for sql in ["SELECT pgarbor_delete_branch('dev')", "SELECT pgarbor_reset_branch('dev')"] {
        let verb = if sql.contains("delete") { "delete" } else { "reset" };
        fails(&mut dev, sql, "55006", &format!("cannot {verb} the current branch \"dev\""));
    }
    // Another session is connected to it.
    assert_eq!(main.simple_query("SELECT pgarbor_delete_branch('dev')").expect_err("busy").sqlstate.code(), "55006");
    assert_eq!(main.simple_query("SELECT pgarbor_reset_branch('dev')").expect_err("busy").sqlstate.code(), "55006");

    let block = "CREATE BRANCH cannot run inside a transaction block";
    execute(&mut main, "BEGIN");
    fails(&mut main, "SELECT pgarbor_create_branch('no')", "25001", block);
    execute(&mut main, "ROLLBACK");
    fails(&mut main, "SELECT 1; SELECT pgarbor_create_branch('no')", "25001", block);
    execute(&mut main, "SET default_transaction_read_only = on");
    fails(
        &mut main,
        "SELECT pgarbor_create_branch('no')",
        "25006",
        "cannot execute CREATE BRANCH in a read-only transaction",
    );
    execute(&mut main, "RESET default_transaction_read_only");

    execute(&mut main, "CREATE ROLE plain");
    execute(&mut main, "SET ROLE plain");
    for function in ["create_branch('no')", "delete_branch('dev')", "create_snapshot('dev', 'no')"] {
        let name = function.split('(').next().expect("name");
        fails(
            &mut main,
            &format!("SELECT pgarbor_{function}"),
            "42501",
            &format!("permission denied for function pgarbor_{name}"),
        );
    }
    execute(&mut main, "RESET ROLE");
    assert_eq!(names(&mut main), text_rows(&["dev", "main"]));

    // The owner of the current database may.
    execute(&mut main, "ALTER DATABASE postgres OWNER TO plain");
    execute(&mut main, "SET ROLE plain");
    execute(&mut main, "SELECT pgarbor_create_branch('mine')");
    assert_eq!(names(&mut main), text_rows(&["dev", "main", "mine"]));
}

#[test]
fn create_branch_at_and_rewind_branch_sql_wrappers() {
    use pgarbor_branches::history::commit_seq_to_lsn;
    use pgarbor_branches::manager::HistoryPoint;
    use pgarbor_branches::options::AtTarget;
    use pgarbor_branches::BranchRef;

    let (db, mut main) = crate::support::open_main();
    let mgr = db.engine().branches();
    let t1_str = "2026-12-23 10:00:00+00";
    let t1_us = match AtTarget::parse(t1_str).expect("t1") {
        AtTarget::TimestampUnixMicros(us) => us,
        AtTarget::Lsn(_) => unreachable!(),
    };

    execute(&mut main, "CREATE TABLE t(id int PRIMARY KEY)");
    execute(&mut main, "INSERT INTO t VALUES (1)");
    let rec1 = mgr.get(&BranchRef::name("main")).expect("main at v1");
    let lsn1 = AtTarget::format_lsn(commit_seq_to_lsn(rec1.head_seq));
    mgr.record_history_point(
        &BranchRef::Id(rec1.id),
        HistoryPoint {
            commit_seq: rec1.head_seq,
            lsn: commit_seq_to_lsn(rec1.head_seq),
            time_unix_us: t1_us,
            data_root: rec1.data_root,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .expect("record main v1");

    execute(&mut main, "INSERT INTO t VALUES (2)");
    assert_eq!(ids(&mut main), want(&[1, 2]));

    // 2-arg pgarbor_create_branch_at(name, target) forks from current branch.
    assert_eq!(
        rows(&mut main, &format!("SELECT pgarbor_create_branch_at('recovery', '{lsn1}')")),
        text_rows(&["recovery"])
    );
    assert_eq!(ids(&mut session(&db, "recovery")), want(&[1]));
    let recovery_rec = mgr.get(&BranchRef::name("recovery")).expect("recovery rec");
    assert!(mgr.dx_meta(&recovery_rec.id).expect("meta").from_past);

    // Timestamp with explicit offset works; bare timestamp without offset is rejected.
    assert_eq!(
        rows(&mut main, &format!("SELECT pgarbor_create_branch_at('recovery_ts', '{t1_str}')")),
        text_rows(&["recovery_ts"])
    );
    assert_eq!(ids(&mut session(&db, "recovery_ts")), want(&[1]));
    fails(
        &mut main,
        "SELECT pgarbor_create_branch_at('bad_ts', '2026-12-23 10:00:00')",
        "22023",
        "invalid timestamp \"2026-12-23 10:00:00\": expected YYYY-MM-DD HH:MM:SS[+-HH[:MM]|Z] with an explicit timezone offset",
    );
    fails(
        &mut main,
        "SELECT pgarbor_create_branch_at('too_old', '2026-12-23 09:00:00+00')",
        "55000",
        &format!(
            "requested point is outside the history window of branch \"main\"; oldest recorded time is {} (LSN {lsn1})",
            AtTarget::format_timestamp_utc(t1_us),
        ),
    );

    // Create a control branch to rewind main from, plus a dev branch for named undo testing.
    execute(&mut main, "SELECT pgarbor_create_branch('ops')");
    execute(&mut main, "SELECT pgarbor_create_branch('dev')");
    drop(main);

    let mut ops = session(&db, "ops");
    // 3-arg pgarbor_create_branch_at(name, from_branch, target).
    assert_eq!(
        rows(&mut ops, &format!("SELECT pgarbor_create_branch_at('recovery_from', 'main', '{lsn1}')")),
        text_rows(&["recovery_from"])
    );
    assert_eq!(ids(&mut session(&db, "recovery_from")), want(&[1]));

    // Protected default branch `main` refuses rewind cleanly.
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('main', '{lsn1}')"),
        "55000",
        "cannot reset protected branch \"main\"",
    );
    assert_eq!(ids(&mut session(&db, "main")), want(&[1, 2]));

    // Another live session holding `main` blocks rewind with 55006.
    mgr.set_protected(&BranchRef::name("main"), false).expect("unprotect main");
    let busy_main = session(&db, "main");
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('main', '{lsn1}')"),
        "55006",
        "branch \"main\" is being accessed by other sessions",
    );
    drop(busy_main);

    // Rewinding current branch is refused with 55006.
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('ops', '{lsn1}')"),
        "55006",
        "cannot rewind the current branch \"ops\"",
    );

    // 2-arg rewind of unprotected `main` succeeds and preserves old head in auto-named undo branch.
    assert_eq!(
        rows(&mut ops, &format!("SELECT pgarbor_rewind_branch('main', '{lsn1}')")),
        text_rows(&["main"])
    );
    assert_eq!(ids(&mut session(&db, "main")), want(&[1]));
    let all_names = names(&mut ops);
    let undo_main = all_names
        .iter()
        .filter_map(|r| match &r[0] {
            Datum::Text(s) if s.starts_with("main-undo-") => Some(s.clone()),
            _ => None,
        })
        .next()
        .expect("auto-named undo branch for main");
    assert_eq!(ids(&mut session(&db, &undo_main)), want(&[1, 2]));

    // 3-arg rewind of `dev` with explicit undo branch name.
    let mut dev = session(&db, "dev");
    execute(&mut dev, "INSERT INTO t VALUES (3)");
    let dev_rec1 = mgr.get(&BranchRef::name("dev")).expect("dev v1");
    let dev_lsn1 = AtTarget::format_lsn(commit_seq_to_lsn(dev_rec1.head_seq));
    mgr.record_history_point(
        &BranchRef::Id(dev_rec1.id),
        HistoryPoint {
            commit_seq: dev_rec1.head_seq,
            lsn: commit_seq_to_lsn(dev_rec1.head_seq),
            time_unix_us: t1_us + 1_000_000,
            data_root: dev_rec1.data_root,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .expect("record dev v1");
    execute(&mut dev, "INSERT INTO t VALUES (4)");
    drop(dev);

    assert_eq!(
        rows(&mut ops, &format!("SELECT pgarbor_rewind_branch('dev', '{dev_lsn1}', 'dev-before-rewind')")),
        text_rows(&["dev"])
    );
    assert_eq!(ids(&mut session(&db, "dev")), want(&[1, 2, 3]));
    assert_eq!(ids(&mut session(&db, "dev-before-rewind")), want(&[1, 2, 3, 4]));

    // Transaction block, read-only, privilege, and NULL strictness checks.
    execute(&mut ops, "BEGIN");
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('dev', '{dev_lsn1}')"),
        "25001",
        "REWIND BRANCH cannot run inside a transaction block",
    );
    execute(&mut ops, "ROLLBACK");
    execute(&mut ops, "SET default_transaction_read_only = on");
    fails(
        &mut ops,
        &format!("SELECT pgarbor_create_branch_at('ro', '{lsn1}')"),
        "25006",
        "cannot execute CREATE BRANCH in a read-only transaction",
    );
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('dev', '{dev_lsn1}')"),
        "25006",
        "cannot execute REWIND BRANCH in a read-only transaction",
    );
    execute(&mut ops, "RESET default_transaction_read_only");
    execute(&mut ops, "CREATE ROLE viewer");
    execute(&mut ops, "SET ROLE viewer");
    fails(
        &mut ops,
        &format!("SELECT pgarbor_create_branch_at('nope', '{lsn1}')"),
        "42501",
        "permission denied for function pgarbor_create_branch_at",
    );
    fails(
        &mut ops,
        &format!("SELECT pgarbor_rewind_branch('dev', '{dev_lsn1}')"),
        "42501",
        "permission denied for function pgarbor_rewind_branch",
    );
    execute(&mut ops, "RESET ROLE");
    assert_eq!(rows(&mut ops, "SELECT pgarbor_create_branch_at('x', NULL)"), vec![vec![Datum::Null]]);
    assert_eq!(rows(&mut ops, "SELECT pgarbor_rewind_branch('dev', NULL)"), vec![vec![Datum::Null]]);
}

#[test]
fn rewind_branch_resets_sequence_and_cache_state() {
    use pgarbor_branches::history::commit_seq_to_lsn;
    use pgarbor_branches::manager::HistoryPoint;
    use pgarbor_branches::options::AtTarget;
    use pgarbor_branches::BranchRef;

    let (db, mut main) = crate::support::open_main();
    let mgr = db.engine().branches();
    let t1_us = match AtTarget::parse("2026-12-23 11:00:00+00").expect("t1") {
        AtTarget::TimestampUnixMicros(us) => us,
        AtTarget::Lsn(_) => unreachable!(),
    };

    execute(&mut main, "CREATE SEQUENCE seq_rw CACHE 10");
    execute(&mut main, "CREATE TABLE items(id int PRIMARY KEY)");
    execute(&mut main, "SELECT pgarbor_create_branch('ops')");
    execute(&mut main, "SELECT pgarbor_create_branch('seqbr')");
    drop(main);

    let mut seqbr = session(&db, "seqbr");
    execute(&mut seqbr, "INSERT INTO items VALUES (1)");
    let rec1 = mgr.get(&BranchRef::name("seqbr")).expect("seqbr v1");
    let lsn1 = AtTarget::format_lsn(commit_seq_to_lsn(rec1.head_seq));
    mgr.record_history_point(
        &BranchRef::Id(rec1.id),
        HistoryPoint {
            commit_seq: rec1.head_seq,
            lsn: commit_seq_to_lsn(rec1.head_seq),
            time_unix_us: t1_us,
            data_root: rec1.data_root,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .expect("record seqbr v1");

    // Advance sequence in-cache (CACHE 10 reserves 1..=10) and insert another row after the rewind point.
    assert_eq!(rows(&mut seqbr, "SELECT nextval('seq_rw')"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut seqbr, "SELECT nextval('seq_rw')"), vec![vec![Datum::Int8(2)]]);
    assert_eq!(rows(&mut seqbr, "SELECT nextval('seq_rw')"), vec![vec![Datum::Int8(3)]]);
    execute(&mut seqbr, "INSERT INTO items VALUES (2)");
    drop(seqbr);

    let mut ops = session(&db, "ops");
    assert_eq!(
        rows(&mut ops, &format!("SELECT pgarbor_rewind_branch('seqbr', '{lsn1}', 'seqbr-undo')")),
        text_rows(&["seqbr"])
    );

    // Rewound branch must NOT serve stale cached sequence values from before the rewind.
    let mut seqbr_after = session(&db, "seqbr");
    assert_eq!(rows(&mut seqbr_after, "SELECT id FROM items ORDER BY id"), want(&[1]));
    let after_val = match rows(&mut seqbr_after, "SELECT nextval('seq_rw')")[0][0] {
        Datum::Int8(v) => v,
        ref other => panic!("expected Int8, got {other:?}"),
    };
    assert_eq!(after_val, 1, "expected sequence cache on seqbr to be reset by rewind");

    // Undo branch preserves the pre-rewind rows and flushed sequence state (CACHE 10 reserved 1..=10).
    let mut undo = session(&db, "seqbr-undo");
    assert_eq!(rows(&mut undo, "SELECT id FROM items ORDER BY id"), want(&[1, 2]));
    let undo_val = match rows(&mut undo, "SELECT nextval('seq_rw')")[0][0] {
        Datum::Int8(v) => v,
        ref other => panic!("expected Int8, got {other:?}"),
    };
    assert_eq!(undo_val, 11, "expected undo branch to keep pre-rewind flushed sequence state");
}
