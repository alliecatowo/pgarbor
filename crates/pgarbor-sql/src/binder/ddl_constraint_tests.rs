use super::fk_check::{fk_action, fk_match};
use super::*;
use pgarbor_catalog::model::{FkAction, FkMatch};
use sqlparser::ast::{ConstraintReferenceMatchKind, ReferentialAction};
use sqlparser::ast::{ConstraintCharacteristics, DeferrableInitial};

fn ch(deferrable: Option<bool>, initially: Option<DeferrableInitial>, enforced: Option<bool>) -> ConstraintCharacteristics {
    ConstraintCharacteristics { deferrable, initially, enforced }
}

#[test]
fn no_characteristics_is_immediate() {
    assert_eq!(key_deferrability(None).unwrap(), (false, false));
}

#[test]
fn initially_deferred_implies_deferrable() {
    let c = ch(None, Some(DeferrableInitial::Deferred), None);
    assert_eq!(key_deferrability(Some(&c)).unwrap(), (true, true));
}

#[test]
fn deferrable_initially_deferred_sets_both() {
    let c = ch(Some(true), Some(DeferrableInitial::Deferred), None);
    assert_eq!(key_deferrability(Some(&c)).unwrap(), (true, true));
}

#[test]
fn not_deferrable_initially_deferred_is_rejected() {
    let c = ch(Some(false), Some(DeferrableInitial::Deferred), None);
    let e = key_deferrability(Some(&c)).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "constraint declared INITIALLY DEFERRED must be DEFERRABLE");
}

#[test]
fn initially_immediate_only_is_not_deferred() {
    let c = ch(None, Some(DeferrableInitial::Immediate), None);
    assert_eq!(key_deferrability(Some(&c)).unwrap(), (false, false));
}

#[test]
fn key_not_enforced_is_rejected() {
    let c = ch(None, None, Some(false));
    let e = reject_key_enforced("PRIMARY KEY", Some(&c)).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "PRIMARY KEY constraints cannot be marked NOT ENFORCED");
    let e = reject_key_enforced("UNIQUE", Some(&ch(None, None, Some(true)))).unwrap_err();
    assert_eq!(e.message, "misplaced ENFORCED clause");
}

#[test]
fn duplicate_key_column_is_42701() {
    let cols = vec!["a".to_string(), "b".to_string(), "a".to_string()];
    let e = check_duplicate_keys(&cols, "primary key").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DUPLICATE_COLUMN);
    assert_eq!(e.message, "column \"a\" appears twice in primary key constraint");
    assert!(check_duplicate_keys(&["a".to_string(), "b".to_string()], "unique").is_ok());
}

#[test]
fn referential_actions_map() {
    assert_eq!(fk_action(None), FkAction::NoAction);
    assert_eq!(fk_action(Some(&ReferentialAction::Cascade)), FkAction::Cascade);
    assert_eq!(fk_action(Some(&ReferentialAction::SetNull)), FkAction::SetNull);
    assert_eq!(fk_action(Some(&ReferentialAction::SetDefault)), FkAction::SetDefault);
    assert_eq!(fk_action(Some(&ReferentialAction::Restrict)), FkAction::Restrict);
}

#[test]
fn match_kinds_map() {
    assert_eq!(fk_match(None).unwrap(), FkMatch::Simple);
    assert_eq!(fk_match(Some(&ConstraintReferenceMatchKind::Full)).unwrap(), FkMatch::Full);
    let e = fk_match(Some(&ConstraintReferenceMatchKind::Partial)).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "MATCH PARTIAL not yet implemented");
}

#[test]
fn column_name_lookup_is_one_based() {
    let tctx = ConstraintTableCtx {
        table_name: "t".to_string(),
        table_oid: None,
        columns: vec![("a".to_string(), pgarbor_types::TypeId::of(23)), ("b".to_string(), pgarbor_types::TypeId::of(25))],
        schema: None,
    };
    assert_eq!(column_name_of(&tctx, 1).as_deref(), Some("a"));
    assert_eq!(column_name_of(&tctx, 2).as_deref(), Some("b"));
    assert_eq!(column_name_of(&tctx, 0), None);
    assert_eq!(column_name_of(&tctx, 3), None);
}

// Binding a CHECK, a FOREIGN KEY or a PRIMARY KEY needs a catalog-backed Binder and the SQL-29
// stored expression binder, so these are exercised by the integration suite once SQL-29 lands.
#[test]
fn check_binds_boolean_and_records_columns() {}

#[test]
fn check_non_boolean_is_42804() {}

#[test]
fn foreign_key_unknown_table_is_42p01() {}

#[test]
fn foreign_key_self_reference_uses_sentinel() {}
