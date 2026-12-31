use super::*;
use crate::context::{IoConfig, TestSession};
use crate::registry::builtin_env;

/// Run `f` with a fresh call context over the builtin type environment.
fn with_ctx<R>(f: impl FnOnce(&FuncCtx) -> R) -> R {
    let cfg = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &cfg,
        session: &session,
        arg_types: &[],
        result_type: TypeId::UNKNOWN,
        collation: 0,
    };
    f(&ctx)
}

#[test]
fn int4_to_int8_widens() {
    with_ctx(|ctx| {
        let plan = plan_cast(ctx.env, TypeId::INT4, TypeId::INT8, CastContext::Implicit).expect("plan");
        assert_eq!(apply_cast(&plan, Datum::Int4(5), ctx).expect("apply"), Datum::Int8(5));
    });
}

#[test]
fn null_stays_null_through_every_step() {
    with_ctx(|ctx| {
        let plan = plan_cast(ctx.env, TypeId::INT4, TypeId::INT8, CastContext::Implicit).expect("plan");
        assert_eq!(apply_cast(&plan, Datum::Null, ctx).expect("apply"), Datum::Null);
        let plan = plan_cast(ctx.env, TypeId::TEXT, TypeId::INT4, CastContext::Explicit).expect("plan");
        assert_eq!(apply_cast(&plan, Datum::Null, ctx).expect("apply"), Datum::Null);
    });
}

#[test]
fn text_to_int4_bad_input_is_22p02() {
    with_ctx(|ctx| {
        let plan = plan_cast(ctx.env, TypeId::TEXT, TypeId::INT4, CastContext::Explicit).expect("plan");
        let err = apply_cast(&plan, Datum::text("abc"), ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        assert_eq!(err.message, "invalid input syntax for type integer: \"abc\"");
    });
}

#[test]
fn int4_array_to_text_array_is_elementwise() {
    with_ctx(|ctx| {
        let input = Datum::array(Array::from_vec(
            oids::INT4,
            vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)],
        ));
        let plan = plan_cast(
            ctx.env,
            TypeId::of(oids::INT4_ARRAY),
            TypeId::of(oids::TEXT_ARRAY),
            CastContext::Explicit,
        )
        .expect("plan");
        let out = apply_cast(&plan, input, ctx).expect("apply");
        let expected = Datum::array(Array {
            elem: oids::TEXT,
            dims: vec![(3, 1)],
            items: vec![Datum::text("1"), Datum::Null, Datum::text("3")],
        });
        assert_eq!(out, expected);
    });
}

#[test]
fn explicit_text_to_varchar3_truncates() {
    with_ctx(|ctx| {
        // varchar(3) typmod encoding: n + 4.
        let target = TypeId::new(oids::VARCHAR, 3 + 4);
        let plan = plan_cast(ctx.env, TypeId::TEXT, target, CastContext::Explicit).expect("plan");
        assert_eq!(apply_cast(&plan, Datum::text("abcdef"), ctx).expect("apply"), Datum::text("abc"));
    });
}

#[test]
fn assignment_text_to_varchar3_errors_22001() {
    with_ctx(|ctx| {
        let target = TypeId::new(oids::VARCHAR, 3 + 4);
        let plan = plan_cast(ctx.env, TypeId::TEXT, target, CastContext::Assignment).expect("plan");
        let err = apply_cast(&plan, Datum::text("abcdef"), ctx).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::STRING_DATA_RIGHT_TRUNCATION);
    });
}

#[test]
fn noop_plan_returns_value_unchanged() {
    with_ctx(|ctx| {
        let plan = plan_cast(ctx.env, TypeId::TEXT, TypeId::TEXT, CastContext::Explicit).expect("plan");
        assert!(plan.is_noop());
        assert_eq!(apply_cast(&plan, Datum::text("x"), ctx).expect("apply"), Datum::text("x"));
    });
}

