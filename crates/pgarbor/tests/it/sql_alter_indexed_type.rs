//! ALTER COLUMN TYPE keeps each index under its own access method's operator class.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn hash_gin_and_brin_indexes_survive_a_type_change() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let cases = [
        ("hash", "text", "varchar(20)", "'a'", "k = 'a'"),
        ("gin", "int[]", "bigint[]", "'{1}'", "k @> '{1}'"),
        ("brin", "int", "bigint", "1", "k = 1"),
    ];
    for (method, from, to, value, search) in cases {
        for populated in [false, true] {
            let t = format!("{method}_{populated}");
            execute(&mut s, &format!("CREATE TABLE {t} (k {from})"));
            execute(&mut s, &format!("CREATE INDEX {t}_k ON {t} USING {method} (k)"));
            if populated {
                execute(&mut s, &format!("INSERT INTO {t} VALUES ({value})"));
            }
            execute(&mut s, &format!("ALTER TABLE {t} ALTER COLUMN k TYPE {to}"));
            execute(&mut s, &format!("INSERT INTO {t} VALUES ({value})"));
            execute(&mut s, "SET enable_seqscan = off");
            let found = if populated { 2 } else { 1 };
            assert_eq!(
                rows(&mut s, &format!("SELECT count(*) FROM {t} WHERE {search}")),
                vec![vec![Datum::Int8(found)]],
                "{t}"
            );
            execute(&mut s, "RESET enable_seqscan");
            assert_eq!(
                rows(&mut s, &format!("SELECT pg_get_indexdef('{t}_k'::regclass)")),
                vec![vec![Datum::Text(format!("CREATE INDEX {t}_k ON public.{t} USING {method} (k)").into())]]
            );
        }
    }
    execute(&mut s, "CREATE TABLE p (k text)");
    execute(&mut s, "CREATE INDEX ON p USING hash (k)");
    let error = s.simple_query("ALTER TABLE p ALTER COLUMN k TYPE point USING NULL").expect_err("no hash class");
    assert_eq!(error.sqlstate.code(), "42704", "{error:?}");
    assert_eq!(error.message, "data type point has no default operator class for access method \"hash\"");
}
