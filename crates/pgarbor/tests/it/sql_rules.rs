//! Rewrite rules beyond the recorded cases: rule-taking views, renames, and views over views.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_view_with_instead_rules_writes_through_them() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE q (id int PRIMARY KEY, v int)");
    execute(&mut s, "CREATE VIEW vq AS SELECT * FROM q");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO vq DO INSTEAD INSERT INTO q VALUES (new.id, new.v)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO vq DO INSTEAD UPDATE q SET v = new.v WHERE id = old.id");
    execute(&mut s, "CREATE RULE d AS ON DELETE TO vq DO INSTEAD DELETE FROM q WHERE id = old.id");
    execute(&mut s, "INSERT INTO vq VALUES (1, 1), (2, 2)");
    execute(&mut s, "INSERT INTO vq SELECT 3, 3");
    execute(&mut s, "UPDATE vq SET v = v * 10 WHERE id > 1");
    execute(&mut s, "DELETE FROM vq WHERE id = 1");
    assert_eq!(
        rows(&mut s, "SELECT id, v FROM q ORDER BY id"),
        vec![vec![Datum::Int4(2), Datum::Int4(20)], vec![Datum::Int4(3), Datum::Int4(30)]]
    );
}

#[test]
fn rules_and_atomic_bodies_follow_renames() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (a int)");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a)");
    execute(&mut s, "CREATE FUNCTION total() RETURNS bigint BEGIN ATOMIC SELECT sum(a) FROM log; END");
    execute(&mut s, "CREATE TABLE allowed (a int)");
    execute(&mut s, "CREATE POLICY p ON t USING (EXISTS (SELECT 1 FROM allowed WHERE a > 0))");
    execute(&mut s, "CREATE SCHEMA other");
    for sql in [
        "ALTER TABLE allowed RENAME COLUMN a TO z",
        "ALTER TABLE log RENAME TO log2",
        "ALTER TABLE t RENAME COLUMN a TO b",
        "ALTER TABLE log2 RENAME COLUMN a TO c",
        "ALTER TABLE log2 SET SCHEMA other",
        "ALTER SCHEMA other RENAME TO kept",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(
        rows(&mut s, "SELECT qual LIKE '%allowed.z > 0%' FROM pg_policies WHERE policyname = 'p'"),
        vec![vec![Datum::Bool(true)]]
    );
    execute(&mut s, "INSERT INTO t (b) VALUES (4)");
    assert_eq!(rows(&mut s, "SELECT total()::int, (SELECT c FROM kept.log2)"), vec![vec![Datum::Int4(4), Datum::Int4(4)]]);
}

#[test]
fn a_view_over_a_view_keeps_referring_to_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW a AS SELECT 1 AS x");
    execute(&mut s, "CREATE VIEW b AS SELECT * FROM a");
    execute(&mut s, "CREATE OR REPLACE VIEW a AS SELECT 2 AS x");
    assert_eq!(rows(&mut s, "SELECT x FROM b"), vec![vec![Datum::Int4(2)]]);
}

#[test]
fn also_rules_fire_beside_automatic_view_updates() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int, v int DEFAULT 7)");
    execute(&mut s, "CREATE TABLE log (op int, o int, n int)");
    execute(&mut s, "CREATE VIEW w AS SELECT id AS k, v AS x FROM t WHERE id > 0");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO w DO ALSO INSERT INTO log VALUES (1, NULL, new.x)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO w DO ALSO INSERT INTO log VALUES (2, old.x, new.x)");
    execute(&mut s, "CREATE RULE d AS ON DELETE TO w DO ALSO INSERT INTO log VALUES (3, old.x, NULL)");
    // The base default fills the table; the view has none, so NEW.x is null.
    execute(&mut s, "INSERT INTO w (k) VALUES (1)");
    execute(&mut s, "UPDATE w SET x = x + 1 WHERE k = 1");
    execute(&mut s, "DELETE FROM w WHERE x = 8");
    let int = Datum::Int4;
    assert_eq!(
        rows(&mut s, "SELECT op, o, n FROM log ORDER BY op"),
        vec![
            vec![int(1), Datum::Null, Datum::Null],
            vec![int(2), int(7), int(8)],
            vec![int(3), int(8), Datum::Null],
        ]
    );
    assert_eq!(rows(&mut s, "SELECT id FROM t"), Vec::<Vec<Datum>>::new());
}

