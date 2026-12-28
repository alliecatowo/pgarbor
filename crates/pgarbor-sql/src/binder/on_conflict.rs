//! `INSERT ... ON CONFLICT` (SQL-27). PG references: `parse_clause.c` (`transformOnConflictArbiter`,
//! `resolve_unique_index_expr`, `infer_arbiter_indexes` is planner/`plancat.c`), `analyze.c`
//! (`transformOnConflictClause`), `gram.y` (`opt_on_conflict`).
//!
//! `bind_on_conflict(b, oc, target, columns)` (sqlparser `OnConflict { conflict_target, action }`):
//! * **Arbiter** (`Arbiter`): `ConflictTarget::Columns(idents)` -> find the unique indexes of the target
//!   whose plain key columns EXACTLY match the inferred columns (order-insensitive) and whose expression
//!   keys EXACTLY match the inferred expressions (PG `infer_arbiter_indexes`), non-partial, immediate,
//!   valid (use `env.snapshot().indexes_of(table)`); none -> 42P10 `there is no unique or
//!   exclusion constraint matching the ON CONFLICT specification`. An expression element
//!   (`ON CONFLICT (lower(a))`) reaches this module as a [`CONFLICT_EXPR_MARKER`] identifier carrying its
//!   source text (the parser rewrites it, sqlparser 0.63 takes identifiers only); it is parsed, bound in
//!   the target's scope and compared with the stored key expressions. A COLLATE element is 0A000 SQL-27.
//!   `WHERE index_predicate` (not representable in sqlparser 0.63's `ConflictTarget::Columns`) reaches
//!   this module as a trailing [`CONFLICT_WHERE_MARKER`] identifier; a partial index qualifies only when
//!   the written predicate implies its predicate. `ConflictTarget::OnConstraint(name)` ->
//!   the named unique/PK constraint's backing index (42704 `constraint "x" for table "t" does not
//!   exist`, oracle; a CHECK constraint name: 42809 `constraint in ON CONFLICT clause has no associated
//!   index`). No target: only legal with `DO NOTHING`
//!   (`Arbiter { indexes: [], any_unique: true }`); with DO UPDATE: 42601 `ON CONFLICT DO UPDATE
//!   requires inference specification or constraint name` HINT `For example, ON CONFLICT (column_name).`
//! * **DO NOTHING** -> `ConflictAction::DoNothing`.
//! * **DO UPDATE SET ... [WHERE]**: register the pseudo relation `excluded` (columns = target
//!   columns, `PseudoRelation::Excluded`, same attnums, `access.select`) as range entry 2 of the INSERT
//!   scope and make both the target (by its alias/name) and `excluded` visible. Assignments are bound by
//!   `update_delete::bind_assignments` against the target (`excluded.c` and `t.c` references allowed in
//!   values and WHERE; the SET targets are unqualified column names of the target). `DoUpdate.selection`
//!   -> `coerce_to_boolean("WHERE")`. A column assigned twice: 42601 `multiple assignments to same
//!   column "x"`. Generated columns / identity ALWAYS as SET targets: 428C9 as for UPDATE.
//! * Result `BoundOnConflict { arbiter, action, excluded_rt }` where `excluded_rt` is the range-table
//!   index of `excluded` (0 for DO NOTHING).
//! * Runtime errors the executor raises (documented here for the bind side): 21000 `ON CONFLICT DO
//!   UPDATE command cannot affect row a second time` HINT `Ensure that no rows proposed for insertion
//!   within the same command have duplicate constrained values.`
use crate::ir::BoolOp;
use crate::predicate::implied_by;
use pgarbor_types::Datum;
use pgarbor_catalog::Index;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use pgarbor_catalog::builtin::FIRST_UNPINNED_OID;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{ConflictTarget, Expr, Ident, ObjectName, OnConflict, OnConflictAction};

use super::coerce::coerce_to_boolean;
use super::context::{Binder, ExprCtx};
use super::expr::bind_arg;
use super::from::relation_range_entry;
use super::scope::{add_namespace_for_range, add_namespace_item, add_range_entry, mark_access, AccessKind};
use super::stored::{bind_relation_expr, bind_stored_expr};
use super::update_delete::bind_assignments;
use pgarbor_types::cast::{apply_cast, CastContext};
use pgarbor_types::catalog_data::{builtin_proc, ImplModule, Volatility};
use pgarbor_types::context::{FuncCtx, TestSession, TypeEnv};
use crate::ir::{AccessNeeded, Arbiter, ArbiterSpec, BoolTestKind, BoundExpr, BoundOnConflict, CoercionForm, ConflictAction, ExprKind, InferenceQual, PseudoRelation, RangeKind, TargetTable};
use crate::parser::{parse_expr_text, CONFLICT_EXPR_MARKER, CONFLICT_NO_TARGET_MARKER, CONFLICT_TARGET_MARKER, CONFLICT_WHERE_MARKER};

