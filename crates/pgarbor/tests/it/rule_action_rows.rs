//! Whole-row OLD and NEW, and a multi-row INSERT, in rule actions (PostgreSQL 18.6).
use crate::support::{execute, rows, session};
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn whole_rows_and_several_values_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "create table r (a int, b text); create table l (t text); \
         create rule u as on update to r do also insert into l values (old::text), (new::text); \
         insert into r values (1, 'x'), (2, 'y'); update r set b = 'z'",
    )
    .expect("setup");
    let out = s.simple_query("select string_agg(t, ' ' order by t) from l").expect("select");
    match &out.last().expect("statement").result {
        StatementResult::Rows { rows, .. } => {
            assert_eq!(rows[0][0], Datum::Text("(1,x) (1,z) (2,y) (2,z)".into()));
        }
        other => panic!("expected rows: {other:?}"),
    }
}

/// As PostgreSQL 18.6: the system columns of NEW are those of the row an UPDATE replaces, and NULL for a
/// row that is about to be inserted.
#[test]
fn rules_read_the_system_columns_of_old_and_new() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (a int, b text); CREATE TABLE lg (n serial, op text, c text, tb oid, x xid);
         CREATE RULE ru AS ON UPDATE TO t DO ALSO
           INSERT INTO lg (op, c, tb, x) VALUES ('u', old.ctid::text || '>' || new.ctid::text, new.tableoid, old.xmin);
         CREATE RULE ri AS ON INSERT TO t DO ALSO
           INSERT INTO lg (op, c, tb, x) VALUES ('i', new.ctid::text, new.tableoid, new.xmin);
         CREATE RULE rd AS ON DELETE TO t WHERE old.tableoid = 't'::regclass DO ALSO
           INSERT INTO lg (op, c, tb, x) VALUES ('d', old.ctid::text, old.tableoid, old.xmin);
         INSERT INTO t VALUES (1, 'x'), (2, 'y');
         UPDATE t SET b = 'z' WHERE a = 1;
         DELETE FROM t WHERE a = 2;",
    );
    let text = |v: &str| Datum::text(v);
    assert_eq!(
        rows(&mut s, "SELECT op, c, tb = 't'::regclass, x IS NULL FROM lg ORDER BY n"),
        vec![
            vec![text("i"), Datum::Null, Datum::Null, Datum::Bool(true)],
            vec![text("i"), Datum::Null, Datum::Null, Datum::Bool(true)],
            vec![text("u"), text("(0,1)>(0,1)"), Datum::Bool(true), Datum::Bool(false)],
            vec![text("d"), text("(0,2)"), Datum::Bool(true), Datum::Bool(false)],
        ]
    );
    // A conditional INSTEAD rule takes the same values where it limits the statement itself.
    execute(
        &mut s,
        "CREATE RULE ri2 AS ON INSERT TO t WHERE new.ctid IS NULL DO INSTEAD NOTHING;
         CREATE RULE ru2 AS ON UPDATE TO t WHERE new.ctid = old.ctid DO INSTEAD NOTHING;
         INSERT INTO t VALUES (3, 'q'); UPDATE t SET b = 'w'",
    );
    assert_eq!(rows(&mut s, "SELECT a, b FROM t"), vec![vec![Datum::Int4(1), text("z")]]);
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t");
    let e = s
        .simple_query("CREATE RULE vr AS ON UPDATE TO v DO INSTEAD UPDATE t SET b = old.ctid::text WHERE a = old.a")
        .unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42703", "column old.ctid does not exist"));
}
