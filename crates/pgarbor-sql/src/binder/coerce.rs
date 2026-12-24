//! Type coercion at bind time (SQL-09, sonnet). PG reference: `src/backend/parser/parse_coerce.c`
//! (`coerce_to_target_type`, `coerce_type`, `can_coerce_type`, `coerce_to_boolean`,
//! `coerce_to_specific_type`, `select_common_type`, `coerce_to_common_type`,
//! `coerce_record_to_complex`, `coerce_to_domain`), `parse_func.c` for `coerce_type` with
//! unknown literals, `parse_param.c` (parameter hook).
//!
//! Rules (all observable PG behavior, oracle-checked):
//! 1. **Unknown literal -> concrete type**: a `Const(Datum::Text(s))` of type `unknown` is converted
//!    NOW with `pgarbor_types::io::input(&b.io_ctx(), target, s)` into a `Const` of the target type
//!    (so `select 1 + 'x'` -> `22P02 invalid input syntax for type integer: "x"` at the literal;
//!    `insert into t(int_col) values ('x')` the same). `Const(Null)` of type unknown becomes a typed
//!    NULL. Input errors get `BoundArg::pos` if they have no position. Array targets use array input
//!    (`'{1,2}'` to `int4[]`); enum targets validate labels (22P02 `invalid input value for enum`);
//!    domain targets: input of the base type, then wrap `CoerceToDomain` (constraints checked at run
//!    time); typmod targets apply the typmod (`'abc'` -> `varchar(2)` is 22001 for explicit-or-assignment
//!    casts, silently-truncating only for explicit; follow `enforce_typmod` rules). A literal of an
//!    array or composite type with a domain inside is wrapped in `CoerceToDomain` too, so that the
//!    executor checks every domain value it contains.
//! 2. **Unknown Param -> concrete type**: `params::resolve_param` pins the parameter type.
//! 3. **Typed expression -> target**: if `source == target` (same oid; typmod difference needs a
//!    length-coercion step when `target.typmod != -1` and differs) return it unchanged. Else
//!    `pgarbor_types::cast::plan_cast(env, from, to, ctx)`; wrap `ExprKind::Cast(CastExpr{arg, plan,
//!    form: Implicit})` (`Explicit` form for user casts) with `ty = target`. Binary-coercible
//!    relabels are Cast nodes with a Relabel-only plan (cheap at run time). No cast path ->
//!    `Ok(None)` from `try_coerce`.
//! 4. Contexts (`CastContext`): `Implicit` for operator/function arguments, `Assignment` for
//!    INSERT/UPDATE targets and similar, `Explicit` for `CAST`/`::`.
//! 5. **Domains**: coercing to a domain type D = coerce to D's base type then `CoerceToDomain`.
//!    Coercing FROM a domain to its base is a relabel.
//! 6. **Polymorphic targets** are never passed here (function resolution substitutes actual types).
//! 7. **Row/record**: `ROW(1,'a')` to a composite type coerces field-wise (`coerce_record_to_complex`);
//!    wrong arity -> 42846 `cannot cast type record to <composite>` DETAIL `Input has too few
//!    columns.` / `Input has too many columns.`.
//! 8. Constant folding: when the operand is already a `Const` and the cast is IMMUTABLE and safe,
//!    fold at bind time with `cast::cast_datum` (only for literals; keeps `EXPLAIN` text like PG).
//!    Do NOT fold if it errors (`'x'::int` errors at bind: the error IS the PG behavior).
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::plan_cast;
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::io;
use pgarbor_types::oids;
use pgarbor_types::registry::{base_type_and_typmod, contains_domain, is_polymorphic};
use pgarbor_types::resolve::coerce::{select_common_type_at, select_common_typmod, verify_common_type};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use super::context::{Binder, BoundArg};
use super::params;
use crate::diag;
use crate::ir::{BoundExpr, CoerceToDomain, CoercionForm, CollateExpr, ExprKind};