#[test]
fn other_rules_stop_a_view_from_updating_itself() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO v WHERE NEW.a > 0 DO INSTEAD INSERT INTO t VALUES (NEW.a)");
    let outcome = format!("{:?}", s.simple_query("INSERT INTO v VALUES (1)"));
    assert!(outcome.contains("cannot insert into view"), "{outcome}");
    assert!(outcome.contains("conditional DO INSTEAD rules"), "{outcome}");
    let outcome = format!("{:?}", s.simple_query("MERGE INTO v USING (VALUES (1)) s(a) ON v.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (s.a)"));
    assert!(outcome.contains("cannot execute MERGE on relation"), "{outcome}");
    // A DO ALSO rule fires beside the automatic update.
    execute(&mut s, "CREATE RULE also AS ON DELETE TO v DO ALSO SELECT 1");
    execute(&mut s, "DELETE FROM v");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), rows(&mut s, "SELECT 0::bigint"));
}

#[test]
fn network_and_money_columns_can_be_hash_and_brin_indexed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE n (i inet, c cidr, m macaddr, e macaddr8, p money)");
    for (col, value) in [("i", "10.0.0.1"), ("c", "10.0.0.0/8"), ("m", "08:00:2b:01:02:03"), ("e", "08:00:2b:01:02:03:04:05"), ("p", "1.50")] {
        // money has only a btree operator class, as in PostgreSQL.
        let method = if col == "p" { "btree" } else { "hash" };
        execute(&mut s, &format!("CREATE INDEX ON n USING {method} ({col})"));
        execute(&mut s, &format!("INSERT INTO n ({col}) VALUES ('{value}')"));
        assert_eq!(rows(&mut s, &format!("SELECT count(*) FROM n WHERE {col} = '{value}'")), rows(&mut s, "SELECT 1::bigint"));
    }
    execute(&mut s, "CREATE INDEX ON n USING brin (i inet_minmax_ops)");
}

#[test]
fn prepared_statements_are_rewritten_by_rules() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (a int)");
    // Prepared before the rule exists: EXECUTE must see it too.
    execute(&mut s, "PREPARE early AS INSERT INTO t VALUES (3)");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO INSTEAD INSERT INTO log VALUES (new.a)");
    execute(&mut s, "EXECUTE early");
    execute(&mut s, "PREPARE p AS INSERT INTO t VALUES (1)");
    execute(&mut s, "EXECUTE p");
    execute(&mut s, "PREPARE p2(int) AS INSERT INTO t VALUES ($1)");
    execute(&mut s, "EXECUTE p2(7)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO v DO INSTEAD INSERT INTO log VALUES (new.a)");
    execute(&mut s, "PREPARE pv(int) AS INSERT INTO v VALUES ($1)");
    execute(&mut s, "EXECUTE pv(9)");
    let plan = format!("{:?}", rows(&mut s, "EXPLAIN (COSTS OFF) EXECUTE pv(9)"));
    assert!(plan.contains("Insert on log"), "{plan}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), rows(&mut s, "SELECT 0::bigint"));
    assert_eq!(
        rows(&mut s, "SELECT a FROM log ORDER BY a"),
        [1, 3, 7, 9].map(|a| vec![Datum::Int4(a)]).to_vec()
    );
}

#[test]
fn rule_actions_use_the_owners_privileges_and_the_statement_the_invokers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE bob",
        "CREATE TABLE secret (a int)",
        "CREATE TABLE front (a int, b int)",
        "CREATE TABLE deeper (a int)",
        "CREATE RULE i AS ON INSERT TO front DO INSTEAD INSERT INTO secret VALUES (new.a) RETURNING secret.a, 0",
        "CREATE RULE n AS ON INSERT TO secret WHERE new.a > 100 DO ALSO INSERT INTO deeper VALUES (new.a)",
        "CREATE RULE u AS ON UPDATE TO front DO INSTEAD UPDATE secret SET a = new.a",
        "CREATE RULE d AS ON DELETE TO front DO INSTEAD DELETE FROM secret",
        "GRANT INSERT ON front TO bob",
        "SET ROLE bob",
        "INSERT INTO front VALUES (500, 0)",
    ] {
        execute(&mut s, sql);
    }
    let denied = |s: &mut pgarbor::Session, sql: &str, relation: &str| {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "42501", "{sql}: {error:?}");
        assert_eq!(error.message, format!("permission denied for table {relation}"), "{sql}");
    };
    // The rule lets bob write `secret` but not read it, and only through `front`.
    denied(&mut s, "SELECT * FROM secret", "secret");
    denied(&mut s, "INSERT INTO secret VALUES (1)", "secret");
    // What the statement itself reads stays bob's.
    denied(&mut s, "INSERT INTO front SELECT a, 0 FROM secret", "secret");
    denied(&mut s, "INSERT INTO front VALUES ((SELECT max(a) FROM secret), 0)", "secret");
    denied(&mut s, "INSERT INTO front VALUES (1, 0) RETURNING a", "front");
    denied(&mut s, "UPDATE front SET a = 2", "front");
    denied(&mut s, "DELETE FROM front", "front");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "REVOKE INSERT ON front FROM bob");
    execute(&mut s, "GRANT INSERT ON secret TO bob");
    execute(&mut s, "SET ROLE bob");
    denied(&mut s, "INSERT INTO front VALUES (6, 0)", "front");
    denied(&mut s, "PREPARE p AS INSERT INTO front VALUES (6, 0); EXECUTE p", "front");
    execute(&mut s, "RESET ROLE");
    assert_eq!(rows(&mut s, "SELECT a FROM secret"), vec![vec![Datum::Int4(500)]]);
    assert_eq!(rows(&mut s, "SELECT a FROM deeper"), vec![vec![Datum::Int4(500)]]);
}