/// Range-table index of the DML target in the INSERT scope (`open_target_table` registers the
/// target first, so it is always entry 1).
const TARGET_RT: u32 = 1;

/// Bind the ON CONFLICT clause of an INSERT (module docs). `columns` = target attnums of the INSERT
/// column list. The `excluded` row always carries every target column (the executor lays out
/// `existing ++ excluded` over all attnum slots), so `columns` does not change the binding.
pub fn bind_on_conflict(b: &mut Binder, oc: &OnConflict, target: &TargetTable, columns: &[i16]) -> Result<BoundOnConflict> {
    let _ = columns;
    match &oc.action {
        OnConflictAction::DoNothing => {
            reject_catalog_target(b, target)?;
            // PG transformOnConflictArbiter: arbiter first, then the (absent) action.
            let arbiter = infer_arbiter(b, oc.conflict_target.as_ref(), target, false)?;
            Ok(BoundOnConflict { arbiter, action: ConflictAction::DoNothing, excluded_rt: 0 })
        }
        OnConflictAction::DoUpdate(du) => {
            // PG transformOnConflictArbiter (parse_clause.c): DO UPDATE needs an inference
            // specification or a constraint name. The clause position is not carried by sqlparser 0.63.
            // The parser marks a missing inference list with CONFLICT_NO_TARGET_MARKER, whose span is
            // the ON keyword.
            let marker = match &oc.conflict_target {
                None => None,
                Some(ConflictTarget::Columns(cols)) if cols.len() == 1 && cols[0].value.starts_with(CONFLICT_NO_TARGET_MARKER) => {
                    Some(b.pos_span(cols[0].span))
                }
                Some(_) => None,
            };
            if oc.conflict_target.is_none() || marker.is_some() {
                return Err(PgError::syntax(
                    "ON CONFLICT DO UPDATE requires inference specification or constraint name",
                    marker.flatten().or_else(|| on_conflict_position(b)),
                )
                .with_hint("For example, ON CONFLICT (column_name)."));
            }
            // PG adds EXCLUDED and the target to the namespace before the arbiter is transformed, and
            // matches the arbiter indexes only when the statement is planned, after the action is bound.
            let excluded_rt = bind_excluded(b, target)?;
            ensure_target_visible(b)?;
            let assignments = bind_assignments(b, &du.assignments, target, TARGET_RT)?;
            let where_ = match &du.selection {
                Some(e) => {
                    let arg = bind_arg(b, e, ExprCtx::where_())?;
                    Some(coerce_to_boolean(b, &arg, "WHERE")?)
                }
                None => None,
            };
            let arbiter = infer_arbiter(b, oc.conflict_target.as_ref(), target, true)?;
            Ok(BoundOnConflict { arbiter, action: ConflictAction::DoUpdate { assignments, where_ }, excluded_rt })
        }
    }
}

/// PG 42P10 raised by `infer_arbiter_indexes` (plancat.c) when no index matches.
pub(super) fn no_arbiter_error() -> PgError {
    PgError::new(
        SqlState::INVALID_COLUMN_REFERENCE,
        "there is no unique or exclusion constraint matching the ON CONFLICT specification",
    )
}

/// Arbiter selection for `ON CONFLICT [target]`. `do_update` only changes the exclusion-constraint
/// check of the named-constraint form.
fn infer_arbiter(b: &mut Binder, spec: Option<&ConflictTarget>, target: &TargetTable, do_update: bool) -> Result<Arbiter> {
    match spec {
        None => Ok(Arbiter { indexes: Vec::new(), any_unique: true, index_predicate: None, spec: ArbiterSpec::Any }),
        Some(ConflictTarget::Columns(idents)) => infer_by_columns(b, idents, target),
        Some(ConflictTarget::OnConstraint(name)) => infer_by_constraint(b, name, target, do_update),
    }
}