/// Coerce `arg` to `target` in context `cctx`. `Ok(Some(expr))` on success; `Ok(None)` when no cast
/// path exists in that context (the caller builds the context-specific error); `Err` for conversion
/// errors of literals (22P02, 22003, 22007, ...), inconsistent parameter types (42P08).
/// `form` is the display form recorded on a created Cast node (`Implicit` for the binder's own
/// casts, `Explicit` for user `::`).
pub fn try_coerce(
    b: &mut Binder,
    arg: &BoundArg,
    target: TypeId,
    cctx: CastContext,
    form: CoercionForm,
) -> Result<Option<BoundExpr>> {
    // Coercion to `any` (and to `unknown` itself) never changes the node, nor does coercing a
    // value of a polymorphic type to that type (the CASE branches of `pg_stats`).
    let same_polymorphic = is_polymorphic(target.oid) && arg.ty().oid == target.oid;
    if target.oid == oids::ANY || target.oid == oids::UNKNOWN || same_polymorphic {
        return Ok(Some(arg.expr.clone()));
    }
    // Polymorphic targets are substituted by function resolution before they reach here. A user's
    // cast of a literal goes to the type's input function (`NULL::anyarray` in `pg_stats`).
    if is_polymorphic(target.oid) && !(arg.is_unknown() && cctx == CastContext::Explicit) {
        return Ok(None);
    }
    if arg.is_unknown() {
        return coerce_unknown(b, arg, target, cctx, form);
    }
    // PG `coerce_type`: a composite value (or a domain over one) already is a `record`; the node is
    // returned as it is, keeping the descriptor that functions such as `record_eq` read.
    if target.oid == oids::RECORD {
        let env: &dyn TypeEnv = b.env;
        let base = if is_domain(env, arg.ty().oid) { domain_base(env, arg.ty()) } else { arg.ty() };
        if env.type_info(base.oid).is_some_and(|t| t.typtype == b'c') {
            return Ok(Some(arg.expr.clone()));
        }
    }
    let stored = stored_row_fields(b, arg, target);
    if stored.is_none() {
        check_row_arity(b, arg, target)?;
    }
    if arg.ty().oid == oids::RECORD {
        if let ExprKind::Row(row) = &arg.expr.kind {
            let env: &dyn TypeEnv = b.env;
            let composite = if is_domain(env, target.oid) { domain_base(env, target) } else { target };
            if env.type_info(composite.oid).is_some_and(|t| t.typtype == b'c') {
                if let Some(fields) = env.composite_fields(composite.oid) {
                    let mut args = Vec::with_capacity(fields.len());
                    let mut names = Vec::with_capacity(fields.len());
                    let mut source = row.args.iter();
                    for (i, field) in fields.iter().enumerate() {
                        names.push(field.name.clone());
                        if field.dropped {
                            args.push(BoundExpr::null(field.type_id));
                        } else {
                            let value = match &stored {
                                Some(places) => match places.get(i).copied().flatten() {
                                    Some(place) => row.args.get(place),
                                    // The type gained this attribute after the text was written. The NULL has
                                    // no type of its own, which tells the deparser to write it bare.
                                    None => {
                                        args.push(BoundExpr::null(TypeId::UNKNOWN));
                                        continue;
                                    }
                                },
                                None => source.next(),
                            };
                            let value = value.ok_or_else(|| PgError::internal("record arity changed after validation"))?;
                            // Printed again since the type gained this attribute: still a bare NULL.
                            if stored.is_some() && value.ty == TypeId::UNKNOWN && matches!(value.kind, ExprKind::Const(Datum::Null)) {
                                args.push(value.clone());
                                continue;
                            }
                            let field_arg = BoundArg::new(value.clone(), arg.pos);
                            args.push(coerce_strict(b, &field_arg, field.type_id, cctx, form)?);
                        }
                    }
                    let version = env.row_version(composite.oid, usize::MAX).map(|now| now.version);
                    let record = BoundExpr::new(ExprKind::Row(Box::new(crate::ir::RowExpr { args, names, explicit_cast: form != CoercionForm::Implicit, join_alias: None, version })), composite);
                    return Ok(Some(if composite.oid != target.oid { wrap_domain(record, target, form) } else { record }));
                }
            }
        }
    }
    coerce_expr_to(b, &arg.expr, target, cctx, form)
}

