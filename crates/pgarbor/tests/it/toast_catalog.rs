//! TOAST tables in the catalogs, and what commands record for them. Values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let cell = |d: &Datum| match d {
        Datum::Text(t) => t.to_string(),
        Datum::Null => "null".to_string(),
        other => panic!("not text: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(" ")).collect()
}

const TOAST: &str = "(SELECT reltoastrelid FROM pg_class WHERE oid = 'big'::regclass)";

fn toast_name(s: &mut Session) -> String {
    text(s, "SELECT reltoastrelid::regclass::text FROM pg_class WHERE oid = 'big'::regclass").remove(0)
}

/// `relpages reltuples` of the TOAST table and of its index.
fn estimates(s: &mut Session) -> [String; 2] {
    let of = |class: &str| format!("SELECT relpages || ' ' || reltuples FROM pg_class WHERE oid = {class}");
    let index = format!("(SELECT indexrelid FROM pg_index WHERE indrelid = {TOAST})");
    [text(s, &of(TOAST)).remove(0), text(s, &of(&index)).remove(0)]
}

#[test]
fn a_toast_table_is_catalogued_with_its_owner() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int4 PRIMARY KEY, body text) WITH (toast.vacuum_truncate = off, fillfactor = 90)");
    let names = format!(
        "SELECT replace(c.relname, 'big'::regclass::oid::text, 'N') || ' ' || c.relkind::text || ' ' || c.relnamespace::regnamespace \
         || ' ' || c.relnatts || ' ' || coalesce(c.reloptions::text, '') FROM pg_class c \
         WHERE c.oid = {TOAST} OR c.oid IN (SELECT indexrelid FROM pg_index WHERE indrelid = {TOAST}) ORDER BY c.relkind DESC"
    );
    assert_eq!(text(&mut s, &names), ["pg_toast_N t pg_toast 3 {vacuum_truncate=off}", "pg_toast_N_index i pg_toast 2 "]);
    assert_eq!(text(&mut s, "SELECT reloptions::text FROM pg_class WHERE relname = 'big'"), ["{fillfactor=90}"]);
    let columns = format!("SELECT attname || ' ' || atttypid::regtype FROM pg_attribute WHERE attrelid = {TOAST} AND attnum > 0 ORDER BY attnum");
    assert_eq!(text(&mut s, &columns), ["chunk_id oid", "chunk_seq integer", "chunk_data bytea"]);

    let toast = toast_name(&mut s);
    let e = s.simple_query(&format!("SELECT * FROM {toast}")).expect_err("chunks are not stored");
    assert_eq!(e.sqlstate.0, *b"0A000");
    let name = toast.trim_start_matches("pg_toast.").to_string();
    let denied = |name: &str| format!("permission denied: \"{name}\" is a system catalog");
    for (sql, message) in [
        (format!("INSERT INTO {toast} VALUES (1, 1, 'a')"), format!("cannot change TOAST relation \"{name}\"")),
        (format!("DELETE FROM {toast}"), format!("cannot change TOAST relation \"{name}\"")),
        (format!("DROP TABLE {toast}"), format!("\"{name}\" is not a table")),
        (format!("DROP INDEX {toast}_index"), denied(&format!("{name}_index"))),
        (format!("ALTER INDEX {toast}_index RENAME TO q"), denied(&format!("{name}_index"))),
        (format!("ALTER TABLE {toast} RENAME TO q"), denied(&name)),
        (format!("ALTER TABLE {toast} SET (fillfactor = 50)"), denied(&name)),
        (format!("CREATE INDEX q ON {toast} (chunk_id)"), denied(&name)),
    ] {
        let e = s.simple_query(&sql).expect_err("rejected");
        assert_eq!(e.message, message, "{sql}");
    }

    execute(&mut s, "DROP TABLE big");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_class WHERE relkind = 't'"), [[Datum::Int8(0)]]);
}

#[test]
fn a_toast_table_appears_with_the_first_long_column() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE a (a int)");
    let has = "SELECT (reltoastrelid <> 0)::text FROM pg_class WHERE relname = 'a'";
    assert_eq!(text(&mut s, has), ["false"]);
    execute(&mut s, "ALTER TABLE a ADD b text");
    assert_eq!(text(&mut s, has), ["true"]);
    execute(&mut s, "ALTER TABLE a DROP b");
    assert_eq!(text(&mut s, has), ["true"]);
}

#[test]
fn vacuum_counts_toast_chunks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int4 PRIMARY KEY, body text)");
    execute(&mut s, "ALTER TABLE big ALTER body SET STORAGE EXTERNAL");
    execute(&mut s, "INSERT INTO big SELECT g, repeat('x', 5000) FROM generate_series(1, 20) g");
    let size = format!("SELECT pg_relation_size({TOAST})::text");
    assert_eq!(estimates(&mut s), ["0 -1", "1 0"]);
    assert_eq!(text(&mut s, &size), ["122880"]);
    for (sql, want) in [
        ("VACUUM big", ["15 60", "1 0"]),
        ("DELETE FROM big WHERE id > 10", ["15 60", "1 0"]),
        ("VACUUM big", ["8 30", "2 30"]),
        ("VACUUM FULL big", ["0 -1", "1 0"]),
    ] {
        execute(&mut s, sql);
        assert_eq!(estimates(&mut s), want, "after {sql}");
    }
    assert_eq!(text(&mut s, &size), ["65536"]);
}

