use super::*;
use super::record_cmp::{image_eq_value, image_ord_value, record_eq_value};
use crate::context::{CompositeField, IoConfig, TestSession, TypeEnv};
use std::cmp::Ordering;
use crate::registry::{builtin_env, BuiltinTypeEnv, TypeInfo};
use std::sync::Arc;

const ROW_OID: Oid = 900_001;

/// Builtin types plus one anonymous-free composite `row(a int4, b text)` with a dropped column.
struct RowEnv(&'static BuiltinTypeEnv);

impl TypeEnv for RowEnv {
    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        self.0.type_info(oid)
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        self.0.type_by_name(schema, typname)
    }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        if type_oid != ROW_OID {
            return None;
        }
        Some(Arc::from(vec![
            CompositeField { name: "a".to_string(), type_id: TypeId::of(oids::INT4), dropped: false, collation: 0 },
            CompositeField { name: "gone".to_string(), type_id: TypeId::of(oids::INT4), dropped: true, collation: 0 },
            CompositeField { name: "b".to_string(), type_id: TypeId::of(oids::TEXT), dropped: false, collation: 0 },
        ]))
    }
}

fn row_type() -> TypeId {
    TypeId::of(ROW_OID)
}

#[test]
fn output_record_matches_pg_quoting() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(builtin_env(), &cfg);
    let types = [TypeId::of(oids::INT4), TypeId::of(oids::TEXT), TypeId::of(oids::TEXT)];
    let vals = [Datum::Int4(1), Datum::Text("a b".into()), Datum::Null];
    assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"a b\",)");
    let vals = [Datum::Int4(1), Datum::Text("a\"b".into()), Datum::Null];
    assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"a\"\"b\",)");
    let vals = [Datum::Int4(1), Datum::Text(String::new()), Datum::Null];
    assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"\",)");
}

#[test]
fn input_parses_fields_and_reports_pg_errors() {
    let env = RowEnv(builtin_env());
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(&env, &cfg);
    match input(&ctx, row_type(), "(7,\"x y\")") {
        Ok(Datum::Record(v)) => {
            assert_eq!(v.len(), 3);
            assert_eq!(v[0], Datum::Int4(7));
            assert_eq!(v[1], Datum::Null);
            assert_eq!(v[2], Datum::Text("x y".into()));
        }
        Ok(other) => panic!("unexpected {other:?}"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(input(&ctx, row_type(), "(1)").is_err());
    assert!(input(&ctx, row_type(), "(1,a,b) x").is_err());
    assert!(input(&ctx, TypeId::of(oids::RECORD), "(1,a)").is_err());
}

#[test]
fn output_skips_dropped_columns() {
    let env = RowEnv(builtin_env());
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(&env, &cfg);
    let v = Datum::record(vec![Datum::Int4(5), Datum::Null, Datum::Text(String::new())]);
    assert_eq!(output(&ctx, row_type(), &v).unwrap(), "(5,\"\")");
}

#[test]
fn anonymous_eq_with_null_is_unknown_type() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let types = [TypeId::of(oids::RECORD)];
    let fctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &types,
        result_type: TypeId::of(oids::BOOL),
        collation: 0,
    };
    let a = Datum::record(vec![Datum::Int4(1), Datum::Null]);
    assert!(record_eq_value(&fctx, &a, &a).is_err());
    let b = Datum::record(vec![Datum::Int4(2), Datum::Null]);
    assert!(!record_eq_value(&fctx, &a, &b).unwrap());
}