/// `try_coerce`, failing with 42846 `cannot cast type <from> to <to>` (position = `arg.pos`,
/// `diag::cannot_cast`) when there is no path. Used for explicit casts and internal conversions.
pub fn coerce_strict(b: &mut Binder, arg: &BoundArg, target: TypeId, cctx: CastContext, form: CoercionForm) -> Result<BoundExpr> {
    match try_coerce(b, arg, target, cctx, form)? {
        Some(e) => Ok(e),
        None => Err(diag::cannot_cast(&b.type_name(arg.ty()), &b.type_name(target), arg.pos)),
    }
}

/// Assignment coercion for INSERT / UPDATE / COPY values into column `col_name` of type `col_type`:
/// `try_coerce(.., Assignment, Implicit)`, else 42804 `column "a" is of type integer but expression
/// is of type text` + HINT `You will need to rewrite or cast the expression.`
/// (`diag::assignment_type_mismatch`). A `SetToDefault` expression passes through unchanged.
pub fn coerce_assignment(b: &mut Binder, arg: &BoundArg, col_name: &str, col_type: TypeId) -> Result<BoundExpr> {
    if matches!(arg.expr.kind, ExprKind::SetToDefault { .. }) {
        return Ok(arg.expr.clone());
    }
    match try_coerce(b, arg, col_type, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(e) => Ok(e),
        None => Err(record_to_composite_error(b, arg, col_type).unwrap_or_else(|| {
            diag::assignment_type_mismatch(col_name, &b.type_name(col_type), &b.type_name(arg.ty()), arg.pos)
        })),
    }
}

/// PG takes a `record` to be coercible to any composite type and finds out while building the
/// coercion that it can take apart only a written row: that failure is 42846, not a type mismatch.
pub(super) fn record_to_composite_error(b: &Binder, arg: &BoundArg, target: TypeId) -> Option<PgError> {
    if arg.ty().oid != oids::RECORD {
        return None;
    }
    let env: &dyn TypeEnv = b.env;
    let composite = if is_domain(env, target.oid) { domain_base(env, target) } else { target };
    env.type_info(composite.oid).filter(|t| t.typtype == b'c')?;
    Some(diag::cannot_cast(&b.type_name(arg.ty()), &b.type_name(target), arg.pos))
}

/// Assignment coercion of a column DEFAULT to the column type (PG `build_column_default`): as
/// [`coerce_assignment`], but the mismatch names the column and says `default expression`.
pub fn coerce_column_default(b: &mut Binder, arg: &BoundArg, col_name: &str, col_type: TypeId) -> Result<BoundExpr> {
    if matches!(arg.expr.kind, ExprKind::SetToDefault { .. }) {
        return Ok(arg.expr.clone());
    }
    match try_coerce(b, arg, col_type, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(e) => Ok(e),
        None => Err(diag::default_type_mismatch(
            col_name,
            &b.type_name(col_type),
            &b.type_name(arg.ty()),
            arg.pos,
        )),
    }
}

