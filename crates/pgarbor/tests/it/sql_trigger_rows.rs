//! What a row trigger may return, who it runs as, and what happens when it writes the row it was
//! fired for; expected values observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_common::PgError;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> PgError {
    match s.simple_query(sql) {
        Ok(_) => panic!("SQL {sql:?} succeeded"),
        Err(e) => e,
    }
}

/// Every value of the result as `a|b` text lines.
fn lines(s: &mut Session, table: &str) -> Vec<String> {
    let sql = format!("SELECT x::text FROM {table} AS x ORDER BY x::text");
    rows(s, &sql).iter().map(|r| match &r[0] {
        pgarbor_types::Datum::Text(t) => t.to_string(),
        other => format!("{other:?}"),
    }).collect()
}

fn define(s: &mut Session, name: &str, body: &str) {
    execute(s, &format!("CREATE OR REPLACE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS $$ {body} $$"));
}

#[test]
fn definer_trigger_functions_run_as_their_owner_with_their_settings() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE trigger_owner",
        "GRANT USAGE, CREATE ON SCHEMA public TO trigger_owner",
        "CREATE TABLE t (a int4)",
        "CREATE TABLE seen (who name, path text, mem text)",
        "GRANT INSERT ON seen TO trigger_owner",
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER \
         SET search_path = public, pg_temp SET work_mem = '77kB' AS $$ BEGIN INSERT INTO seen VALUES \
         (current_user, current_setting('search_path'), current_setting('work_mem')); RETURN new; END $$",
        "ALTER FUNCTION f() OWNER TO trigger_owner",
        "CREATE TRIGGER t BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        "INSERT INTO t VALUES (1)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(lines(&mut s, "seen"), ["(trigger_owner,\"public, pg_temp\",77kB)"]);
    let back = "(SELECT current_user = session_user, current_setting('work_mem') <> '77kB')";
    assert_eq!(lines(&mut s, back), ["(t,t)"]);

    execute(&mut s, "CREATE OR REPLACE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS \
                     $$ BEGIN SET ROLE trigger_owner; RETURN new; END $$");
    let err = failure(&mut s, "INSERT INTO t VALUES (2)");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "cannot set parameter \"role\" within security-definer function");
    assert_eq!(lines(&mut s, back), ["(t,t)"]);
}