#[test]
fn record_image_order_follows_postgres_datum_words_and_stored_bytes() {
    // Oracle (PostgreSQL 18.6): btrecordimagecmp and record_image_lt on these rows.
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let types = [TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)];
    let fctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &types,
        result_type: TypeId::of(oids::INT4),
        collation: 0,
    };
    let row = |v: Vec<Datum>| Datum::record(v);
    let cmp = |a: Datum, b: Datum| image_ord_value(&fctx, &a, &b).unwrap();
    assert_eq!(cmp(row(vec![Datum::Int4(256)]), row(vec![Datum::Int4(1)])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Int4(-1)]), row(vec![Datum::Int4(1)])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Int8(1)]), row(vec![Datum::Int8(256)])), Ordering::Less);
    assert_eq!(cmp(row(vec![Datum::Int2(-1)]), row(vec![Datum::Int2(1)])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Float8(1.5)]), row(vec![Datum::Float8(2.5)])), Ordering::Less);
    assert_eq!(cmp(row(vec![Datum::Float8(-1.5)]), row(vec![Datum::Float8(1.5)])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Float4(-1.0)]), row(vec![Datum::Float4(1.0)])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Oid(1)]), row(vec![Datum::Oid(256)])), Ordering::Less);
    assert_eq!(cmp(row(vec![Datum::Date(7305)]), row(vec![Datum::Date(-365)])), Ordering::Less);
    assert_eq!(cmp(row(vec![Datum::Bool(false)]), row(vec![Datum::Bool(true)])), Ordering::Less);
    assert_eq!(cmp(row(vec![Datum::Text("ab".into())]), row(vec![Datum::Text("a".into())])), Ordering::Greater);
    assert_eq!(cmp(row(vec![Datum::Bytea(vec![1])]), row(vec![Datum::Bytea(vec![1, 0])])), Ordering::Less);
    let num = |s: &str| {
        let d: bigdecimal::BigDecimal = s.parse().unwrap();
        Datum::Numeric(crate::numeric::Numeric::from_decimal(d))
    };
    assert_eq!(cmp(row(vec![num("1.0")]), row(vec![num("1.00")])), Ordering::Greater);
    assert_eq!(cmp(row(vec![num("12")]), row(vec![num("2")])), Ordering::Greater);
    assert_eq!(cmp(row(vec![num("1.5")]), row(vec![num("2.5")])), Ordering::Less);
}

#[test]
fn record_image_column_count_is_an_error_only_after_equal_columns() {
    let sess = TestSession::default();
    let cfg = IoConfig::default();
    let types = [TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)];
    let fctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &sess,
        arg_types: &types,
        result_type: TypeId::of(oids::BOOL),
        collation: 0,
    };
    let r = |v: Vec<Datum>| Datum::record(v);
    // Oracle: record_image_eq(row(1,2),row(3)) is false, record_image_lt(row(1,2),row(3)) is true,
    // record_image_gt(row(2),row(1,5)) is true, and record_image_eq(row(1),row(1,2)) is 42804.
    assert!(!image_eq_value(&fctx, &r(vec![Datum::Int4(1), Datum::Int4(2)]), &r(vec![Datum::Int4(3)])).unwrap());
    assert_eq!(
        image_ord_value(&fctx, &r(vec![Datum::Int4(1), Datum::Int4(2)]), &r(vec![Datum::Int4(3)])).unwrap(),
        Ordering::Less
    );
    assert_eq!(
        image_ord_value(&fctx, &r(vec![Datum::Int4(2)]), &r(vec![Datum::Int4(1), Datum::Int4(5)])).unwrap(),
        Ordering::Greater
    );
    assert!(image_eq_value(&fctx, &r(vec![Datum::Int4(1)]), &r(vec![Datum::Int4(1), Datum::Int4(2)])).is_err());
}

#[test]
fn values_image_eq_treats_null_as_equal_only_to_null() {
    let zero = Datum::Int4(0);
    assert!(values_image_eq(&[Datum::Null, zero.clone()], &[Datum::Null, Datum::Int4(0)]).unwrap());
    assert!(!values_image_eq(&[Datum::Null], std::slice::from_ref(&zero)).unwrap());
    assert!(!values_image_eq(std::slice::from_ref(&zero), &[Datum::Int4(1)]).unwrap());
    assert!(values_image_eq(&[], &[]).unwrap());
}