/// `ON CONFLICT (c1, (expr), ..)`: every valid unique index whose plain key columns are exactly the
/// inferred columns and whose expression keys are exactly the inferred expressions (PG
/// `infer_arbiter_indexes`). Order-insensitive; repeated elements collapse.
fn infer_by_columns(b: &mut Binder, idents: &[Ident], target: &TargetTable) -> Result<Arbiter> {
    let mut attnums: Vec<i16> = Vec::with_capacity(idents.len());
    let mut exprs: Vec<BoundExpr> = Vec::new();
    let mut predicate: Option<BoundExpr> = None;
    let mut elements: Vec<BoundExpr> = Vec::with_capacity(idents.len());
    let mut quals: Vec<InferenceQual> = Vec::new();
    let (pos, idents) = match idents.split_first() {
        Some((marker, rest)) if marker.value == CONFLICT_TARGET_MARKER => (b.pos_span(marker.span), rest),
        _ => (None, idents),
    };
    for id in idents {
        if let Some(text) = id.value.strip_prefix(CONFLICT_WHERE_MARKER) {
            // The predicate is bound as written: only an element's COLLATE says which index to match.
            predicate = Some(bind_inference_text(b, parse_expr_text(text)?, id, target)?);
            continue;
        }
        if let Some(element) = id.value.strip_prefix(CONFLICT_EXPR_MARKER) {
            let mut parts = element.split('\0');
            let text = parts.next().unwrap_or_default();
            let (opclass, order) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
            if !order.is_empty() {
                let msg = format!("{order} is not allowed in ON CONFLICT clause");
                let err = PgError::new(SqlState::INVALID_COLUMN_REFERENCE, msg);
                return Err(match pos {
                    Some(pos) => err.with_position(pos),
                    None => err,
                });
            }
            let (bound, collation) = bind_inference_expr(b, text, id, target)?;
            let opclass = if opclass.is_empty() { 0 } else { resolve_inference_opclass(b, opclass)? };
            if opclass != 0 || collation != 0 {
                quals.push(InferenceQual { element: elements.len(), opclass, collation });
            }
            elements.push(bound.clone());
            // A parenthesized column (`((c))`) is the plain column, as in PG's parse tree.
            let plain = match &bound.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1 && c.attnum >= 1 => Some(c.attnum),
                _ => None,
            };
            match plain {
                Some(attnum) => {
                    if !attnums.contains(&attnum) {
                        attnums.push(attnum);
                    }
                }
                None => {
                    if !exprs.contains(&bound) {
                        exprs.push(bound);
                    }
                }
            }
            continue;
        }
        let name = b.ident(id);
        let attnum = match target.live_columns().find(|c| c.name == name) {
            Some(c) => {
                elements.push(BoundExpr::column(0, TARGET_RT, c.attnum, c.ty));
                c.attnum
            }
            None => return Err(super::scope::missing_unqualified_column(b, &name, pos)),
        };
        if !attnums.contains(&attnum) {
            attnums.push(attnum);
        }
    }
    attnums.sort_unstable();
    let spec = ArbiterSpec::Inferred { elements: elements.clone(), predicate: predicate.clone(), quals: quals.clone() };
    // PG picks the arbiter indexes when the statement is planned. Over a view they are those of its base
    // table, which `view_dml::rewrite_insert` matches once the view is expanded.
    if planned_later(b) || target.kind == pgarbor_catalog::model::RelKind::View {
        return Ok(Arbiter { indexes: Vec::new(), any_unique: false, index_predicate: None, spec });
    }
    let indexes = match_arbiters(b, target, &attnums, &exprs, predicate.as_ref(), (&elements, &quals))?;
    Ok(Arbiter { indexes, any_unique: false, index_predicate: None, spec })
}

/// Whether the statement is only analyzed here: a definition to be stored, or a routine body to validate.
fn planned_later(b: &Binder) -> bool {
    b.storing_definition || super::plhook::defer_arbiter_inference(b.src)
}

/// The unique indexes of `target` over exactly the columns `attnums` (sorted) and expressions `exprs`.
pub(super) fn match_arbiters(
    b: &mut Binder,
    target: &TargetTable,
    attnums: &[i16],
    exprs: &[BoundExpr],
    predicate: Option<&BoundExpr>,
    (elements, quals): (&[BoundExpr], &[InferenceQual]),
) -> Result<Vec<Oid>> {
    let env = b.env;
    let mut matched: Vec<&Index> = Vec::new();
    for idx in env.snapshot().indexes_of(target.oid) {
        match inference_candidate_columns(idx, predicate.is_some()) {
            Some(cols) if cols == attnums => {}
            _ => continue,
        }
        if let (Some(stored), Some(want)) = (&idx.predicate, &predicate) {
            // A partial index arbitrates when the written predicate implies the index predicate.
            let want = settled(b, form_free(want)?);
            let have = form_free(&bind_stored_expr(b, stored, target.oid, ExprCtx::index_expr())?)?;
            let have = settled(b, have);
            if !implied_by(std::slice::from_ref(&want), &have) {
                continue;
            }
        }
        if index_expressions_match(b, idx, target, exprs)? && index_quals_match(b, idx, target, elements, quals)? {
            matched.push(idx);
        }
    }
    if matched.is_empty() {
        // PG rewrites the statement before the planner infers the arbiter indexes, so rules that refuse
        // ON CONFLICT are reported first.
        if env.snapshot().relation(target.oid).is_some_and(|r| super::rule_rewrite::rules_refuse_on_conflict(r, env.replica_role())) {
            return Err(super::rule_rewrite::on_conflict_over_rules());
        }
        return Err(no_arbiter_error());
    }
    check_arbiters_immediate(&matched, target)?;
    Ok(matched.iter().map(|i| i.oid).collect())
}

