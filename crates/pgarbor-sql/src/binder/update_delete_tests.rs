use super::*;

fn set_col(attnum: i16, name: &str, generated: bool, identity_always: bool) -> SetCol {
    SetCol { attnum, name: name.to_string(), ty: TypeId::of(oids::INT4), generated, identity_always }
}

#[test]
fn default_keyword_is_unquoted_default_identifier_only() {
    assert!(is_default_keyword(&Expr::Identifier(Ident::new("DEFAULT"))));
    assert!(is_default_keyword(&Expr::Identifier(Ident::new("default"))));
    let mut quoted = Ident::new("default");
    quoted.quote_style = Some('"');
    assert!(!is_default_keyword(&Expr::Identifier(quoted)));
    assert!(!is_default_keyword(&Expr::Identifier(Ident::new("defaults"))));
}

#[test]
fn duplicate_assignment_is_42601_without_position() {
    let mut seen: Vec<i16> = Vec::new();
    assert!(claim(&mut seen, &set_col(1, "a", false, false)).is_ok());
    let err = claim(&mut seen, &set_col(1, "a", false, false)).err().expect("duplicate must fail");
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(err.message, "multiple assignments to same column \"a\"");
    assert_eq!(err.position, None);
    assert!(claim(&mut seen, &set_col(2, "b", false, false)).is_ok());
}

#[test]
fn generated_column_accepts_only_default() {
    let g = set_col(2, "g", true, false);
    assert!(check_default_only(&g, true).is_ok());
    let err = check_default_only(&g, false).err().expect("non-default must fail");
    assert_eq!(err.sqlstate.code(), "428C9");
    assert_eq!(err.message, "column \"g\" can only be updated to DEFAULT");
    assert_eq!(err.detail.as_deref(), Some("Column \"g\" is a generated column."));
}

#[test]
fn identity_always_column_accepts_only_default() {
    let id = set_col(1, "id", false, true);
    assert!(check_default_only(&id, true).is_ok());
    let err = check_default_only(&id, false).err().expect("non-default must fail");
    assert_eq!(err.sqlstate.code(), "428C9");
    assert_eq!(err.message, "column \"id\" can only be updated to DEFAULT");
    assert_eq!(
        err.detail.as_deref(),
        Some("Column \"id\" is an identity column defined as GENERATED ALWAYS.")
    );
}

#[test]
fn plain_column_accepts_any_value() {
    let a = set_col(1, "a", false, false);
    assert!(check_default_only(&a, false).is_ok());
}

#[test]
fn update_and_delete_register_target_once() {
    use crate::binder::context::{BindContext, BindSession};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;

    let (mut kv, env) = testing::bootstrapped().unwrap();
    let spec = CreateTableSpec {
        namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
        name: "t".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4)), ColumnSpec::new("b", TypeId::of(oids::TEXT))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_r, env2) = testing::run(&mut kv, &env, |t| {
        t.create_table(&spec)?;
        Ok(())
    })
    .unwrap();
    let ctx = BindContext {
        env: &env2,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    for sql in ["UPDATE t SET b = b || '!' WHERE a = 1", "DELETE FROM t WHERE a = 2", "UPDATE t x SET b = 'q' WHERE x.a = 1"] {
        let raw = crate::parser::parse_one(sql).unwrap();
        crate::binder::bind(&raw, &ctx).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}
