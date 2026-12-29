use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{CoercionForm, ExprKind};
use pgarbor_types::cast::plan_cast;
use pgarbor_types::IoConfig;
use std::cell::Cell;

/// Run `f` over a fresh executor with a bootstrapped catalog and an in-memory transaction.
fn run<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut txn = MemTxn::new();
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn int4(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}

#[test]
fn int4_to_int8_cast() {
    run(|ex| {
        let plan = plan_cast(&ex.se().env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?;
        let c = CastExpr { arg: int4(7), plan, form: CoercionForm::Explicit };
        let d = eval_cast(ex, &c, TypeId::INT8, &[])?;
        assert!(matches!(d, Datum::Int8(7)));
        Ok(())
    })
    .unwrap();
}

#[test]
fn text_to_int4_failure_message() {
    let err = run(|ex| {
        let plan = plan_cast(&ex.se().env, TypeId::TEXT, TypeId::INT4, CastContext::Explicit)?;
        let arg = BoundExpr::constant(Datum::Text("abc".to_string()), TypeId::TEXT);
        let c = CastExpr { arg, plan, form: CoercionForm::Explicit };
        eval_cast(ex, &c, TypeId::INT4, &[])
    })
    .unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P02");
    assert_eq!(err.message, "invalid input syntax for type integer: \"abc\"");
}

#[test]
fn array_element_and_slice() {
    run(|ex| {
        let elements = vec![int4(10), int4(20), int4(30)];
        let arr = ArrayExpr { elements, elem_type: TypeId::INT4.oid, multidims: false };
        let array = BoundExpr::new(ExprKind::Array(Box::new(arr)), TypeId::INT4_ARRAY);

        // ARRAY[10,20,30][2] = 20
        let element = SubscriptExpr {
            array: array.clone(),
            subscripts: vec![SubscriptItem { lower: Some(int4(2)), upper: None }],
            is_slice: false,
        };
        assert!(matches!(eval_subscript(ex, &element, TypeId::INT4, &[])?, Datum::Int4(20)));

        // ARRAY[10,20,30][5] = NULL
        let missing = SubscriptExpr {
            array: array.clone(),
            subscripts: vec![SubscriptItem { lower: Some(int4(5)), upper: None }],
            is_slice: false,
        };
        assert!(matches!(eval_subscript(ex, &missing, TypeId::INT4, &[])?, Datum::Null));

        // ARRAY[10,20,30][2:3] = {20,30}
        let slice = SubscriptExpr {
            array,
            subscripts: vec![SubscriptItem { lower: Some(int4(2)), upper: Some(int4(3)) }],
            is_slice: true,
        };
        match eval_subscript(ex, &slice, TypeId::INT4_ARRAY, &[])? {
            Datum::Array(a) => assert_eq!(a.items, vec![Datum::Int4(20), Datum::Int4(30)]),
            other => panic!("expected an array, got {other:?}"),
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn row_field_select() {
    run(|ex| {
        let args = vec![
            int4(1),
            BoundExpr::constant(Datum::Text("x".to_string()), TypeId::TEXT),
        ];
        let row = RowExpr { args, names: vec!["a".to_string(), "b".to_string()], explicit_cast: false, join_alias: None, version: None };
        let record = BoundExpr::new(ExprKind::Row(Box::new(row)), TypeId::of(2249));
        let sel = FieldSelect { arg: record, field: 2, field_name: "b".to_string() };
        match eval_field_select(ex, &sel, TypeId::TEXT, &[])? {
            Datum::Text(s) => assert_eq!(s, "x"),
            other => panic!("expected text, got {other:?}"),
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn coerce_assignment_identity_needs_no_cast() {
    run(|ex| {
        let v = coerce_assignment(ex, Datum::Int4(3), TypeId::INT4, TypeId::INT4)?;
        assert!(matches!(v, Datum::Int4(3)));
        let n = coerce_assignment(ex, Datum::Null, TypeId::INT4, TypeId::INT8)?;
        assert!(matches!(n, Datum::Null));
        Ok(())
    })
    .unwrap();
}

#[test]
fn builtin_information_schema_domain_resolves() {
    run(|ex| {
        // information_schema.sql_identifier (13312), a builtin domain over `name`.
        assert_eq!(domain_name(ex, 13312)?, "sql_identifier");
        let rt = domain_rt(ex, 13312)?;
        assert!(!rt.not_null && rt.checks.is_empty());
        assert!(domain_rt(ex, 999_999).is_err());
        Ok(())
    })
    .unwrap();
}

#[test]
fn record_coerce_to_record_preserves_composite_stamp() {
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let spec = pgarbor_catalog::ddl::spec::CreateCompositeSpec {
        namespace: 2200,
        name: "pair_d_p2_4".into(),
        owner: 10,
        attributes: vec![
            pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4),
            pgarbor_catalog::ddl::spec::ColumnSpec::new("b", TypeId::TEXT),
        ],
    };
    let mut rel_oid = 0;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        rel_oid = t.create_composite(&spec)?;
        Ok(())
    })
    .unwrap();
    let oid = env.snapshot().relation(rel_oid).unwrap().rowtype;
    let guc = crate::context::NoGuc;
    let svc = crate::context::NoServices;
    let rng = std::cell::Cell::new(1);
    let mut txn = crate::memtxn::MemTxn::new();
    txn.kv = kv;
    let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let stamped = crate::record_check::new_row(&cx, oid, vec![Datum::Int4(1), Datum::Text("hi".into())]);
    let plan = CastPlan {
        from: TypeId::of(oid),
        to: TypeId::RECORD,
        context: CastContext::Implicit,
        steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
    };
    let out = run_cast(&mut cx, &plan, stamped, TypeId::of(oid), TypeId::RECORD).unwrap();
    match out {
        Datum::Record(rec) => {
            assert_eq!(rec.stamp().map(|s| s.type_oid()), Some(oid));
            assert_eq!(rec.as_slice(), &[Datum::Int4(1), Datum::Text("hi".into())]);
        }
        other => panic!("expected stamped record, got {other:?}"),
    }
}

#[test]
fn record_coerce_anon_shaped_to_shapeless_preserves_shape() {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let shape_ty = pgarbor_types::anon_record::record_type(&env, [TypeId::INT4, TypeId::TEXT]).unwrap();
    let guc = crate::context::NoGuc;
    let svc = crate::context::NoServices;
    let rng = std::cell::Cell::new(1);
    let mut txn = crate::memtxn::MemTxn::new();
    txn.kv = kv;
    let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let shaped = Datum::Record(
        pgarbor_types::composite::Record::from(vec![Datum::Int4(7), Datum::Text("ok".into())])
            .with_shape(shape_ty.typmod),
    );
    let plan = CastPlan {
        from: shape_ty,
        to: TypeId::RECORD,
        context: CastContext::Implicit,
        steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
    };
    let out = run_cast(&mut cx, &plan, shaped, shape_ty, TypeId::RECORD).unwrap();
    match out {
        Datum::Record(rec) => {
            assert_eq!(rec.shape(), Some(shape_ty.typmod));
            assert_eq!(rec.stamp(), None);
            assert_eq!(rec.as_slice(), &[Datum::Int4(7), Datum::Text("ok".into())]);
        }
        other => panic!("expected shaped anonymous record, got {other:?}"),
    }
}

#[test]
fn record_coerce_named_composite_to_shaped_anon_drops_stamp() {
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let spec = pgarbor_catalog::ddl::spec::CreateCompositeSpec {
        namespace: 2200,
        name: "pair_c_p1_1".into(),
        owner: 10,
        attributes: vec![
            pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4),
            pgarbor_catalog::ddl::spec::ColumnSpec::new("b", TypeId::TEXT),
        ],
    };
    let mut rel_oid = 0;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        rel_oid = t.create_composite(&spec)?;
        Ok(())
    })
    .unwrap();
    let oid = env.snapshot().relation(rel_oid).unwrap().rowtype;
    let shape_ty = pgarbor_types::anon_record::record_type(&env, [TypeId::INT8, TypeId::TEXT]).unwrap();
    let guc = crate::context::NoGuc;
    let svc = crate::context::NoServices;
    let rng = std::cell::Cell::new(1);
    let mut txn = crate::memtxn::MemTxn::new();
    txn.kv = kv;
    let se = SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let stamped = crate::record_check::new_row(&cx, oid, vec![Datum::Int4(9), Datum::Text("hey".into())]);
    let plan = CastPlan {
        from: TypeId::of(oid),
        to: shape_ty,
        context: CastContext::Implicit,
        steps: vec![CastStep::RecordCoerce { to: shape_ty }],
    };
    let out = run_cast(&mut cx, &plan, stamped, TypeId::of(oid), shape_ty).unwrap();
    match out {
        Datum::Record(rec) => {
            assert_eq!(rec.stamp(), None);
            assert_eq!(rec.shape(), Some(shape_ty.typmod));
            assert_eq!(rec.as_slice(), &[Datum::Int8(9), Datum::Text("hey".into())]);
        }
        other => panic!("expected shaped anonymous record without stamp, got {other:?}"),
    }
}