#[test]
fn a_rule_action_reaches_stored_text_with_unqualified_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE myseq");
    execute(&mut s, "CREATE FUNCTION myf() RETURNS int LANGUAGE sql AS 'SELECT 7'");
    execute(&mut s, "CREATE TYPE color AS ENUM ('red', 'blue')");
    execute(&mut s, "CREATE TABLE priv (p int)");
    execute(&mut s, "INSERT INTO priv VALUES (1), (2)");
    execute(&mut s, "CREATE VIEW pv AS SELECT * FROM priv");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(
        &mut s,
        "CREATE TABLE log (seq serial, a int CHECK (myf() > a), n bigint DEFAULT nextval('myseq'), \
         f int DEFAULT myf(), c color DEFAULT 'blue', k bigint)",
    );
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log (a, k) VALUES (new.a, (SELECT count(*) FROM pv))");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(
        rows(&mut s, "SELECT seq::text, a::text, n::text, f::text, c::text, k::text FROM log"),
        vec![["1", "1", "1", "7", "blue", "2"].map(|v| Datum::Text(v.to_string())).to_vec()]
    );
    let error = s.simple_query("INSERT INTO t VALUES (9)").expect_err("check constraint");
    assert_eq!(error.sqlstate.code(), "23514", "{error:?}");
}

#[test]
fn json_table_puts_nested_columns_after_the_levels_own() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE out (id text, a text, e text, b text, c text)");
    execute(
        &mut s,
        r#"INSERT INTO out SELECT id::text, a::text, e::text, b, c FROM json_table('[{"a":1,"b":["x"]}]', '$[*]'
           COLUMNS (id FOR ORDINALITY, a int PATH '$.a',
                    NESTED PATH '$.b[*]' COLUMNS (NESTED PATH '$' COLUMNS (c text PATH '$'), b text PATH '$'),
                    e bool EXISTS PATH '$.zz')) AS jt"#,
    );
    execute(
        &mut s,
        r#"INSERT INTO out SELECT * FROM (SELECT id::text, a::text, e::text, b, c FROM json_table('[{"a":1,"b":["x"]}]', '$[*]'
           COLUMNS (id FOR ORDINALITY, NESTED PATH '$.b[*]' COLUMNS (b text PATH '$', c text PATH '$'),
                    a int PATH '$.a', e bool EXISTS PATH '$.zz'))) q"#,
    );
    // `SELECT *` follows the same order.
    assert_eq!(
        rows(
            &mut s,
            r#"SELECT jt::text FROM json_table('{"a":1,"b":["x"]}', '$'
               COLUMNS (NESTED PATH '$.b[*]' COLUMNS (b text PATH '$'), a text PATH '$.a')) AS jt"#
        ),
        vec![vec![Datum::Text("(1,x)".to_string())]]
    );
    assert_eq!(
        rows(&mut s, "SELECT id, a, e, b, c FROM out"),
        vec![["1", "1", "false", "x", "x"].map(|v| Datum::Text(v.to_string())).to_vec(); 2]
    );
}

#[test]
fn a_rule_action_reaches_domain_generated_and_argument_default_text() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION myf() RETURNS int LANGUAGE sql AS 'SELECT 7'");
    execute(&mut s, "CREATE FUNCTION plus(x int, y int DEFAULT myf()) RETURNS int LANGUAGE sql AS 'SELECT x + y'");
    execute(&mut s, "CREATE DOMAIN small AS int CHECK (VALUE < myf())");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE TABLE log (a small, g int GENERATED ALWAYS AS (a * 2) STORED, p int DEFAULT plus(1))");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log (a) VALUES (new.a)");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(
        rows(&mut s, "SELECT a::int::text, g::text, p::text FROM log"),
        vec![["1", "2", "8"].map(|v| Datum::Text(v.to_string())).to_vec()]
    );
    let error = s.simple_query("INSERT INTO t VALUES (9)").expect_err("domain check");
    assert_eq!(error.sqlstate.code(), "23514", "{error:?}");
}