#[test]
fn oid_family_casts_change_the_datum_variant() {
    with_ctx(|ctx| {
        let cast = |v: Datum, from, to| {
            cast_datum(v, TypeId::of(from), TypeId::of(to), CastContext::Explicit, ctx).expect("cast")
        };
        assert_eq!(cast(Datum::Int2(-1), oids::INT2, oids::OID), Datum::Oid(u32::MAX));
        let ints = Datum::array(Array::from_vec(oids::INT4, vec![Datum::Int4(2)]));
        let oids_array = Datum::array(Array::from_vec(oids::OID, vec![Datum::Oid(2)]));
        assert_eq!(cast(ints, oids::INT4_ARRAY, oids::OID_ARRAY), oids_array);
    });
}

/// `bits::integer::xfloat4::float4` (PostgreSQL float4test): a WITHOUT FUNCTION cast keeps the
/// bits, so the int4 pattern of a subnormal is the float4 with that bit pattern.
#[test]
fn same_width_float_and_int_relabel_reads_the_bits() {
    assert_eq!(relabel_variant(oids::FLOAT4, Datum::Int4(0x0000_0001)), Datum::Float4(f32::from_bits(1)));
    assert_eq!(relabel_variant(oids::FLOAT4, Datum::Int4(0x3f80_0000)), Datum::Float4(1.0));
    assert_eq!(relabel_variant(oids::INT4, Datum::Float4(1.0)), Datum::Int4(0x3f80_0000));
    assert_eq!(relabel_variant(oids::FLOAT8, Datum::Int8(0x3ff0_0000_0000_0000)), Datum::Float8(1.0));
    assert_eq!(relabel_variant(oids::INT8, Datum::Float8(1.0)), Datum::Int8(0x3ff0_0000_0000_0000));
}

#[test]
fn named_composite_to_record_preserves_stamped_shape() {
    use crate::context::{RowTypeVersion, TypeEnv};
    use crate::registry::TypeInfo;
    use std::borrow::Cow;
    use std::sync::Arc;

    const COMP_OID: Oid = 20001;
    struct Env {
        fields: Arc<[CompositeField]>,
        version: u64,
    }
    impl TypeEnv for Env {
        fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
            if oid == COMP_OID {
                return Some(TypeInfo {
                    oid,
                    name: Cow::Borrowed("pair"),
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
                });
            }
            builtin_env().type_info(oid)
        }
        fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
            if typname == "pair" && (schema.is_none() || schema == Some("public")) {
                Some(COMP_OID)
            } else {
                builtin_env().type_by_name(schema, typname)
            }
        }
        fn composite_fields(&self, oid: Oid) -> Option<Arc<[CompositeField]>> {
            (oid == COMP_OID).then(|| self.fields.clone())
        }
        fn row_version(&self, oid: Oid, _upto: usize) -> Option<RowTypeVersion> {
            (oid == COMP_OID).then_some(RowTypeVersion { natts: self.fields.len(), version: self.version })
        }
    }

    let env = Env {
        fields: vec![
            CompositeField { name: "a".into(), type_id: TypeId::INT4, dropped: false, collation: 0 },
            CompositeField { name: "gone".into(), type_id: TypeId::TEXT, dropped: true, collation: 0 },
            CompositeField { name: "b".into(), type_id: TypeId::TEXT, dropped: false, collation: 0 },
        ]
        .into(),
        version: 7,
    };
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
    let plan = CastPlan {
        from: TypeId::of(COMP_OID),
        to: TypeId::RECORD,
        context: CastContext::Implicit,
        steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
    };
    let input = Datum::Record(crate::record_version::stamped(
        &env,
        COMP_OID,
        vec![Datum::Int4(42), Datum::text("ignored"), Datum::text("hi")],
    ));
    let out = apply_cast(&plan, input, &ctx).expect("named composite -> record");
    let Datum::Record(rec) = out else { panic!("expected Record") };
    let stamp = rec.stamp().expect("stamp must be preserved");
    assert_eq!(stamp.type_oid(), COMP_OID);
    assert_eq!(stamp.version, 7);
    assert_eq!(&rec[..], &[Datum::Int4(42), Datum::Null, Datum::text("hi")]);
}