/// Coerce to boolean for WHERE/HAVING/ON/FILTER/CASE WHEN/AND/OR/NOT: unknown literal -> bool input
/// (`where 'x'` is 22P02 `invalid input syntax for type boolean: "x"`); non-boolean typed ->
/// implicit cast if one exists else 42804 `argument of WHERE must be type boolean, not type
/// integer` (`what` is the clause word; `diag::not_boolean`).
/// PG `coerce_to_boolean` coerces with `COERCION_ASSIGNMENT` (not implicit), so the cast context
/// used here is `Assignment`.
pub fn coerce_to_boolean(b: &mut Binder, arg: &BoundArg, what: &str) -> Result<BoundExpr> {
    let coerced = if arg.ty().oid == oids::BOOL {
        arg.expr.clone()
    } else {
        match try_coerce(b, arg, TypeId::BOOL, CastContext::Assignment, CoercionForm::Implicit)? {
            Some(e) => e,
            None => return Err(diag::not_boolean(what, &b.type_name(arg.ty()), arg.pos)),
        }
    };
    if coerced.contains_srf() {
        return Err(diag::with_position(
            PgError::new(SqlState::DATATYPE_MISMATCH, format!("argument of {what} must not return a set")),
            b.last_srf_pos,
        ));
    }
    Ok(coerced)
}

/// Coerce to a specific type with implicit casting, producing the standard
/// `argument of <what> must be type <target>, not type <actual>` 42804 error (used by LIMIT/OFFSET
/// `bigint`, window frame offsets, `FETCH`).
/// PG `coerce_to_specific_type` uses `COERCION_ASSIGNMENT` (so `LIMIT 2.5` is accepted); the cast
/// context used here is `Assignment` to match PG.
pub fn coerce_to_specific(b: &mut Binder, arg: &BoundArg, target: TypeId, what: &str) -> Result<BoundExpr> {
    match try_coerce(b, arg, target, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(e) => Ok(e),
        None => Err(diag::with_position(
            PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("argument of {what} must be type {}, not type {}", b.type_name(target), b.type_name(arg.ty())),
            ),
            arg.pos,
        )),
    }
}

/// Pick the common type of `args` (UNION/INTERSECT/EXCEPT columns, CASE results, COALESCE/GREATEST/
/// LEAST/NULLIF-like lists, ARRAY[] elements, VALUES columns, IN lists) with
/// `pgarbor_types::resolve::coerce::select_common_type(env, &oids, context)`, coerce every
/// argument with Implicit context and return them with the common `TypeId` (typmod:
/// `select_common_typmod`). All-unknown inputs resolve to `text`. `context` is the PG context word
/// used in the error `<context> types integer and text cannot be matched` (42804): `UNION`,
/// `INTERSECT`, `EXCEPT`, `CASE`, `COALESCE`, `GREATEST`, `LEAST`, `VALUES`, `ARRAY`, `IN`.
pub fn coerce_to_common(b: &mut Binder, args: Vec<BoundArg>, context: &str) -> Result<(Vec<BoundExpr>, TypeId)> {
    if args.is_empty() {
        return Err(PgError::internal("coerce_to_common called with no arguments"));
    }
    let env: &dyn TypeEnv = b.env;
    let oids_in: Vec<Oid> = args.iter().map(|a| a.ty().oid).collect();
    let types_in: Vec<TypeId> = args.iter().map(|a| a.ty()).collect();
    let common = select_common_type_at(env, &oids_in, context)
        .map_err(|(at, e)| diag::with_position(e, args.get(at).and_then(|a| a.pos)))?;
    let typmod = select_common_typmod(&types_in, common)?;
    for arg in &args {
        verify_common_type(env, &[arg.ty().oid], common, context).map_err(|e| diag::with_position(e, arg.pos))?;
    }
    let target = TypeId::new(common, typmod);
    let mut out = Vec::with_capacity(args.len());
    for arg in &args {
        // A branch of a polymorphic common type (an `anyarray` catalog column) may be an unknown
        // NULL; a literal would have to go through the pseudo-type's input function, which refuses.
        if is_polymorphic(target.oid) && arg.ty().oid == target.oid {
            out.push(arg.expr.clone());
            continue;
        }
        if is_polymorphic(target.oid) && arg.is_unknown() {
            match &arg.expr.kind {
                ExprKind::Const(Datum::Null) => {
                    out.push(BoundExpr::null(target));
                    continue;
                }
                ExprKind::Const(_) => {
                    let msg = format!("cannot accept a value of type {}", b.type_name(target));
                    return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg), arg.pos));
                }
                _ => {}
            }
        }
        match try_coerce(b, arg, target, CastContext::Implicit, CoercionForm::Implicit)? {
            Some(e) => out.push(e),
            None => {
                return Err(diag::with_position(
                    PgError::new(
                        SqlState::CANNOT_COERCE,
                        format!("{context} could not convert type {} to {}", b.type_name(arg.ty()), b.type_name(target)),
                    ),
                    arg.pos,
                ))
            }
        }
    }
    Ok((out, target))
}