#[test]
fn ddl_that_postgres_refuses_is_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let code = |s: &mut pgarbor::Session, sql: &str| s.simple_query(sql).expect_err(sql).sqlstate.code().to_string();
    execute(&mut s, "CREATE TYPE pt AS (x int, y text)");
    execute(&mut s, "CREATE TABLE pts (p pt)");
    execute(&mut s, "CREATE VIEW v1 AS SELECT (p).y AS yy FROM pts");
    execute(&mut s, "CREATE VIEW v2 AS SELECT (p).* FROM pts");
    assert_eq!(code(&mut s, "ALTER TYPE pt DROP ATTRIBUTE y"), "2BP01");
    execute(&mut s, "ALTER TYPE pt DROP ATTRIBUTE y CASCADE");
    assert!(rows(&mut s, "SELECT viewname FROM pg_views WHERE schemaname = 'public'").is_empty());
    assert_eq!(code(&mut s, "CREATE FUNCTION h() RETURNS language_handler LANGUAGE sql AS 'select 1'"), "42P13");
    execute(&mut s, "ALTER LANGUAGE plpgsql RENAME TO pl_renamed");
    assert_eq!(code(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS 'begin return 1; end'"), "42704");
    execute(&mut s, "DO $$ BEGIN NULL; END $$ LANGUAGE pl_renamed");
    execute(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE pl_renamed AS 'begin return 1; end'");
}

#[test]
fn an_update_rule_alone_blocks_on_conflict() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int PRIMARY KEY, v int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1)");
    execute(&mut s, "CREATE RULE r AS ON UPDATE TO t DO INSTEAD NOTHING");
    let sql = "INSERT INTO t VALUES (1, 9) ON CONFLICT (id) DO UPDATE SET v = 9";
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!(error.sqlstate.code(), "0A000");
    assert_eq!(rows(&mut s, "SELECT v FROM t"), vec![vec![Datum::Int4(1)]]);
}

#[test]
fn a_rule_action_may_be_a_table_command() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (a int)");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO src DO ALSO TABLE src");
}

/// `SELECT who, o, nw FROM log ORDER BY n`, one `who:o:nw` per row.
fn logged(s: &mut Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT string_agg(concat_ws(':', who, coalesce(o::text, '-'), coalesce(nw::text, '-')), ' ' ORDER BY n) FROM log")
}

fn text(value: &str) -> Vec<Vec<Datum>> {
    vec![vec![Datum::Text(value.into())]]
}

#[test]
fn also_rules_fire_on_every_view_of_a_chain() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int PRIMARY KEY, b int DEFAULT 7)");
    execute(&mut s, "CREATE TABLE log (n serial, who text, o int, nw int)");
    execute(&mut s, "CREATE VIEW v1 AS SELECT a, b FROM t WHERE a < 100");
    execute(&mut s, "CREATE VIEW v2 AS SELECT b AS y, a AS x FROM v1 WHERE a > 0");
    execute(&mut s, "CREATE VIEW v3 AS SELECT x, y FROM v2");
    for (rule, on, a, b) in [("v1", "v1", "a", "b"), ("v3", "v3", "x", "y"), ("t", "t", "a", "b")] {
        execute(&mut s, &format!("CREATE RULE i AS ON INSERT TO {on} DO ALSO INSERT INTO log (who, nw) VALUES ('{rule}i', new.{a})"));
        execute(&mut s, &format!("CREATE RULE u AS ON UPDATE TO {on} DO ALSO INSERT INTO log (who, o, nw) VALUES ('{rule}u', old.{b}, new.{b})"));
        execute(&mut s, &format!("CREATE RULE d AS ON DELETE TO {on} DO ALSO INSERT INTO log (who, o) VALUES ('{rule}d', old.{a})"));
    }
    let int = Datum::Int4;
    // An INSERT runs before the actions, UPDATE and DELETE after them.
    assert_eq!(rows(&mut s, "INSERT INTO v3 VALUES (1, 10) RETURNING x, y"), vec![vec![int(1), int(10)]]);
    assert_eq!(rows(&mut s, "UPDATE v3 SET y = y + 1 WHERE x = 1 RETURNING x, y"), vec![vec![int(1), int(11)]]);
    // The view in the middle has no rules of its own.
    execute(&mut s, "UPDATE v2 SET y = 0 WHERE x = 1");
    execute(&mut s, "DELETE FROM v3 WHERE x = 1");
    assert_eq!(
        logged(&mut s),
        text("ti:-:1 v1i:-:1 v3i:-:1 v3u:10:11 v1u:10:11 tu:10:11 v1u:11:0 tu:11:0 v3d:1:- v1d:1:- td:1:-")
    );
    // A rule action on a view with rules fires them too, and is stored with the view it names.
    execute(&mut s, "TRUNCATE log");
    execute(&mut s, "CREATE TABLE src (k int)");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO src DO ALSO INSERT INTO v3 VALUES (new.k, new.k * 2)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO src DO ALSO UPDATE v3 SET y = new.k WHERE x = old.k");
    execute(&mut s, "CREATE RULE d AS ON DELETE TO src DO ALSO DELETE FROM v3 WHERE x = old.k");
    execute(&mut s, "INSERT INTO src VALUES (50)");
    execute(&mut s, "UPDATE src SET k = 60 WHERE k = 50");
    assert_eq!(rows(&mut s, "SELECT a, b FROM t"), vec![vec![int(50), int(60)]]);
    execute(&mut s, "INSERT INTO src VALUES (51)");
    execute(&mut s, "DELETE FROM src WHERE k = 51");
    assert_eq!(
        logged(&mut s),
        text("ti:-:50 v1i:-:50 v3i:-:50 v3u:100:60 v1u:100:60 tu:100:60 ti:-:51 v1i:-:51 v3i:-:51 v3d:51:- v1d:51:- td:51:-")
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_get_ruledef(r.oid) FROM pg_rewrite r JOIN pg_class c ON c.oid = ev_class WHERE relname = 'src' AND rulename = 'd'"),
        text("CREATE RULE d AS\n    ON DELETE TO public.src DO  DELETE FROM v3\n  WHERE (v3.x = old.k);")
    );
}

