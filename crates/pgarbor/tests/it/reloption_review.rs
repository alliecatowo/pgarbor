use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn quoted_fillfactor_is_read_as_its_value() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE MATERIALIZED VIEW m1 WITH (fillfactor = '70') AS SELECT 1 AS n");
    execute(&mut s, "CREATE MATERIALIZED VIEW m2 WITH (fillfactor = $$71$$) AS SELECT 1 AS n");
    execute(&mut s, "CREATE MATERIALIZED VIEW m3 WITH (fillfactor = E'7\\062') AS SELECT 1 AS n");
    execute(&mut s, "CREATE TABLE t (a int) WITH (fillfactor = \"73\")");
    execute(&mut s, "CREATE TABLE u (a int) WITH (fillfactor = +74)");
    // PostgreSQL stores the text of the value as written.
    execute(&mut s, "CREATE TABLE v (a int) WITH (fillfactor = ' 75 ')");
    for (name, option) in [("m1", "70"), ("m2", "71"), ("m3", "72"), ("t", "73"), ("u", "74"), ("v", " 75 ")] {
        let sql = format!("SELECT array_to_string(reloptions, ',') FROM pg_class WHERE relname = '{name}'");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Text(format!("fillfactor={option}").into())]], "{name}");
    }
    for (value, message) in [
        ("'5'", "value 5 out of bounds for option \"fillfactor\""),
        ("'abc'", "invalid value for integer option \"fillfactor\": abc"),
        ("'it''s'", "invalid value for integer option \"fillfactor\": it's"),
    ] {
        let sql = format!("CREATE MATERIALIZED VIEW bad WITH (fillfactor = {value}) AS SELECT 1 AS n");
        let e = s.simple_query(&sql).unwrap_err();
        assert_eq!((e.sqlstate.code(), e.message.as_str()), ("22023", message));
    }
}