/// `resolveTargetListUnknowns`: an output expression of type `unknown` (string literal, NULL, bare
/// parameter) is coerced to `text` (`select 'a'` has type text; `select null` text; `select $1`
/// pins `$1` to text). Other types unchanged.
pub fn resolve_unknown_output(b: &mut Binder, arg: &BoundArg) -> Result<BoundExpr> {
    if !arg.is_unknown() {
        return Ok(arg.expr.clone());
    }
    match try_coerce(b, arg, TypeId::TEXT, CastContext::Implicit, CoercionForm::Implicit)? {
        Some(e) => Ok(e),
        None => Err(PgError::internal("unknown-typed output expression has no text conversion")),
    }
}

/// Build a Cast node from a plan (no checks). Fully implemented helper used by the lease bodies.
pub fn make_cast_node(arg: BoundExpr, plan: pgarbor_types::cast::CastPlan, form: CoercionForm) -> BoundExpr {
    let ty = plan.to;
    BoundExpr::new(crate::ir::ExprKind::Cast(Box::new(crate::ir::CastExpr { arg, plan, form })), ty)
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Is `oid` a domain type (`typtype = 'd'`)?
pub(super) fn is_domain(env: &dyn TypeEnv, oid: Oid) -> bool {
    env.type_info(oid).map(|t| t.typtype == b'd').unwrap_or(false)
}

/// Base type of a domain target, carrying the domain's typmod unless the target supplies one
/// (same rule as `io::domain_base` and `plan_cast`).
pub(super) fn domain_base(env: &dyn TypeEnv, target: TypeId) -> TypeId {
    let (base, tm) = base_type_and_typmod(env, target.oid, -1);
    TypeId::new(base, if target.typmod >= 0 { target.typmod } else { tm })
}

/// `CoerceToDomain` over `inner`; the node's type is the domain (rule 5).
fn wrap_domain(inner: BoundExpr, domain: TypeId, form: CoercionForm) -> BoundExpr {
    BoundExpr::new(
        ExprKind::CoerceToDomain(Box::new(CoerceToDomain { arg: inner, domain: domain.oid, form, pos: None })),
        domain,
    )
}

/// Coerce an unknown-typed argument (literal string, NULL, or unresolved parameter) to `target`.
fn coerce_unknown(
    b: &mut Binder,
    arg: &BoundArg,
    target: TypeId,
    cctx: CastContext,
    form: CoercionForm,
) -> Result<Option<BoundExpr>> {
    let env: &dyn TypeEnv = b.env;
    let domain = is_domain(env, target.oid);
    let base = if domain { domain_base(env, target) } else { target };
    // PG passes typmod -1 to the input function, except INTERVAL which must see its typmod (parse_coerce.c
    // `coerce_type`); the length/precision rule is then applied as a separate coercion step.
    let input_ty = if base.oid == oids::INTERVAL { base } else { TypeId::of(base.oid) };
    let node = match &arg.expr.kind {
        ExprKind::Param(n) => {
            // The parameter is pinned to the type itself, unmodified; a typmod is applied afterwards.
            let pinned = params::resolve_param(b, *n, TypeId::of(target.oid), arg.pos)?;
            if target.typmod >= 0 && !domain {
                return coerce_plain(env, &pinned, target, cctx, form);
            }
            return Ok(Some(pinned));
        }
        ExprKind::Const(Datum::Null) => BoundExpr::null(base),
        ExprKind::Const(Datum::Text(s)) => {
            let ctx = b.io_ctx();
            // PG `setup_parser_errposition_callback`: the literal's place replaces one inside its text.
            let datum = io::input(&ctx, input_ty, s).map_err(|mut e| {
                e.position = arg.pos.or(e.position);
                e
            })?;
            if let Datum::TsQuery(q) = &datum {
                if let Some(n) = pgarbor_types::tsearch::input_notice(q, s) {
                    b.notice(n);
                }
            }
            let literal = BoundExpr::constant(datum, input_ty);
            // `io::input` cannot evaluate constraints: a literal of an array or composite type with a
            // domain inside carries a node that makes the executor check its parts.
            if contains_domain(env, input_ty.oid) {
                BoundExpr::new(
                    ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
                        arg: literal,
                        domain: input_ty.oid,
                        form: CoercionForm::Implicit,
                        pos: arg.pos,
                    })),
                    input_ty,
                )
            } else {
                literal
            }
        }
        // PG `coerce_type` on a CollateExpr: the coercion is pushed under the COLLATE clause, so
        // `'a' COLLATE "C"` takes the target type, and the collation is reinstalled on top.
        ExprKind::Collate(c) => {
            let inner = BoundArg::new(c.arg.clone(), arg.pos);
            let Some(coerced) = try_coerce(b, &inner, target, cctx, form)? else {
                return Ok(None);
            };
            let collatable = env.type_info(target.oid).map(|t| t.is_collatable()).unwrap_or(false);
            if !collatable {
                return Ok(Some(coerced));
            }
            let collate = CollateExpr { arg: coerced, collation: c.collation };
            return Ok(Some(BoundExpr::new(ExprKind::Collate(Box::new(collate)), target)));
        }
        // PG `coerce_type`: only a literal or a parameter of type unknown can be converted. A field
        // read out of a `ROW(..)` that kept its literal unknown is neither.
        _ if arg.expr.ty.oid == oids::UNKNOWN && target.oid != oids::UNKNOWN => {
            let to = pgarbor_types::names::format_type(env, target.oid, -1)?;
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("failed to find conversion function from unknown to {to}"),
            ));
        }
        _ => return coerce_expr_to(b, &arg.expr, target, cctx, form),
    };
    let node = match coerce_plain(env, &node, base, cctx, form)? {
        Some(n) => n,
        None => return Ok(None),
    };
    Ok(Some(if domain { wrap_domain(node, target, form) } else { node }))
}

