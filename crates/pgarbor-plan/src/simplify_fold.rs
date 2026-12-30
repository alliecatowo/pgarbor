use super::*;

/// Fold a call of immutable builtin `proc` whose arguments are all constants.
pub(crate) fn fold_call(
    ctx: &PlanContext,
    proc: Oid,
    collation: Oid,
    args: &[BoundExpr],
    result_ty: TypeId,
) -> Result<Option<Datum>> {
    // Whether the lack of a collation matters is known when the call runs.
    if collation == pgarbor_types::oids::INDETERMINATE_COLLATION {
        return Ok(None);
    }
    let vals = match const_values(args) {
        Some(v) => v,
        None => return Ok(None),
    };
    let h = match scalar_handle(ctx, proc) {
        Some(h) => h,
        None => return Ok(None),
    };
    let types: Vec<TypeId> = args.iter().map(|a| a.ty).collect();
    with_ctx(ctx, &types, result_ty, |fc| {
        with_collation(fc.env, collation, |env| h.call(&vals, &FuncCtx { env, collation, ..*fc }))
    })
    .map(Some)
}

/// Fold a call of an immutable, non-SRF PL/pgSQL function via the host-installed callback
/// (`context::try_eval_plpgsql`). Returns `None` cleanly when no callback is installed,
/// arguments are not all constants, metadata disqualifies folding, or execution errors.
pub(super) fn fold_plpgsql_call(
    ctx: &PlanContext,
    proc: Oid,
    collation: Oid,
    strict: bool,
    args: &[BoundExpr],
    result_ty: TypeId,
) -> Option<Datum> {
    if collation == pgarbor_types::oids::INDETERMINATE_COLLATION || result_ty.oid == pgarbor_types::oids::RECORD {
        return None;
    }
    let f = ctx.env.snapshot().function(proc)?;
    if f.language != pgarbor_catalog::builtin::LANG_PLPGSQL
        || f.kind != FuncKind::Function
        || f.retset
        || f.volatility != FuncVolatility::Immutable
        || f.security_definer
        || f.acl.is_some()
        || !f.config.is_empty()
    {
        return None;
    }
    let vals = const_values(args)?;
    if strict && vals.iter().any(Datum::is_null) {
        ctx.functions.note_folded(proc);
        return Some(Datum::Null);
    }
    let arg_types: Vec<TypeId> = args.iter().map(|a| a.ty).collect();
    let out = crate::context::try_eval_plpgsql(proc, &vals, &arg_types, result_ty, collation)?;
    ctx.functions.note_folded(proc);
    Some(out)
}

