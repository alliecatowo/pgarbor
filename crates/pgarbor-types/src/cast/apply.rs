//! Cast execution (TYPE-03). Lease TYP-53.
//!
//! `apply_cast(plan, value, ctx)` runs `plan.steps` in order:
//! - NULL input → NULL output (all steps skipped; domain NOT NULL is the executor's job).
//! - `Relabel`: identity, except that the Datum variant must match the target's mapping — the only
//!   relabel that changes variants is none in v1 (text/varchar/bpchar/name are all `Datum::Text`;
//!   oid/regclass/... are all `Datum::Oid`), so this is a no-op.
//! - `Func { proc, nargs }`: `func::implementation(proc)?.call(args)` with args `[value]`,
//!   `[value, Int4(target typmod)]` or `[value, Int4(typmod), Bool(explicit)]`, `FuncCtx::with_types`
//!   set to the cast function's declared arg types and the target result type.
//! - `ViaIo { from, to }`: `io::output(from, value)` then `io::input(to, text)` (target typmod applied
//!   by input). Errors are those of the input function (`'abc'::text::int4` → 22P02
//!   `invalid input syntax for type integer: "abc"`).
//! - `ArrayCoerce { elem_plan }`: apply `elem_plan` to every element, keep dims, set `elem` to the target
//!   element type.
//! - `RecordCoerce { to }`: field-wise via `plan_cast` of each field to the target field type
//!   (`ctx.env.composite_fields`); field count mismatch → 42846 `cannot cast type record to x`
//!   with DETAIL `Input has too few columns.` / `Input has too many columns.`.
//! - `Typmod { to, explicit }`: `typmod::enforce_typmod(ctx, to, value, explicit)`.
//! - `DomainCheck`: identity here.
use super::lookup::{plan_cast, CastPlan, CastStep};
use crate::array::Array;
use crate::catalog_data::CastContext;
use crate::context::{CompositeField, FuncCtx};
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::func;
use crate::io;
use crate::names::display_name;
use crate::registry::base_type;
use crate::oids;
use crate::typmod;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// Execute a planned cast.
// CONTRACT
pub fn apply_cast(plan: &CastPlan, value: Datum, ctx: &FuncCtx) -> Result<Datum> {
    if value.is_null() {
        return Ok(Datum::Null);
    }
    let mut value = value;
    for step in &plan.steps {
        if value.is_null() {
            // Every cast step is strict with respect to NULL; a NULL produced mid-plan stays NULL.
            break;
        }
        value = apply_step(plan, step, value, ctx)?;
    }
    Ok(value)
}

/// Plan + apply in one call (convenience for constant folding and tests).
pub fn cast_datum(value: Datum, from: TypeId, to: TypeId, context: CastContext, ctx: &FuncCtx) -> Result<Datum> {
    let plan = plan_cast(ctx.env, from, to, context)?;
    apply_cast(&plan, value, ctx)
}

/// Binary-coercible (relabel) casts keep the bits but may change the Datum variant: `int4 -> oid`,
/// `oid -> int4`, the `reg*` family (pg_cast castmethod 'b'), and the float and integer pairs of
/// the same width, which a `CREATE CAST ... WITHOUT FUNCTION` can join (PG reads the same Datum
/// bits as either type). Every other relabel keeps its variant.
fn relabel_variant(target: Oid, value: Datum) -> Datum {
    match value {
        Datum::Int4(v) if OID_DATUM_TYPES.contains(&target) => Datum::Oid(v as u32),
        Datum::Int4(v) if target == oids::FLOAT4 => Datum::Float4(f32::from_bits(v as u32)),
        Datum::Oid(v) if target == oids::INT4 => Datum::Int4(v as i32),
        Datum::Float4(v) if target == oids::INT4 => Datum::Int4(v.to_bits() as i32),
        Datum::Int8(v) if target == oids::FLOAT8 => Datum::Float8(f64::from_bits(v as u64)),
        Datum::Float8(v) if target == oids::INT8 => Datum::Int8(v.to_bits() as i64),
        other => other,
    }
}

/// Types whose Datum variant is `Datum::Oid` (see the `datum` module table).
const OID_DATUM_TYPES: &[Oid] = &[
    oids::OID,
    24,   // regproc
    2202, // regprocedure
    2203, // regoper
    2204, // regoperator
    2205, // regclass
    2206, // regtype
    3734, // regconfig
    3769, // regdictionary
    4089, // regnamespace
    4096, // regrole
    4191, // regcollation
    28,   // xid
    29,   // cid
];