#[test]
fn a_returned_row_of_another_type_is_matched_by_position() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE r (a int4, junk int4, b text, c numeric)",
        "ALTER TABLE r DROP COLUMN junk",
        "CREATE TYPE same3 AS (x int4, y text, z numeric)",
        "CREATE TYPE cast3 AS (x int4, y varchar, z int4)",
    ] {
        execute(&mut s, sql);
    }
    define(&mut s, "f", "BEGIN RETURN row(new.a + 1, 's', 3)::same3; END");
    execute(&mut s, "CREATE TRIGGER t BEFORE INSERT ON r FOR EACH ROW EXECUTE FUNCTION f()");
    for (body, stored) in [
        ("BEGIN RETURN row(new.a + 1, 's', 3)::same3; END", "(2,s,3)"),
        ("BEGIN RETURN row(new.a + 2, 's'::text, 3::numeric); END", "(3,s,3)"),
        ("DECLARE q record; BEGIN SELECT new.a + 5 AS m, 'q'::text AS n, 9.5::numeric AS o INTO q; RETURN q; END",
         "(6,q,9.5)"),
    ] {
        define(&mut s, "f", body);
        execute(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
        assert_eq!(lines(&mut s, "r"), [stored], "{body}");
        execute(&mut s, "DELETE FROM r");
    }

    const SHAPE: &str = "returned row structure does not match the structure of the triggering table";
    for (body, message, detail) in [
        ("BEGIN RETURN row(1, 's', 3)::cast3; END", SHAPE,
         Some("Returned type character varying does not match expected type text in column \"b\" (position 2).")),
        ("DECLARE q record; BEGIN SELECT 1 AS m, 'q'::text AS n INTO q; RETURN q; END", SHAPE,
         Some("Number of returned columns (2) does not match expected column count (3).")),
        ("BEGIN RETURN 5; END", "cannot return non-composite value from function returning composite type", None),
    ] {
        define(&mut s, "f", body);
        let err = failure(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
        assert_eq!(err.sqlstate.code(), "42804", "{body}");
        assert_eq!(err.message, message, "{body}");
        assert_eq!(err.detail.as_deref(), detail, "{body}");
    }

    // A statement trigger's result is ignored; an AFTER ROW trigger's must still have the right shape.
    define(&mut s, "f", "BEGIN RETURN row(1, 2); END");
    execute(&mut s, "DROP TRIGGER t ON r");
    execute(&mut s, "CREATE TRIGGER t BEFORE INSERT ON r FOR EACH STATEMENT EXECUTE FUNCTION f()");
    execute(&mut s, "INSERT INTO r VALUES (1, 'a', 1)");
    execute(&mut s, "DROP TRIGGER t ON r");
    execute(&mut s, "CREATE TRIGGER t AFTER INSERT ON r FOR EACH ROW EXECUTE FUNCTION f()");
    assert_eq!(failure(&mut s, "INSERT INTO r VALUES (1, 'a', 1)").message, SHAPE);
}

/// Assert the 27000 error for a `change` of a row a nested command wrote.
fn self_modified(s: &mut Session, sql: &str, change: &str) -> PgError {
    let err = failure(s, sql);
    assert_eq!(err.sqlstate.code(), "27000", "{sql}");
    let expected = format!("tuple to be {change} was already modified by an operation triggered by the current command");
    assert_eq!(err.message, expected, "{sql}");
    assert_eq!(
        err.hint.as_deref(),
        Some("Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows.")
    );
    err
}

#[test]
fn a_row_its_own_before_trigger_wrote_is_not_overwritten() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int4 PRIMARY KEY, v int4 CHECK (v < 100))");
    execute(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    define(&mut s, "same", "BEGIN IF pg_trigger_depth() < 2 THEN UPDATE t SET v = v WHERE id = old.id; END IF; \
                            IF tg_op = 'DELETE' THEN RETURN old; END IF; RETURN new; END");
    define(&mut s, "other", "BEGIN IF pg_trigger_depth() < 2 THEN UPDATE t SET v = v + 1 WHERE id <> old.id; END IF; \
                             IF tg_op = 'DELETE' THEN RETURN old; END IF; RETURN new; END");
    define(&mut s, "undone", "BEGIN BEGIN IF pg_trigger_depth() < 2 THEN UPDATE t SET v = v + 1 WHERE id = old.id; \
                              END IF; RAISE 'x'; EXCEPTION WHEN raise_exception THEN NULL; END; RETURN new; END");
    let merge = "MERGE INTO t USING (VALUES (1), (2)) s(i) ON t.id = s.i WHEN MATCHED THEN";

    execute(&mut s, "CREATE TRIGGER b BEFORE UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION same()");
    self_modified(&mut s, "UPDATE t SET v = 5 WHERE id = 1", "updated");
    self_modified(&mut s, "INSERT INTO t VALUES (1, 9) ON CONFLICT (id) DO UPDATE SET v = 7", "updated");
    self_modified(&mut s, "DELETE FROM t WHERE id = 2", "deleted");
    self_modified(&mut s, &format!("{merge} UPDATE SET v = 3"), "updated or deleted");
    self_modified(&mut s, &format!("{merge} DELETE"), "updated or deleted");
    // The new row's constraints are checked first.
    assert_eq!(failure(&mut s, "UPDATE t SET v = 800 WHERE id = 1").sqlstate.code(), "23514");

    execute(&mut s, "DROP TRIGGER b ON t");
    execute(&mut s, "CREATE TRIGGER b BEFORE UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION other()");
    for sql in ["UPDATE t SET v = 5", "DELETE FROM t", &format!("{merge} UPDATE SET v = 3"), &format!("{merge} DELETE")] {
        self_modified(&mut s, sql, "updated");
    }
    assert_eq!(lines(&mut s, "t"), ["(1,1)", "(2,2)"]);

    // A write that was rolled back does not count.
    execute(&mut s, "DROP TRIGGER b ON t");
    execute(&mut s, "CREATE TRIGGER b BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION undone()");
    execute(&mut s, "UPDATE t SET v = 7 WHERE id = 1");
    assert_eq!(lines(&mut s, "t"), ["(1,7)", "(2,2)"]);
}

