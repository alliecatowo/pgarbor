//! Records of different column counts: `record_cmp` errors only when the columns both have are equal.
use crate::support::{execute, rows};
use pgarbor::Datum;

#[test]
fn record_operators_compare_common_columns_before_the_column_count() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE testtype1 AS (a int, b int)");
    execute(&mut s, "CREATE TYPE testtype5 AS (a int)");
    let error = s.simple_query("SELECT row(1, 2)::testtype1 < row(1)::testtype5").expect_err("column counts differ");
    assert_eq!(error.sqlstate.code(), "42804");
    assert_eq!(error.message, "cannot compare record types with different numbers of columns");
    // PG 18.6: a column both sides have that differs decides before the count does.
    let decided = "SELECT row(2, 2)::testtype1 < row(1)::testtype5, row(2, 2)::testtype1 = row(1)::testtype5, \
                   array[row(1, 2)] = array[row(2)]";
    assert_eq!(rows(&mut s, decided), [[Datum::Bool(false), Datum::Bool(false), Datum::Bool(false)]]);
}
