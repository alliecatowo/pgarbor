//! Stored enum labels are text in the engine; rename must update rows atomically and durably.
mod support;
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
