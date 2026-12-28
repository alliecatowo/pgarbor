//! `EXPLAIN (VERBOSE)` of MERGE with RETURNING (output line from PostgreSQL 18.6).
use pgarbor_types::Datum;

use crate::support::{execute, rows};

#[test]
fn returning_list_of_merge_is_shown() {
    let (_db, mut s) = crate::support::open_main();
    let s = &mut s;
    execute(s, "CREATE TABLE tt(a int)");
    let plan = rows(
        s,
        "EXPLAIN (COSTS OFF, VERBOSE) MERGE INTO tt t USING tt s ON t.a = s.a WHEN MATCHED THEN UPDATE SET a = 1 \
         RETURNING t.*, s.*, merge_action()",
    );
    assert_eq!(plan[1], [Datum::text("  Output: t.a, s.a, MERGE_ACTION()")]);
}