/// `ON CONSTRAINT name`: the index backing the named constraint of the target (PG
/// `get_relation_constraint_oid` + `get_constraint_index`).
fn infer_by_constraint(b: &mut Binder, name: &ObjectName, target: &TargetTable, do_update: bool) -> Result<Arbiter> {
    let pos = b.pos(name);
    let qn = b.qual(name)?;
    if qn.catalog.is_some() || qn.schema.is_some() {
        // The grammar takes a single `name` here, so a qualified name is a syntax error at the dot.
        return Err(PgError::syntax("syntax error at or near \".\"", pos));
    }

    let env = b.env;
    let snap = env.snapshot();
    let constraint = match snap.constraints_of(target.oid).into_iter().find(|c| c.name == qn.name) {
        Some(c) => c,
        None => {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("constraint \"{}\" for table \"{}\" does not exist", qn.name, target.name),
            ))
        }
    };
    let spec = ArbiterSpec::Constraint { name: constraint.name.clone(), oid: constraint.oid };
    if planned_later(b) {
        // PG looks only the name up at parse analysis; `infer_arbiter_indexes` and the executor
        // check the index itself.
        return Ok(Arbiter { indexes: Vec::new(), any_unique: false, index_predicate: None, spec });
    }
    if constraint.index == 0 {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            "constraint in ON CONFLICT clause has no associated index",
        ));
    }
    let idx = match snap.index(constraint.index) {
        Some(i) if i.valid => i,
        _ => return Err(no_arbiter_error()),
    };
    if idx.exclusion && do_update {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            "ON CONFLICT DO UPDATE not supported with exclusion constraints",
        ));
    }
    check_arbiters_immediate(&[idx], target)?;
    Ok(Arbiter { indexes: vec![idx.oid], any_unique: false, index_predicate: None, spec })
}

/// Deferrable unique/exclusion indexes cannot arbitrate: PG raises this from the executor
/// (`execIndexing.c`, 55000) on the first arbiter probe; raised here at bind time instead.
fn check_arbiters_immediate(matched: &[&Index], target: &TargetTable) -> Result<()> {
    for idx in matched {
        if !idx.immediate {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
            )
            .with_table(target.schema.clone(), target.name.clone())
            .with_constraint(idx.name.clone()));
        }
    }
    Ok(())
}

/// Sorted attnum set of the plain key columns of an index usable for `ON CONFLICT (..)` inference, or
/// None. Expression keys are matched by [`index_expressions_match`].
fn inference_candidate_columns(idx: &Index, allow_partial: bool) -> Option<Vec<i16>> {
    let n = idx.n_key_columns as usize;
    let keys: Vec<Option<i16>> = idx.keys.iter().take(n).map(|k| k.column).collect();
    candidate_key_set(idx.unique, idx.exclusion, idx.valid, idx.predicate.is_some() && !allow_partial, &keys)
}

/// Core of [`inference_candidate_columns`]: only unique, non-exclusion, valid, non-partial indexes
/// qualify (PG plancat.c `infer_arbiter_indexes`). `None` entries are expression keys.
fn candidate_key_set(unique: bool, exclusion: bool, valid: bool, partial: bool, keys: &[Option<i16>]) -> Option<Vec<i16>> {
    if !unique || exclusion || !valid || partial || keys.is_empty() {
        return None;
    }
    let mut cols: Vec<i16> = keys.iter().flatten().copied().collect();
    cols.sort_unstable();
    cols.dedup();
    Some(cols)
}

/// The expression part of PG `infer_arbiter_indexes`: the expression keys of `idx` and the inference
/// expressions must be the same set (every inference expression is a cataloged index expression and no
/// cataloged expression is left unmatched). Stored key text is bound in the target's scope.
fn index_expressions_match(b: &mut Binder, idx: &Index, target: &TargetTable, exprs: &[BoundExpr]) -> Result<bool> {
    let mut keys: Vec<BoundExpr> = Vec::new();
    for key in idx.key_columns() {
        if let Some(stored) = &key.expr {
            keys.push(form_free(&bind_stored_expr(b, stored, target.oid, ExprCtx::index_expr())?)?);
        }
    }
    let exprs: Vec<BoundExpr> = exprs.iter().map(form_free).collect::<Result<_>>()?;
    Ok(keys.iter().all(|k| exprs.contains(k)) && exprs.iter().all(|e| keys.contains(e)))
}

/// `e` with the written form and context of every cast erased. The stored key text of an index reparses
/// an implicit cast as an explicit one, and PG compares the stored tree, so the two must compare equal.
fn form_free(e: &BoundExpr) -> Result<BoundExpr> {
    e.clone().transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Cast(cast) = &mut x.kind {
            cast.form = CoercionForm::Implicit;
            cast.plan.context = CastContext::Implicit;
        }
        Ok(x)
    })
}

