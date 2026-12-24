//! `pg_event_trigger_ddl_commands()` for every kind of command. The listings are those of PostgreSQL 18.6.

use pgarbor::{Database, Session};

use crate::support::{execute, rows, seen, session};

const SETUP: &[&str] = &[
    "CREATE TABLE src (a int CONSTRAINT nn NOT NULL, b int DEFAULT 1, CONSTRAINT chk CHECK (b > 0))",
    "CREATE INDEX ON src (b)",
    "COMMENT ON COLUMN src.b IS 'x'",
    "COMMENT ON CONSTRAINT nn ON src IS 'x'",
    "COMMENT ON CONSTRAINT chk ON src IS 'x'",
    "CREATE TABLE src2 (w int PRIMARY KEY)",
    "CREATE TABLE log (n serial, line text)",
    "CREATE FUNCTION lg() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(line) SELECT concat_ws('|', command_tag, object_type, coalesce(schema_name, '-'), coalesce(object_identity, '-'), nullif(objsubid, 0)) FROM pg_event_trigger_ddl_commands(); END $$",
    "CREATE EVENT TRIGGER ev ON ddl_command_end EXECUTE FUNCTION lg()",
];

/// Statements with one `tag|type|schema|identity|column` line for each command they are listed as.
const LISTINGS: &[(&str, &[&str])] = &[
    (
        "CREATE SCHEMA s CREATE TABLE a (x int PRIMARY KEY) CREATE VIEW v AS SELECT x FROM a",
        &[
            "CREATE SCHEMA|schema|-|s",
            "CREATE TABLE|table|s|s.a",
            "CREATE INDEX|index|s|s.a_pkey",
            "CREATE VIEW|view|s|s.v",
        ],
    ),
    ("CREATE SCHEMA IF NOT EXISTS s", &[]),
    (
        "CREATE TABLE t (id serial PRIMARY KEY, n int GENERATED ALWAYS AS IDENTITY, u text UNIQUE, r int REFERENCES s.a, CHECK (n > 0))",
        &[
            "CREATE SEQUENCE|sequence|public|public.t_id_seq",
            "CREATE SEQUENCE|sequence|public|public.t_n_seq",
            "CREATE TABLE|table|public|public.t",
            "CREATE INDEX|index|public|public.t_pkey",
            "CREATE INDEX|index|public|public.t_u_key",
            "ALTER TABLE|table|public|public.t",
            "ALTER SEQUENCE|sequence|public|public.t_id_seq",
            "ALTER SEQUENCE|sequence|public|public.t_n_seq",
        ],
    ),
    (
        "CREATE TABLE l (z serial, LIKE src INCLUDING ALL, y serial)",
        &[
            "CREATE SEQUENCE|sequence|public|public.l_z_seq",
            "CREATE SEQUENCE|sequence|public|public.l_y_seq",
            "CREATE TABLE|table|public|public.l",
            "ALTER TABLE|table|public|public.l",
            "COMMENT|table constraint|public|chk on public.l",
            "CREATE INDEX|index|public|public.l_b_idx",
            "ALTER SEQUENCE|sequence|public|public.l_z_seq",
            "COMMENT|table column|public|public.l.b|3",
            "COMMENT|table constraint|public|nn on public.l",
            "ALTER SEQUENCE|sequence|public|public.l_y_seq",
        ],
    ),
    (
        "CREATE TABLE l2 (LIKE src INCLUDING CONSTRAINTS, LIKE src2 INCLUDING INDEXES)",
        &[
            "CREATE TABLE|table|public|public.l2",
            "ALTER TABLE|table|public|public.l2",
            "CREATE INDEX|index|public|public.l2_pkey",
        ],
    ),
    ("CREATE TABLE c AS SELECT 1 AS one", &["CREATE TABLE AS|table|public|public.c"]),
    ("CREATE MATERIALIZED VIEW m AS SELECT 1 AS one", &["CREATE MATERIALIZED VIEW|materialized view|public|public.m"]),
    (
        "CREATE OR REPLACE VIEW s.v AS SELECT x FROM s.a",
        &[
            "CREATE VIEW|view|s|s.v",
            "CREATE VIEW|view|s|s.v",
        ],
    ),
    ("CREATE INDEX i ON t (u, n)", &["CREATE INDEX|index|public|public.i"]),
    ("CREATE TYPE e AS ENUM ('a')", &["CREATE TYPE|type|public|public.e"]),
    ("CREATE TYPE k AS (f int)", &["CREATE TYPE|type|public|public.k"]),
    ("CREATE TYPE g AS RANGE (subtype = int4)", &["CREATE TYPE|type|public|public.g"]),
    ("CREATE DOMAIN d AS int CONSTRAINT pos CHECK (VALUE > 0)", &["CREATE DOMAIN|type|public|public.d"]),
    ("CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT 1'", &["CREATE FUNCTION|function|public|public.f(integer)"]),
    ("CREATE OR REPLACE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT 2'", &["CREATE FUNCTION|function|public|public.f(integer)"]),
    ("CREATE POLICY p ON t", &["CREATE POLICY|policy|-|p on public.t"]),
    ("CREATE RULE r AS ON DELETE TO t DO INSTEAD NOTHING", &["CREATE RULE|rule|-|r on public.t"]),
    ("CREATE STATISTICS st ON id, n FROM t", &["CREATE STATISTICS|statistics object|public|public.st"]),
    (
        "ALTER TABLE t ADD o int, ADD n2 serial",
        &[
            "ALTER TABLE|table|public|public.t",
            "CREATE SEQUENCE|sequence|public|public.t_n2_seq",
            "ALTER TABLE|table|public|public.t",
            "ALTER SEQUENCE|sequence|public|public.t_n2_seq",
        ],
    ),
    (
        "ALTER TABLE t DROP o, ADD n3 serial, ADD n4 serial",
        &[
            "ALTER TABLE|table|public|public.t",
            "CREATE SEQUENCE|sequence|public|public.t_n3_seq",
            "ALTER TABLE|table|public|public.t",
            "CREATE SEQUENCE|sequence|public|public.t_n4_seq",
            "ALTER TABLE|table|public|public.t",
            "ALTER SEQUENCE|sequence|public|public.t_n3_seq",
            "ALTER SEQUENCE|sequence|public|public.t_n4_seq",
        ],
    ),
    (
        "ALTER TABLE t ALTER n SET GENERATED BY DEFAULT",
        &[
            "ALTER SEQUENCE|sequence|public|public.t_n_seq",
            "ALTER TABLE|table|public|public.t",
        ],
    ),
    (
        "ALTER TABLE t ALTER n TYPE bigint, ALTER u SET DEFAULT 'x'",
        &[
            "ALTER SEQUENCE|sequence|public|public.t_n_seq",
            "ALTER TABLE|table|public|public.t",
        ],
    ),
    ("ALTER TABLE t RENAME n2 TO n9", &["ALTER TABLE|table column|public|public.t.n9|6"]),
    ("ALTER TABLE t RENAME CONSTRAINT t_u_key TO tk", &["ALTER TABLE|table constraint|public|tk on public.t"]),
    ("ALTER TABLE t RENAME TO tt", &["ALTER TABLE|table|public|public.tt"]),
    ("ALTER TABLE IF EXISTS nope ADD x int", &[]),
    ("ALTER VIEW s.v RENAME x TO xx", &["ALTER VIEW|view column|s|s.v.xx|1"]),
    ("ALTER INDEX i RENAME TO ii", &["ALTER INDEX|index|public|public.ii"]),
    ("ALTER SEQUENCE t_id_seq INCREMENT 2", &["ALTER SEQUENCE|sequence|public|public.t_id_seq"]),
    ("ALTER TYPE k ADD ATTRIBUTE h int", &["ALTER TYPE|composite type|public|public.k"]),
    ("ALTER TYPE k RENAME TO kk", &["ALTER TYPE|type|public|public.kk"]),
    ("ALTER TYPE e ADD VALUE 'b'", &["ALTER TYPE|type|public|public.e"]),
    ("ALTER DOMAIN d SET DEFAULT 1", &["ALTER DOMAIN|type|public|public.d"]),
    ("ALTER DOMAIN d RENAME CONSTRAINT pos TO pos2", &["ALTER DOMAIN|domain constraint|public|pos2 on public.d"]),
    ("ALTER FUNCTION f(int) RENAME TO ff", &["ALTER FUNCTION|function|public|public.ff(integer)"]),
    ("ALTER POLICY p ON tt RENAME TO pp", &["ALTER POLICY|policy|-|pp on public.tt"]),
    ("ALTER RULE r ON tt RENAME TO rr", &["ALTER RULE|rule|-|rr on public.tt"]),
    ("ALTER STATISTICS st SET STATISTICS 5", &["ALTER STATISTICS|statistics object|public|public.st"]),
    ("ALTER SCHEMA s RENAME TO s2", &["ALTER SCHEMA|schema|-|s2"]),
    ("GRANT SELECT ON tt TO PUBLIC", &["GRANT|TABLE|-|-"]),
    ("GRANT USAGE ON SEQUENCE t_id_seq TO PUBLIC", &["GRANT|SEQUENCE|-|-"]),
    ("GRANT USAGE ON SCHEMA s2 TO PUBLIC", &["GRANT|SCHEMA|-|-"]),
    ("GRANT EXECUTE ON ROUTINE ff(int) TO PUBLIC", &["GRANT|ROUTINE|-|-"]),
    ("REVOKE USAGE ON DOMAIN d FROM PUBLIC", &["REVOKE|DOMAIN|-|-"]),
    ("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC", &["ALTER DEFAULT PRIVILEGES|TABLES|-|-"]),
    ("COMMENT ON TABLE tt IS 'x'", &["COMMENT|table|public|public.tt"]),
    ("COMMENT ON COLUMN tt.u IS 'x'", &["COMMENT|table column|public|public.tt.u|3"]),
    ("COMMENT ON FUNCTION ff(int) IS 'x'", &["COMMENT|function|public|public.ff(integer)"]),
    ("COMMENT ON POLICY pp ON tt IS 'x'", &["COMMENT|policy|-|pp on public.tt"]),
    (
        "CREATE OPERATOR CLASS oc FOR TYPE int4 USING btree AS OPERATOR 1 <, FUNCTION 1 btint4cmp(int4, int4)",
        &[
            "CREATE OPERATOR FAMILY|operator family|public|public.oc USING btree",
            "CREATE OPERATOR CLASS|operator class|public|public.oc USING btree",
        ],
    ),
    ("ALTER OPERATOR FAMILY oc USING btree RENAME TO oc2", &["ALTER OPERATOR FAMILY|operator family|public|public.oc2 USING btree"]),
    ("REFRESH MATERIALIZED VIEW m", &["REFRESH MATERIALIZED VIEW|materialized view|public|public.m"]),
    ("REINDEX INDEX ii", &["REINDEX|index|public|public.ii"]),
    ("DROP TABLE c", &[]),
];

