use super::*;
use crate::composite::Record;
use crate::context::{IoConfig, TestSession};
use crate::registry::{builtin_env, TypeInfo};
use std::borrow::Cow;
use std::sync::Arc;

const COMP_OID: Oid = 20010;
const COMP_DROPPED_OID: Oid = 20011;
const COMP_DOMAIN_OID: Oid = 20012;
const NN_INT_OID: Oid = 20020;

struct AnonEnv {
    comp: Arc<[CompositeField]>,
    comp_dropped: Arc<[CompositeField]>,
    comp_domain: Arc<[CompositeField]>,
}

impl AnonEnv {
    fn new() -> Self {
        Self {
            comp: vec![
                CompositeField { name: "a".into(), type_id: TypeId::INT4, dropped: false, collation: 0 },
                CompositeField { name: "b".into(), type_id: TypeId::TEXT, dropped: false, collation: 0 },
            ]
            .into(),
            comp_dropped: vec![
                CompositeField { name: "a".into(), type_id: TypeId::INT4, dropped: false, collation: 0 },
                CompositeField { name: "gone".into(), type_id: TypeId::BOOL, dropped: true, collation: 0 },
                CompositeField { name: "b".into(), type_id: TypeId::TEXT, dropped: false, collation: 0 },
            ]
            .into(),
            comp_domain: vec![
                CompositeField { name: "a".into(), type_id: TypeId::INT4, dropped: false, collation: 0 },
                CompositeField { name: "b".into(), type_id: TypeId::of(NN_INT_OID), dropped: false, collation: 0 },
            ]
            .into(),
        }
    }
}

fn composite_info(oid: Oid, name: &'static str) -> TypeInfo {
    TypeInfo {
        oid,
        name: Cow::Borrowed(name),
        namespace: oids::PUBLIC_NAMESPACE,
        len: -1,
        byval: false,
        typtype: b'c',
        category: b'C',
        preferred: false,
        delim: b',',
        relid: 0,
        elem: 0,
        array: 0,
        input: "record_in",
        output: "record_out",
        receive: "record_recv",
        send: "record_send",
        align: b'd',
        storage: b'x',
        basetype: 0,
        typmod: -1,
        ndims: 0,
        collation: 0,
    }
}

impl TypeEnv for AnonEnv {
    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        match oid {
            COMP_OID => Some(composite_info(COMP_OID, "w70_c")),
            COMP_DROPPED_OID => Some(composite_info(COMP_DROPPED_OID, "w70_dropped")),
            COMP_DOMAIN_OID => Some(composite_info(COMP_DOMAIN_OID, "w70_dom_c")),
            NN_INT_OID => Some(TypeInfo {
                oid: NN_INT_OID,
                name: Cow::Borrowed("nn_int"),
                namespace: oids::PUBLIC_NAMESPACE,
                len: 4,
                byval: true,
                typtype: b'd',
                category: b'N',
                preferred: false,
                delim: b',',
                relid: 0,
                elem: 0,
                array: 0,
                input: "domain_in",
                output: "int4out",
                receive: "domain_recv",
                send: "int4send",
                align: b'i',
                storage: b'p',
                basetype: oids::INT4,
                typmod: -1,
                ndims: 0,
                collation: 0,
            }),
            _ => builtin_env().type_info(oid),
        }
    }

    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        if schema.is_none() || schema == Some("public") {
            match typname {
                "w70_c" => return Some(COMP_OID),
                "w70_dropped" => return Some(COMP_DROPPED_OID),
                "w70_dom_c" => return Some(COMP_DOMAIN_OID),
                "nn_int" => return Some(NN_INT_OID),
                _ => {}
            }
        }
        builtin_env().type_by_name(schema, typname)
    }

    fn composite_fields(&self, oid: Oid) -> Option<Arc<[CompositeField]>> {
        match oid {
            COMP_OID => Some(self.comp.clone()),
            COMP_DROPPED_OID => Some(self.comp_dropped.clone()),
            COMP_DOMAIN_OID => Some(self.comp_domain.clone()),
            _ => None,
        }
    }
}

fn with_env<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let env = AnonEnv::new();
    let cfg = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env: &env,
        io: &cfg,
        session: &session,
        arg_types: &[],
        result_type: TypeId::RECORD,
        collation: 0,
    };
    f(&ctx)
}

fn record_coerce_plan(from: TypeId, to: TypeId, context: CastContext) -> CastPlan {
    CastPlan { from, to, context, steps: vec![CastStep::RecordCoerce { to }] }
}

#[test]
fn unshaped_anon_record_to_named_composite_handles_null_and_values() {
    with_env(|ctx| {
        let to = TypeId::of(COMP_OID);
        let plan = record_coerce_plan(TypeId::RECORD, to, CastContext::Explicit);

        let with_null = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null]));
        let out = apply_cast(&plan, with_null, ctx).expect("(ROW(1, NULL)::record)::w70_c");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null])));

        let with_text = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::text("hello")]));
        let out = apply_cast(&plan, with_text, ctx).expect("(ROW(1, 'hello')::record)::w70_c");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(1), Datum::text("hello")])));

        // Non-null field with coercible type (int4 -> text).
        let with_int = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Int4(42)]));
        let out = apply_cast(&plan, with_int, ctx).expect("coerce int4 field to text");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(1), Datum::text("42")])));
    });
}