#[test]
fn rules_of_a_view_underneath_replace_the_statement() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int PRIMARY KEY, b int DEFAULT 7)");
    execute(&mut s, "CREATE TABLE log (n serial, who text, o int, nw int)");
    execute(&mut s, "CREATE VIEW w1 AS SELECT a, b FROM t");
    execute(&mut s, "CREATE VIEW w2 AS SELECT a AS x, b AS y FROM w1 WHERE a > 0 WITH CHECK OPTION");
    // The default of the view underneath applies on the way down.
    execute(&mut s, "ALTER VIEW w1 ALTER b SET DEFAULT 11");
    let int = Datum::Int4;
    assert_eq!(rows(&mut s, "INSERT INTO w2 (x) VALUES (20) RETURNING y"), vec![vec![int(11)]]);

    execute(&mut s, "CREATE RULE a AS ON INSERT TO w1 DO ALSO INSERT INTO log (who, nw) VALUES ('w1a', new.b)");
    let error = s.simple_query("INSERT INTO w2 VALUES (-1, 4)").expect_err("check option");
    assert_eq!(error.sqlstate.code(), "44000", "{error:?}");
    assert_eq!(error.message, "new row violates check option for view \"w2\"");
    assert_eq!(rows(&mut s, "INSERT INTO w2 (x) VALUES (9) RETURNING *"), vec![vec![int(9), int(11)]]);
    for (sql, message) in [
        (
            "WITH q AS (INSERT INTO w2 VALUES (21, 1) RETURNING x) SELECT * FROM q",
            "DO ALSO rules are not supported for data-modifying statements in WITH",
        ),
        (
            "WITH q AS (SELECT 30 AS k) INSERT INTO w2 SELECT k, k FROM q",
            "WITH cannot be used in a query that is rewritten by rules into multiple queries",
        ),
        ("COPY (INSERT INTO w2 VALUES (41, 1) RETURNING x) TO STDOUT", "DO ALSO rules are not supported for COPY"),
        (
            "MERGE INTO w2 USING (VALUES (9)) z(q) ON x = q WHEN MATCHED THEN UPDATE SET y = 9",
            "cannot execute MERGE on relation \"w1\"",
        ),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.as_str()), ("0A000", message), "{sql}");
    }
    execute(&mut s, "PREPARE p(int) AS INSERT INTO w2 VALUES ($1, $1)");
    execute(&mut s, "EXECUTE p(42)");
    assert_eq!(logged(&mut s), text("w1a:-:11 w1a:-:42"));
    execute(&mut s, "DROP RULE a ON w1");

    // An unconditional INSTEAD rule underneath takes the statement; the check option above is not applied.
    execute(&mut s, "TRUNCATE log");
    execute(&mut s, "CREATE RULE i AS ON INSERT TO w1 DO INSTEAD INSERT INTO log (who, nw) VALUES ('w1i', new.b) RETURNING o, nw");
    execute(&mut s, "CREATE RULE a AS ON INSERT TO w2 DO ALSO INSERT INTO log (who, nw) VALUES ('w2a', new.y)");
    assert_eq!(rows(&mut s, "INSERT INTO w2 (x) VALUES (2) RETURNING x, y"), vec![vec![Datum::Null, int(11)]]);
    execute(&mut s, "INSERT INTO w2 VALUES (-5, 1)");
    assert_eq!(logged(&mut s), text("w1i:-:11 w2a:-:- w1i:-:1 w2a:-:1"));
    execute(&mut s, "DROP RULE i ON w1");
    execute(&mut s, "CREATE RULE c AS ON INSERT TO w1 WHERE new.a > 5 DO INSTEAD NOTHING");
    let error = s.simple_query("INSERT INTO w2 VALUES (3, 3)").expect_err("conditional rule");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("55000", "cannot insert into view \"w1\""));
    assert_eq!(rows(&mut s, "SELECT string_agg(a::text, ',' ORDER BY a) FROM t"), text("9,20,42"));
}