fn logged(s: &mut Session, log: &str) -> Vec<String> {
    let lines = rows(s, &format!("SELECT line FROM {log} ORDER BY n"));
    execute(s, &format!("DELETE FROM {log}"));
    lines.iter().map(|r| format!("{:?}", r[0])).collect()
}

fn texts(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|l| format!("Text({l:?})")).collect()
}

#[test]
fn ddl_commands_are_listed_for_every_kind_of_command() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in SETUP {
        execute(&mut s, sql);
    }
    logged(&mut s, "log");
    for (sql, commands) in LISTINGS {
        execute(&mut s, sql);
        assert_eq!(logged(&mut s, "log"), texts(commands), "{sql}");
    }
}

#[test]
fn a_table_rewrite_sees_the_commands_completed_before_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log(n serial, line text)");
    execute(&mut s, "CREATE TABLE t(i int GENERATED ALWAYS AS IDENTITY, j int)");
    execute(&mut s, "INSERT INTO t(j) VALUES (1)");
    execute(
        &mut s,
        "CREATE FUNCTION lg() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(line) \
         SELECT command_tag || ' ' || object_identity FROM pg_event_trigger_ddl_commands(); END $$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER ev ON table_rewrite EXECUTE FUNCTION lg()");
    execute(&mut s, "ALTER TABLE t ALTER j TYPE bigint");
    assert_eq!(logged(&mut s, "log"), texts(&[]));
    execute(&mut s, "ALTER TABLE t ALTER i TYPE bigint");
    assert_eq!(logged(&mut s, "log"), texts(&["ALTER SEQUENCE public.t_i_seq"]));
    execute(&mut s, "ALTER TABLE t ADD k serial, ADD l serial");
    assert_eq!(
        logged(&mut s, "log"),
        texts(&["CREATE SEQUENCE public.t_k_seq", "ALTER TABLE public.t", "CREATE SEQUENCE public.t_l_seq"])
    );
}