#[test]
fn vacuum_leaves_a_btree_without_dead_entries_uncounted() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE v (a int)");
    execute(&mut s, "CREATE INDEX v_a ON v (a)");
    execute(&mut s, "INSERT INTO v SELECT generate_series(1, 1000)");
    let index = "SELECT relpages || ' ' || reltuples FROM pg_class WHERE relname = 'v_a'";
    for (sql, want) in [
        ("VACUUM v", "1 0"),
        ("DELETE FROM v WHERE a > 900", "1 0"),
        ("VACUUM (INDEX_CLEANUP off) v", "1 0"),
        ("VACUUM v", "5 900"),
        ("INSERT INTO v SELECT generate_series(1, 500)", "5 900"),
        ("VACUUM v", "5 900"),
    ] {
        execute(&mut s, sql);
        assert_eq!(text(&mut s, index), [want], "after {sql}");
    }
}

#[test]
fn vacuum_and_reindex_accept_a_toast_table() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int4 PRIMARY KEY, body text)");
    execute(&mut s, "ALTER TABLE big ALTER body SET STORAGE EXTERNAL");
    execute(&mut s, "INSERT INTO big SELECT g, repeat('x', 5000) FROM generate_series(1, 20) g");
    let toast = toast_name(&mut s);
    execute(&mut s, "DELETE FROM big WHERE id > 10");
    execute(&mut s, &format!("VACUUM {toast}"));
    assert_eq!(estimates(&mut s), ["8 30", "2 30"]);
    let main = "SELECT relpages || ' ' || reltuples FROM pg_class WHERE relname = 'big'";
    assert_eq!(text(&mut s, main), ["0 -1"], "the main table was not vacuumed");
    let indexes = format!("SELECT count(*)::text FROM pg_index WHERE indrelid = {TOAST}");
    for sql in [
        format!("REINDEX TABLE {toast}"),
        format!("REINDEX INDEX {toast}_index"),
        format!("REINDEX TABLE CONCURRENTLY {toast}"),
        "REINDEX TABLE big".to_string(),
        "REINDEX TABLE CONCURRENTLY big".to_string(),
    ] {
        execute(&mut s, &sql);
        assert_eq!(text(&mut s, &indexes), ["1"], "after {sql}");
    }
    assert_eq!(text(&mut s, "SELECT sum(length(body))::text FROM big"), ["50000"]);
}

#[test]
fn vacuum_full_of_the_toast_table_alone_leaves_the_rows_where_they_are() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE big (id int4, body text)");
    execute(&mut s, "ALTER TABLE big ALTER body SET STORAGE external");
    let size = "SELECT (pg_relation_size(reltoastrelid) / 8192)::text FROM pg_class WHERE oid = 'big'::regclass";
    for vacuum in ["VACUUM (FULL, PROCESS_MAIN FALSE) big".to_string(), "VACUUM FULL {toast}".to_string()] {
        execute(&mut s, "TRUNCATE big");
        execute(&mut s, "INSERT INTO big SELECT g, repeat('x', 10000) FROM generate_series(1, 40) g");
        execute(&mut s, "DELETE FROM big WHERE id <= 39");
        let vacuum = vacuum.replace("{toast}", &toast_name(&mut s));
        execute(&mut s, &vacuum);
        assert_eq!(text(&mut s, "SELECT ctid::text FROM big"), ["(0,40)"], "{vacuum}");
        assert_eq!(text(&mut s, size), ["2"], "{vacuum}");
    }
}

#[test]
fn only_storage_parameter_lists_read_toast_names() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION reset(int) RETURNS int LANGUAGE sql AS 'select $1 + 1'");
    execute(&mut s, "CREATE TABLE src (x int); INSERT INTO src VALUES (1)");
    execute(&mut s, "CREATE TABLE dst AS SELECT reset(toast.x) AS y FROM src AS toast");
    assert_eq!(rows(&mut s, "SELECT y FROM dst"), [[Datum::Int4(2)]]);
    execute(&mut s, "CREATE TABLE toast (x int)");
    execute(
        &mut s,
        "ALTER TABLE toast ALTER x TYPE int USING reset(toast.x), SET (toast.autovacuum_enabled = false)",
    );
    execute(&mut s, "ALTER TABLE toast RESET (toast.autovacuum_enabled)");
    execute(&mut s, "ALTER TABLE IF EXISTS ONLY public.toast SET (toast.vacuum_truncate = off)");
}

#[test]
fn a_quoted_toast_namespace_is_the_toast_namespace() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE w (v text) WITH (\"toast\".autovacuum_enabled = false)");
    let options = "SELECT array_to_string(reloptions, ',') FROM pg_class \
                   WHERE oid = (SELECT reltoastrelid FROM pg_class WHERE oid = 'w'::regclass)";
    assert_eq!(rows(&mut s, options), [[Datum::text("autovacuum_enabled=false")]]);
    execute(&mut s, "ALTER TABLE w SET (\"toast\".vacuum_truncate = false)");
    execute(&mut s, "ALTER TABLE w RESET (\"toast\".autovacuum_enabled)");
    assert_eq!(rows(&mut s, options), [[Datum::text("vacuum_truncate=false")]]);
}
