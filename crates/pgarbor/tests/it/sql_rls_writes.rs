//! Row-level security on MERGE, ON CONFLICT DO UPDATE and COPY (expectations taken from PG 18.6).

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup() -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(id int PRIMARY KEY, owner text, v int)",
        "INSERT INTO t VALUES (1,'u',10),(2,'other',20),(3,'u',30),(4,'u',500)",
        "GRANT ALL ON t TO u",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON t FOR SELECT USING (v < 100)",
        "CREATE POLICY w ON t FOR UPDATE USING (owner = current_user) WITH CHECK (v < 50)",
        "CREATE POLICY d ON t FOR DELETE USING (owner = current_user)",
        "CREATE POLICY i ON t FOR INSERT WITH CHECK (owner = current_user)",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    (db, s)
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (String::from_utf8_lossy(&e.sqlstate.0).into_owned(), e.message.clone())
}

fn count(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql)[0][0].clone()
}

const NEW_ROW: &str = "new row violates row-level security policy for table \"t\"";
const OLD_ROW: &str = "target row violates row-level security policy (USING expression) for table \"t\"";

#[test]
fn merge_applies_policies() {
    let (_db, mut s) = setup();
    let merge = |id: i32, action: &str| format!("MERGE INTO t USING (VALUES ({id})) x(id) ON t.id = x.id {action}");
    for action in ["WHEN MATCHED THEN UPDATE SET v = 1", "WHEN MATCHED THEN DELETE"] {
        assert_eq!(error(&mut s, &merge(2, action)), ("42501".into(), OLD_ROW.into()));
    }
    for sql in [
        merge(1, "WHEN MATCHED THEN UPDATE SET v = 60"),
        merge(9, "WHEN NOT MATCHED THEN INSERT VALUES (9, 'other', 1)"),
        merge(9, "WHEN NOT MATCHED THEN INSERT VALUES (9, 'u', 200) RETURNING *"),
    ] {
        assert_eq!(error(&mut s, &sql), ("42501".into(), NEW_ROW.into()), "{sql}");
    }
    // A row the SELECT policy hides never matches.
    execute(&mut s, &merge(4, "WHEN MATCHED THEN DELETE"));
    execute(&mut s, &merge(1, "WHEN MATCHED THEN UPDATE SET v = 11"));
    execute(&mut s, &merge(9, "WHEN NOT MATCHED THEN INSERT VALUES (9, 'u', 1)"));
    execute(&mut s, "RESET ROLE");
    assert_eq!(count(&mut s, "SELECT count(*) FROM t"), Datum::Int8(5));
    assert_eq!(count(&mut s, "SELECT v FROM t WHERE id = 1"), Datum::Int4(11));
}

#[test]
fn upsert_checks_the_existing_and_updated_rows() {
    let (_db, mut s) = setup();
    let upsert = |id: i32, v: i32, set: &str| {
        format!("INSERT INTO t VALUES ({id}, 'u', {v}) ON CONFLICT (id) DO UPDATE SET {set}")
    };
    let existing = "new row violates row-level security policy (USING expression) for table \"t\"";
    assert_eq!(error(&mut s, &upsert(2, 5, "v = 1")), ("42501".into(), existing.into()));
    for sql in [upsert(3, 5, "v = 70"), upsert(3, 200, "v = 1")] {
        assert_eq!(error(&mut s, &sql), ("42501".into(), NEW_ROW.into()), "{sql}");
    }
    // The policies see the conflicting row before WHERE does (18.7).
    assert_eq!(error(&mut s, &upsert(2, 5, "v = 1 WHERE false")), ("42501".into(), existing.into()));
    execute(&mut s, &upsert(3, 5, "v = excluded.v"));
    execute(&mut s, &upsert(8, 8, "v = 1"));
    assert_eq!(count(&mut s, "SELECT v FROM t WHERE id = 3"), Datum::Int4(5));
}

#[test]
fn copy_respects_policies() {
    let (_db, mut s) = setup();
    assert_eq!(
        error(&mut s, "COPY t FROM STDIN"),
        ("0A000".into(), "COPY FROM not supported with row-level security".into())
    );
    execute(&mut s, "SET row_security = off");
    assert_eq!(
        error(&mut s, "COPY t TO STDOUT"),
        ("42501".into(), "query would be affected by row-level security policy for table \"t\"".into())
    );
}

