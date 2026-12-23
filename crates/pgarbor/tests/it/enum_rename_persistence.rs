//! Stored enum labels are text in the engine; rename must update rows atomically and durably.
use crate::support;
use pgarbor::{Database, OpenOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn setup(s: &mut pgarbor::Session) {
    execute(s, "CREATE TYPE mood AS ENUM ('ok', 'sad')");
    execute(s, "CREATE TABLE moods(id int primary key, value mood)");
    execute(s, "INSERT INTO moods VALUES (1, 'ok'), (2, 'sad'), (3, 'ok')");
}

fn labels(s: &mut pgarbor::Session) -> Vec<Vec<Datum>> {
    rows(s, "SELECT value FROM moods ORDER BY id")
}

#[test]
fn enum_rename_row_rewrite_rolls_back_with_explicit_transaction() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup(&mut s);

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'");
    assert_eq!(labels(&mut s), vec![vec![Datum::Text("fine".into())], vec![Datum::Text("sad".into())], vec![Datum::Text("fine".into())]]);
    execute(&mut s, "ROLLBACK");

    assert_eq!(labels(&mut s), vec![vec![Datum::Text("ok".into())], vec![Datum::Text("sad".into())], vec![Datum::Text("ok".into())]]);
    // The catalog rename rolls back with the data rewrite.
    assert!(s.simple_query("SELECT 'ok'::mood").is_ok());
    assert!(s.simple_query("SELECT 'fine'::mood").is_err());
}

#[test]
fn enum_rename_rows_and_index_survive_database_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("enum-rename.pga");
    {
        let db = Database::create(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        setup(&mut s);
        execute(&mut s, "CREATE INDEX moods_value_idx ON moods(value)");
        execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'");
        assert_eq!(labels(&mut s), vec![vec![Datum::Text("fine".into())], vec![Datum::Text("sad".into())], vec![Datum::Text("fine".into())]]);
        s.close();
        db.close().unwrap();
    }

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    assert_eq!(labels(&mut s), vec![vec![Datum::Text("fine".into())], vec![Datum::Text("sad".into())], vec![Datum::Text("fine".into())]]);
    assert!(s.simple_query("SELECT 'fine'::mood").is_ok());
    assert!(s.simple_query("SELECT 'ok'::mood").is_err());
    s.close();
    db.close().unwrap();
}

#[test]
fn enum_rename_rejects_concurrent_writes_before_changing_any_table() {
    let db = Database::in_memory().unwrap();
    let mut writer = session(&db, "main");
    let mut ddl = session(&db, "main");
    setup(&mut writer);
    execute(&mut writer, "CREATE TABLE other(v mood)");
    execute(&mut writer, "BEGIN");
    execute(&mut writer, "INSERT INTO other VALUES ('ok')");
    execute(&mut ddl, "SET lock_timeout = '100ms'");
    let rename = "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'";
    let error = ddl.simple_query(rename).unwrap_err();
    assert_eq!(error.sqlstate.code(), "55P03");
    assert_eq!(labels(&mut ddl)[0][0], Datum::Text("ok".into()));
    execute(&mut writer, "COMMIT");
    execute(&mut ddl, rename);
    assert_eq!(rows(&mut ddl, "SELECT v FROM other"), vec![vec![Datum::Text("fine".into())]]);
    assert_eq!(labels(&mut ddl)[0][0], Datum::Text("fine".into()));
}

