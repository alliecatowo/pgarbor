//! Wave 3E integration tests: `DELETE FROM pg_class` and `sql_drop` TOAST reporting.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn delete_from_pg_class_hides_only_the_catalog_row() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE keep_me (a int)");
    execute(&mut s, "INSERT INTO keep_me VALUES (42)");
    execute(&mut s, "CREATE TABLE drop_me (c int)");

    // Refuses built-in catalogs with 0A000.
    let err = s
        .simple_query("DELETE FROM pg_class WHERE relname = 'pg_class'")
        .expect_err("built-in pg_class delete must fail");
    assert_eq!(err.sqlstate.code(), "0A000");

    // Deletes only the user relation's pg_class row.
    execute(&mut s, "DELETE FROM pg_class WHERE relname = 'drop_me'");
    assert!(rows(&mut s, "SELECT relname FROM pg_class WHERE relname = 'drop_me'").is_empty());
    assert_eq!(rows(&mut s, "SELECT a FROM keep_me"), vec![vec![Datum::Int4(42)]]);
    // Teardown path matches intra-grant-inplace.spec.
    execute(&mut s, "DROP TABLE IF EXISTS drop_me");
}

#[test]
fn sql_drop_reports_toast_table_and_index_in_pg_order() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE et_log (n serial, line text)");
    execute(&mut s, "CREATE TABLE et_toast_test (id int, body text)");
    execute(
        &mut s,
        "CREATE FUNCTION et_show_drop() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO et_log(line) \
           SELECT concat_ws('|', object_type, schema_name, original, normal, is_temporary) \
           FROM pg_event_trigger_dropped_objects(); \
         END $$",
    );
    execute(&mut s, "CREATE EVENT TRIGGER et_toast_drop ON sql_drop EXECUTE FUNCTION et_show_drop()");
    execute(&mut s, "DROP TABLE et_toast_test");
    let got: Vec<String> = rows(&mut s, "SELECT line FROM et_log ORDER BY n")
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.to_string(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(
        got,
        vec![
            "table|public|t|f|f",
            "type|public|f|f|f",
            "type|public|f|f|f",
            "toast table|pg_toast|f|f|f",
            "index|pg_toast|f|f|f",
        ]
    );
}