#[test]
fn unshaped_anon_record_to_shapeless_record_infers_types_and_keeps_null() {
    with_env(|ctx| {
        let plan = record_coerce_plan(TypeId::RECORD, TypeId::RECORD, CastContext::Explicit);
        let input = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null]));
        let fields = record_field_casts(&plan, TypeId::RECORD, input.clone(), ctx).expect("field casts");
        assert_eq!(fields.len(), 2);
        let (p0, v0) = fields[0].as_ref().expect("slot 0");
        assert_eq!((p0.from, p0.to, v0), (TypeId::INT4, TypeId::INT4, &Datum::Int4(1)));
        let (p1, v1) = fields[1].as_ref().expect("slot 1");
        assert_eq!((p1.from, p1.to, v1), (TypeId::UNKNOWN, TypeId::UNKNOWN, &Datum::Null));

        let out = apply_cast(&plan, input, ctx).expect("(ROW(1, NULL)::record)::record");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null])));
    });
}

#[test]
fn unshaped_anon_record_to_typed_anon_record_coerces_and_checks_counts() {
    with_env(|ctx| {
        let to_shape =
            crate::anon_record::record_type(ctx.env, [TypeId::INT8, TypeId::INT4]).expect("to_shape");
        let plan = record_coerce_plan(TypeId::RECORD, to_shape, CastContext::Explicit);

        let input = Datum::Record(Record::from(vec![Datum::Int4(9), Datum::text("12")]));
        let out = apply_cast(&plan, input, ctx).expect("unshaped -> shaped anon");
        let Datum::Record(rec) = out else { panic!("expected Record") };
        assert_eq!(rec.shape(), Some(to_shape.typmod));
        assert_eq!(&rec[..], &[Datum::Int8(9), Datum::Int4(12)]);

        let with_null = Datum::Record(Record::from(vec![Datum::Null, Datum::text("7")]));
        let out = apply_cast(&plan, with_null, ctx).expect("unshaped with null -> shaped anon");
        let Datum::Record(rec) = out else { panic!("expected Record") };
        assert_eq!(rec.shape(), Some(to_shape.typmod));
        assert_eq!(&rec[..], &[Datum::Null, Datum::Int4(7)]);

        let too_few = Datum::Record(Record::from(vec![Datum::Int4(1)]));
        let err = apply_cast(&plan, too_few, ctx).expect_err("too few");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too few columns."));

        let too_many = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::text("2"), Datum::Bool(true)]));
        let err = apply_cast(&plan, too_many, ctx).expect_err("too many");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too many columns."));

        let impl_plan = record_coerce_plan(TypeId::RECORD, to_shape, CastContext::Implicit);
        let incompatible = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::text("2")]));
        let err = apply_cast(&impl_plan, incompatible, ctx).expect_err("incompatible field");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
    });
}

#[test]
fn unshaped_anon_record_to_named_composite_checks_counts_and_dropped_cols() {
    with_env(|ctx| {
        let to_dropped = TypeId::of(COMP_DROPPED_OID);
        let plan = record_coerce_plan(TypeId::RECORD, to_dropped, CastContext::Explicit);

        let input = Datum::Record(Record::from(vec![Datum::Int4(5), Datum::text("hi")]));
        let out = apply_cast(&plan, input, ctx).expect("coerced with dropped attr");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(5), Datum::Null, Datum::text("hi")])));

        let too_few = Datum::Record(Record::from(vec![Datum::Int4(5)]));
        let err = apply_cast(&plan, too_few, ctx).expect_err("too few");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too few columns."));

        let too_many = Datum::Record(Record::from(vec![Datum::Int4(5), Datum::text("hi"), Datum::Bool(true)]));
        let err = apply_cast(&plan, too_many, ctx).expect_err("too many");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too many columns."));

        let impl_plan = record_coerce_plan(TypeId::RECORD, to_dropped, CastContext::Implicit);
        let bad_type = Datum::Record(Record::from(vec![Datum::text("nope"), Datum::text("hi")]));
        let err = apply_cast(&impl_plan, bad_type, ctx).expect_err("incompatible field");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
    });
}

#[test]
fn unshaped_anon_record_with_value_shape_uses_shape_for_named_composite() {
    with_env(|ctx| {
        let shape =
            crate::anon_record::record_type(ctx.env, [TypeId::INT4, TypeId::TEXT]).expect("shape");
        let plan = record_coerce_plan(TypeId::RECORD, TypeId::of(COMP_OID), CastContext::Explicit);
        let input = Datum::Record(Record::from(vec![Datum::Int4(3), Datum::Null]).with_shape(shape.typmod));
        let fields = record_field_casts(&plan, TypeId::of(COMP_OID), input.clone(), ctx).expect("shaped fields");
        let (p1, v1) = fields[1].as_ref().expect("slot 1");
        assert_eq!((p1.from, p1.to, v1), (TypeId::TEXT, TypeId::TEXT, &Datum::Null));
        let out = apply_cast(&plan, input, ctx).expect("shaped value -> named composite");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(3), Datum::Null])));
    });
}

#[test]
fn unshaped_anon_record_to_domain_composite_preserves_domain_check_step() {
    with_env(|ctx| {
        let to_dom = TypeId::of(COMP_DOMAIN_OID);
        let plan = record_coerce_plan(TypeId::RECORD, to_dom, CastContext::Explicit);
        let input = Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null]));
        let fields = record_field_casts(&plan, to_dom, input.clone(), ctx).expect("domain field casts");
        let (p1, v1) = fields[1].as_ref().expect("slot 1");
        assert_eq!((p1.from, p1.to, v1), (TypeId::of(NN_INT_OID), TypeId::of(NN_INT_OID), &Datum::Null));
        assert!(p1.steps.iter().any(|s| matches!(s, CastStep::DomainCheck { domain } if *domain == NN_INT_OID)));
        // apply_cast treats DomainCheck as identity and NULL stays NULL at the type layer.
        let out = apply_cast(&plan, input, ctx).expect("type-layer domain composite cast");
        assert_eq!(out, Datum::Record(Record::from(vec![Datum::Int4(1), Datum::Null])));
    });
}
