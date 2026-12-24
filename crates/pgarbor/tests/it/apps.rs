//! What applications and their tools send. Expected values are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The primary key lookup of JDBC's `DatabaseMetaData.getPrimaryKeys`.
#[test]
fn polymorphic_output_columns_of_a_builtin_have_the_argument_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int PRIMARY KEY, a text)");
    let found = rows(&mut s, "SELECT r.a_attnum, (r.keys).n FROM (SELECT information_schema._pg_expandarray(i.indkey) AS keys, a.attnum AS a_attnum \
        FROM pg_attribute a JOIN pg_index i ON a.attrelid = i.indrelid WHERE i.indrelid = 'b'::regclass) r WHERE r.a_attnum = (r.keys).x");
    assert_eq!(found, [[Datum::Int2(1), Datum::Int4(1)]]);
    let types = rows(&mut s, "SELECT pg_typeof(x)::text FROM information_schema._pg_expandarray(ARRAY['a'])");
    assert_eq!(types, [[Datum::Text("text".into())]]);
}

#[test]
fn a_loop_over_no_statements_can_be_stopped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET statement_timeout = '100ms'");
    for sql in ["DO $$ BEGIN LOOP END LOOP; END $$", "DO $$ BEGIN WHILE true LOOP END LOOP; END $$"] {
        assert_eq!(s.simple_query(sql).unwrap_err().message, "canceling statement due to statement timeout", "{sql}");
    }
}

/// psycopg's server-side cursors: DECLARE, then the protocol's Describe of the portal by name.
#[test]
fn a_declared_cursor_is_a_portal_of_the_protocol() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT 1 AS a, 'x'::text AS b");
    let described = s.describe_portal("c").unwrap().unwrap();
    assert_eq!(described.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    s.close_portal("c").unwrap();
    assert_eq!(s.describe_portal("c").unwrap_err().message, "portal \"c\" does not exist");
}

#[test]
fn on_conflict_follows_a_query_with_only_a_select_list() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (id int PRIMARY KEY, v text)");
    for sql in [
        "INSERT INTO p(id) SELECT 1 ON CONFLICT (id) DO NOTHING",
        "INSERT INTO p(id) SELECT DISTINCT 2 ON CONFLICT DO NOTHING",
        "INSERT INTO p(id) SELECT 1 UNION SELECT 3 ON CONFLICT DO NOTHING",
        "INSERT INTO p SELECT 1, 'u' ON CONFLICT (id) DO UPDATE SET v = excluded.v",
    ] {
        execute(&mut s, sql);
    }
    let found = rows(&mut s, "SELECT id, v FROM p ORDER BY id");
    assert_eq!(found, [[Datum::Int4(1), Datum::Text("u".into())], [Datum::Int4(2), Datum::Null], [Datum::Int4(3), Datum::Null]]);
}

#[test]
fn a_function_puts_a_setting_back_to_its_default() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION f() RETURNS text LANGUAGE plpgsql AS $$ DECLARE a text; BEGIN SET work_mem = '2MB'; \
         SET work_mem TO DEFAULT; a := current_setting('work_mem'); SET LOCAL search_path = x; RESET search_path; \
         RETURN a || ' ' || current_setting('search_path'); END $$",
    );
    assert_eq!(rows(&mut s, "SELECT f()"), [[Datum::Text("4MB \"$user\", public".into())]]);
}

/// Tools join the catalogs; the inner side is searched once for every outer row.
#[test]
fn a_catalog_searched_again_gives_each_search_its_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for table in 1..=20 {
        execute(&mut s, &format!("CREATE TABLE k{table} (id int PRIMARY KEY, a int, b text)"));
    }
    for setting in ["on", "off"] {
        execute(&mut s, &format!("SET enable_hashjoin = {setting}"));
        execute(&mut s, &format!("SET enable_mergejoin = {setting}"));
        let found = rows(
            &mut s,
            "SELECT c.relname, x.n FROM pg_class c, LATERAL (SELECT count(*) AS n FROM pg_attribute a \
             WHERE a.attrelid = c.oid AND a.attnum > 0) x WHERE c.relname ~ '^k[0-9]+$'",
        );
        assert_eq!(found.len(), 20);
        assert!(found.iter().all(|r| r[1] == Datum::Int8(3)), "{found:?}");
    }
}
