//! A catalog looked up by key, above all inside a nested loop, produces the rows of the key and not the
//! whole catalog, and each statement sees the catalog as it is then.

use pgarbor::{Database, Session};
use pgarbor_catalog::vrel::rows_produced_on_this_thread;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

/// Foreign keys with the names of their columns and types, as drivers ask for them.
const FOREIGN_KEYS: &str = "SELECT co.conname, a.attname, af.attname, t.typname FROM pg_constraint co \
    JOIN pg_class cr ON cr.oid = co.conrelid JOIN pg_class cf ON cf.oid = co.confrelid \
    JOIN pg_attribute a ON a.attrelid = cr.oid AND a.attnum = ANY (co.conkey) \
    JOIN pg_attribute af ON af.attrelid = cf.oid AND af.attnum = ANY (co.confkey) \
    JOIN pg_type t ON t.oid = a.atttypid JOIN pg_namespace n ON n.oid = cr.relnamespace \
    WHERE co.contype = 'f' AND n.nspname = 'public' ORDER BY 1";

fn chain(s: &mut Session, tables: usize) {
    execute(s, "CREATE TABLE t1 (id int PRIMARY KEY)");
    for i in 2..=tables {
        execute(s, &format!("CREATE TABLE t{i} (id int PRIMARY KEY, p int REFERENCES t{})", i - 1));
    }
    execute(s, "ANALYZE");
}

#[test]
fn a_nested_loop_over_catalogs_produces_the_rows_it_looks_up() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    chain(&mut s, 40);
    let before = rows_produced_on_this_thread();
    assert_eq!(rows(&mut s, FOREIGN_KEYS).len(), 39);
    let produced = rows_produced_on_this_thread() - before;
    // Each of the 39 keys reads its two relations, their few columns and one type. Producing all of
    // `pg_attribute` for one of the lookups alone is more than this.
    assert!(produced < 39 * 40, "{produced} catalog rows produced");

    let before = rows_produced_on_this_thread();
    assert_eq!(rows(&mut s, "SELECT relname FROM pg_class WHERE oid = 't7'::regclass").len(), 1);
    assert_eq!(rows(&mut s, "SELECT attname FROM pg_attribute WHERE attrelid = 't7'::regclass AND attnum > 0").len(), 2);
    let described = "SELECT d.description FROM pg_class c JOIN pg_description d ON d.objoid = c.oid AND \
        d.classoid = c.tableoid WHERE c.relnamespace = 'public'::regnamespace";
    assert!(rows(&mut s, described).is_empty());
    let produced = rows_produced_on_this_thread() - before;
    assert!(produced < 100, "{produced} catalog rows produced");
}

/// The columns of `public.seen`, read through nested loops of index scans.
fn columns(s: &mut Session) -> Vec<String> {
    let sql = "SELECT a.attname, d.description FROM pg_namespace n JOIN pg_class c ON c.relnamespace = n.oid \
        JOIN pg_attribute a ON a.attrelid = c.oid LEFT JOIN pg_description d ON d.objoid = c.oid AND \
        d.objsubid = a.attnum WHERE n.nspname = 'public' AND c.relname = 'seen' AND a.attnum > 0 \
        AND NOT a.attisdropped ORDER BY a.attnum";
    rows(s, sql)
        .into_iter()
        .map(|r| match (&r[0], &r[1]) {
            (Datum::Text(name), Datum::Text(comment)) => format!("{name}:{comment}"),
            (Datum::Text(name), _) => name.to_string(),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_catalog_query_sees_each_change_at_once() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let mut other = session(&db, "main");
    for setting in ["enable_hashjoin", "enable_mergejoin"] {
        execute(&mut s, &format!("SET {setting} = off"));
    }
    execute(&mut s, "CREATE TABLE seen (a int)");
    assert_eq!(columns(&mut s), ["a"]);

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE seen ADD b int");
    assert_eq!(columns(&mut s), ["a", "b"]);
    execute(&mut s, "COMMENT ON COLUMN seen.b IS 'new'");
    assert_eq!(columns(&mut s), ["a", "b:new"]);
    execute(&mut s, "SAVEPOINT p");
    execute(&mut s, "ALTER TABLE seen ADD c int");
    execute(&mut s, "ALTER TABLE seen DROP b");
    assert_eq!(columns(&mut s), ["a", "c"]);
    execute(&mut s, "ROLLBACK TO p");
    assert_eq!(columns(&mut s), ["a", "b:new"]);
    execute(&mut s, "COMMIT");

    execute(&mut other, "ALTER TABLE seen RENAME a TO z");
    assert_eq!(columns(&mut s), ["z", "b:new"]);

    db.create_branch("side", "main").expect("branch");
    let mut side = session(&db, "side");
    execute(&mut side, "ALTER TABLE seen ADD on_side int");
    assert_eq!(columns(&mut side), ["z", "b:new", "on_side"]);
    assert_eq!(columns(&mut s), ["z", "b:new"]);
}

/// The producer of a catalog's rows may look a key up itself: that finds what all its rows hold.
#[test]
fn a_looked_up_key_finds_the_rows_that_all_rows_hold() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    chain(&mut s, 3);
    for sql in [
        "CREATE VIEW v AS SELECT * FROM t2",
        "CREATE SEQUENCE q",
        "CREATE DOMAIN positive AS int CHECK (VALUE > 0)",
        "CREATE TABLE parted (a int, b text) PARTITION BY RANGE (a)",
        "CREATE TABLE part PARTITION OF parted FOR VALUES FROM (0) TO (10)",
        "CREATE INDEX ON t2 ((p + 1))",
        "COMMENT ON TABLE t1 IS 'table'",
        "COMMENT ON COLUMN t1.id IS 'column'",
    ] {
        execute(&mut s, sql);
    }
    for (catalog, key) in [
        ("pg_class", "oid"),
        ("pg_class", "relname"),
        ("pg_attribute", "attrelid"),
        ("pg_type", "oid"),
        ("pg_type", "typname"),
        ("pg_constraint", "conrelid"),
        ("pg_constraint", "oid"),
        ("pg_index", "indrelid"),
        ("pg_index", "indexrelid"),
        ("pg_description", "objoid"),
        ("pg_depend", "objid"),
        ("pg_proc", "oid"),
    ] {
        // The user's objects and a few of the builtin ones.
        let keys = format!("SELECT DISTINCT {key} FROM {catalog} ORDER BY 1 DESC LIMIT 12");
        for value in rows(&mut s, &keys) {
            let value = match &value[0] {
                Datum::Oid(oid) => oid.to_string(),
                Datum::Text(text) => format!("'{text}'"),
                other => panic!("{other:?}"),
            };
            let looked_up = rows(&mut s, &format!("SELECT c::text FROM {catalog} c WHERE {key} = {value} ORDER BY 1"));
            let all = format!("SELECT c::text FROM (SELECT * FROM {catalog} OFFSET 0) c WHERE {key} = {value} ORDER BY 1");
            assert_eq!(looked_up, rows(&mut s, &all), "{catalog}.{key} = {value}");
        }
    }
}
