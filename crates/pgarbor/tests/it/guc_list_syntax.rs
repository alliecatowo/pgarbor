//! A list setting that only has its syntax checked: output_plugin_libraries (PG
//! `check_output_plugin_libraries`). Recorded from PostgreSQL 18.7 (guc).
use crate::support::*;
use pgarbor::Database;

#[test]
fn output_plugin_libraries_rejects_a_list_with_a_trailing_comma() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let err = s.simple_query("SELECT set_config('output_plugin_libraries', 'pgoutput,', true)").unwrap_err();
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str()),
        ("22023", "invalid value for parameter \"output_plugin_libraries\": \"pgoutput,\"")
    );
    assert_eq!(seen(&mut s, "SELECT set_config('output_plugin_libraries', 'pgoutput, test_decoding', true)"), "pgoutput, test_decoding");
}
