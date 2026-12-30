use pgarbor_catalog::model::{FkAction, FkMatch, IndexMethod};
use pgarbor_common::SqlState;
use pgarbor_types::{Datum, TypeId};

use super::fk_check::{index_order, mixed_nulls_error, needs_parent, parent_reference_diagnostic};
use crate::tabledesc::{FkDesc, IdxKeyDesc, IndexDesc};

fn fk_with(match_type: FkMatch, cols: Vec<i16>) -> FkDesc {
    FkDesc {
        oid: 1000,
        name: "c_a_fkey".to_string(),
        fk_table: 2000,
        fk_schema: "public".to_string(),
        fk_table_name: "c".to_string(),
        cols: cols.clone(),
        ref_table: 3000,
        ref_schema: "public".to_string(),
        ref_table_name: "p".to_string(),
        ref_cols: cols,
        ref_index: 4000,
        on_update: FkAction::NoAction,
        on_delete: FkAction::NoAction,
        match_type,
        deferrable: false,
        initially_deferred: false,
        validated: true,
        delete_set_columns: Vec::new(),
        period: false,
    }
}

#[test]
fn restrict_and_no_action_have_distinct_parent_diagnostics() {
    let fk = fk_with(FkMatch::Simple, vec![1]);
    let restrict = parent_reference_diagnostic(&fk, "Key (a)=(1)", FkAction::Restrict);
    assert_eq!(restrict.sqlstate, SqlState::RESTRICT_VIOLATION);
    assert_eq!(restrict.message, "update or delete on table \"p\" violates RESTRICT setting of foreign key constraint \"c_a_fkey\" on table \"c\"");
    assert_eq!(restrict.detail.as_deref(), Some("Key (a)=(1) is referenced from table \"c\"."));
    assert_eq!(restrict.schema.as_deref(), Some("public"));
    assert_eq!(restrict.table.as_deref(), Some("c"));
    assert_eq!(restrict.constraint.as_deref(), Some("c_a_fkey"));
    assert_eq!(restrict.position, None);

    let no_action = parent_reference_diagnostic(&fk, "Key (a)=(1)", FkAction::NoAction);
    assert_eq!(no_action.sqlstate, SqlState::FOREIGN_KEY_VIOLATION);
    assert_eq!(no_action.message, "update or delete on table \"p\" violates foreign key constraint \"c_a_fkey\" on table \"c\"");
    assert_eq!(no_action.detail.as_deref(), Some("Key (a)=(1) is still referenced from table \"c\"."));
}

#[test]
fn match_simple_skips_any_null_key() {
    let fk = fk_with(FkMatch::Simple, vec![1, 2]);
    assert!(!needs_parent(&[Datum::Int4(1), Datum::Null], &fk));
    assert!(needs_parent(&[Datum::Int4(1), Datum::Int4(2)], &fk));
}

#[test]
fn match_full_skips_all_null_and_rejects_mixed() {
    let fk = fk_with(FkMatch::Full, vec![1, 2]);
    assert!(!needs_parent(&[Datum::Null, Datum::Null], &fk));
    assert!(needs_parent(&[Datum::Int4(1), Datum::Null], &fk));
    let err = mixed_nulls_error(&fk);
    assert!(err.sqlstate == SqlState::FOREIGN_KEY_VIOLATION);
    assert_eq!(err.detail.as_deref(), Some("MATCH FULL does not allow mixing of null and nonnull key values."));
}

#[test]
fn index_order_maps_permuted_unique_index() {
    let key = |attnum: i16| IdxKeyDesc {
        column: Some(attnum),
        expr: None,
        ty: TypeId::of(23),
        descending: false,
        nulls_first: false,
        label: format!("c{attnum}"),
    };
    let idx = IndexDesc {
        valid: true,
        stale: None,
        exclusion: Vec::new(),
        without_overlaps: false,
        oid: 4000,
        name: "p_pkey".to_string(),
        unique: true,
        primary: true,
        deferrable: false,
        nulls_not_distinct: false,
        keys: vec![key(2), key(1)],
        include: Vec::new(),
        key_cols: Vec::new(),
        predicate: None,
        constraint: None,
        method: IndexMethod::Btree,
        checks: Vec::new(),
        rules: Vec::new(),
        key_options: Vec::new(),
        returned: Vec::new(),
        support: Vec::new(),
        options: Vec::new(),
    };
    assert_eq!(index_order(&idx, &[1, 2]).unwrap(), vec![1, 0]);
    assert!(index_order(&idx, &[1, 3]).is_err());
}