#[test]
fn merge_checks_an_inheritance_childs_old_row_before_its_triggers() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE p(id int, v int)",
        "CREATE TABLE c() INHERITS (p)",
        "INSERT INTO c VALUES (1, 10)",
        "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'",
        "CREATE TRIGGER skip BEFORE UPDATE OR DELETE ON c FOR EACH ROW EXECUTE FUNCTION skip()",
        "GRANT SELECT, UPDATE, DELETE ON p TO u",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON p FOR SELECT USING (true)",
        "CREATE POLICY w ON p FOR UPDATE USING (false)",
        "CREATE POLICY d ON p FOR DELETE USING (false)",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    let denied = "target row violates row-level security policy (USING expression) for table \"p\"";
    for action in ["UPDATE SET v = 1", "DELETE"] {
        let sql = format!("MERGE INTO p USING (VALUES (1)) x(id) ON p.id = x.id WHEN MATCHED THEN {action}");
        assert_eq!(error(&mut s, &sql), ("42501".into(), denied.into()), "{sql}");
    }
}

#[test]
fn a_column_grant_reads_through_policies() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r",
        "CREATE TABLE c(a int, b int)",
        "INSERT INTO c VALUES (1, 1), (2, 0)",
        "GRANT SELECT (a) ON c TO r",
        "ALTER TABLE c ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON c USING (b = 1)",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT a FROM c"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(count(&mut s, "SELECT count(*) FROM c"), Datum::Int8(1));
    for sql in ["SELECT b FROM c", "SELECT * FROM c", "SELECT a FROM c WHERE b = 1"] {
        assert_eq!(error(&mut s, sql), ("42501".into(), "permission denied for table c".into()), "{sql}");
    }
}

#[test]
fn a_locking_read_through_a_view_applies_the_view_owners_update_policies() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE ROLE own; CREATE ROLE cal; GRANT CREATE ON SCHEMA public TO own;
        CREATE TABLE t(id int); INSERT INTO t VALUES (1), (2), (3); ALTER TABLE t ENABLE ROW LEVEL SECURITY;
        GRANT SELECT, UPDATE ON t TO own, cal;
        CREATE POLICY s ON t FOR SELECT USING (true);
        CREATE POLICY uo ON t FOR UPDATE TO own USING (id <= 2);
        CREATE POLICY uc ON t FOR UPDATE TO cal USING (id >= 2);
        SET ROLE own; CREATE VIEW v AS SELECT id FROM t; CREATE VIEW vv AS SELECT id FROM (SELECT id FROM v) q; RESET ROLE;
        CREATE VIEW vi WITH (security_invoker) AS SELECT id FROM t;
        GRANT SELECT, UPDATE ON v, vv, vi TO cal; SET ROLE cal");
    let locked = |s: &mut Session, from: &str| count(s, &format!("SELECT string_agg(id::text, ',') FROM (SELECT id FROM {from} FOR UPDATE) x"));
    for (from, ids) in [("v", "1,2"), ("vv", "1,2"), ("vi", "2,3"), ("t", "2,3")] {
        assert_eq!(locked(s, from), Datum::text(ids), "{from}");
    }
}

/// A row locked at two query levels has each UPDATE policy condition once (PG `list_append_unique`).
#[test]
fn nested_row_locks_apply_the_update_policy_once() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(a int)",
        "INSERT INTO t VALUES (1), (2)",
        "CREATE FUNCTION f(int) RETURNS bool LANGUAGE plpgsql VOLATILE AS $$BEGIN RAISE NOTICE 'f %', $1; RETURN true; END$$",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON t FOR SELECT USING (true)",
        "CREATE POLICY w ON t FOR UPDATE USING (f(a))",
        "GRANT SELECT, UPDATE ON t TO u",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for sql in [
        "SELECT * FROM t FOR UPDATE",
        "SELECT * FROM (SELECT * FROM t FOR UPDATE) x FOR UPDATE",
        "SELECT * FROM (SELECT * FROM (SELECT * FROM t FOR SHARE) y FOR UPDATE) x FOR UPDATE",
    ] {
        let output = s.simple_query(sql).expect(sql);
        let notices: Vec<_> = output.into_iter().flat_map(|o| o.notices).map(|n| n.message.clone()).collect();
        assert_eq!(notices, ["f 1", "f 2"], "{sql}");
    }
}

