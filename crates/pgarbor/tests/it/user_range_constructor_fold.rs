//! The constructor of a range type of the user is folded while planning, so `<@` of its result becomes
//! comparisons. Expected plans are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn containment_in_a_constructed_range_is_two_comparisons() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE textrange_supp AS RANGE (subtype = text, subtype_opclass = text_pattern_ops)");
    execute(&mut s, "CREATE TABLE t (t text)");
    execute(&mut s, "INSERT INTO t VALUES ('a'), ('c'), ('d')");
    for sql in [
        "SELECT * FROM t WHERE t <@ textrange_supp('a', 'd')",
        "SELECT * FROM t WHERE textrange_supp('a', 'd') @> t",
    ] {
        let plan = rows(&mut s, &format!("EXPLAIN (COSTS OFF) {sql}"));
        assert_eq!(plan[1][0], Datum::Text("  Filter: ((t ~>=~ 'a'::text) AND (t ~<~ 'd'::text))".into()), "{sql}");
        assert_eq!(rows(&mut s, sql).len(), 2, "{sql}");
    }
    // The constructor still refuses bounds out of order.
    let err = s.simple_query("SELECT textrange_supp('d', 'a')").unwrap_err();
    assert_eq!(err.message, "range lower bound must be less than or equal to range upper bound");
    // Without the privilege the call is made at run time, which checks it.
    execute(&mut s, "REVOKE EXECUTE ON FUNCTION textrange_supp(text, text) FROM PUBLIC");
    execute(&mut s, "CREATE ROLE other");
    execute(&mut s, "GRANT SELECT ON t TO other");
    execute(&mut s, "SET ROLE other");
    let err = s.simple_query("SELECT * FROM t WHERE t <@ textrange_supp('a', 'd')").unwrap_err();
    assert_eq!(err.message, "permission denied for function textrange_supp");
}