/// Whether `oid` is an immutable built-in callable directly inside the binder.
fn is_builtin_callable(oid: Oid) -> bool {
    builtin_proc(oid).is_some_and(|p| !matches!(p.module, ImplModule::External))
}

/// Evaluate a pure built-in function/operator over already-constant arguments.
fn eval_const_call(
    b: &Binder,
    proc_oid: Oid,
    args: &[BoundExpr],
    result: pgarbor_types::TypeId,
) -> Option<Datum> {
    let mut vals = Vec::with_capacity(args.len());
    let mut tys = Vec::with_capacity(args.len());
    for a in args {
        vals.push(a.as_const()?.clone());
        tys.push(a.ty);
    }
    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
    let ctx = FuncCtx {
        env: b.env as &dyn TypeEnv,
        io: &b.ctx.io_config,
        session: &ts,
        arg_types: &tys,
        result_type: result,
        collation: 0,
    };
    pgarbor_types::func::call(proc_oid, &vals, &ctx).ok()
}

/// The inference predicate with its constant subexpressions and boolean arms settled, matching
/// PG's planner before the implication proof (`eval_const_expressions`, then `canonicalize_qual`):
/// immutable built-in calls and casts fold, strict non-volatile calls with a NULL constant fold to
/// NULL, an OR drops arms that are never true, an AND with such an arm is false, and arms that are
/// all NULL leave NULL.
fn settled(b: &Binder, e: BoundExpr) -> BoundExpr {
    let ty = e.ty;
    let collation = e.collation;
    let keep = |kind| BoundExpr { kind, ty, collation };
    match e.kind {
        ExprKind::Cast(mut c) => {
            c.arg = settled(b, c.arg);
            if c.plan.user_functions().is_empty() {
                if let Some(val) = c.arg.as_const() {
                    let ts = TestSession { now: b.ctx.statement_timestamp, ..TestSession::default() };
                    let no_types: [pgarbor_types::TypeId; 0] = [];
                    let ctx = FuncCtx {
                        env: b.env as &dyn TypeEnv,
                        io: &b.ctx.io_config,
                        session: &ts,
                        arg_types: &no_types,
                        result_type: ty,
                        collation: 0,
                    };
                    if let Ok(d) = apply_cast(&c.plan, val.clone(), &ctx) {
                        return BoundExpr::constant(d, ty);
                    }
                }
            }
            keep(ExprKind::Cast(c))
        }
        ExprKind::Op(mut o) => {
            o.args = o.args.into_iter().map(|a| settled(b, a)).collect();
            if o.op.volatility == Volatility::Immutable && is_builtin_callable(o.op.proc) {
                if o.op.strict
                    && o.args.iter().any(BoundExpr::is_null_const)
                    && o.args.iter().all(|a| a.volatility() != Volatility::Volatile)
                {
                    return BoundExpr::constant(Datum::Null, ty);
                }
                if let Some(d) = eval_const_call(b, o.op.proc, &o.args, ty) {
                    return BoundExpr::constant(d, ty);
                }
            }
            keep(ExprKind::Op(o))
        }
        ExprKind::FuncCall(mut f) => {
            f.args = f.args.into_iter().map(|a| settled(b, a)).collect();
            if f.volatility == Volatility::Immutable && !f.retset && is_builtin_callable(f.func) {
                if f.strict
                    && f.args.iter().any(BoundExpr::is_null_const)
                    && f.args.iter().all(|a| a.volatility() != Volatility::Volatile)
                {
                    return BoundExpr::constant(Datum::Null, ty);
                }
                if let Some(d) = eval_const_call(b, f.func, &f.args, ty) {
                    return BoundExpr::constant(d, ty);
                }
            }
            keep(ExprKind::FuncCall(f))
        }
        ExprKind::NullTest(mut nt) => {
            nt.arg = settled(b, nt.arg);
            if !nt.row_semantics {
                if let Some(d) = nt.arg.as_const() {
                    return BoundExpr::constant(Datum::Bool(d.is_null() == nt.is_null), ty);
                }
            }
            keep(ExprKind::NullTest(nt))
        }
        ExprKind::BooleanTest(mut bt) => {
            bt.arg = settled(b, bt.arg);
            if let Some(d) = bt.arg.as_const() {
                let res = match bt.test {
                    BoolTestKind::IsTrue => matches!(d, Datum::Bool(true)),
                    BoolTestKind::IsNotTrue => !matches!(d, Datum::Bool(true)),
                    BoolTestKind::IsFalse => matches!(d, Datum::Bool(false)),
                    BoolTestKind::IsNotFalse => !matches!(d, Datum::Bool(false)),
                    BoolTestKind::IsUnknown => d.is_null(),
                    BoolTestKind::IsNotUnknown => !d.is_null(),
                };
                return BoundExpr::constant(Datum::Bool(res), ty);
            }
            keep(ExprKind::BooleanTest(bt))
        }
        ExprKind::Coalesce(args) => {
            let mut out = Vec::with_capacity(args.len());
            for a in args {
                let a = settled(b, a);
                if a.is_null_const() {
                    continue;
                }
                if out.is_empty() {
                    if let Some(d) = a.as_const() {
                        return BoundExpr::constant(d.clone(), ty);
                    }
                }
                out.push(a);
            }
            if out.is_empty() {
                return BoundExpr::constant(Datum::Null, ty);
            }
            keep(ExprKind::Coalesce(out))
        }
        ExprKind::Case(mut c) if c.arg.is_none() => {
            let mut arms = Vec::with_capacity(c.arms.len());
            let mut matched = false;
            for mut arm in c.arms {
                arm.cond = settled(b, arm.cond);
                if matches!(arm.cond.as_const(), Some(Datum::Bool(false) | Datum::Null)) {
                    continue;
                }
                arm.result = settled(b, arm.result);
                if matches!(arm.cond.as_const(), Some(Datum::Bool(true))) {
                    if arms.is_empty() {
                        return arm.result;
                    }
                    arms.push(arm);
                    matched = true;
                    break;
                }
                arms.push(arm);
            }
            if arms.is_empty() {
                return match c.default {
                    Some(d) => settled(b, *d),
                    None => BoundExpr::constant(Datum::Null, ty),
                };
            }
            c.arms = arms;
            c.default = if matched { None } else { c.default.map(|d| Box::new(settled(b, *d))) };
            keep(ExprKind::Case(c))
        }
        ExprKind::Bool(mut be) if be.op == BoolOp::Not => {
            if let Some(arg) = be.args.pop() {
                let arg = settled(b, arg);
                match arg.as_const() {
                    Some(Datum::Bool(v)) => return BoundExpr::constant(Datum::Bool(!v), ty),
                    Some(Datum::Null) => return BoundExpr::constant(Datum::Null, ty),
                    _ => be.args.push(arg),
                }
            }
            keep(ExprKind::Bool(be))
        }
        ExprKind::Bool(mut be) if matches!(be.op, BoolOp::And | BoolOp::Or) => {
            let and = be.op == BoolOp::And;
            let null = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Null));
            let fals = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Bool(false)));
            let always = |a: &BoundExpr| matches!(a.as_const(), Some(Datum::Bool(true)));
            be.args = be.args.into_iter().map(|a| settled(b, a)).collect();
            if and && be.args.iter().any(fals) {
                return BoundExpr::constant(Datum::Bool(false), ty);
            }
            be.args.retain(|a| if and { !always(a) } else { !fals(a) });
            if !be.args.is_empty() && be.args.iter().all(null) {
                return BoundExpr::constant(Datum::Null, ty);
            }
            if and && be.args.iter().any(null) {
                return BoundExpr::constant(Datum::Bool(false), ty);
            }
            be.args.retain(|a| !null(a));
            match be.args.pop() {
                None => BoundExpr::constant(Datum::Bool(and), ty),
                Some(only) if be.args.is_empty() => only,
                Some(last) => {
                    be.args.push(last);
                    keep(ExprKind::Bool(be))
                }
            }
        }
        other => keep(other),
    }
}