/// `x op ANY/ALL (array)` with constant operands (PG `ExecEvalScalarArrayOp` semantics).
pub(super) fn fold_saop(ctx: &PlanContext, s: &ScalarArrayOp) -> Result<Option<Datum>> {
    if s.op.volatility != Volatility::Immutable || s.op.collation != 0 {
        return Ok(None);
    }
    let lv = match s.left.as_const() {
        Some(v) => v,
        None => return Ok(None),
    };
    let rv = match s.right.as_const() {
        Some(v) => v,
        None => return Ok(None),
    };
    let arr = match rv {
        Datum::Null => return Ok(Some(Datum::Null)),
        Datum::Array(a) => a,
        _ => return Ok(None),
    };
    if arr.items.is_empty() {
        return Ok(Some(Datum::Bool(!s.use_or)));
    }
    if lv.is_null() && s.op.strict {
        return Ok(Some(Datum::Null));
    }
    let h = match scalar_handle(ctx, s.op.proc) {
        Some(h) => h,
        None => return Ok(None),
    };
    let types = [s.left.ty, pgarbor_types::anon_record::element_type(s.right.ty, arr.elem)];
    let mut has_null = false;
    for item in &arr.items {
        let r = invoke(ctx, &h, &[lv.clone(), item.clone()], &types, TypeId::BOOL)?;
        match r {
            Datum::Null => has_null = true,
            Datum::Bool(b) => {
                if b == s.use_or {
                    return Ok(Some(Datum::Bool(s.use_or)));
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(if has_null { Datum::Null } else { Datum::Bool(!s.use_or) }))
}

/// PostgreSQL marks `age(timestamptz, timestamptz)` immutable although it subtracts the fields of
/// the session's local time, so it cannot be folded with the pinned settings of [`with_ctx`].
pub(super) fn reads_time_zone(proc: Oid) -> bool {
    const TIMESTAMPTZ_AGE: Oid = 1199;
    proc == TIMESTAMPTZ_AGE
}

/// Datum values of `args` when every argument is a constant.
pub(super) fn const_values(args: &[BoundExpr]) -> Option<Vec<Datum>> {
    args.iter().map(|a| a.as_const().cloned()).collect()
}

/// The builtin implementation of `proc` when it is a plain scalar function (else `None`: the node
/// is left for the executor, which reports the same error at run time). A routine with a stored ACL
/// is also left for it: the executor checks EXECUTE.
pub(super) fn scalar_handle(ctx: &PlanContext, proc: Oid) -> Option<FuncHandle> {
    if ctx.env.snapshot().builtin_routine_acl(proc).is_some() {
        return None;
    }
    if let Some(function) = ctx.env.snapshot().function(proc) {
        return range_constructor(function);
    }
    match func::implementation(proc) {
        Ok(h) => {
            let is_scalar = matches!(h.imp, FuncImpl::Scalar(_));
            if is_scalar {
                Some(h)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

/// The constructor `CREATE TYPE ... AS RANGE` made: a `LANGUAGE internal` function that PG folds like any other
/// immutable one. With privileges of its own it is left to the executor, which checks them.
fn range_constructor(f: &Function) -> Option<FuncHandle> {
    if f.language != INTERNAL_LANGUAGE || f.acl.is_some() || !f.config.is_empty() || f.security_definer {
        return None;
    }
    if !f.body.starts_with("range_constructor") {
        return None;
    }
    let proc = procs_with_prosrc(&f.body).find(|p| p.nargs as usize == f.args.len())?;
    func::implementation_for(proc).ok()
}

/// Run `f` with a function context for constant evaluation: catalog types from the planner's
/// environment, the session's I/O settings (PG folds with them too, e.g. `max_stack_depth` in a json
/// cast), and a deterministic session.
pub(super) fn with_ctx<R>(
    ctx: &PlanContext,
    arg_types: &[TypeId],
    result_type: TypeId,
    f: impl FnOnce(&FuncCtx) -> Result<R>,
) -> Result<R> {
    let io = &ctx.options.io_config;
    let session = TestSession::default();
    let fctx = FuncCtx { env: ctx.env, io, session: &session, arg_types, result_type, collation: 0 };
    let out = f(&fctx);
    ctx.notices.borrow_mut().append(&mut session.notices.borrow_mut());
    out
}

pub(super) fn invoke(
    ctx: &PlanContext,
    h: &FuncHandle,
    args: &[Datum],
    arg_types: &[TypeId],
    result_type: TypeId,
) -> Result<Datum> {
    with_ctx(ctx, arg_types, result_type, |fc| h.call(args, fc))
}

/// An array coercion over functions whose EXECUTE privilege somebody has changed is left to the executor,
/// which checks it (`ExecInitFunc`).
pub(super) fn element_rights_withdrawn(ctx: &PlanContext, plan: &CastPlan) -> bool {
    if !plan.steps.iter().any(|s| matches!(s, CastStep::ArrayCoerce { .. })) {
        return false;
    }
    let mut withdrawn = false;
    plan.for_each_step(&mut |_, step| {
        if let CastStep::Func { proc, .. } = step {
            withdrawn |= ctx.env.snapshot().builtin_routine_acl(*proc).is_some();
        }
    });
    withdrawn
}

/// A cast can be folded when evaluating it at plan time cannot differ from run time: every
/// function is immutable, no domain constraint is pending, and no text-to-clock input (which reads
/// the transaction clock for 'now', 'today', ...) is involved.
fn cast_foldable(plan: &CastPlan) -> bool {
    plan.steps.iter().all(step_foldable)
}

pub(super) fn cast_foldable_in(ctx: &PlanContext, plan: &CastPlan) -> bool {
    plan.steps.iter().all(|step| match step {
        CastStep::RecordCoerce { .. } if ctx.env.rowtype_inherits(plan.from.oid, plan.to.oid) => {
            let (Some(from_fields), Some(to_fields)) = (
                ctx.env.composite_fields(plan.from.oid),
                ctx.env.composite_fields(plan.to.oid),
            ) else {
                return false;
            };
            to_fields.iter().filter(|tf| !tf.dropped).all(|tf| {
                from_fields
                    .iter()
                    .find(|sf| !sf.dropped && sf.name == tf.name)
                    .and_then(|sf| pgarbor_types::cast::plan_cast(ctx.env, sf.type_id, tf.type_id, plan.context).ok())
                    .is_some_and(|fp| cast_foldable_in(ctx, &fp))
            })
        }
        other => step_foldable(other),
    })
}

fn step_foldable(step: &CastStep) -> bool {
    match step {
        CastStep::Relabel | CastStep::Typmod { .. } => true,
        CastStep::DomainCheck { .. } | CastStep::RecordCoerce { .. } => false,
        CastStep::Func { proc, .. } => match builtin_proc(*proc) {
            Some(p) => p.volatility == Volatility::Immutable,
            None => false,
        },
        // Date/time I/O depends on DateStyle/TimeZone/IntervalStyle in either
        // direction. Bytea output depends on bytea_output, float output on extra_float_digits.
        CastStep::ViaIo { from, to } => {
            !prints_floats(from.oid)
                && !(is_text_like(from.oid) && is_clock_type(to.oid))
                && !(is_clock_type(from.oid) && is_text_like(to.oid))
                && !(from.oid == TypeId::INTERVAL.oid && is_text_like(to.oid))
                && !(is_text_like(from.oid) && to.oid == TypeId::INTERVAL.oid)
                && from.oid != TypeId::BYTEA.oid
                // `record_in` and `record_out` are STABLE (as are the I/O functions of most other user-defined types):
                // a composite constant is read with the definition its type has at run time.
                && !((from.oid == TypeId::RECORD.oid || from.oid >= 10000) && is_text_like(to.oid))
                && !((is_text_like(from.oid) || from.oid == pgarbor_types::oids::CSTRING)
                    && (to.oid == TypeId::RECORD.oid || to.oid >= 10000))
                // `array_in` and `array_out` are STABLE.
                && !is_array(from.oid)
                && !is_array(to.oid)
        }
        CastStep::ArrayCoerce { elem_plan } => cast_foldable(elem_plan),
    }
}

/// Types whose output function reads extra_float_digits: the floats, the geometric types, arrays of
/// either, and anonymous records, which may hold them.
fn prints_floats(oid: Oid) -> bool {
    matches!(oid, 700 | 701 | 1021 | 1022 | 600..=604 | 628 | 718 | 629 | 719 | 1017..=1020 | 1027 | 2249)
}

fn is_array(oid: Oid) -> bool {
    pgarbor_types::catalog_data::builtin_type(oid).is_some_and(|t| t.input == "array_in")
}

fn is_text_like(oid: Oid) -> bool {
    [TypeId::TEXT.oid, TypeId::VARCHAR.oid, TypeId::BPCHAR.oid, TypeId::NAME.oid, TypeId::UNKNOWN.oid]
        .contains(&oid)
}

fn is_clock_type(oid: Oid) -> bool {
    [TypeId::DATE.oid, TypeId::TIME.oid, TypeId::TIMETZ.oid, TypeId::TIMESTAMP.oid, TypeId::TIMESTAMPTZ.oid]
        .contains(&oid)
}

// ---------------------------------------------------------------------------------------------
// Structural rewrites (no evaluation)
// ---------------------------------------------------------------------------------------------

/// Structural rewrites of a node whose children are already simplified.
pub(super) fn rewrite(ctx: &PlanContext, e: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = e;
    match kind {
        ExprKind::Bool(b) => {
            let BoolExpr { op, args } = *b;
            match op {
                BoolOp::And => simplify_bool(args, ty, true),
                BoolOp::Or => simplify_bool(args, ty, false),
                BoolOp::Not => {
                    if args.len() == 1 {
                        let mut args = args;
                        negate(args.remove(0))
                    } else {
                        BoundExpr { kind: ExprKind::Bool(Box::new(BoolExpr { op, args })), ty, collation: 0 }
                    }
                }
            }
        }
        ExprKind::Cast(c) => rewrite_cast(*c, ty),
        ExprKind::NullTest(test) => split_row_test(*test, ty),
        ExprKind::FieldSelect(f) => simplify_field_select(ctx, *f, ty, collation),
        ExprKind::Op(o) => truth_comparison(*o).unwrap_or_else(|o| BoundExpr { kind: ExprKind::Op(Box::new(o)), ty, collation }),
        kind => BoundExpr { kind, ty, collation },
    }
}

/// Optimize field selection from a whole-row `Column` into a simple `Column` (matching PG
/// `clauses.c:3455-3485`), or extract the selected field directly from a `Row(...)` constructor
/// when no sibling field is volatile or contains a subplan.
fn simplify_field_select(ctx: &PlanContext, f: pgarbor_sql::ir::FieldSelect, ty: TypeId, collation: Oid) -> BoundExpr {
    if f.field > 0
        && let ExprKind::Column(c) = &f.arg.kind
        && c.levels_up == 0
        && c.attnum == 0
        && let Some(idx) = usize::try_from(f.field - 1).ok()
        && let Some(fields) = pgarbor_types::TypeEnv::composite_fields(ctx.env, f.arg.ty.oid)
        && let Some(field) = fields.get(idx)
        && !field.dropped
        && field.type_id.oid == ty.oid
        && field.type_id.typmod == ty.typmod
        && field.collation == collation
    {
        return BoundExpr::column(c.levels_up, c.rt_index, f.field, ty).collated(collation);
    }
    if let ExprKind::Row(row) = &f.arg.kind
        && !row.explicit_cast
        && row.version.is_none()
        && let Some(idx) = usize::try_from(f.field).ok().and_then(|n| n.checked_sub(1))
        && idx < row.args.len()
        && row.args[idx].ty.oid == ty.oid
        && row.args.iter().enumerate().all(|(i, a)| {
            i == idx
                || (a.volatility() == Volatility::Immutable
                    && !a.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))))
        })
    {
        return row.args[idx].clone();
    }
    BoundExpr { kind: ExprKind::FieldSelect(Box::new(f)), ty, collation }
}

/// `x = true`, `x <> false` as `x`, and `x = false`, `x <> true` as `NOT x` (PG `simplify_boolean_equality`).
fn truth_comparison(mut o: OpExpr) -> std::result::Result<BoundExpr, OpExpr> {
    let equal = match o.op.op {
        BOOL_EQUAL => true,
        BOOL_NOT_EQUAL => false,
        _ => return Err(o),
    };
    let constant = |e: &BoundExpr| match e.as_const() {
        Some(Datum::Bool(b)) => Some(*b),
        _ => None,
    };
    let (at, truth) = match o.args.as_slice() {
        [left, right] => match (constant(left), constant(right)) {
            (Some(truth), _) => (1, truth),
            (None, Some(truth)) => (0, truth),
            (None, None) => return Err(o),
        },
        _ => return Err(o),
    };
    let tested = o.args.swap_remove(at);
    Ok(if truth == equal { tested } else { negate(tested) })
}

/// `boolean = boolean` and `boolean <> boolean`.
const BOOL_EQUAL: Oid = 91;
const BOOL_NOT_EQUAL: Oid = 85;

/// AND (`is_and`) or OR of `args`: flatten same-operator children, absorb constants.
/// A test of a `ROW(..)` for NULL is one test of each field (PG `eval_const_expressions_mutator`, `T_NullTest`): a
/// constant field answers at once or drops out, and the others are tested as values, not as rows.
fn split_row_test(test: NullTest, ty: TypeId) -> BoundExpr {
    let NullTest { arg, is_null, row_semantics } = test;
    match arg.kind {
        ExprKind::Row(row) if row_semantics => {
            let mut tests = Vec::with_capacity(row.args.len());
            for field in row.args {
                match field.as_const() {
                    Some(d) if d.is_null() != is_null => return BoundExpr::constant(Datum::Bool(false), ty),
                    Some(_) => {}
                    None => {
                        let test = NullTest { arg: field, is_null, row_semantics: false };
                        tests.push(BoundExpr { kind: ExprKind::NullTest(Box::new(test)), ty, collation: 0 });
                    }
                }
            }
            simplify_bool(tests, ty, true)
        }
        kind => {
            let arg = BoundExpr { kind, ty: arg.ty, collation: arg.collation };
            BoundExpr { kind: ExprKind::NullTest(Box::new(NullTest { arg, is_null, row_semantics })), ty, collation: 0 }
        }
    }
}

fn simplify_bool(args: Vec<BoundExpr>, ty: TypeId, is_and: bool) -> BoundExpr {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(args.len());
    let mut have_null = false;
    let mut forced = false;
    for a in args {
        absorb(a, is_and, &mut out, &mut have_null, &mut forced);
    }
    if forced {
        // AND absorbs to FALSE, OR to TRUE.
        return BoundExpr::constant(Datum::Bool(!is_and), ty);
    }
    if have_null {
        out.push(BoundExpr::null(ty));
    }
    match out.len() {
        0 => BoundExpr::constant(Datum::Bool(is_and), ty),
        1 => out.remove(0),
        _ => BoundExpr {
            kind: ExprKind::Bool(Box::new(BoolExpr {
                op: if is_and { BoolOp::And } else { BoolOp::Or },
                args: out,
            })),
            ty,
            collation: 0,
        },
    }
}

fn absorb(e: BoundExpr, is_and: bool, out: &mut Vec<BoundExpr>, have_null: &mut bool, forced: &mut bool) {
    let BoundExpr { kind, ty, collation } = e;
    let same_op = if is_and { BoolOp::And } else { BoolOp::Or };
    match kind {
        ExprKind::Const(Datum::Null) => *have_null = true,
        ExprKind::Const(Datum::Bool(v)) => {
            // The absorbing element of AND is FALSE, of OR is TRUE; the identity is dropped.
            if v == !is_and {
                *forced = true;
            }
        }
        ExprKind::Bool(b) if b.op == same_op => {
            for x in b.args {
                absorb(x, is_and, out, have_null, forced);
            }
        }
        kind => out.push(BoundExpr { kind, ty, collation }),
    }
}

/// `NOT x` for a simplified boolean `x`, pushing the negation into the node where that is exact
/// (PG `negate_clause`).
fn negate(x: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = x;
    let kind = match kind {
        ExprKind::Const(Datum::Bool(v)) => return BoundExpr::constant(Datum::Bool(!v), ty),
        ExprKind::Const(Datum::Null) => return BoundExpr::constant(Datum::Null, ty),
        ExprKind::Bool(b) => {
            let BoolExpr { op, args } = *b;
            match op {
                BoolOp::Not if args.len() == 1 => {
                    let mut args = args;
                    return args.remove(0);
                }
                BoolOp::And | BoolOp::Or => {
                    let flipped = if op == BoolOp::And { BoolOp::Or } else { BoolOp::And };
                    let negated: Vec<BoundExpr> = args.into_iter().map(negate).collect();
                    return BoundExpr {
                        kind: ExprKind::Bool(Box::new(BoolExpr { op: flipped, args: negated })),
                        ty,
                        collation: 0,
                    };
                }
                BoolOp::Not => ExprKind::Bool(Box::new(BoolExpr { op, args })),
            }
        }
        ExprKind::Op(o) => {
            let OpExpr { op, args } = *o;
            if args.len() == 2
                && let Some(nop) = negated_op(&op, args[0].ty.oid, Some(args[1].ty.oid)) {
                    return BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op: nop, args })), ty, collation: 0 };
                }
            ExprKind::Op(Box::new(OpExpr { op, args }))
        }
        ExprKind::ScalarArrayOp(s) => {
            let ScalarArrayOp { op, use_or, left, right } = *s;
            if let Some(nop) = negated_op(&op, left.ty.oid, None) {
                return BoundExpr {
                    kind: ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp {
                        op: nop,
                        use_or: !use_or,
                        left,
                        right,
                    })),
                    ty,
                    collation: 0,
                };
            }
            ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op, use_or, left, right }))
        }
        ExprKind::NullTest(n) => {
            let NullTest { arg, is_null, row_semantics } = *n;
            // `NOT (row IS NULL)` is not `row IS NOT NULL` under row semantics.
            if !row_semantics {
                return BoundExpr {
                    kind: ExprKind::NullTest(Box::new(NullTest { arg, is_null: !is_null, row_semantics })),
                    ty,
                    collation: 0,
                };
            }
            ExprKind::NullTest(Box::new(NullTest { arg, is_null, row_semantics }))
        }
        ExprKind::BooleanTest(b) => {
            let BooleanTest { arg, test } = *b;
            let flipped = match test {
                BoolTestKind::IsTrue => BoolTestKind::IsNotTrue,
                BoolTestKind::IsNotTrue => BoolTestKind::IsTrue,
                BoolTestKind::IsFalse => BoolTestKind::IsNotFalse,
                BoolTestKind::IsNotFalse => BoolTestKind::IsFalse,
                BoolTestKind::IsUnknown => BoolTestKind::IsNotUnknown,
                BoolTestKind::IsNotUnknown => BoolTestKind::IsUnknown,
            };
            return BoundExpr { kind: ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: flipped })), ty, collation: 0 };
        }
        ExprKind::DistinctFrom(d) => {
            // The result is never NULL, so `NOT (a IS DISTINCT FROM b)` is `a IS NOT DISTINCT FROM b`.
            let DistinctFrom { left, right, eq, negated } = *d;
            return BoundExpr {
                kind: ExprKind::DistinctFrom(Box::new(DistinctFrom { left, right, eq, negated: !negated })),
                ty,
                collation: 0,
            };
        }
        other => other,
    };
    BoundExpr::not(BoundExpr { kind, ty, collation })
}