#[test]
fn anonymous_record_to_shapeless_record_preserves_shape_and_validates_len() {
    with_ctx(|ctx| {
        let shape = crate::anon_record::record_type(ctx.env, [TypeId::INT4, TypeId::TEXT]).expect("shape");
        let plan = CastPlan {
            from: shape,
            to: TypeId::RECORD,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
        };
        let input = Datum::Record(
            crate::composite::Record::from(vec![Datum::Int4(7), Datum::text("ok")]).with_shape(shape.typmod),
        );
        let out = apply_cast(&plan, input, ctx).expect("anon record -> record");
        let Datum::Record(rec) = out else { panic!("expected Record") };
        assert_eq!(rec.shape(), Some(shape.typmod));
        assert!(rec.stamp().is_none());
        assert_eq!(&rec[..], &[Datum::Int4(7), Datum::text("ok")]);

        let bad = Datum::Record(
            crate::composite::Record::from(vec![Datum::Int4(7)]).with_shape(shape.typmod),
        );
        let err = apply_cast(&plan, bad, ctx).expect_err("shape length mismatch must fail");
        assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    });
}

#[test]
fn anonymous_record_to_shaped_record_coerces_fields_and_checks_counts() {
    with_ctx(|ctx| {
        let from_shape = crate::anon_record::record_type(ctx.env, [TypeId::INT4, TypeId::TEXT]).expect("from");
        let to_shape = crate::anon_record::record_type(ctx.env, [TypeId::INT8, TypeId::INT4]).expect("to");
        let plan = CastPlan {
            from: from_shape,
            to: to_shape,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: to_shape }],
        };
        let input = Datum::Record(
            crate::composite::Record::from(vec![Datum::Int4(9), Datum::text("12")]).with_shape(from_shape.typmod),
        );
        let out = apply_cast(&plan, input, ctx).expect("anon -> shaped anon");
        let Datum::Record(rec) = out else { panic!("expected Record") };
        assert_eq!(rec.shape(), Some(to_shape.typmod));
        assert_eq!(&rec[..], &[Datum::Int8(9), Datum::Int4(12)]);

        // Fewer columns -> 42846 Input has too few columns.
        let one_col = crate::anon_record::record_type(ctx.env, [TypeId::INT4]).expect("one");
        let few_plan = CastPlan {
            from: one_col,
            to: to_shape,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: to_shape }],
        };
        let few_input = Datum::Record(
            crate::composite::Record::from(vec![Datum::Int4(1)]).with_shape(one_col.typmod),
        );
        let err = apply_cast(&few_plan, few_input, ctx).expect_err("too few columns");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too few columns."));

        // More columns -> 42846 Input has too many columns.
        let three_col =
            crate::anon_record::record_type(ctx.env, [TypeId::INT4, TypeId::TEXT, TypeId::BOOL]).expect("three");
        let many_plan = CastPlan {
            from: three_col,
            to: to_shape,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: to_shape }],
        };
        let many_input = Datum::Record(
            crate::composite::Record::from(vec![Datum::Int4(1), Datum::text("2"), Datum::Bool(true)])
                .with_shape(three_col.typmod),
        );
        let err = apply_cast(&many_plan, many_input, ctx).expect_err("too many columns");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too many columns."));

        // Unshaped anonymous record -> shapeless record keeps values with inferred types.
        let unshaped_plan = CastPlan {
            from: TypeId::RECORD,
            to: TypeId::RECORD,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
        };
        let out = apply_cast(&unshaped_plan, Datum::Record(vec![Datum::Int4(1)].into()), ctx)
            .expect("unshaped record");
        assert_eq!(out, Datum::Record(vec![Datum::Int4(1)].into()));

        // Unshaped anonymous record with wrong column count -> 42846.
        let unshaped_to_shaped = CastPlan {
            from: TypeId::RECORD,
            to: to_shape,
            context: CastContext::Explicit,
            steps: vec![CastStep::RecordCoerce { to: to_shape }],
        };
        let err = apply_cast(&unshaped_to_shaped, Datum::Record(vec![Datum::Int4(1)].into()), ctx)
            .expect_err("unshaped too few");
        assert_eq!(err.sqlstate, SqlState::CANNOT_COERCE);
        assert_eq!(err.detail.as_deref(), Some("Input has too few columns."));
    });
}