/// Run one step of `plan` on a non-NULL value.
fn apply_step(plan: &CastPlan, step: &CastStep, value: Datum, ctx: &FuncCtx) -> Result<Datum> {
    match step {
        CastStep::Relabel => {
            let target = base_type(ctx.env, plan.to.oid);
            Ok(match value {
                // A binary-coercible array takes the target's element type (PG ExecEvalArrayCoerce):
                // comparisons and concatenation look at the one the value carries.
                Datum::Array(mut array) => {
                    if let Some(elem) = crate::registry::element_type_of(ctx.env, target)
                        && array.elem != elem {
                            array.elem = elem;
                            let items = std::mem::take(&mut array.items);
                            array.items = items.into_iter().map(|item| relabel_variant(elem, item)).collect();
                        }
                    Datum::Array(array)
                }
                other => relabel_variant(target, other),
            })
        }
        CastStep::DomainCheck { .. } => Ok(value),
        // `int2 -> oid`/`reg*` runs `int4(int2)` and then relabels its result (PG: the function's int4
        // is binary-coercible to the target).
        CastStep::Func { proc, nargs, .. } => {
            let out = apply_func(plan, *proc, *nargs, value, ctx)?;
            Ok(relabel_variant(base_type(ctx.env, plan.to.oid), out))
        }
        CastStep::ViaIo { from, to } => {
            let text = io::output(&ctx.io_ctx(), *from, &value)?;
            let out = io::input(&ctx.io_ctx(), *to, &text)?;
            if let Datum::TsQuery(q) = &out
                && let Some(n) = crate::tsearch::input_notice(q, &text) {
                    ctx.session.notice(n);
                }
            Ok(out)
        }
        CastStep::ArrayCoerce { elem_plan } => apply_array(elem_plan, value, ctx),
        CastStep::RecordCoerce { to } => apply_record(plan, *to, value, ctx),
        CastStep::Typmod { to, explicit } => typmod::enforce_typmod(ctx, *to, value, *explicit),
    }
}

/// `Func` step: call the cast function (PG `cast function`, or a length-coercion function when the
/// target carries a typmod).
fn apply_func(plan: &CastPlan, proc_oid: Oid, nargs: u8, value: Datum, ctx: &FuncCtx) -> Result<Datum> {
    let handle = func::implementation(proc_oid)?;
    let nargs = nargs as usize;
    // Declared argument types of the cast function; positions beyond the catalog row are the
    // typmod (int4) and explicit (bool) arguments that PG passes to length-coercion functions.
    let declared: Vec<TypeId> = (0..nargs)
        .map(|i| {
            let oid = match handle.proc.arg_types.get(i) {
                Some(o) => *o,
                None => match i {
                    0 => plan.from.oid,
                    1 => oids::INT4,
                    _ => oids::BOOL,
                },
            };
            TypeId::of(oid)
        })
        .collect();
    let fctx = ctx.with_types(&declared, plan.to);
    let out = match nargs {
        0 | 1 => handle.call(std::slice::from_ref(&value), &fctx),
        2 => handle.call(&[value, Datum::Int4(plan.to.typmod)], &fctx),
        _ => {
            let explicit = plan.context == CastContext::Explicit;
            handle.call(&[value, Datum::Int4(plan.to.typmod), Datum::Bool(explicit)], &fctx)
        }
    }?;
    // pg_cast reaches `oid` and the `reg*` types from `int2` through `int4(int2)`, whose result is
    // binary-coercible to the target.
    match out {
        Datum::Int4(_) => Ok(relabel_variant(base_type(ctx.env, plan.to.oid), out)),
        other => Ok(other),
    }
}

/// `ArrayCoerce` step: element-wise cast, dimensions kept, element type set to the target's.
fn apply_array(elem_plan: &CastPlan, value: Datum, ctx: &FuncCtx) -> Result<Datum> {
    let arr = match value {
        Datum::Array(a) => *a,
        other => return Err(type_mismatch("Array", &other)),
    };
    let Array { dims, items: src, .. } = arr;
    let mut items = Vec::with_capacity(src.len());
    for item in src {
        items.push(apply_cast(elem_plan, item, ctx)?);
    }
    Ok(Datum::array(Array { elem: elem_plan.to.oid, dims, items }))
}

/// `RecordCoerce` step: field-wise coercion of a composite (or anonymous record) value.
fn apply_record(plan: &CastPlan, to: TypeId, value: Datum, ctx: &FuncCtx) -> Result<Datum> {
    let (stamp_oid, out_shape) = if to.oid == oids::RECORD {
        if to.typmod >= 0 {
            (oids::RECORD, Some(to.typmod))
        } else {
            match &value {
                Datum::Record(values) => {
                    let own = crate::record_version::own_type(plan.from.oid, values);
                    let shape = (own == oids::RECORD)
                        .then(|| {
                            values
                                .shape()
                                .or_else(|| (plan.from.oid == oids::RECORD && plan.from.typmod >= 0).then_some(plan.from.typmod))
                        })
                        .flatten();
                    (own, shape)
                }
                _ => (to.oid, None),
            }
        }
    } else {
        (to.oid, None)
    };
    let mut out = Vec::new();
    for field in record_field_casts(plan, to, value, ctx)? {
        out.push(match field {
            Some((field_plan, v)) => apply_cast(&field_plan, v, ctx)?,
            None => Datum::Null,
        });
    }
    let rec = if let Some(typmod) = out_shape {
        crate::composite::Record::from(out).with_shape(typmod)
    } else {
        crate::record_version::stamped(ctx.env, stamp_oid, out)
    };
    Ok(Datum::Record(rec))
}