#[test]
fn rules_read_the_values_of_a_multiple_column_assignment() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m (a int, b int)");
    execute(&mut s, "CREATE VIEW mv AS SELECT a, b FROM m");
    execute(&mut s, "CREATE TABLE ml (x int, y int)");
    execute(&mut s, "INSERT INTO m VALUES (1, 2)");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO mv DO ALSO INSERT INTO ml VALUES (new.a, new.b)");
    execute(&mut s, "UPDATE mv SET (a, b) = (3, 4)");
    execute(&mut s, "UPDATE mv SET (a, b) = ROW(5, 6)");
    let message = "NEW variables in ON UPDATE rules cannot reference columns that are part of a multiple assignment in the subject UPDATE command";
    let error = s.simple_query("UPDATE mv SET (a, b) = (SELECT 7, 8)").expect_err("NEW of a sub-SELECT");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("0A000", message));
    // A rule that reads only OLD does not mind.
    execute(&mut s, "DROP RULE u ON mv");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO mv DO ALSO INSERT INTO ml (x) VALUES (old.a)");
    execute(&mut s, "UPDATE mv SET (a, b) = (SELECT 7, 8)");
    let int = Datum::Int4;
    assert_eq!(
        rows(&mut s, "SELECT x, y FROM ml ORDER BY x, y"),
        vec![vec![int(3), int(4)], vec![int(5), int(6)], vec![int(5), Datum::Null]]
    );
    assert_eq!(rows(&mut s, "SELECT a, b FROM m"), vec![vec![int(7), int(8)]]);
    execute(&mut s, "CREATE RULE c AS ON UPDATE TO m WHERE new.a > 8 DO INSTEAD NOTHING");
    let error = s.simple_query("UPDATE m SET (a, b) = (SELECT 9, 9)").expect_err("NEW in a condition");
    assert_eq!((error.sqlstate.code(), error.message.as_str()), ("0A000", message));
    execute(&mut s, "UPDATE m SET (a, b) = (9, 9)");
    assert_eq!(rows(&mut s, "SELECT a, b FROM m"), vec![vec![int(7), int(8)]]);
}

#[test]
fn update_to_default_through_a_view_uses_the_default_of_the_view() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE g (a int, b int DEFAULT 7, c int GENERATED ALWAYS AS (a * 2) STORED)");
    execute(&mut s, "CREATE VIEW g1 AS SELECT * FROM g");
    let int = Datum::Int4;
    assert_eq!(rows(&mut s, "INSERT INTO g1 (a) VALUES (1) RETURNING b"), vec![vec![int(7)]]);
    assert_eq!(rows(&mut s, "UPDATE g1 SET b = DEFAULT RETURNING b"), vec![vec![Datum::Null]]);
    execute(&mut s, "ALTER VIEW g1 ALTER b SET DEFAULT 11");
    assert_eq!(rows(&mut s, "UPDATE g1 SET (b, a) = (DEFAULT, 5) RETURNING a, b"), vec![vec![int(5), int(11)]]);
    let error = s.simple_query("UPDATE g1 SET c = DEFAULT").expect_err("generated column");
    assert_eq!(error.message, "column \"c\" can only be updated to DEFAULT");
}

#[test]
fn explain_shows_every_query_the_rules_produce() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "CREATE TABLE l (x int)");
    execute(&mut s, "CREATE VIEW v AS SELECT a, b FROM t");
    execute(&mut s, "CREATE RULE u AS ON UPDATE TO v DO ALSO INSERT INTO l VALUES (old.a)");
    execute(&mut s, "INSERT INTO v VALUES (1, 1), (2, 2)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) UPDATE v SET b = 3 WHERE a = 1");
    let line = |value: &str| vec![Datum::Text(value.into())];
    let at = |value: &str| plan.iter().position(|row| *row == line(value));
    assert_eq!(at("Insert on l"), Some(0), "{plan:?}");
    // A blank line separates the plans; the update runs after the action.
    let after = at("").and_then(|i| plan.get(i + 1));
    assert!(format!("{after:?}").contains("Update on t"), "{plan:?}");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM l"), rows(&mut s, "SELECT 0::bigint"));
    rows(&mut s, "EXPLAIN (ANALYZE, COSTS OFF) UPDATE v SET b = 3 WHERE a = 1");
    assert_eq!(rows(&mut s, "SELECT x FROM l"), vec![vec![Datum::Int4(1)]]);
    assert_eq!(rows(&mut s, "SELECT b FROM t WHERE a = 1"), vec![vec![Datum::Int4(3)]]);
    execute(&mut s, "CREATE RULE n AS ON INSERT TO l DO INSTEAD NOTHING");
    assert_eq!(rows(&mut s, "EXPLAIN INSERT INTO l VALUES (1)"), vec![line("Query rewrites to nothing")]);
}


