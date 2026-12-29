use super::*;

#[test]
fn rename_index_tag_is_alter_index() {
    let a = AlterAction::RenameRelation {
        rel: 16400,
        new_name: "i2".to_string(),
        keyword: AlterRelKeyword::Index,
    };
    assert_eq!(a.tag(), "ALTER INDEX");
    let s = AlterAction::RenameSchema { old: "a".to_string(), new: "b".to_string() };
    assert_eq!(s.tag(), "ALTER SCHEMA");
}

#[test]
fn domain_error_messages_match_oracle() {
    let n = not_null_error("public", "t", "a");
    assert_eq!(n.sqlstate, SqlState::NOT_NULL_VIOLATION);
    assert_eq!(n.message, "column \"a\" of table \"t\" contains null values");
    assert_eq!(n.table.as_deref(), Some("t"));
    assert_eq!(n.column.as_deref(), Some("a"));

    let c = domain_check_error("public", "t", "a");
    assert_eq!(c.sqlstate, SqlState::CHECK_VIOLATION);
    assert_eq!(c.message, "column \"a\" of table \"t\" contains values that violate the new constraint");
}

#[test]
fn attnum_to_slot_and_null_padding() {
    assert!(slot_index(0).is_err());
    assert_eq!(slot_index(1).ok(), Some(0));
    assert_eq!(slot_index(3).ok(), Some(2));
    let row = vec![Datum::Int4(1), Datum::Null];
    assert!(!is_null_at(&row, 0));
    assert!(is_null_at(&row, 1));
    assert!(is_null_at(&row, 5));
}