#[test]
fn statement_triggers_and_volatile_functions_cannot_lose_their_writes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (id int4 PRIMARY KEY, v int4)",
        "CREATE INDEX ON t (v)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
        "CREATE FUNCTION bump(int4) RETURNS int4 LANGUAGE plpgsql AS $$ BEGIN \
         UPDATE t SET v = v + 1 WHERE id = $1; RETURN 50; END $$",
    ] {
        execute(&mut s, sql);
    }
    self_modified(&mut s, "UPDATE t SET v = bump(id)", "updated");
    self_modified(&mut s, "DELETE FROM t WHERE bump(id) = 50", "deleted");
    self_modified(&mut s, "INSERT INTO t VALUES (1, 0) ON CONFLICT (id) DO UPDATE SET v = bump(1)", "updated");
    execute(&mut s, "UPDATE t SET v = bump(1) WHERE id = 2");
    assert_eq!(lines(&mut s, "t"), ["(1,2)", "(2,50)"]);

    define(&mut s, "first", "BEGIN IF pg_trigger_depth() = 1 THEN UPDATE t SET v = v + 100 WHERE id = 1; END IF; \
                             RETURN NULL; END");
    execute(&mut s, "CREATE TRIGGER b BEFORE UPDATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION first()");
    execute(&mut s, "UPDATE t SET v = v + 1 WHERE id = 2");
    assert_eq!(lines(&mut s, "t"), ["(1,102)", "(2,51)"]);
    self_modified(&mut s, "UPDATE t SET v = v + 1", "updated");
    self_modified(&mut s, "DELETE FROM t", "deleted");
}

#[test]
fn upserts_notice_rows_written_by_triggers_and_other_statement_parts() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int4 PRIMARY KEY, v int4)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1), (2, 2)");
    // A row the upsert updated is skipped by the statement's other parts.
    execute(&mut s, "WITH a AS (INSERT INTO t AS x VALUES (1, 50) ON CONFLICT (id) DO UPDATE SET v = 50 RETURNING x.id) \
                     UPDATE t SET v = t.v + 1000 FROM a");
    assert_eq!(lines(&mut s, "t"), ["(1,50)", "(2,1002)"]);

    define(&mut s, "f", "BEGIN UPDATE t SET v = v + 1 WHERE id = new.id; RETURN new; END");
    execute(&mut s, "CREATE TRIGGER b BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()");
    for action in ["DO UPDATE SET v = excluded.v", "DO UPDATE SET v = excluded.v WHERE false"] {
        let err = failure(&mut s, &format!("INSERT INTO t VALUES (1, 5) ON CONFLICT (id) {action}"));
        assert_eq!(err.sqlstate.code(), "21000");
        assert_eq!(err.message, "ON CONFLICT DO UPDATE command cannot affect row a second time");
    }
    execute(&mut s, "INSERT INTO t VALUES (1, 5) ON CONFLICT (id) DO NOTHING");
    assert_eq!(lines(&mut s, "t"), ["(1,51)", "(2,1002)"]);

    // Rows of different partitions are different rows, whatever their row ids.
    for sql in [
        "CREATE TABLE k (p int4, id int4, v int4, PRIMARY KEY (p, id)) PARTITION BY LIST (p)",
        "CREATE TABLE k1 PARTITION OF k FOR VALUES IN (1)",
        "CREATE TABLE k2 PARTITION OF k FOR VALUES IN (2)",
        "INSERT INTO k VALUES (2, 1, 0)",
        "INSERT INTO k VALUES (1, 1, 1), (2, 1, 1) ON CONFLICT (p, id) DO UPDATE SET v = k.v + 10",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(lines(&mut s, "k"), ["(1,1,1)", "(2,1,10)"]);
}

#[test]
fn partition_moves_notice_rows_their_triggers_wrote() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE pt (id int4, v int4) PARTITION BY LIST (id)",
        "CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1)",
        "CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2)",
        "INSERT INTO pt VALUES (1, 1)",
    ] {
        execute(&mut s, sql);
    }
    define(&mut s, "f", "BEGIN IF pg_trigger_depth() < 2 THEN UPDATE pt SET v = v + 1 WHERE id = old.id; END IF; RETURN new; END");
    execute(&mut s, "CREATE TRIGGER u BEFORE UPDATE ON pt FOR EACH ROW EXECUTE FUNCTION f()");
    self_modified(&mut s, "UPDATE pt SET v = 5", "updated");
    self_modified(&mut s, "UPDATE pt SET id = 2", "deleted");
    execute(&mut s, "CREATE TRIGGER d BEFORE DELETE ON pt FOR EACH ROW EXECUTE FUNCTION f()");
    self_modified(&mut s, "UPDATE pt SET id = 2", "updated");
    assert_eq!(lines(&mut s, "pt"), ["(1,1)"]);
}

