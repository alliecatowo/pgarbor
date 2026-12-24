//! Which RETURNING system columns a row that moved between partitions still has, as PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use support::session;

#[test]
fn a_moved_row_has_system_columns_only_where_postgres_has_them() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "create table p(k int, v int) partition by range(k)",
        "create table p2 partition of p for values from (10) to (20)",
        "create table p3(v int, k int)",
        "alter table p attach partition p3 for values from (20) to (30)",
        "create table p4 partition of p for values from (30) to (40)",
    ] {
        s.simple_query(sql).expect(sql);
    }
    // p3 is the partition whose layout differs from the parent's.
    let update = |from: i32, to: i32, column: &str| format!("update p set k = {to} where k = {from} returning {column} is not null");
    let merge = |from: i32, to: i32, column: &str| {
        format!("merge into p using (values ({from})) q(x) on p.k = q.x when matched then update set k = {to} returning {column} is not null")
    };
    for (from, to, column, fails) in [
        (21, 11, "old.xmin", true),
        (11, 21, "old.xmin", true),
        (11, 31, "old.xmin", false),
        (11, 31, "xmin", false),
        (11, 11, "old.xmin", false),
        (21, 21, "old.xmin", false),
        (21, 11, "xmin", true),
        (11, 21, "new.xmin", false),
    ] {
        for (command, column) in [(update(from, to, column), column), (merge(from, to, column), column)] {
            let command = if command.starts_with("merge") && column == "xmin" { command.replace("returning xmin", "returning p.xmin") } else { command };
            s.simple_query(&format!("insert into p values ({from}, 0)")).expect("insert");
            let out = s.simple_query(&command);
            let state = out.err().map(|e| e.sqlstate.to_string());
            assert_eq!(state.as_deref(), fails.then_some("0A000"), "{command}");
            s.simple_query("delete from p").expect("delete");
        }
    }
}
