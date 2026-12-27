use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_function_named_conflict_in_a_join_condition_is_not_a_conflict_target() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION conflict(int) RETURNS bool LANGUAGE sql AS 'SELECT $1 > 0'");
    execute(&mut s, "CREATE TABLE c(id int)");
    execute(&mut s, "CREATE TABLE d(id int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO c VALUES (1), (2)");
    let join = "SELECT x.id FROM c x JOIN c y ON conflict(x.id) AND x.id = y.id";
    assert_eq!(rows(&mut s, &format!("{join} WHERE x.id = 1")), vec![vec![Datum::Int4(1)]]);
    for tail in [
        "",
        " ON CONFLICT (id) DO NOTHING",
        " WHERE x.id > 0 ON CONFLICT ((id)) DO UPDATE SET id = EXCLUDED.id",
    ] {
        execute(&mut s, "DELETE FROM d");
        execute(&mut s, &format!("INSERT INTO d SELECT x.id FROM c x JOIN c y ON conflict(x.id) AND x.id = y.id{tail}"));
    }
    execute(&mut s, "DELETE FROM d");
    execute(&mut s, "INSERT INTO d SELECT x.id FROM c x JOIN c y ON conflict(x.id) WHERE x.id = y.id ON CONFLICT DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM d"), vec![vec![Datum::Int8(2)]]);
}