/// Coerce a typed expression to `target`, going through the base type first for domains (rule 5).
fn coerce_expr_to(
    b: &Binder,
    expr: &BoundExpr,
    target: TypeId,
    cctx: CastContext,
    form: CoercionForm,
) -> Result<Option<BoundExpr>> {
    let env: &dyn TypeEnv = b.env;
    if is_domain(env, target.oid) {
        // PG `coerce_type` returns a node already of the target type unchanged: no CoerceToDomain,
        // so its value is not re-checked against the domain constraints.
        if expr.ty.oid == target.oid {
            return Ok(Some(expr.clone()));
        }
        let base = domain_base(env, target);
        return Ok(coerce_plain(env, expr, base, cctx, form)?.map(|inner| wrap_domain(inner, target, form)));
    }
    coerce_plain(env, expr, target, cctx, form)
}

/// Typed, non-domain coercion (rule 3). `Ok(None)` when `find_cast` finds no pathway in `cctx`.
fn coerce_plain(
    env: &dyn TypeEnv,
    expr: &BoundExpr,
    target: TypeId,
    cctx: CastContext,
    form: CoercionForm,
) -> Result<Option<BoundExpr>> {
    let from = expr.ty;
    if from.oid == target.oid && (target.typmod < 0 || target.typmod == from.typmod) {
        return Ok(Some(expr.clone()));
    }
    // PG `coerce_record_to_complex` takes apart a `ROW(..)` or a whole-row reference, not a column
    // or a sub-select that happens to hold a record.
    if from.oid == oids::RECORD
        && (matches!(&expr.kind, ExprKind::Column(c) if c.attnum > 0) || matches!(expr.kind, ExprKind::SubLink(_)))
        && env.type_info(target.oid).is_some_and(|t| t.typtype == b'c')
    {
        return Ok(None);
    }
    if pgarbor_types::cast::find_cast(env, from.oid, target.oid, cctx)?.is_none() {
        return Ok(None);
    }
    let plan = plan_cast(env, from, target, cctx)?;
    Ok(Some(make_cast_node(expr.clone(), plan, form)))
}

