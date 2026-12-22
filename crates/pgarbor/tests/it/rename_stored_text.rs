//! A column rename reaches the text of stored expressions and view queries.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn renamed() -> (Database, pgarbor::Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b text CONSTRAINT b_set CHECK (b <> ''))");
    execute(&mut s, "CREATE VIEW v AS SELECT a, b AS b FROM t");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN b TO bb");
    (db, s)
}

#[test]
fn column_rename_rewrites_view_text() {
    let (_db, mut s) = renamed();
    assert_eq!(
        rows(&mut s, "SELECT pg_get_viewdef('v')"),
        [[Datum::Text(" SELECT a,\n    bb AS b\n   FROM t;".into())]]
    );
}

#[test]
fn column_rename_rewrites_check_constraint() {
    let (_db, mut s) = renamed();
    execute(&mut s, "INSERT INTO t VALUES (1, 'x')");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'b_set'"),
        [[Datum::Text("CHECK ((bb <> ''::text))".into())]]
    );
}

#[test]
fn column_rename_rewrites_every_stored_expression() {
    let (_db, mut s) = {
        let db = Database::in_memory().expect("create");
        let s = session(&db, "main");
        (db, s)
    };
    execute(&mut s, "CREATE TABLE u(k text)");
    execute(&mut s, "CREATE TABLE t(a int, g int GENERATED ALWAYS AS (a * 2) STORED, b text DEFAULT 'b', CHECK (a > 0))");
    execute(&mut s, "CREATE INDEX t_expr ON t((a + 1)) WHERE a > 1");
    execute(&mut s, "CREATE POLICY p ON t USING (a > 0 AND b IN (SELECT u.k FROM u)) WITH CHECK (a < 100)");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN a TO aa");
    execute(&mut s, "INSERT INTO t(aa) VALUES (2)");
    assert_eq!(rows(&mut s, "SELECT aa, g, b FROM t"), [[Datum::Int4(2), Datum::Int4(4), Datum::Text("b".into())]]);
    assert_eq!(
        rows(&mut s, "SELECT pg_get_indexdef('t_expr'::regclass)"),
        [[Datum::Text("CREATE INDEX t_expr ON public.t USING btree (((aa + 1))) WHERE (aa > 1)".into())]]
    );
    assert_eq!(
        rows(&mut s, "SELECT with_check FROM pg_policies WHERE policyname = 'p'"),
        [[Datum::Text("(aa < 100)".into())]]
    );
    let using = rows(&mut s, "SELECT qual FROM pg_policies WHERE policyname = 'p'");
    assert!(matches!(&using[0][0], Datum::Text(q) if q.contains("(aa > 0)") && q.contains("u.k")), "{using:?}");
}

#[test]
fn policy_sublink_rewrite_survives_from_inside_the_table_name() {
    let (_db, mut s) = renamed();
    execute(&mut s, "CREATE TABLE \"a FROM b\"(id int)");
    execute(&mut s, "CREATE TABLE other(k int)");
    execute(&mut s, "CREATE POLICY p ON \"a FROM b\" USING (id > 0 AND EXISTS (SELECT 1 FROM other WHERE other.k = \"a FROM b\".id))");
    execute(&mut s, "ALTER TABLE other RENAME TO other2");
    let qual = rows(&mut s, "SELECT qual FROM pg_policies WHERE policyname = 'p'");
    let Datum::Text(qual) = &qual[0][0] else { panic!("expected policy text") };
    assert!(qual.contains("other2") && qual.contains("id > 0"), "{qual}");
    assert!(!qual.contains("FROM \"a"), "{qual}");
    execute(&mut s, "INSERT INTO \"a FROM b\" VALUES (1)");
}

#[test]
fn domain_check_survives_a_function_rename() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION pos(int) RETURNS bool LANGUAGE sql AS 'SELECT $1 > 0'");
    execute(&mut s, "CREATE DOMAIN d AS int CHECK (pos(VALUE))");
    execute(&mut s, "ALTER FUNCTION pos(int) RENAME TO positive");
    execute(&mut s, "CREATE TABLE t(a d)");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'd_check'"),
        [[Datum::Text("CHECK (positive(VALUE))".into())]]
    );
}

