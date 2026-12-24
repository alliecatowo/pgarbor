//! `pg_get_viewdef` of views over aliased joins; the texts are PostgreSQL 18.6's.
use serde_json::json;
use support::*;

use crate::support;

const DEF: &str = "SELECT pg_get_viewdef('v', true)";

#[test]
fn an_aliased_join_keeps_its_alias_and_column_names() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE tt5(a int, b int); CREATE TABLE tt6(c int, d int); \
         CREATE VIEW v AS SELECT * FROM (tt5 CROSS JOIN tt6) j(aa, bb, cc, dd)",
    ));
    assert_eq!(
        c.rows("main", DEF),
        json!([[" SELECT j.aa,\n    j.bb,\n    j.cc,\n    j.dd\n   FROM (tt5\n     CROSS JOIN tt6) j(aa, bb, cc, dd);"]])
    );
    // Added columns appear in the list and keep away from the written names.
    json_ok(c.sql("main", "ALTER TABLE tt5 ADD COLUMN c int; ALTER TABLE tt5 ADD COLUMN cc int"));
    assert_eq!(
        c.rows("main", DEF),
        json!([[" SELECT j.aa,\n    j.bb,\n    j.cc,\n    j.dd\n   FROM (tt5\n     CROSS JOIN tt6) j(aa, bb, c, cc_1, cc, dd);"]])
    );
}

#[test]
fn a_using_join_alias_names_merged_and_plain_columns() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE TABLE tt2(a int, b int, c int); CREATE TABLE tt3(ax int8, b int2, c numeric); \
         CREATE VIEW v AS SELECT * FROM (tt2 JOIN tt3 USING (b, c)) j",
    ));
    assert_eq!(
        c.rows("main", DEF),
        json!([[" SELECT j.b,\n    j.c,\n    j.a,\n    j.ax\n   FROM (tt2\n     JOIN tt3 USING (b, c)) j;"]])
    );
    assert_eq!(c.rows("main", "SELECT * FROM v"), json!([]));
}
