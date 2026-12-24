//! `pg_restore_attribute_stats` checks the values against their domain, and then that the column
//! the domain's constraint may have dropped is still there. Values from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_column_dropped_during_the_import_is_reported() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION chk(int) RETURNS bool LANGUAGE plpgsql AS $$BEGIN \
         IF $1 = 7 THEN DROP DOMAIN d CASCADE; END IF; RETURN $1 >= 0; END$$",
    );
    execute(&mut s, "CREATE DOMAIN d AS int CHECK (chk(value))");
    execute(&mut s, "CREATE TABLE t (k int, v d)");
    let restore = |bounds: &str| {
        format!(
            "SELECT pg_restore_attribute_stats('schemaname', 'public', 'relname', 't', 'attname', 'v', \
             'inherited', false, 'histogram_bounds', '{bounds}'::text)"
        )
    };
    assert_eq!(rows(&mut s, &restore("{1,-1}")), [vec![Datum::Bool(false)]]);
    let err = s.simple_query(&restore("{1,7}")).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42703");
    assert_eq!(err.message, "could not restore statistics for column \"v\": it was dropped during the import");
}