/// The operator that computes `NOT (x op y)` for a builtin comparison: its `negator`, provided
/// the operand types match exactly and the negator returns boolean. `right = None` skips the right
/// operand check (ScalarArrayOp, whose element type is the operator's right type).
fn negated_op(op: &OpRef, left: Oid, right: Option<Oid>) -> Option<OpRef> {
    let bo = builtin_operator(op.op)?;
    if bo.negator == 0 || bo.result != TypeId::BOOL.oid || bo.left != left {
        return None;
    }
    if let Some(r) = right
        && bo.right != r {
            return None;
        }
    let neg = builtin_operator(bo.negator)?;
    if neg.result != TypeId::BOOL.oid || neg.left != bo.left || neg.right != bo.right {
        return None;
    }
    let p = builtin_proc(neg.proc)?;
    Some(OpRef {
        op: neg.oid,
        proc: neg.proc,
        name: neg.name.to_string(),
        volatility: p.volatility,
        strict: p.strict,
        collation: op.collation,
    })
}

/// PG `eval_const_expressions_mutator` (`T_CoerceToDomain`): replace a constraint-free domain
/// coercion with a plain `Relabel` cast so stacked no-op casts collapse in `rewrite_cast`
/// (e.g. `((f1)::information_schema.sql_identifier)::name` -> `f1`).
///
/// Array/composite literals carrying domain elements also use `CoerceToDomain` with a non-domain
/// type OID; those must be preserved because `is_constrained_domain` only inspects `TypeDef::Domain`.
fn is_dummy_domain(snap: &pgarbor_catalog::CatalogSnapshot, mut oid: Oid) -> bool {
    for step in 0..64 {
        match snap.type_obj(oid).map(|t| &t.def) {
            Some(pgarbor_catalog::model::TypeDef::Domain { base, not_null, .. }) => {
                if *not_null || !snap.domain_constraints(oid).is_empty() {
                    return false;
                }
                oid = base.oid;
            }
            Some(_) => return step > 0,
            None => {
                // Builtin constraint-free `information_schema` domains (PG `information_schema.sql`):
                // `character_data` (13310), `sql_identifier` (13312), `time_stamp` (13318).
                // `cardinal_number` (13307) and `yes_or_no` (13320) carry CHECK constraints.
                return if matches!(oid, 13310 | 13312 | 13318) {
                    snap.domain_constraints(oid).is_empty()
                } else {
                    step > 0 && !matches!(oid, 13307 | 13320)
                };
            }
        }
    }
    false
}