/// The cast and source value of each attribute a `RecordCoerce { to }` step produces.
///
/// Field values are indexed by attribute position, dropped attributes included. Dropped target
/// attributes are `None` and come out as NULL.
pub fn record_field_casts(
    plan: &CastPlan,
    to: TypeId,
    value: Datum,
    ctx: &FuncCtx,
) -> Result<Vec<Option<(CastPlan, Datum)>>> {
    let Datum::Record(values) = value else { return Err(type_mismatch("Record", &value)) };
    let from = crate::record_version::own_type(plan.from.oid, &values);
    let values = crate::record_version::readable(ctx.env, ctx.io.composite_mismatch, from, &values)?.into_owned();
    if to.oid == oids::RECORD {
        let from_anon_types = |values: &crate::composite::Record| {
            let value_ty = values.shape().map(|typmod| TypeId::new(oids::RECORD, typmod));
            value_ty
                .and_then(|ty| crate::anon_record::field_types(ctx.env, ty))
                .or_else(|| crate::anon_record::field_types(ctx.env, plan.from))
        };
        if let Some(to_types) = crate::anon_record::field_types(ctx.env, to) {
            if let Some(fields) = ctx.env.composite_fields(from) {
                if values.len() != fields.len() {
                    return Err(PgError::corruption(format!(
                        "record value has {} fields but type {} has {} attributes",
                        values.len(),
                        from,
                        fields.len()
                    )));
                }
                let live: Vec<(&CompositeField, Datum)> =
                    fields.iter().zip(values).filter(|(f, _)| !f.dropped).collect();
                check_record_column_count(ctx, TypeId::of(from), to, live.len(), to_types.len())?;
                return live
                    .into_iter()
                    .zip(to_types.iter())
                    .map(|((sf, sv), tf)| {
                        Ok(Some((plan_cast(ctx.env, sf.type_id, *tf, plan.context)?, sv)))
                    })
                    .collect();
            }
            if from == oids::RECORD {
                if let Some(from_types) = from_anon_types(&values) {
                    if values.len() != from_types.len() {
                        return Err(PgError::corruption(format!(
                            "record value has {} fields but type {} has {} attributes",
                            values.len(),
                            from,
                            from_types.len()
                        )));
                    }
                    check_record_column_count(ctx, plan.from, to, from_types.len(), to_types.len())?;
                    return from_types
                        .iter()
                        .zip(to_types.iter())
                        .zip(values)
                        .map(|((sf, tf), sv)| {
                            Ok(Some((plan_cast(ctx.env, *sf, *tf, plan.context)?, sv)))
                        })
                        .collect();
                }
                check_record_column_count(ctx, plan.from, to, values.len(), to_types.len())?;
                return Err(PgError::unimplemented(
                    "TYP-53",
                    "coercion from an unshaped anonymous record to a typed record",
                ));
            }
            return Err(PgError::internal(format!("composite fields unknown for type {from}")));
        }
        if let Some(fields) = ctx.env.composite_fields(from) {
            if values.len() != fields.len() {
                return Err(PgError::corruption(format!(
                    "record value has {} fields but type {} has {} attributes",
                    values.len(),
                    from,
                    fields.len()
                )));
            }
            return Ok(fields
                .iter()
                .zip(values)
                .map(|(f, v)| {
                    if f.dropped {
                        None
                    } else {
                        Some((
                            CastPlan {
                                from: f.type_id,
                                to: f.type_id,
                                context: plan.context,
                                steps: vec![CastStep::Relabel],
                            },
                            v,
                        ))
                    }
                })
                .collect());
        }
        if from == oids::RECORD {
            let Some(from_types) = from_anon_types(&values) else {
                return Err(PgError::unimplemented(
                    "TYP-53",
                    "coercion from an anonymous record without a tuple descriptor",
                ));
            };
            if values.len() != from_types.len() {
                return Err(PgError::corruption(format!(
                    "record value has {} fields but type {} has {} attributes",
                    values.len(),
                    from,
                    from_types.len()
                )));
            }
            return Ok(from_types
                .iter()
                .zip(values)
                .map(|(ft, v)| {
                    Some((
                        CastPlan {
                            from: *ft,
                            to: *ft,
                            context: plan.context,
                            steps: vec![CastStep::Relabel],
                        },
                        v,
                    ))
                })
                .collect());
        }
        return Err(PgError::internal(format!("composite fields unknown for type {from}")));
    }
    let to_fields = ctx.env.composite_fields(to.oid).ok_or_else(|| {
        PgError::internal(format!("composite fields unknown for type {}", to.oid))
    })?;
    // A `ROW(...)` result carries its field types in the typmod of `record`.
    let shape: Vec<CompositeField>;
    let named;
    let from_fields: &[CompositeField] = match ctx.env.composite_fields(from) {
        Some(f) => {
            named = f;
            &named
        }
        None if plan.from.oid == oids::RECORD => {
            let Some(types) = crate::anon_record::field_types(ctx.env, plan.from) else {
                return Err(PgError::unimplemented("TYP-53", "record coercion from an anonymous record value"));
            };
            shape = types
                .iter()
                .enumerate()
                .map(|(i, t)| CompositeField { name: format!("f{}", i + 1), type_id: *t, dropped: false, collation: 0 })
                .collect();
            &shape
        }
        None => return Err(PgError::internal(format!("composite fields unknown for type {}", plan.from.oid))),
    };
    if values.len() != from_fields.len() {
        return Err(PgError::corruption(format!(
            "record value has {} fields but type {} has {} attributes",
            values.len(),
            plan.from.oid,
            from_fields.len()
        )));
    }

    // An inheriting table's row converts by column name (PG `ConvertRowtypeExpr`): the child may
    // have more columns than the parent, in another order.
    if ctx.env.rowtype_inherits(plan.from.oid, to.oid) {
        let mut out = Vec::with_capacity(to_fields.len());
        for tf in to_fields.iter() {
            if tf.dropped {
                out.push(None);
                continue;
            }
            let (sf, sv) = from_fields
                .iter()
                .zip(&values)
                .find(|(f, _)| !f.dropped && f.name == tf.name)
                .ok_or_else(|| PgError::internal(format!("inherited column \"{}\" is missing", tf.name)))?;
            out.push(Some((plan_cast(ctx.env, sf.type_id, tf.type_id, plan.context)?, sv.clone())));
        }
        return Ok(out);
    }

    // Column-count check first (PG ExecEvalConvertRowtype), so no field is coerced for a bad row.
    let target_live = to_fields.iter().filter(|f| !f.dropped).count();
    let source_live = from_fields.iter().filter(|f| !f.dropped).count();
    check_record_column_count(ctx, plan.from, to, source_live, target_live)?;

    let live_source: Vec<(&CompositeField, Datum)> = from_fields
        .iter()
        .zip(values)
        .filter(|(f, _)| !f.dropped)
        .collect();
    let mut live_source = live_source.into_iter();

    let mut out = Vec::with_capacity(to_fields.len());
    for tf in to_fields.iter() {
        if tf.dropped {
            out.push(None);
            continue;
        }
        // The counts were checked above, so a live target attribute always has a live source.
        let (sf, sv) = live_source.next().ok_or_else(|| {
            PgError::internal("record field count changed during coercion")
        })?;
        let field_plan = plan_cast(ctx.env, sf.type_id, tf.type_id, plan.context)?;
        out.push(Some((field_plan, sv)));
    }
    Ok(out)
}

