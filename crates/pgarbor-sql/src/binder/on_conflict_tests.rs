use super::*;

#[test]
fn candidate_requires_unique_valid_total_non_partial() {
    assert_eq!(candidate_key_set(IndexFlags { unique: false, exclusion: false, valid: true, partial: false }, &[Some(1)]), None);
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: true, valid: true, partial: false }, &[Some(1)]), None);
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: false, partial: false }, &[Some(1)]), None);
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: true }, &[Some(1)]), None);
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: false }, &[]), None);
}

#[test]
fn an_expression_key_of_a_constraint_reads_the_whole_row() {
    let mut access = AccessNeeded::default();
    mark_target_reads(&mut access, &[2], [1, 2, 4].into_iter());
    assert_eq!(access.select_cols, vec![2]);
    mark_target_reads(&mut access, &[2, 0], [1, 2, 4].into_iter());
    assert_eq!(access.select_cols, vec![1, 2, 4]);
}

#[test]
fn expression_keys_leave_the_plain_set_alone() {
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: false }, &[Some(1), None]), Some(vec![1]));
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: false }, &[None]), Some(Vec::new()));
}

#[test]
fn inference_element_positions_move_into_the_query() {
    let e = PgError::unimplemented("SQL-27", "x").with_position(3);
    assert_eq!(rebase_position(e, Some(10)).position, Some(12));
    let e = PgError::unimplemented("SQL-27", "x");
    assert_eq!(rebase_position(e, Some(10)).position, Some(10));
    let e = PgError::unimplemented("SQL-27", "x").with_position(3);
    assert_eq!(rebase_position(e, None).position, Some(3));
}

#[test]
fn candidate_set_is_sorted_and_deduplicated() {
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: false }, &[Some(3), Some(1), Some(3)]), Some(vec![1, 3]));
    assert_eq!(candidate_key_set(IndexFlags { unique: true, exclusion: false, valid: true, partial: false }, &[Some(2)]), Some(vec![2]));
}

#[test]
fn no_arbiter_error_is_42p10_with_pg_text() {
    let e = no_arbiter_error();
    assert!(e.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
    assert_eq!(
        e.message,
        "there is no unique or exclusion constraint matching the ON CONFLICT specification"
    );
    assert!(e.position.is_none());
}

#[test]
fn do_update_without_target_hint_text() {
    let e = PgError::syntax(
        "ON CONFLICT DO UPDATE requires inference specification or constraint name",
        None,
    )
    .with_hint("For example, ON CONFLICT (column_name).");
    assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
    assert_eq!(e.hint.as_deref(), Some("For example, ON CONFLICT (column_name)."));
}