/// PG `infer_collation_opclass_match`: an element written with a collation or operator class needs a key
/// of `idx` over the same column or expression with that collation, and that operator family and input type.
fn index_quals_match(
    b: &mut Binder,
    idx: &Index,
    target: &TargetTable,
    elements: &[BoundExpr],
    quals: &[InferenceQual],
) -> Result<bool> {
    let env = b.env;
    let family = |opclass: Oid| env.opclass_info(opclass).map(|c| (c.family, c.input_type));
    'quals: for qual in quals {
        let Some(element) = elements.get(qual.element) else { return Ok(false) };
        for key in idx.key_columns() {
            if (qual.opclass != 0 && family(key.opclass) != family(qual.opclass))
                || (qual.collation != 0 && key.collation != qual.collation)
            {
                continue;
            }
            let same = match (&element.kind, &key.expr) {
                (ExprKind::Column(c), _) if c.levels_up == 0 && c.attnum >= 1 => key.column == Some(c.attnum),
                (_, Some(stored)) => bind_stored_expr(b, stored, target.oid, ExprCtx::index_expr())? == *element,
                _ => false,
            };
            if same {
                continue 'quals;
            }
        }
        return Ok(false);
    }
    Ok(true)
}

/// The operator class of an inference element: PG looks it up among the btree ones.
fn resolve_inference_opclass(b: &mut Binder, text: &str) -> Result<Oid> {
    const BTREE_AM: Oid = 403;
    let name = Parser::new(&PostgreSqlDialect {})
        .try_with_sql(text)
        .and_then(|mut p| p.parse_object_name(false))
        .map_err(|_| PgError::internal(format!("could not parse operator class name \"{text}\"")))?;
    let qn = b.qual(&name)?;
    b.env
        .lookup_opclass(BTREE_AM, qn.schema_str(), &qn.name)?
        .ok_or_else(|| pgarbor_catalog::ext::opclass_does_not_exist(&qn.display(), "btree"))
}

