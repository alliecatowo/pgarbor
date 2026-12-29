use super::*;
use pgarbor_catalog::model::GeneratedKind;
use pgarbor_types::TypeId;

fn column(attnum: i16, name: &str, identity: Option<IdentityKind>, generated: bool) -> TargetColumn {
    TargetColumn {
        attnum,
        name: name.to_string(),
        ty: TypeId::INT4,
        dropped: false,
        not_null: false,
        collation: 0,
        default: None,
        identity,
        generated: if generated {
            Some((GeneratedKind::Stored, BoundExpr::bool_const(true)))
        } else {
            None
        },
    }
}

fn table(columns: Vec<TargetColumn>) -> TargetTable {
    TargetTable {
        oid: 16384,
        namespace: 2200,
        schema: "public".to_string(),
        name: "t".to_string(),
        kind: pgarbor_catalog::model::RelKind::Table,
        columns,
        checks: Vec::new(),
        wco: Vec::new(),
        check_as: None,
        requires: Vec::new(),
    }
}

#[test]
fn identity_always_error_text() {
    let e = identity_always_error("id");
    assert_eq!(e.sqlstate.code(), "428C9");
    assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"id\"");
    assert_eq!(e.detail.as_deref(), Some("Column \"id\" is an identity column defined as GENERATED ALWAYS."));
    assert_eq!(e.hint.as_deref(), Some("Use OVERRIDING SYSTEM VALUE to override."));
}

#[test]
fn generated_column_error_text() {
    let e = generated_column_error("g");
    assert_eq!(e.sqlstate.code(), "428C9");
    assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"g\"");
    assert_eq!(e.detail.as_deref(), Some("Column \"g\" is a generated column."));
    assert!(e.hint.is_none());
}

#[test]
fn supplied_fate_rules() {
    let always = column(1, "id", Some(IdentityKind::Always), false);
    assert!(supplied_fate(&always, None).is_err());
    assert!(matches!(supplied_fate(&always, Some(Overriding::System)), Ok(SuppliedFate::Keep)));
    assert!(matches!(supplied_fate(&always, Some(Overriding::User)), Ok(SuppliedFate::UseDefault)));
    let generated = column(2, "g", None, true);
    assert!(supplied_fate(&generated, Some(Overriding::System)).is_err());
    let plain = column(3, "v", None, false);
    assert!(matches!(supplied_fate(&plain, None), Ok(SuppliedFate::Keep)));
}

#[test]
fn implicit_list_includes_generated_columns() {
    let t = table(vec![
        column(1, "a", None, false),
        column(2, "b", None, true),
        column(3, "c", Some(IdentityKind::ByDefault), false),
    ]);
    assert_eq!(implicit_column_list(&t), vec![1, 2, 3]);
}

#[test]
fn default_cell_for_overridden_identity() {
    let t = table(vec![column(1, "id", Some(IdentityKind::Always), false)]);
    let cell = BoundExpr::constant(pgarbor_types::Datum::Null, TypeId::INT4);
    let out = bind_value_cell(&t, 1, cell, Some(Overriding::User)).ok();
    assert_eq!(out.map(|e| e.kind), Some(ExprKind::SetToDefault { attnum: 1 }));
}
