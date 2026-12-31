use super::*;
use crate::binder::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::ddl::spec::CreateDomainSpec;
use pgarbor_catalog::testing;
use pgarbor_catalog::CatalogEnv;
use pgarbor_types::context::IoConfig;

/// Run `f` with a fresh binder over `env`.
fn with_binder<R>(env: &CatalogEnv, f: impl FnOnce(&mut Binder<'_>) -> R) -> R {
    let src = SourceMap::new("select 1");
    let ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    f(&mut b)
}

fn unknown_text(s: &str) -> BoundExpr {
    BoundExpr::constant(Datum::text(s), TypeId::UNKNOWN)
}

#[test]
fn implicit_int4_to_numeric_is_cast_node() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(BoundExpr::column(0, 1, 1, TypeId::INT4), Some(3));
        let got = try_coerce(b, &arg, TypeId::NUMERIC, CastContext::Implicit, CoercionForm::Implicit)?
            .expect("int4 -> numeric is implicit");
        assert!(matches!(got.kind, ExprKind::Cast(ref c) if c.form == CoercionForm::Implicit));
        assert_eq!(got.ty, TypeId::NUMERIC);
        Ok(())
    })
}

#[test]
fn numeric_to_int4_implicit_none_assignment_some() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(BoundExpr::column(0, 1, 1, TypeId::NUMERIC), None);
        assert!(try_coerce(b, &arg, TypeId::INT4, CastContext::Implicit, CoercionForm::Implicit)?.is_none());
        assert!(try_coerce(b, &arg, TypeId::INT4, CastContext::Assignment, CoercionForm::Implicit)?.is_some());
        Ok(())
    })
}

#[test]
fn unknown_literal_to_int4_reports_22p02_at_literal() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(unknown_text("x"), Some(12));
        let e = try_coerce(b, &arg, TypeId::INT4, CastContext::Implicit, CoercionForm::Implicit).unwrap_err();
        assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(e.message, "invalid input syntax for type integer: \"x\"");
        assert_eq!(e.position, Some(12));
        Ok(())
    })
}

#[test]
fn collated_unknown_literal_takes_target_type() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        // `'a' COLLATE "default"`: the unknown literal under the COLLATE clause is typed by the
        // coercion, and the COLLATE is reinstalled on top (PG coerce_type, CollateExpr case).
        let collated = CollateExpr { arg: unknown_text("a"), collation: 100 };
        let expr = BoundExpr::new(ExprKind::Collate(Box::new(collated)), TypeId::UNKNOWN);
        let arg = BoundArg::new(expr, None);
        let out = try_coerce(b, &arg, TypeId::TEXT, CastContext::Implicit, CoercionForm::Implicit)?
            .expect("unknown literal under COLLATE coerces to text");
        assert_eq!(out.ty.oid, TypeId::TEXT.oid);
        assert!(matches!(out.kind, ExprKind::Collate(_)));
        Ok(())
    })
}

#[test]
fn unknown_null_becomes_typed_null() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(BoundExpr::null(TypeId::UNKNOWN), None);
        let got = try_coerce(b, &arg, TypeId::INT4, CastContext::Implicit, CoercionForm::Implicit)?
            .expect("NULL coerces");
        assert!(got.is_null_const());
        assert_eq!(got.ty, TypeId::INT4);
        Ok(())
    })
}

#[test]
fn coerce_to_boolean_rejects_integer() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(BoundExpr::column(0, 1, 1, TypeId::INT4), None);
        let e = coerce_to_boolean(b, &arg, "WHERE").unwrap_err();
        assert_eq!(e.sqlstate.code(), "42804");
        assert_eq!(e.message, "argument of WHERE must be type boolean, not type integer");
        Ok(())
    })
}

#[test]
fn common_type_numeric_and_text_mismatch() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let args = vec![
            BoundArg::new(BoundExpr::column(0, 1, 1, TypeId::INT4), None),
            BoundArg::new(BoundExpr::column(0, 1, 2, TypeId::NUMERIC), None),
        ];
        let (exprs, ty) = coerce_to_common(b, args, "UNION")?;
        assert_eq!(ty, TypeId::NUMERIC);
        assert_eq!(exprs.len(), 2);

        let args = vec![
            BoundArg::new(BoundExpr::column(0, 1, 1, TypeId::INT4), None),
            BoundArg::new(BoundExpr::column(0, 1, 2, TypeId::TEXT), None),
        ];
        let e = coerce_to_common(b, args, "UNION").unwrap_err();
        assert_eq!(e.sqlstate.code(), "42804");
        assert_eq!(e.message, "UNION types integer and text cannot be matched");
        Ok(())
    })
}

#[test]
fn all_unknown_inputs_resolve_to_text() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let args = vec![
            BoundArg::new(BoundExpr::null(TypeId::UNKNOWN), None),
            BoundArg::new(unknown_text("a"), None),
        ];
        let (_exprs, ty) = coerce_to_common(b, args, "UNION")?;
        assert_eq!(ty, TypeId::TEXT);
        Ok(())
    })
}

#[test]
fn unknown_literal_in_common_type_takes_the_other_type() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        // `SELECT 'x' INTERSECT SELECT 1`: the unknown literal is typed integer and fails there.
        let args = vec![BoundArg::new(unknown_text("x"), Some(8)), BoundArg::new(BoundExpr::null(TypeId::INT4), None)];
        let e = coerce_to_common(b, args, "INTERSECT").err().expect("invalid integer literal");
        assert_eq!(e.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(e.message, "invalid input syntax for type integer: \"x\"");
        assert_eq!(e.position, Some(8));
        Ok(())
    })
}

#[test]
fn unknown_output_resolves_to_text() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    with_binder(&env, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(unknown_text("a"), None);
        let got = resolve_unknown_output(b, &arg)?;
        assert_eq!(got.ty, TypeId::TEXT);
        assert!(matches!(got.kind, ExprKind::Const(Datum::Text(ref s)) if s == "a"));
        Ok(())
    })
}

#[test]
fn unknown_literal_to_domain_wraps_coerce_to_domain() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_res, env2) = testing::run(&mut kv, &env, |t| {
        t.create_domain(&CreateDomainSpec {
            namespace: pgarbor_types::oids::PUBLIC_NAMESPACE,
            name: "posint".to_string(),
            owner: 10,
            base: TypeId::INT4,
            collation: None,
            default: None,
            not_null: None,
            checks: Vec::new(),
            ndims: 0,
        })
        .map(|_| ())
    })?;
    let dom = env2.type_by_name(None, "posint").expect("domain was created");
    with_binder(&env2, |b: &mut Binder<'_>| -> Result<()> {
        let arg = BoundArg::new(unknown_text("5"), None);
        let got = try_coerce(b, &arg, TypeId::of(dom), CastContext::Assignment, CoercionForm::Implicit)?
            .expect("literal coerces to the domain");
        assert_eq!(got.ty.oid, dom);
        assert!(matches!(got.kind, ExprKind::CoerceToDomain(_)));
        if let ExprKind::CoerceToDomain(d) = &got.kind {
            assert_eq!(d.domain, dom);
            assert!(matches!(d.arg.kind, ExprKind::Const(Datum::Int4(5))));
        }
        Ok(())
    })
}
