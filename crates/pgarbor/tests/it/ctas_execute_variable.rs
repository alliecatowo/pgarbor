//! PL/pgSQL variables are not visible to `CREATE TABLE AS EXECUTE` arguments (PostgreSQL 18.6).

#[test]
fn a_variable_argument_is_an_unknown_column() {
    let (_db, mut s) = crate::support::open_main();
    s.simple_query("prepare p(int) as select $1").expect("prepare");
    let e = s.simple_query("do $$ declare v int := 1; begin create table t as execute p(v); end $$").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42703", "column \"v\" does not exist"));
}
