//! What `CREATE TYPE .. AS RANGE` makes. The messages are PostgreSQL 18.6's.

use crate::support;

use support::{execute, rows, seen};

#[test]
fn a_range_casts_to_its_multirange() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE tr AS RANGE (subtype = text, collation = \"C\")");
    assert_eq!(rows(&mut s, "SELECT tr('a', 'c')::tr_multirange = tr_multirange(tr('a', 'c'))").len(), 1);
}

#[test]
fn a_range_is_no_member_of_its_subtype() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TYPE two AS (a int)");
    execute(&mut s, "CREATE TYPE two_range AS RANGE (subtype = two)");
    assert_eq!(
        seen(&mut s, "ALTER TYPE two ADD ATTRIBUTE c two_multirange"),
        "42P16 composite type two cannot be made a member of itself"
    );
}