#[test]
fn referential_actions_run_as_a_nested_command_of_the_table_owner() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE child_owner",
        "CREATE TABLE p (id int4 PRIMARY KEY)",
        "CREATE TABLE c (k int4 PRIMARY KEY, pid int4 REFERENCES p ON UPDATE CASCADE ON DELETE CASCADE, who text)",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO c VALUES (1, 1), (2, 1)",
    ] {
        execute(&mut s, sql);
    }
    define(&mut s, "f", "BEGIN new.who = current_user || pg_trigger_depth(); RETURN new; END");
    execute(&mut s, "CREATE TRIGGER b BEFORE UPDATE OR DELETE ON c FOR EACH ROW EXECUTE FUNCTION f()");
    execute(&mut s, "ALTER TABLE c OWNER TO child_owner");
    execute(&mut s, "UPDATE p SET id = 10 WHERE id = 1");
    assert_eq!(lines(&mut s, "c"), ["(1,10,child_owner2)", "(2,10,child_owner2)"]);
    assert_eq!(lines(&mut s, "(SELECT current_user = session_user AS same)"), ["(t)"]);

    execute(&mut s, "ALTER TABLE c OWNER TO CURRENT_USER");
    let update = "SQL statement \"UPDATE ONLY \"public\".\"c\" SET \"pid\" = $1 WHERE $2 OPERATOR(pg_catalog.=) \"pid\"\"";
    let delete = "SQL statement \"DELETE FROM ONLY \"public\".\"c\" WHERE $1 OPERATOR(pg_catalog.=) \"pid\"\"";
    for (rows, deleting) in [("k = old.k", "deleted"), ("k <> old.k", "updated")] {
        define(&mut s, "f", &format!(
            "BEGIN IF pg_trigger_depth() < 3 THEN UPDATE c SET who = 'x' WHERE {rows}; END IF; \
             IF tg_op = 'DELETE' THEN RETURN old; END IF; RETURN new; END"
        ));
        let err = self_modified(&mut s, "UPDATE p SET id = 11 WHERE id = 10", "updated");
        assert_eq!(err.context.as_deref(), Some(update));
        let err = self_modified(&mut s, "DELETE FROM p WHERE id = 10", deleting);
        assert_eq!(err.context.as_deref(), Some(delete));
    }
}

#[test]
fn copy_into_a_partitioned_table_fires_each_row_trigger_once() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE cp (id int4, v int4) PARTITION BY LIST (id)",
        "CREATE TABLE cp1 PARTITION OF cp FOR VALUES IN (1)",
        "CREATE TABLE cp2 PARTITION OF cp FOR VALUES IN (2)",
    ] {
        execute(&mut s, sql);
    }
    define(&mut s, "f", "BEGIN IF new.v < 0 THEN RETURN NULL; END IF; new.v = new.v + 1; RETURN new; END");
    execute(&mut s, "CREATE TRIGGER x BEFORE INSERT ON cp FOR EACH ROW EXECUTE FUNCTION f()");
    s.set_copy_channel(Some(Box::new(pgarbor::MemChannel {
        input: Some(b"1\t5\n2\t-1\n2\t7\n".to_vec()),
        output: Vec::new(),
    })));
    let out = s.simple_query("COPY cp FROM STDIN").expect("copy");
    assert_eq!(out[0].result.tag(), "COPY 2");
    assert_eq!(lines(&mut s, "cp"), ["(1,6)", "(2,8)"]);
}

#[test]
fn redundant_update_suppression_keeps_columns_aligned_after_a_drop() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE su (a int4, junk int4, b text)",
        "ALTER TABLE su DROP COLUMN junk",
        "INSERT INTO su VALUES (1, 'x'), (2, 'y')",
        "CREATE TRIGGER z BEFORE UPDATE ON su FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger()",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "UPDATE su SET b = 'x' RETURNING a").len(), 1);
    assert_eq!(lines(&mut s, "su"), ["(1,x)", "(2,x)"]);
}