/// For stored text being bound again: where each attribute that the composite type `target` has now is
/// among the fields of a `ROW(...)` written for the attributes it had then. PG stores a field for each
/// attribute number, so one added since is NULL and one dropped since is left out. `None` when `arg` is
/// not such a row.
fn stored_row_fields(b: &Binder, arg: &BoundArg, target: TypeId) -> Option<Vec<Option<usize>>> {
    let env: &dyn TypeEnv = b.env;
    let row = match &arg.expr.kind {
        ExprKind::Row(r) if arg.expr.ty.oid == oids::RECORD => r,
        _ => return None,
    };
    let composite = if is_domain(env, target.oid) { domain_base(env, target) } else { target };
    let relid = env.type_info(composite.oid).filter(|t| t.typtype == b'c')?.relid;
    let shape = b.env.stored_shape(relid)?;
    let written: Vec<i16> = (1..=shape.natts).filter(|a| !shape.dropped.contains(a)).collect();
    let fields = env.composite_fields(composite.oid)?;
    // A text printed again writes a field for each attribute there was then, although a composite type's
    // recorded width stays: those past it are bare NULLs.
    let extra = row.args.get(written.len()..)?;
    let bare_null = |e: &BoundExpr| e.ty == TypeId::UNKNOWN && matches!(e.kind, ExprKind::Const(Datum::Null));
    if !extra.iter().all(bare_null) {
        return None;
    }
    let later = (1i16..).zip(fields.iter()).map(|(attnum, _)| attnum).filter(|a| *a > shape.natts && !shape.dropped.contains(a));
    let written: Vec<i16> = written.into_iter().chain(later.take(extra.len())).collect();
    if written.len() != row.args.len() {
        return None;
    }
    Some((1..=fields.len()).map(|attnum| written.iter().position(|a| usize::try_from(*a) == Ok(attnum))).collect())
}

/// PG `coerce_record_to_complex` arity rule (rule 7): a `ROW(...)` coerced to a composite type must
/// supply exactly the composite's non-dropped attributes.
fn check_row_arity(b: &Binder, arg: &BoundArg, target: TypeId) -> Result<()> {
    let env: &dyn TypeEnv = b.env;
    let row = match &arg.expr.kind {
        ExprKind::Row(r) if arg.expr.ty.oid == oids::RECORD => r,
        _ => return Ok(()),
    };
    let composite = if is_domain(env, target.oid) { domain_base(env, target) } else { target };
    let is_composite = env.type_info(composite.oid).map(|t| t.typtype == b'c').unwrap_or(false);
    if !is_composite {
        return Ok(());
    }
    let fields = match env.composite_fields(composite.oid) {
        Some(f) => f,
        None => return Ok(()),
    };
    let wanted = fields.iter().filter(|f| !f.dropped).count();
    let got = row.args.len();
    if got == wanted {
        return Ok(());
    }
    let detail = if got < wanted { "Input has too few columns." } else { "Input has too many columns." };
    let mut err = diag::cannot_cast("record", &b.type_name(composite), arg.pos);
    err.detail = Some(detail.to_string());
    Err(err)
}

#[cfg(test)]
mod tests {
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
}
