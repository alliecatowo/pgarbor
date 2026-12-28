//! Who may act on a role or on what it owns. Expected behavior is PostgreSQL 18's.
use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The one text column that `sql` returns.
fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    let rows = rows(s, sql);
    rows.into_iter().map(|row| match row.into_iter().next() {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text from {sql}: {other:?}"),
    }).collect()
}

/// The error of `sql`: SQLSTATE, message and detail.
fn refused(s: &mut Session, sql: &str) -> (String, String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone(), e.detail.clone().unwrap_or_default())
}

#[test]
fn what_the_system_owns_is_neither_reassigned_nor_dropped() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE d; CREATE ROLE e; CREATE TABLE kept (a int)");
    for (sql, what) in [
        ("REASSIGN OWNED BY postgres TO d", "reassign ownership of objects owned by role postgres"),
        ("REASSIGN OWNED BY e, pg_monitor TO d", "reassign ownership of objects owned by role pg_monitor"),
        ("DROP OWNED BY postgres", "drop objects owned by role postgres"),
        ("DROP OWNED BY e, pg_monitor CASCADE", "drop objects owned by role pg_monitor"),
    ] {
        let message = format!("cannot {what} because they are required by the database system");
        assert_eq!(refused(&mut s, sql), ("2BP01".into(), message, String::new()), "{sql}");
    }
    execute(&mut s, "TABLE kept");
    // Rights are looked at first, and the message names the command.
    execute(&mut s, "SET ROLE e");
    let detail = "Only roles with privileges of role \"postgres\" may drop objects owned by it.";
    assert_eq!(refused(&mut s, "DROP OWNED BY postgres"), ("42501".into(), "permission denied to drop objects".into(), detail.into()));
    // As ALTER ... OWNER TO says it (18.7).
    assert_eq!(refused(&mut s, "REASSIGN OWNED BY e TO d"), ("42501".into(), "must be able to SET ROLE \"d\"".into(), String::new()));
}

#[test]
fn comment_on_role_needs_createrole_and_the_admin_option() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a CREATEROLE; CREATE ROLE z; CREATE ROLE su SUPERUSER; CREATE ROLE q; GRANT z TO q WITH ADMIN OPTION");
    execute(&mut s, "SET ROLE a; CREATE ROLE b; COMMENT ON ROLE b IS 'mine'");
    let admin_on = |role: &str| format!("The current user must have the ADMIN option on role \"{role}\".");
    for (role, detail) in [
        ("a", admin_on("a")),
        ("z", admin_on("z")),
        ("pg_monitor", admin_on("pg_monitor")),
        ("su", "The current user must have the SUPERUSER attribute.".into()),
    ] {
        let sql = format!("COMMENT ON ROLE {role} IS 'x'");
        assert_eq!(refused(&mut s, &sql), ("42501".into(), "permission denied".into(), detail), "{sql}");
    }
    execute(&mut s, "RESET ROLE; SET ROLE q");
    let detail = "The current user must have the CREATEROLE attribute.".to_string();
    assert_eq!(refused(&mut s, "COMMENT ON ROLE z IS 'x'"), ("42501".into(), "permission denied".into(), detail));
    execute(&mut s, "RESET ROLE; GRANT pg_monitor TO a WITH ADMIN OPTION; SET ROLE a; COMMENT ON ROLE pg_monitor IS 'x'");
}

#[test]
fn a_granted_role_is_a_name() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; CREATE ROLE c");
    for sql in ["GRANT current_user TO c", "REVOKE ADMIN OPTION FOR session_user FROM a", "COMMENT ON ROLE current_user IS 'x'"] {
        assert_eq!(refused(&mut s, sql).0, "42601", "{sql}");
    }
    let columns = "column names cannot be included in GRANT/REVOKE ROLE".to_string();
    assert_eq!(refused(&mut s, "GRANT a (x) TO c"), ("0LP01".into(), columns, String::new()));
    execute(&mut s, "GRANT a TO current_user; ALTER ROLE ALL SET work_mem = '5MB'");
}

#[test]
fn maintenance_needs_the_maintain_privilege() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (a int); CREATE INDEX i ON t (a); INSERT INTO t VALUES (1);
         CREATE MATERIALIZED VIEW m AS SELECT a FROM t; CREATE UNIQUE INDEX mi ON m (a);
         CREATE TABLE p (a int) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2); CREATE INDEX pi ON p (a);
         CREATE ROLE nobody; CREATE ROLE keeper; GRANT MAINTAIN ON t, m, p, p1 TO keeper; SET ROLE nobody",
    );
    let maintain = [
        ("CLUSTER t USING i", "table t"),
        ("CLUSTER t", "table t"),
        ("CLUSTER m USING mi", "materialized view m"),
        ("REINDEX TABLE t", "table t"),
        ("REINDEX TABLE CONCURRENTLY t", "table t"),
        ("REINDEX INDEX i", "index i"),
        ("REINDEX INDEX pg_class_oid_index", "index pg_class_oid_index"),
        ("REFRESH MATERIALIZED VIEW m", "materialized view m"),
        ("REFRESH MATERIALIZED VIEW t", "table t"),
    ];
    for (sql, what) in maintain {
        assert_eq!(refused(&mut s, sql), ("42501".into(), format!("permission denied for {what}"), String::new()), "{sql}");
    }
    assert_eq!(refused(&mut s, "REINDEX DATABASE").1, "must be owner of database postgres");
    // The holder reads nothing of the tables: the view's owner does.
    execute(&mut s, "RESET ROLE; SET ROLE keeper; CLUSTER t USING i; CLUSTER t; CLUSTER m USING mi; REINDEX TABLE t; REINDEX INDEX i");
    execute(&mut s, "REFRESH MATERIALIZED VIEW m; REFRESH MATERIALIZED VIEW CONCURRENTLY m");
    // Of a partitioned table, only the partitions the role may maintain are clustered.
    execute(&mut s, "CLUSTER p USING pi");
    execute(&mut s, "RESET ROLE");
    let marked = "SELECT indrelid::regclass::text FROM pg_index WHERE indisclustered AND indrelid IN ('p1'::regclass, 'p2'::regclass)";
    assert_eq!(texts(&mut s, marked), ["p1"]);
}

/// SET ROLE and the other settings that name an object look it up in the catalog as it is now, not as this
/// session's last statement saw it.
#[test]
fn a_setting_finds_what_another_session_just_created() {
    let db = Database::in_memory().expect("database");
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    rows(&mut b, "SELECT 1");
    execute(&mut a, "CREATE ROLE later_role");
    execute(&mut b, "SET ROLE later_role");
    assert_eq!(texts(&mut b, "SELECT current_user::text"), ["later_role"]);
    execute(&mut b, "RESET ROLE");
    execute(&mut a, "CREATE TEXT SEARCH CONFIGURATION later_config (COPY = simple)");
    execute(&mut b, "SET default_text_search_config = later_config");
    execute(&mut a, "DROP ROLE later_role");
    let e = b.simple_query("SET ROLE later_role").expect_err("dropped");
    assert_eq!(e.message, "role \"later_role\" does not exist");
}
