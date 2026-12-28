//! EXPLAIN VERBOSE of a DELETE: the scan below the ModifyTable returns only the row identity (`ctid`),
//! as PostgreSQL 18.6 shows it, even when the DELETE returns the whole row.

use crate::support::execute;

use crate::support::explain_first_col as plan;

#[test]
fn delete_scan_outputs_only_ctid() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(pk int PRIMARY KEY, c int, d text)");
    let delete = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) DELETE FROM t WHERE c = 1 RETURNING *");
    assert_eq!(
        delete,
        [
            "Delete on public.t",
            "  Output: pk, c, d",
            "  ->  Seq Scan on public.t",
            "        Output: ctid",
            "        Filter: (t.c = 1)",
        ]
    );
}