#[test]
fn pretty_rule_text_qualifies_a_shadowed_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE SCHEMA s1",
        "CREATE SCHEMA s2",
        "CREATE TABLE s1.t (a int)",
        "CREATE TABLE s2.t (a int)",
        "CREATE RULE r AS ON INSERT TO s2.t DO INSTEAD NOTHING",
        "SET search_path = s1, s2",
    ] {
        execute(&mut s, sql);
    }
    let def = rows(&mut s, "SELECT pg_get_ruledef(oid, true) FROM pg_rewrite WHERE rulename = 'r'");
    let Datum::Text(def) = &def[0][0] else { panic!("expected text: {def:?}") };
    assert!(def.contains("ON INSERT TO s2.t"), "{def}");
}

#[test]
fn a_rule_action_may_use_the_whole_old_or_new_row() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b text)");
    execute(&mut s, "CREATE TABLE lg (x text)");
    execute(&mut s, "CREATE RULE r AS ON UPDATE TO t WHERE old.* IS DISTINCT FROM new.* DO ALSO INSERT INTO lg VALUES (old::text || new::text)");
    let def = rows(&mut s, "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r'");
    let Some(Datum::Text(def)) = def.first().and_then(|r| r.first()) else { panic!("no definition") };
    assert!(def.contains("WHERE (old.* IS DISTINCT FROM new.*)"), "{def}");
    assert!(def.contains("VALUES (((old.*)::text || (new.*)::text));"), "{def}");
}

#[test]
fn search_and_cycle_work_in_a_view_and_with_a_wildcard_self_reference() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE VIEW v AS WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT t.n + 1 FROM t WHERE n < 3) \
         SEARCH DEPTH FIRST BY n SET seq CYCLE n SET looped USING path SELECT n, looped FROM t",
    );
    assert_eq!(rows(&mut s, "SELECT n FROM v ORDER BY n").len(), 3);
    let def = rows(&mut s, "SELECT pg_get_viewdef('v')");
    let Some(Datum::Text(def)) = def.first().and_then(|r| r.first()) else { panic!("no definition") };
    assert!(def.contains("SEARCH DEPTH FIRST BY n SET seq CYCLE n SET looped USING path"), "{def}");
    assert_eq!(
        rows(
            &mut s,
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT t.* FROM t WHERE n < 1) \
             SEARCH BREADTH FIRST BY n SET seq SELECT n FROM t",
        )
        .len(),
        1
    );
}

#[test]
fn a_view_keeps_the_cycle_mark_values_of_their_common_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE VIEW v AS WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT t.n + 1 FROM t WHERE n < 3) \
         CYCLE n SET looped TO 1 DEFAULT 2.5 USING path SELECT looped::text FROM t",
    );
    assert_eq!(rows(&mut s, "SELECT * FROM v"), vec![vec![Datum::Text("2.5".into())]; 3]);
    let def = rows(&mut s, "SELECT pg_get_viewdef('v')");
    let Some(Datum::Text(def)) = def.first().and_then(|r| r.first()) else { panic!("no definition") };
    assert!(def.contains("CYCLE n SET looped TO 1 DEFAULT 2.5 USING path"), "{def}");
}

#[test]
fn a_case_nested_in_an_expression_breaks_its_lines_in_a_view_definition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE VIEW c AS SELECT coalesce(CASE WHEN 1 > 0 THEN 1 END, 2) AS x");
    let def = rows(&mut s, "SELECT pg_get_viewdef('c', true)");
    let Some(Datum::Text(def)) = def.first().and_then(|r| r.first()) else { panic!("no definition") };
    assert!(def.contains("CASE\n") && def.contains("END, 2) AS x"), "{def}");
}

#[test]
fn a_rule_keeps_returning_aliases_that_nothing_reads() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE VIEW v AS SELECT a FROM t");
    execute(&mut s, "CREATE RULE r AS ON INSERT TO v DO INSTEAD INSERT INTO t VALUES (new.a) RETURNING WITH (OLD AS o, NEW AS n) a");
    let def = rows(&mut s, "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r'");
    let Some(Datum::Text(def)) = def.first().and_then(|r| r.first()) else { panic!("no definition") };
    assert!(def.contains("WITH (OLD AS o, NEW AS n)"), "{def}");
}

