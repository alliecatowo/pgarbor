//! Catalog details PostgreSQL's own pg_dump and pg_restore depend on. Expected values were
//! observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(values: &[&str]) -> Vec<Vec<Datum>> {
    values.iter().map(|v| vec![Datum::Text((*v).into())]).collect()
}

#[test]
fn a_view_records_what_it_names_on_its_return_rule() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (k int PRIMARY KEY, v text)");
    execute(&mut s, "CREATE VIEW w AS SELECT k, v FROM t GROUP BY k");
    let q = "SELECT classid::regclass::text || ' ' || refclassid::regclass::text || ' ' || deptype::text FROM pg_depend \
             WHERE objid = 'w'::regclass AND refclassid <> 'pg_namespace'::regclass GROUP BY 1 ORDER BY 1";
    assert_eq!(rows(&mut s, q), text(&["pg_rewrite pg_class i", "pg_rewrite pg_class n", "pg_rewrite pg_constraint n"]));
}

#[test]
fn partition_bounds_quote_all_but_integer_numeric_and_boolean() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (a int2, b int8, c numeric, d int4, e bool) PARTITION BY RANGE (a, b, c, d, e)");
    execute(&mut s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (1, 2, 3.5, 4, false) TO (2, 3, 4, 5, true)");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'p1'"),
        text(&["FOR VALUES FROM ('1', '2', 3.5, 4, false) TO ('2', '3', 4, 5, true)"])
    );
}

#[test]
fn identity_options_choose_the_sequence_persistence() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE UNLOGGED TABLE t (a int GENERATED ALWAYS AS IDENTITY (LOGGED), b int)");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN b SET NOT NULL, ALTER COLUMN b ADD GENERATED ALWAYS AS IDENTITY (UNLOGGED)");
    let q = "SELECT relname || ' ' || relpersistence::text FROM pg_class WHERE relkind = 'S' ORDER BY 1";
    assert_eq!(rows(&mut s, q), text(&["t_a_seq p", "t_b_seq u"]));
}

#[test]
fn a_foreign_key_added_over_two_partition_levels_is_validated_in_the_leaves() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE pk (a int PRIMARY KEY)",
        "CREATE TABLE fk (a int) PARTITION BY RANGE (a)",
        "CREATE TABLE fk1 PARTITION OF fk FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (a)",
        "CREATE TABLE fk11 PARTITION OF fk1 FOR VALUES FROM (0) TO (10)",
        "INSERT INTO pk VALUES (1)",
        "INSERT INTO fk VALUES (1)",
        "ALTER TABLE fk ADD FOREIGN KEY (a) REFERENCES pk",
    ] {
        execute(&mut s, sql);
    }
    assert!(s.simple_query("INSERT INTO fk VALUES (2)").is_err());
}

#[test]
fn rule_and_domain_texts_as_pg_dump_writes_them() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int)");
    execute(&mut s, "CREATE RULE n AS ON DELETE TO r DO NOTIFY gone");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'n'"),
        text(&["CREATE RULE n AS\n    ON DELETE TO public.r DO\n NOTIFY gone;"])
    );
    execute(&mut s, "CREATE DOMAIN pair AS int[] CHECK (VALUE[1] < VALUE[2])");
    assert_eq!(
        rows(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'pair_check'"),
        text(&["CHECK (((VALUE)[1] < (VALUE)[2]))"])
    );
}

#[test]
fn template1_takes_connections_and_new_databases_copy_it() {
    let db = Database::in_memory().expect("create");
    let connect = |name: &str| {
        let options = pgarbor::SessionOptions { database: name.to_string(), ..Default::default() };
        db.session("main", options).expect("connect")
    };
    let mut t = connect("template1");
    assert_eq!(rows(&mut t, "SELECT current_database()::text"), text(&["template1"]));
    execute(&mut t, "CREATE TABLE seed (a text)");
    execute(&mut t, "INSERT INTO seed VALUES ('x')");
    drop(t);
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE made");
    execute(&mut s, "CREATE DATABASE bare TEMPLATE template0");
    assert_eq!(rows(&mut connect("made"), "SELECT a FROM seed"), text(&["x"]));
    assert_eq!(rows(&mut connect("bare"), "SELECT count(*)::text FROM pg_class WHERE relname = 'seed'"), text(&["0"]));
}