/// Bind one expression element of an inference list. `text` is its source (see
/// [`CONFLICT_EXPR_MARKER`]). Returns the expression and the collation written on it (0 = none). Errors
/// are positioned in the query, see [`rebase_position`].
fn bind_inference_expr(b: &mut Binder, text: &str, id: &Ident, target: &TargetTable) -> Result<(BoundExpr, Oid)> {
    let (ast, collation) = match parse_expr_text(text)? {
        Expr::Collate { expr, collation } => {
            let qn = b.qual(&collation)?;
            (*expr, b.env.collation_oid(qn.schema_str(), &qn.name)?)
        }
        ast => (ast, 0),
    };
    Ok((bind_inference_text(b, ast, id, target)?, collation))
}

fn bind_inference_text(b: &mut Binder, ast: Expr, id: &Ident, target: &TargetTable) -> Result<BoundExpr> {
    let start = b.pos_span(id.span);
    bind_relation_expr(b, &ast, target.oid, ExprCtx::index_expr()).map_err(|e| rebase_position(e, start))
}

/// The element text was parsed on its own, so the positions inside it count from 1 at its start. Move
/// them to the query: `start` is the element's position in the query (an error without a position is
/// reported at the element).
/// PG `transformOnConflictArbiter`: a system catalog cannot take ON CONFLICT.
fn reject_catalog_target(b: &Binder, target: &TargetTable) -> Result<()> {
    if target.oid >= FIRST_UNPINNED_OID {
        return Ok(());
    }
    let err = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "ON CONFLICT is not supported with system catalog tables");
    Err(match on_conflict_position(b) {
        Some(pos) => err.with_position(pos),
        None => err,
    })
}

/// Position of the `ON` of `ON CONFLICT DO ...` (PG's clause location). sqlparser keeps no span for the
/// clause, so the source is searched for the last `on conflict` (word-bounded) followed by `do`.
fn on_conflict_position(b: &Binder) -> Option<u32> {
    let lower = b.src.text().to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let is_word = |i: usize| i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_');
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let word_at = |i: usize, w: &str| lower[i..].starts_with(w) && !is_word(i + w.len());
    let mut found = None;
    let mut from = 0usize;
    while let Some(i) = lower[from..].find("on") {
        let start = from + i;
        from = start + 2;
        if (start > 0 && is_word(start - 1)) || !word_at(start, "on") {
            continue;
        }
        let conflict = skip_ws(start + 2);
        if conflict == start + 2 || !word_at(conflict, "conflict") {
            continue;
        }
        let after = skip_ws(conflict + "conflict".len());
        if after > conflict + "conflict".len() && word_at(after, "do") {
            found = Some(start);
        }
    }
    found.map(|start| b.src.pos_of_byte(start))
}

fn rebase_position(e: PgError, start: Option<u32>) -> PgError {
    match (start, e.position) {
        (Some(s), Some(p)) => e.with_position(s.saturating_add(p.saturating_sub(1))),
        (Some(s), None) => e.with_position(s),
        _ => e,
    }
}

/// Register `excluded` (PG `addRangeTableEntry` of the target relation under the alias
/// `excluded`, flagged as the proposed row) as a new range-table entry and namespace item.
fn bind_excluded(b: &mut Binder, target: &TargetTable) -> Result<u32> {
    let env = b.env;
    let rel = match env.snapshot().relation(target.oid) {
        Some(r) => r,
        None => {
            return Err(PgError::internal(format!(
                "relation with oid {} is missing from the catalog snapshot",
                target.oid
            )))
        }
    };
    let mut entry = relation_range_entry(b, rel, Some("excluded"), false)?;
    if let RangeKind::Relation { pseudo, .. } = &mut entry.kind {
        *pseudo = Some(PseudoRelation::Excluded);
    }
    let rt = add_range_entry(b, entry)?;
    add_namespace_item(b, rt, true, true, false)?;
    Ok(rt)
}

