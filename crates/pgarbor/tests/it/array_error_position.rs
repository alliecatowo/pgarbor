//! The cursor of an error about an `ARRAY[..]` value points at the keyword of the element that fails,
//! which for a nested array is the inner `ARRAY`, as PostgreSQL 18.6 prints it.

use crate::support::session;
use pgarbor::Database;

#[test]
fn a_nested_array_that_cannot_match_its_siblings_points_at_its_keyword() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT ARRAY[1, ARRAY[2]]";
    let error = s.simple_query(sql).err().expect("type mismatch");
    assert_eq!(error.message, "ARRAY types integer and integer[] cannot be matched");
    assert_eq!(error.position, Some(sql.rfind("ARRAY").expect("inner keyword") as u32 + 1));
}

#[test]
fn an_inner_array_of_the_wrong_element_type_points_at_its_keyword() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT ARRAY[ARRAY[1], ARRAY['a']]";
    let error = s.simple_query(sql).err().expect("type mismatch");
    assert_eq!(error.message, "ARRAY could not convert type text[] to integer[]");
    assert_eq!(error.position, Some(sql.rfind("ARRAY").expect("inner keyword") as u32 + 1));
}