#[test]
fn column_rename_keeps_create_table_check_usable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int CHECK (a > 0), b int, CHECK (a < b))");
    execute(&mut s, "ALTER TABLE t RENAME a TO x");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    let error = s.simple_query("INSERT INTO t VALUES (-1, 2)").expect_err("check violation");
    assert_eq!(error.sqlstate.code(), "23514");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass ORDER BY conname"),
        [[Datum::Text("CHECK ((x > 0))".into())], [Datum::Text("CHECK ((x < b))".into())]]
    );
}

#[test]
fn column_rename_keeps_create_table_partition_key_usable() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int) PARTITION BY RANGE ((a + 1))");
    execute(&mut s, "CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (10)");
    execute(&mut s, "ALTER TABLE t RENAME a TO x");
    assert_eq!(rows(&mut s, "SELECT pg_get_partkeydef('t'::regclass)"), [[Datum::Text("RANGE (((x + 1)))".into())]]);
    execute(&mut s, "INSERT INTO t VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT x FROM t1"), [[Datum::Int4(1)]]);
}

#[test]
fn partition_key_columns_cannot_be_dropped_or_retyped() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int, b int, c int) PARTITION BY RANGE (c, (a + 1))");
    for column in ["a", "c"] {
        for (verb, action) in [("drop", "DROP COLUMN"), ("alter", "ALTER COLUMN")] {
            let tail = if verb == "drop" { "CASCADE" } else { "TYPE bigint" };
            let sql = format!("ALTER TABLE t {action} {column} {tail}");
            let error = s.simple_query(&sql).expect_err("partition key column");
            assert_eq!(error.sqlstate.code(), "42P16");
            assert_eq!(
                error.message,
                format!("cannot {verb} column \"{column}\" because it is part of the partition key of relation \"t\"")
            );
        }
    }
    execute(&mut s, "ALTER TABLE t DROP COLUMN b");
}

#[test]
fn column_rename_respects_parents_outside_the_renamed_tree() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int)");
    execute(&mut s, "CREATE TABLE q(a int)");
    execute(&mut s, "CREATE TABLE c() INHERITS (p, q)");
    for (sql, message) in [
        ("ALTER TABLE p RENAME a TO b", "cannot rename inherited column \"a\""),
        ("ALTER TABLE ONLY p RENAME a TO b", "inherited column \"a\" must be renamed in child tables too"),
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42P16", message));
    }
    execute(&mut s, "SELECT a FROM p UNION ALL SELECT a FROM c");
    // A diamond whose parents are all in the tree renames as a whole.
    execute(&mut s, "CREATE TABLE g(a int)");
    execute(&mut s, "CREATE TABLE h() INHERITS (g)");
    execute(&mut s, "CREATE TABLE i() INHERITS (g)");
    execute(&mut s, "CREATE TABLE j() INHERITS (h, i)");
    execute(&mut s, "ALTER TABLE g RENAME a TO b");
    execute(&mut s, "SELECT b FROM h UNION ALL SELECT b FROM i UNION ALL SELECT b FROM j");
}

#[test]
fn indexdef_qualifies_an_operator_class_hidden_by_an_earlier_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for schema in ["s1", "s2"] {
        execute(&mut s, &format!("CREATE SCHEMA {schema}"));
        execute(
            &mut s,
            &format!(
                "CREATE OPERATOR CLASS {schema}.my_ops FOR TYPE int4 USING btree AS OPERATOR 1 <, OPERATOR 2 <=, \
                 OPERATOR 3 =, OPERATOR 4 >=, OPERATOR 5 >, FUNCTION 1 btint4cmp(int4, int4)"
            ),
        );
    }
    execute(&mut s, "SET search_path = s1, s2");
    execute(&mut s, "CREATE TABLE t(a int)");
    for (index, schema, printed) in [("i1", "s1", "my_ops"), ("i2", "s2", "s2.my_ops")] {
        execute(&mut s, &format!("CREATE INDEX {index} ON t(a {schema}.my_ops)"));
        assert_eq!(
            rows(&mut s, &format!("SELECT pg_get_indexdef('{index}'::regclass)")),
            [[Datum::Text(format!("CREATE INDEX {index} ON s1.t USING btree (a {printed})"))]]
        );
    }
}