/// `SELECT` on the target that ON CONFLICT needs besides what its expressions read: the arbiter's columns
/// (PG `transformOnConflictArbiter`) and those read of `excluded`, which has no privileges of its own.
pub(super) fn mark_reads(b: &mut Binder, on_conflict: &BoundOnConflict, target_rt: u32) -> Result<()> {
    let mut read: Vec<i16> = Vec::new();
    match &on_conflict.arbiter.spec {
        ArbiterSpec::Any => {}
        ArbiterSpec::Constraint { oid, .. } => {
            read.extend(b.env.snapshot().constraint(*oid).into_iter().flat_map(|c| c.columns.iter().copied()));
        }
        ArbiterSpec::Inferred { elements, predicate, .. } => {
            let mut refs = Vec::new();
            for e in elements.iter().chain(predicate) {
                e.collect_columns(0, &mut refs);
            }
            read.extend(refs.iter().map(|c| c.attnum));
        }
    }
    let scope = b.scope_mut()?;
    let index = |rt: u32| (rt as usize).wrapping_sub(1);
    if let Some(excluded) = scope.range_table.get_mut(index(on_conflict.excluded_rt)) {
        read.extend(std::mem::take(&mut excluded.access.select_cols));
    }
    if let Some(target) = scope.range_table.get_mut(index(target_rt)) {
        let live = (1i16..).zip(&target.columns).filter(|(_, c)| !c.dropped).map(|(attnum, _)| attnum);
        mark_target_reads(&mut target.access, &read, live);
    }
    Ok(())
}

/// Record `SELECT` on `read`. Attribute 0, an expression key of a named constraint, is the whole row, so
/// it reads each of the `live` columns.
fn mark_target_reads(access: &mut AccessNeeded, read: &[i16], live: impl Iterator<Item = i16>) {
    let whole_row = if read.contains(&0) { live.collect() } else { Vec::new() };
    for &attnum in read.iter().chain(&whole_row) {
        mark_access(access, AccessKind::Select, attnum);
    }
}

/// Make sure the target (rt 1) is visible in the namespace for the SET and WHERE expressions.
fn ensure_target_visible(b: &mut Binder) -> Result<()> {
    let visible = b.scope()?.namespace.iter().any(|ns| ns.rt_index == Some(TARGET_RT));
    if !visible {
        add_namespace_for_range(b, TARGET_RT, true, true)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_requires_unique_valid_total_non_partial() {
        assert_eq!(candidate_key_set(false, false, true, false, &[Some(1)]), None);
        assert_eq!(candidate_key_set(true, true, true, false, &[Some(1)]), None);
        assert_eq!(candidate_key_set(true, false, false, false, &[Some(1)]), None);
        assert_eq!(candidate_key_set(true, false, true, true, &[Some(1)]), None);
        assert_eq!(candidate_key_set(true, false, true, false, &[]), None);
    }

    #[test]
    fn an_expression_key_of_a_constraint_reads_the_whole_row() {
        let mut access = AccessNeeded::default();
        mark_target_reads(&mut access, &[2], [1, 2, 4].into_iter());
        assert_eq!(access.select_cols, vec![2]);
        mark_target_reads(&mut access, &[2, 0], [1, 2, 4].into_iter());
        assert_eq!(access.select_cols, vec![1, 2, 4]);
    }

    #[test]
    fn expression_keys_leave_the_plain_set_alone() {
        assert_eq!(candidate_key_set(true, false, true, false, &[Some(1), None]), Some(vec![1]));
        assert_eq!(candidate_key_set(true, false, true, false, &[None]), Some(Vec::new()));
    }

    #[test]
    fn inference_element_positions_move_into_the_query() {
        let e = PgError::unimplemented("SQL-27", "x").with_position(3);
        assert_eq!(rebase_position(e, Some(10)).position, Some(12));
        let e = PgError::unimplemented("SQL-27", "x");
        assert_eq!(rebase_position(e, Some(10)).position, Some(10));
        let e = PgError::unimplemented("SQL-27", "x").with_position(3);
        assert_eq!(rebase_position(e, None).position, Some(3));
    }

    #[test]
    fn candidate_set_is_sorted_and_deduplicated() {
        assert_eq!(candidate_key_set(true, false, true, false, &[Some(3), Some(1), Some(3)]), Some(vec![1, 3]));
        assert_eq!(candidate_key_set(true, false, true, false, &[Some(2)]), Some(vec![2]));
    }

    #[test]
    fn no_arbiter_error_is_42p10_with_pg_text() {
        let e = no_arbiter_error();
        assert!(e.sqlstate == SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(
            e.message,
            "there is no unique or exclusion constraint matching the ON CONFLICT specification"
        );
        assert!(e.position.is_none());
    }

    #[test]
    fn do_update_without_target_hint_text() {
        let e = PgError::syntax(
            "ON CONFLICT DO UPDATE requires inference specification or constraint name",
            None,
        )
        .with_hint("For example, ON CONFLICT (column_name).");
        assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
        assert_eq!(e.hint.as_deref(), Some("For example, ON CONFLICT (column_name)."));
    }
}