/// Column-count check returning 42846 with PG's DETAIL when counts differ.
fn check_record_column_count(
    ctx: &FuncCtx,
    from: TypeId,
    to: TypeId,
    source_live: usize,
    target_live: usize,
) -> Result<()> {
    if source_live < target_live {
        return Err(record_cast_error(ctx, from, to, "Input has too few columns."));
    }
    if source_live > target_live {
        return Err(record_cast_error(ctx, from, to, "Input has too many columns."));
    }
    Ok(())
}

/// 42846 `cannot cast type <from> to <to>` with the column-count DETAIL.
fn record_cast_error(ctx: &FuncCtx, from: TypeId, to: TypeId, detail: &str) -> PgError {
    PgError::new(
        SqlState::CANNOT_COERCE,
        format!("cannot cast type {} to {}", display_name(ctx.env, from.oid), display_name(ctx.env, to.oid)),
    )
    .with_detail(detail)
}

#[cfg(test)]
mod tests {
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

            // Unshaped anonymous record -> shapeless record returns 0A000 instead of internal error.
            let unshaped_plan = CastPlan {
                from: TypeId::RECORD,
                to: TypeId::RECORD,
                context: CastContext::Explicit,
                steps: vec![CastStep::RecordCoerce { to: TypeId::RECORD }],
            };
            let err = apply_cast(&unshaped_plan, Datum::Record(vec![Datum::Int4(1)].into()), ctx)
                .expect_err("unshaped record");
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);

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
}
