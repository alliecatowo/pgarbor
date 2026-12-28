//! EXPLAIN VERBOSE of an UPDATE: the scan below the ModifyTable computes the new values of the columns
//! the statement sets, then the row identity, as PostgreSQL 18.6 shows them.

use crate::support::execute;

use crate::support::explain_first_col as plan;

#[test]
fn update_scan_outputs_new_values_and_ctid() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(a int, b int, c int)");
    let update = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE t SET b = a + 1, c = 2 RETURNING b");
    assert_eq!(
        update,
        [
            "Update on public.t",
            "  Output: b",
            "  ->  Seq Scan on public.t",
            "        Output: (a + 1), 2, ctid",
        ]
    );
    let filtered = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE t SET b = 1 WHERE a > 0");
    assert_eq!(filtered, ["Update on public.t", "  ->  Seq Scan on public.t", "        Output: 1, ctid", "        Filter: (t.a > 0)"]);
}