#[test]
fn what_a_command_drops_as_a_side_effect_is_not_listed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log(n serial, line text)");
    execute(&mut s, "CREATE TABLE t(i int GENERATED ALWAYS AS IDENTITY, j int, k serial)");
    execute(
        &mut s,
        "CREATE FUNCTION lg() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(line) \
         SELECT object_type || ' ' || object_identity FROM pg_event_trigger_dropped_objects(); END $$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER ev ON sql_drop EXECUTE FUNCTION lg()");
    execute(&mut s, "ALTER TABLE t ALTER i DROP IDENTITY");
    assert_eq!(logged(&mut s, "log"), texts(&[]));
    execute(&mut s, "ALTER TABLE t DROP j");
    assert_eq!(logged(&mut s, "log"), texts(&["table column public.t.j"]));
}

#[test]
fn a_change_between_the_timestamps_rewrites_unless_the_zone_is_utc() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE log(n serial, line text)");
    execute(&mut s, "CREATE TABLE t(at timestamptz)");
    execute(&mut s, "INSERT INTO t VALUES ('2020-07-01 12:00:00+00')");
    execute(
        &mut s,
        "CREATE FUNCTION lg() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log(line) \
         VALUES (current_setting('timezone')); END $$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER ev ON table_rewrite EXECUTE FUNCTION lg()");
    for (zone, ty, rewrites) in [
        ("UTC", "timestamp", false),
        ("0", "timestamptz", false),
        ("Europe/London", "timestamp", true),
        ("Europe/London", "timestamptz", true),
    ] {
        s.simple_query(&format!("SET timezone TO '{zone}'")).expect("setting");
        execute(&mut s, &format!("ALTER TABLE t ALTER at TYPE {ty}"));
        let expected: &[&str] = if rewrites { &[zone] } else { &[] };
        assert_eq!(logged(&mut s, "log"), texts(expected), "{zone} {ty}");
    }
    s.simple_query("SET timezone TO 'UTC'").expect("setting");
    assert_eq!(seen(&mut s, "SELECT at::text FROM t"), "2020-07-01 12:00:00+00");
}

#[test]
fn login_event_triggers_run_for_each_new_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("t.db"), Default::default()).unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE logins (who text)",
        "CREATE FUNCTION f() RETURNS event_trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO logins VALUES (tg_event || ' ' || tg_tag); END $$",
        "CREATE EVENT TRIGGER t ON login EXECUTE FUNCTION f()",
    ] {
        execute(&mut s, sql);
    }
    let mut other = session(&db, "main");
    assert_eq!(seen(&mut other, "SELECT who FROM logins"), "login LOGIN");
}
