//! `lower`, `upper`, `initcap` and `casefold` run under the collation of their input, declared
//! column collations and `name` included. Expected values were taken from PostgreSQL 18.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn case_mapping_honors_column_and_type_collations() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(c text COLLATE \"C\", p text COLLATE \"POSIX\", n name, d text)");
    execute(&mut s, "INSERT INTO t VALUES ('é','é','é','é')");
    let text = |t: &str| Datum::Text(t.into());
    assert_eq!(
        rows(&mut s, "SELECT upper(c), upper(n), upper(d), upper(c||d), upper(n::text), upper('é'::name) FROM t"),
        vec![vec![text("é"), text("é"), text("É"), text("éé"), text("é"), text("é")]]
    );
    assert_eq!(rows(&mut s, "SELECT upper(x) FROM (SELECT c AS x FROM t) s"), vec![vec![text("é")]]);
    let err = s.simple_query("SELECT lower(c||p) FROM t").unwrap_err();
    assert_eq!(err.message, "could not determine which collation to use for lower() function");
}

#[test]
fn derived_column_collation_ignores_inputs_that_do_not_reach_the_result() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(v text COLLATE \"POSIX\")");
    execute(&mut s, "INSERT INTO t VALUES ('a')");
    for derived in [
        "CASE 'a' COLLATE \"C\" WHEN 'a' THEN v ELSE v END",
        "CASE WHEN 'a' COLLATE \"C\" = 'a' THEN v END",
        "(ARRAY[v])[length('a' COLLATE \"C\")]",
    ] {
        let sql = format!("SELECT upper(q.x || t.v) FROM (SELECT {derived} AS x FROM t) q, t");
        assert_eq!(rows(&mut s, &sql), vec![vec![Datum::Text("AA".into())]], "{derived}");
    }
}