#[test]
fn backslash_quote_off_refuses_an_escaped_quote() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET backslash_quote = off");
    let e = s.simple_query("SELECT E'a\\'b'").unwrap_err();
    assert_eq!(e.message, "unsafe use of \\' in a string literal");
}

#[test]
fn a_schema_qualified_call_in_from_is_not_the_special_form() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SCHEMA s");
    execute(&mut s, "CREATE FUNCTION s.substring(text, int) RETURNS text LANGUAGE sql AS $$ SELECT 'mine' $$");
    assert_eq!(rows(&mut s, "SELECT * FROM s.substring('abc', 2)"), [[Datum::Text("mine".into())]]);
}

#[test]
fn explain_of_a_catalog_update_runs_in_a_read_only_transaction() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN READ ONLY");
    assert_eq!(rows(&mut s, "EXPLAIN (COSTS OFF) UPDATE pg_collation SET collversion = NULL").len(), 2);
    execute(&mut s, "ROLLBACK");
}

/// Results from PostgreSQL 18.6.
#[test]
fn backslash_quote_off_covers_every_continuation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET backslash_quote = off");
    let e = s.simple_query("SELECT E'a'\n'\\''").unwrap_err();
    assert_eq!((e.message.as_str(), e.position), ("unsafe use of \\' in a string literal", Some(8)));
}

#[test]
fn a_schema_with_a_moved_builtin_operator_class_is_not_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SCHEMA s");
    execute(&mut s, "ALTER OPERATOR CLASS pg_catalog.int4_ops USING btree SET SCHEMA s");
    execute(&mut s, "ALTER OPERATOR FAMILY pg_catalog.integer_ops USING btree SET SCHEMA s");
    for sql in ["DROP SCHEMA s", "DROP SCHEMA s CASCADE"] {
        let e = s.simple_query(sql).unwrap_err();
        assert_eq!(
            (e.sqlstate.code(), e.message.as_str()),
            ("2BP01", "cannot drop operator class s.int4_ops for access method btree because it is required by the database system")
        );
    }
}

#[test]
fn a_wildcard_self_reference_uses_its_column_aliases() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let sql = "WITH RECURSIVE t(n, m) AS (SELECT 1, 2 UNION ALL SELECT r.* FROM t AS r(n, renamed) WHERE n < 0) \
               SEARCH DEPTH FIRST BY n SET seq SELECT n, m FROM t";
    assert_eq!(rows(&mut s, sql), [[Datum::Int4(1), Datum::Int4(2)]]);
}

/// Results from PostgreSQL 18.6.
#[test]
fn continued_escape_strings_are_decoded_as_one() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let text = Datum::Text("é".into());
    assert_eq!(rows(&mut s, "SELECT E'\\xC3'\n'\\xA9', E'\\303'\n''\n'\\251'"), [[text.clone(), text]]);
    let e = s.simple_query("SELECT E'\\xC3'\n'x'").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.position), ("22021", None));
    // Text after the literal is not part of it.
    let a = Datum::Text("aA".into());
    assert_eq!(rows(&mut s, "SELECT E'a'\n'\\x41', 1"), [[a, Datum::Int4(1)]]);
}

/// PostgreSQL 18.6: a view reads the columns of a sequence, so the sequence is not dropped under it.
#[test]
fn a_sequence_read_by_a_view_is_dropped_only_with_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE seq");
    execute(&mut s, "CREATE VIEW v1 AS SELECT * FROM seq");
    execute(&mut s, "CREATE VIEW v2 AS SELECT last_value FROM seq");
    let e = s.simple_query("DROP SEQUENCE seq").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("2BP01", "cannot drop sequence seq because other objects depend on it"));
    assert_eq!(e.detail.as_deref(), Some("view v1 depends on sequence seq\nview v2 depends on sequence seq"));
    execute(&mut s, "DROP SEQUENCE seq CASCADE");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_class WHERE relname IN ('v1', 'v2')"), [[Datum::Int8(0)]]);
}

/// What a materialized view's query reads belongs to its rule, its access method to the view itself.
#[test]
fn a_materialized_view_depends_on_its_access_method_itself() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ACCESS METHOD heap2 TYPE TABLE HANDLER heap_tableam_handler");
    execute(&mut s, "CREATE TABLE base (a int)");
    execute(&mut s, "CREATE MATERIALIZED VIEW mv USING heap2 AS SELECT a FROM base");
    let dependents = "SELECT string_agg(pg_describe_object(classid, objid, objsubid), ', ') FROM pg_depend WHERE deptype = 'n' AND ";
    let mut of = |on: &str| support::seen(&mut s, &format!("{dependents}{on}"));
    assert_eq!(of("refclassid = 'pg_am'::regclass"), "materialized view mv");
    assert_eq!(of("refobjid = 'base'::regclass"), "rule _RETURN on materialized view mv");
}