#[test]
fn stale_snapshot_cannot_write_the_retired_label() {
    let db = Database::in_memory().unwrap();
    let mut writer = session(&db, "main");
    let mut ddl = session(&db, "main");
    setup(&mut writer);
    execute(&mut writer, "BEGIN ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(labels(&mut writer).len(), 3);
    execute(&mut ddl, "SET lock_timeout = '100ms'");
    execute(&mut ddl, "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'");
    // A transaction snapshot does not hold the labels back: a value is read and written with those of now.
    execute(&mut writer, "SAVEPOINT s");
    let error = writer.simple_query("INSERT INTO moods VALUES (4,'ok')").unwrap_err();
    assert_eq!(error.sqlstate.code(), "22P02");
    execute(&mut writer, "ROLLBACK TO s");
    execute(&mut writer, "INSERT INTO moods VALUES (4,'fine')");
    assert_eq!(rows(&mut writer, "SELECT count(*) FROM moods WHERE value = 'fine'"), [[Datum::Int8(3)]]);
    let ordered = rows(&mut writer, "SELECT value FROM moods ORDER BY value LIMIT 1");
    assert_eq!(ordered, [[Datum::Text("fine".into())]]);
    assert_eq!(labels(&mut writer)[0][0], Datum::Text("fine".into()));
    execute(&mut writer, "ROLLBACK");
    assert_eq!(labels(&mut ddl).len(), 3);
}

#[test]
fn copy_from_holds_the_writer_lock_until_commit() {
    let db = Database::in_memory().unwrap();
    let mut writer = session(&db, "main");
    let mut ddl = session(&db, "main");
    setup(&mut writer);
    execute(&mut writer, "BEGIN");
    writer.set_copy_channel(Some(Box::new(pgarbor::MemChannel {
        input: Some(b"4\tok\n".to_vec()), output: Vec::new(),
    })));
    execute(&mut writer, "COPY moods FROM STDIN");
    execute(&mut ddl, "SET lock_timeout = '100ms'");
    let rename = "ALTER TYPE mood RENAME VALUE 'ok' TO 'fine'";
    assert_eq!(ddl.simple_query(rename).unwrap_err().sqlstate.code(), "55P03");
    execute(&mut writer, "COMMIT");
    execute(&mut ddl, rename);
    assert_eq!(labels(&mut ddl)[3][0], Datum::Text("fine".into()));
}

#[test]
fn enum_rename_updates_scalar_column_default() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok', 'sad')");
    execute(&mut s, "CREATE TABLE moods(value mood DEFAULT 'ok', note text DEFAULT 'ok')");
    execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'new'");
    execute(&mut s, "INSERT INTO moods DEFAULT VALUES");
    assert_eq!(
        rows(&mut s, "SELECT value, note FROM moods"),
        vec![vec![Datum::Text("new".into()), Datum::Text("ok".into())]]
    );
}

#[test]
fn enum_rename_updates_fast_add_column_missing_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok', 'sad')");
    execute(&mut s, "CREATE TABLE moods(id int)");
    execute(&mut s, "INSERT INTO moods VALUES (1), (2)");
    execute(
        &mut s,
        "ALTER TABLE moods ADD COLUMN value mood DEFAULT 'ok'",
    );
    execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'new'");
    assert_eq!(
        rows(&mut s, "SELECT value FROM moods ORDER BY id"),
        vec![
            vec![Datum::Text("new".into())],
            vec![Datum::Text("new".into())]
        ]
    );
}

#[test]
fn enum_rename_default_rolls_back_and_quotes_labels() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok','sad')");
    execute(&mut s, "CREATE TABLE states(v mood DEFAULT 'ok')");
    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'it''s fine'");
    execute(&mut s, "INSERT INTO states DEFAULT VALUES");
    assert_eq!(rows(&mut s, "SELECT v FROM states"), vec![vec![Datum::Text("it's fine".into())]]);
    execute(&mut s, "ROLLBACK");
    execute(&mut s, "INSERT INTO states DEFAULT VALUES");
    assert_eq!(rows(&mut s, "SELECT v FROM states"), vec![vec![Datum::Text("ok".into())]]);
}

#[test]
fn enum_rename_updates_typed_literals_in_expression_defaults_only() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE mood AS ENUM ('ok','sad')");
    execute(&mut s, "CREATE TABLE choices(a mood DEFAULT COALESCE('ok'::mood,'sad'::mood), \
        b mood DEFAULT CASE WHEN true THEN 'ok'::mood ELSE 'sad'::mood END, note text DEFAULT 'ok')");
    execute(&mut s, "ALTER TYPE mood RENAME VALUE 'ok' TO 'new'");
    execute(&mut s, "INSERT INTO choices DEFAULT VALUES");
    assert_eq!(rows(&mut s, "SELECT a,b,note FROM choices"),
        vec![vec![Datum::Text("new".into()), Datum::Text("new".into()), Datum::Text("ok".into())]]);
}

#[test]
fn partition_bounds_follow_a_renamed_label_and_never_fail_a_pg_class_scan() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TYPE mood AS ENUM ('a','b')",
        "CREATE TABLE pt(m mood) PARTITION BY LIST(m)",
        "CREATE TABLE pt_a PARTITION OF pt FOR VALUES IN ('a')",
        "ALTER TYPE mood RENAME VALUE 'a' TO 'z'",
        "INSERT INTO pt VALUES ('z')",
        "CREATE TABLE tgt(x int)",
        "CREATE TABLE rc(k regclass) PARTITION BY LIST(k)",
        "CREATE TABLE rc1 PARTITION OF rc FOR VALUES IN ('tgt')",
        "DROP TABLE tgt",
    ] {
        s.simple_query(sql).expect(sql);
    }
    let text = |s: &mut pgarbor::Session, sql: &str| format!("{:?}", s.simple_query(sql).expect(sql));
    let bound = text(&mut s, "SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'pt_a'");
    assert!(bound.contains("FOR VALUES IN ('z')"), "{bound}");
    assert!(text(&mut s, "SELECT tableoid::regclass::text FROM pt").contains("pt_a"));
    s.simple_query("SELECT count(*) FROM pg_class").expect("a dropped regclass bound keeps the scan working");
}