pub(super) fn uncheck_dummy_domain(ctx: &PlanContext, e: BoundExpr) -> BoundExpr {
    let BoundExpr { kind, ty, collation } = e;
    match kind {
        ExprKind::CoerceToDomain(c) => {
            let snap = ctx.env.snapshot();
            if c.domain == ty.oid && is_dummy_domain(snap, c.domain) {
                let plan = CastPlan {
                    from: c.arg.ty,
                    to: ty,
                    context: pgarbor_types::cast::CastContext::Explicit,
                    steps: vec![CastStep::Relabel],
                };
                return BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg: c.arg, plan, form: c.form })), ty, collation };
            }
            BoundExpr { kind: ExprKind::CoerceToDomain(c), ty, collation }
        }
        other => BoundExpr { kind: other, ty, collation },
    }
}

/// Cast cleanup for a node whose children are already simplified: identity casts disappear and a
/// relabel over a relabel is collapsed into one cast from the innermost operand.
fn rewrite_cast(c: CastExpr, ty: TypeId) -> BoundExpr {
    let CastExpr { mut arg, mut plan, form } = c;
    // PG converts a row type to another directly, whatever row types it passed through on the way.
    let converts = |p: &CastPlan| p.from.oid != pgarbor_types::oids::RECORD && matches!(p.steps.as_slice(), [CastStep::RecordCoerce { .. }]);
    while converts(&plan) && matches!(&arg.kind, ExprKind::Cast(inner) if converts(&inner.plan)) {
        let BoundExpr { kind, ty: aty, collation } = arg;
        arg = match kind {
            ExprKind::Cast(inner) => inner.arg,
            other => BoundExpr { kind: other, ty: aty, collation },
        };
        plan.from = arg.ty;
    }
    if !plan.is_noop() {
        return BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg, plan, form })), ty, collation: 0 };
    }
    let BoundExpr { kind: akind, ty: aty, collation } = arg;
    let arg = match akind {
        ExprKind::Cast(inner) if inner.plan.is_noop() => {
            let CastExpr { arg: inner_arg, .. } = *inner;
            inner_arg
        }
        other => BoundExpr { kind: other, ty: aty, collation },
    };
    if arg.ty == ty {
        return arg;
    }
    let CastPlan { to, context, steps, .. } = plan;
    let plan = CastPlan { from: arg.ty, to, context, steps };
    BoundExpr { kind: ExprKind::Cast(Box::new(CastExpr { arg, plan, form })), ty, collation: 0 }
}

