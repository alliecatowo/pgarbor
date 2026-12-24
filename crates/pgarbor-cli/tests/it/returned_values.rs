//! Queries whose rows PGArbor once computed differently from PostgreSQL. Expected values are PostgreSQL 18.7's.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn a_volatile_function_without_outer_references_runs_once_beside_a_lateral_one() {
    let c = Cli::new();
    c.init();
    c.sql("main", "CREATE SEQUENCE s1");
    c.sql("main", "CREATE FUNCTION numbered(int, int) RETURNS TABLE (i int, n bigint) LANGUAGE sql AS 'SELECT g, nextval(''s1'') FROM generate_series($1, $2) g'");
    let rows = c.rows("main", "SELECT v.r, f.* FROM (VALUES (1), (2)) v(r), ROWS FROM (numbered(11, 11), generate_series(r, 2)) f ORDER BY 1, 4");
    assert_eq!(rows, json!([[1, 11, 1, 1], [1, null, null, 2], [2, 11, 1, 2]]));
    assert_eq!(c.rows("main", "SELECT nextval('s1')"), json!([[2]]));
}