#[test]
fn checks_follow_rows_into_partitions_and_children() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE p(k int, owner text) PARTITION BY LIST (k)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
        "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)",
        "CREATE TABLE a(k int, owner text)",
        "CREATE TABLE b() INHERITS (a)",
        "CREATE TABLE log(k int, owner text)",
        "INSERT INTO p VALUES (1,'u')",
        "INSERT INTO b VALUES (1,'u')",
        "CREATE VIEW pv AS SELECT * FROM p WHERE owner = 'u' WITH CHECK OPTION",
        "CREATE FUNCTION copy_log() RETURNS trigger LANGUAGE plpgsql AS \
         $$BEGIN INSERT INTO log VALUES (NEW.k, 'other'); RETURN NEW; END$$",
        "CREATE TRIGGER c BEFORE INSERT ON log FOR EACH ROW WHEN (pg_trigger_depth() = 0) EXECUTE FUNCTION copy_log()",
        "CREATE VIEW lv AS SELECT * FROM log WHERE owner = 'u' WITH CHECK OPTION",
        "GRANT ALL ON p, a, log, pv, lv TO u",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE a ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY x ON p USING (true) WITH CHECK (owner = current_user)",
        "CREATE POLICY x ON a USING (true) WITH CHECK (owner = current_user)",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for (sql, table) in [
        ("INSERT INTO p VALUES (1,'other')", "p"),
        ("INSERT INTO p VALUES (2,'other') ON CONFLICT DO NOTHING", "p"),
        ("UPDATE p SET owner = 'other'", "p"),
        ("UPDATE p SET owner = 'other', k = 2", "p"),
        ("UPDATE a SET owner = 'other'", "a"),
    ] {
        let want = format!("new row violates row-level security policy for table \"{table}\"");
        assert_eq!(error(&mut s, sql), ("42501".into(), want), "{sql}");
    }
    execute(&mut s, "RESET ROLE");
    assert_eq!(error(&mut s, "INSERT INTO pv VALUES (1,'other')").0, "44000");
    // What the trigger writes to the same table is not checked against the view the INSERT names.
    execute(&mut s, "INSERT INTO lv VALUES (1,'u')");
    assert_eq!(count(&mut s, "SELECT count(*) FROM log"), Datum::Int8(2));
}

#[test]
fn a_row_merge_or_update_moves_to_another_partition_meets_only_the_update_policy() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(id int, part int, v text) PARTITION BY LIST (part)",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1)",
        "CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2)",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON t FOR SELECT USING (true)",
        "CREATE POLICY i ON t FOR INSERT WITH CHECK (v = 'ins')",
        "CREATE POLICY w ON t FOR UPDATE USING (true) WITH CHECK (v <> 'no')",
        "GRANT ALL ON t TO u",
        "INSERT INTO t VALUES (1, 1, 'a')",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    let insert = "WHEN NOT MATCHED THEN INSERT VALUES (9, 1, 'ins')";
    let merge = |set: &str| format!("MERGE INTO t USING (VALUES (1)) x(id) ON t.id = x.id WHEN MATCHED THEN UPDATE SET {set} {insert}");
    for sql in [merge("part = 2"), "UPDATE t SET part = 1".into(), merge("part = 2"), "UPDATE t SET part = 1".into()] {
        execute(&mut s, &sql);
    }
    assert_eq!(error(&mut s, &merge("part = 2, v = 'no'")), ("42501".into(), NEW_ROW.into()));
    execute(&mut s, &merge("part = 2"));
    assert_eq!(count(&mut s, "SELECT part FROM t"), Datum::Int4(2));
}

// PG `ExecUpdateAct`: a row that leaves its partition is checked only after the destination's
// BEFORE INSERT triggers, which may make it pass.
#[test]
fn a_moved_row_is_checked_after_the_destinations_trigger() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(k int, approved bool) PARTITION BY LIST (k)",
        "CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1)",
        "CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2)",
        "CREATE TABLE t3 PARTITION OF t FOR VALUES IN (3)",
        "INSERT INTO t VALUES (1, false)",
        "CREATE FUNCTION approve() RETURNS trigger LANGUAGE plpgsql AS 'begin new.approved := true; return new; end'",
        "CREATE TRIGGER a BEFORE INSERT ON t2 FOR EACH ROW EXECUTE FUNCTION approve()",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE t1 ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY s ON t FOR SELECT USING (true)",
        "CREATE POLICY w ON t FOR UPDATE USING (true) WITH CHECK (approved)",
        "CREATE POLICY s1 ON t1 FOR SELECT USING (true)",
        "CREATE POLICY w1 ON t1 FOR UPDATE USING (true) WITH CHECK (approved)",
        "GRANT ALL ON t, t1 TO u",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(error(&mut s, "UPDATE t SET k = 3"), ("42501".into(), NEW_ROW.into()));
    // Without a destination to move to, the partition constraint is the error.
    let constraint = "new row for relation \"t1\" violates partition constraint";
    assert_eq!(error(&mut s, "UPDATE t1 SET k = 2"), ("23514".into(), constraint.into()));
    assert_eq!(rows(&mut s, "UPDATE t SET k = 2 RETURNING k, approved"), [[Datum::Int4(2), Datum::Bool(true)]]);
}
