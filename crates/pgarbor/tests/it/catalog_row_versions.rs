//! `xmin`, `cmin`, `xmax`, `cmax` and `ctid` of system catalogs and sequences. Expected values were taken
//! from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The single text value of a query.
fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).as_slice() {
        [row] => match row.as_slice() {
            [Datum::Text(t)] => t.clone(),
            other => panic!("{sql}: {other:?}"),
        },
        other => panic!("{sql}: {} rows", other.len()),
    }
}

const CATALOG_ROWS: [(&str, &str); 5] = [
    ("class", "pg_class WHERE oid = 'cv'::regclass"),
    ("a", "pg_attribute WHERE attrelid = 'cv'::regclass AND attnum = 1"),
    ("b", "pg_attribute WHERE attrelid = 'cv'::regclass AND attnum = 2"),
    ("default", "pg_attrdef WHERE adrelid = 'cv'::regclass"),
    ("type", "pg_type WHERE typname = 'cv'"),
];

fn writers(s: &mut Session) -> Vec<Option<String>> {
    let read = |(_, from): &(&str, &str)| match rows(s, &format!("SELECT xmin::text FROM {from}")).pop() {
        Some(row) => match row.into_iter().next() {
            Some(Datum::Text(t)) => Some(t),
            other => panic!("{from}: {other:?}"),
        },
        None => None,
    };
    CATALOG_ROWS.iter().map(read).collect()
}

#[test]
fn each_catalog_row_shows_who_changed_it_last() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE TABLE cv (a int, b int DEFAULT 1)");
    let creator = text(&mut s, "SELECT txid_current()::text");
    execute(&mut s, "COMMIT");
    let mut before = writers(&mut s);
    assert!(before.iter().all(|x| x.as_ref() == Some(&creator)), "{before:?} {creator}");
    for (sql, changed) in [
        ("ALTER TABLE cv ADD COLUMN c int", "class"),
        ("ALTER TABLE cv ALTER COLUMN b SET DEFAULT 2", "b default"),
        ("ALTER TABLE cv ALTER COLUMN a SET NOT NULL", "a"),
        ("ALTER TABLE cv ALTER COLUMN a SET STATISTICS 10", "a"),
        ("CREATE INDEX ON cv (a)", ""),
        ("CREATE POLICY p ON cv", ""),
        ("ALTER TABLE cv ENABLE ROW LEVEL SECURITY", "class"),
        ("COMMENT ON TABLE cv IS 'x'", ""),
        ("GRANT SELECT ON cv TO public", "class"),
        ("GRANT SELECT (a) ON cv TO public", "a"),
        ("ALTER TABLE cv SET (fillfactor = 50)", "class"),
        ("ANALYZE cv", ""),
        ("CREATE SEQUENCE s1 OWNED BY cv.a", ""),
        ("ALTER TABLE cv DROP COLUMN c", ""),
        ("ALTER TABLE cv ALTER COLUMN b DROP DEFAULT", "b default"),
    ] {
        execute(&mut s, sql);
        let after = writers(&mut s);
        let moved: Vec<_> =
            CATALOG_ROWS.iter().zip(before.iter().zip(&after)).filter(|(_, (b, a))| b != a).map(|((k, _), _)| *k).collect();
        assert_eq!(moved.join(" "), changed, "{sql}");
        before = after;
    }
}

#[test]
fn commands_rollback_and_compiled_in_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let of_class = "SELECT xmin::text || ' ' || xmax::text FROM pg_class WHERE relname = 'pg_class'";
    assert_eq!(text(&mut s, of_class), "1 0");
    execute(&mut s, "BEGIN");
    execute(&mut s, "CREATE SCHEMA s1");
    execute(&mut s, "CREATE SCHEMA s2");
    let ordered = "SELECT (a.xmin = b.xmin AND a.xmin::text = txid_current()::text AND \
                   a.cmin::text::int < b.cmin::text::int AND b.cmin = b.cmax)::text \
                   FROM pg_namespace a, pg_namespace b WHERE a.nspname = 's1' AND b.nspname = 's2'";
    assert_eq!(text(&mut s, ordered), "true");
    execute(&mut s, "COMMIT");
    let writer = "SELECT xmin::text FROM pg_namespace WHERE nspname = 's1'";
    let before = text(&mut s, writer);
    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER SCHEMA s1 OWNER TO CURRENT_USER");
    execute(&mut s, "ROLLBACK");
    assert_eq!(text(&mut s, writer), before);
    execute(&mut s, "COMMENT ON SCHEMA s1 IS 'x'");
    let comment = "SELECT (d.xmin::text::int > n.xmin::text::int)::text FROM pg_description d, pg_namespace n \
                   WHERE d.objoid = n.oid AND n.nspname = 's1'";
    assert_eq!(text(&mut s, comment), "true");
}

#[test]
fn every_catalog_has_positions_and_writers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE TABLE p (a int PRIMARY KEY, m mood DEFAULT 'ok', CHECK (a > 0)) PARTITION BY RANGE (a)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "CREATE VIEW v AS SELECT a FROM p",
        "CREATE RULE r AS ON DELETE TO v DO INSTEAD NOTHING",
        "CREATE POLICY pol ON p",
        "COMMENT ON TABLE p IS 'c'",
        "CREATE ROLE r1",
        "ALTER ROLE r1 SET work_mem = '1MB'",
        "INSERT INTO p VALUES (1)",
        "ANALYZE p1",
    ] {
        execute(&mut s, sql);
    }
    // Catalogs PGArbor does not serve, and large objects, answer 0A000.
    let names = rows(&mut s, "SELECT relname::text FROM pg_class WHERE relnamespace = 11 AND relkind = 'r'");
    for name in names.into_iter().flatten() {
        let Datum::Text(name) = name else { panic!("{name:?}") };
        let sql = format!(
            "SELECT (count(*) = count(DISTINCT ctid) AND bool_and(xmin::text::bigint > 0) IS NOT FALSE)::text FROM {name}"
        );
        match s.simple_query(&sql) {
            Ok(_) => assert_eq!(text(&mut s, &sql), "true", "{name}"),
            Err(e) => assert_eq!(e.sqlstate.code(), "0A000", "{name}: {}", e.message),
        }
    }
    let by_position = "SELECT count(*)::text FROM pg_class a JOIN pg_class b ON a.ctid = b.ctid WHERE a.oid <> b.oid";
    assert_eq!(text(&mut s, by_position), "0");
    let found = "SELECT (SELECT relname FROM pg_class WHERE ctid = (SELECT ctid FROM pg_class WHERE relname = 'p1'))::text";
    assert_eq!(text(&mut s, found), "p1");
}

#[test]
fn sequences_have_one_frozen_row_and_views_have_no_system_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE sq");
    execute(&mut s, "SELECT nextval('sq')");
    let row = "SELECT concat_ws(' ', ctid, xmin, xmax, cmin, cmax, last_value) FROM sq";
    assert_eq!(text(&mut s, row), "(0,1) 2 0 0 0 1");
    for sql in ["SELECT ctid FROM pg_tables", "SELECT ctid FROM information_schema.tables"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.message.as_str()), ("42703", "column \"ctid\" does not exist"), "{sql}");
    }
    assert_eq!(text(&mut s, "SELECT min(ctid)::text FROM information_schema.sql_parts"), "(0,1)");
}
