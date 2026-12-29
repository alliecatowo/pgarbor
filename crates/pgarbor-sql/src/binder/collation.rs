//! PG `parse_collate.c` over a completely bound statement: derives the collation of every expression and
//! writes down the ones that order text otherwise than by code point, that is the ICU collations, where the
//! planner and the executor read them: [`BoundExpr::collation`] for a result, [`OpRef::collation`] and
//! `FuncCallExpr::input_collation` for the inputs of an operator or function.
//!
//! A `COLLATE` clause is explicit, everything else that has a collation (a column, a literal, the result of a
//! sub-query) is implicit. An operator or function merges its inputs; its result, if collatable, takes the merged
//! collation along.
use std::sync::Arc;

use pgarbor_catalog::builtin::LANG_C;
use pgarbor_catalog::ext::LanguageEngine;
use pgarbor_catalog::model::{FuncKind, Relation};
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::AggKind;
use pgarbor_types::text::locale;
use pgarbor_types::{oids, TypeEnv};

use super::context::Binder;
use crate::ir::{
    CollateExpr,
    BoundCte, BoundExpr, BoundQuery, BoundSelect, BoundStatement, ConflictAction, CopyTarget, CteBody, ExprKind,
    FrameBound, FromItem, InsertSource, MergeActionKind, OpRef, QueryBody, RangeEntry, RangeKind, SetOpKind, SubLink,
    SubLinkKind, TargetEntry,
};

/// PG `CollateStrength` with the collation it applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Not collatable.
    None,
    /// Collatable, but its own inputs conflicted: it adds nothing to a merge, and is an error to compare.
    Unset,
    Implicit(Oid),
    /// Two implicit collations that differ, kept for the error of whoever needs one.
    Conflict(Oid, Oid),
    Explicit(Oid),
}

impl State {
    fn implicit(collation: Oid) -> State {
        match collation {
            0 => State::None,
            oids::INDETERMINATE_COLLATION => State::Unset,
            c => State::Implicit(c),
        }
    }

    /// `exprCollation`: 0 when not collatable.
    fn collation(self) -> Oid {
        match self {
            State::None => 0,
            State::Unset | State::Conflict(..) => oids::INDETERMINATE_COLLATION,
            State::Implicit(c) | State::Explicit(c) => c,
        }
    }

    /// The state of a node with a result of a type whose collation is `type_collation`, from its inputs.
    fn result(self, type_collation: Oid) -> State {
        match self {
            _ if type_collation == 0 => State::None,
            State::None => State::Implicit(type_collation),
            inputs => inputs,
        }
    }
}

/// The columns that the expressions of one query level refer to.
#[derive(Default)]
struct Level {
    /// Collations by range table index and column; a missing one is that of the column's type.
    ranges: Vec<Vec<Oid>>,
}

struct Assign<'b, 'a> {
    b: &'b Binder<'a>,
    levels: Vec<Level>,
    /// The column collations of the CTEs of each enclosing WITH clause, innermost last. The `levels_up`
    /// of a CTE reference counts these, not query levels.
    withs: Vec<Vec<Vec<Oid>>>,
    /// Collations of the operands of the enclosing simple `CASE` expressions.
    case_operands: Vec<Oid>,
}

/// Assign the collations of a whole statement.
pub(super) fn assign_statement(b: &Binder, statement: &mut BoundStatement) -> Result<()> {
    Assign { b, levels: Vec::new(), withs: Vec::new(), case_operands: Vec::new() }.statement(statement).map(drop)
}

/// Assign the collations of an expression over the relation in the innermost scope, and return the one it
/// derives (PG `exprCollation`, as for [`assign_over_relation`]).
pub(super) fn assign_in_scope(b: &Binder, e: &mut BoundExpr) -> Result<Oid> {
    let mut assign = Assign { b, levels: Vec::new(), withs: Vec::new(), case_operands: Vec::new() };
    let entries = b.scopes.last().map_or(&[][..], |s| &s.range_table);
    let ranges = entries
        .iter()
        .map(|entry| match &entry.table().kind {
            RangeKind::Relation { oid, .. } => assign.relation_columns(*oid),
            _ => Vec::new(),
        })
        .collect();
    assign.levels.push(Level { ranges });
    Ok(assign.expr(e)?.collation())
}

/// Assign the collations of an expression whose only columns are those of `relation`, and return the one
/// it derives (PG `exprCollation`): 0 when it is not collatable, `INDETERMINATE_COLLATION` when implicit
/// collations conflict. The IR itself stores 0 for every collation in code point order.
pub(super) fn assign_over_relation(b: &Binder, relation: Oid, e: &mut BoundExpr) -> Result<Oid> {
    let mut assign = Assign { b, levels: Vec::new(), withs: Vec::new(), case_operands: Vec::new() };
    let ranges = vec![assign.relation_columns(relation)];
    assign.levels.push(Level { ranges });
    Ok(assign.expr(e)?.collation())
}

/// Whether the built-in `routine` maps the case of characters or asks for their class.
fn uses_ctype(routine: Oid) -> bool {
    const PREFIXES: [&str; 8] =
        ["regexp_", "textregex", "texticregex", "nameregex", "nameicregex", "texticlike", "texticnlike", "nameic"];
    pgarbor_types::catalog_data::builtin_proc(routine).is_some_and(|p| {
        matches!(p.prosrc, "lower" | "upper" | "initcap" | "casefold") || PREFIXES.iter().any(|x| p.prosrc.starts_with(x))
    })
}

impl Assign<'_, '_> {
    /// PG `merge_collation_state`.
    fn merge(&self, a: State, b: State) -> Result<State> {
        Ok(match (a, b) {
            (State::None, x) | (x, State::None) => x,
            (State::Unset, x) | (x, State::Unset) => x,
            (State::Explicit(x), State::Explicit(y)) if x != y => return Err(self.mismatch("explicit", x, y)?),
            (State::Explicit(x), _) | (_, State::Explicit(x)) => State::Explicit(x),
            (c @ State::Conflict(..), _) | (_, c @ State::Conflict(..)) => c,
            (State::Implicit(x), State::Implicit(y)) => match (x, y) {
                _ if x == y || y == oids::DEFAULT_COLLATION => State::Implicit(x),
                (oids::DEFAULT_COLLATION, _) => State::Implicit(y),
                _ => State::Conflict(x, y),
            },
        })
    }

    fn mismatch(&self, strength: &str, x: Oid, y: Oid) -> Result<PgError> {
        let (x, y) = (super::expr_func::collation_name(self.b, x)?, super::expr_func::collation_name(self.b, y)?);
        let msg = format!("collation mismatch between {strength} collations \"{x}\" and \"{y}\"");
        Ok(PgError::new(SqlState::COLLATION_MISMATCH, msg))
    }

    /// What the IR stores for a collation: 0 for those in code point order.
    fn stored(&self, state: State) -> Oid {
        let collation = state.collation();
        let special = match collation {
            oids::INDETERMINATE_COLLATION => true,
            c => self.b.env.is_icu_collation(c),
        };
        if special { collation } else { 0 }
    }

    /// Put a sort column of a hypothetical-set aggregate under the collation it shares with its direct
    /// argument, without changing what either evaluates under (PG `assign_hypothetical_collations`).
    fn relabel(&self, e: &mut BoundExpr, pair: State) {
        let stored = self.stored(pair);
        if stored == e.collation {
            return;
        }
        // Conflicting implicit collations are an error of the comparison, not a collation to write.
        if stored == oids::INDETERMINATE_COLLATION {
            e.collation = stored;
            return;
        }
        let collation = match pair.collation() {
            0 => oids::DEFAULT_COLLATION,
            c => c,
        };
        let ty = e.ty;
        let arg = std::mem::replace(e, BoundExpr::null(ty));
        *e = BoundExpr::new(ExprKind::Collate(Box::new(CollateExpr { arg, collation })), ty).collated(stored);
    }

    fn type_collation(&self, ty: Oid) -> Oid {
        TypeEnv::type_info(self.b.env, ty).map_or(0, |t| t.collation)
    }

    fn relation_columns(&self, relation: Oid) -> Vec<Oid> {
        let relation = self.b.env.snapshot().relation(relation);
        relation.map_or_else(Vec::new, |r| r.columns.iter().map(|c| c.collation).collect())
    }

    /// The relation that declares the attributes of the composite type `ty`, or of a domain over one.
    fn composite_relation(&self, mut ty: Oid) -> Option<&Relation> {
        let mut info = TypeEnv::type_info(self.b.env, ty)?;
        while info.basetype != 0 && info.basetype != ty {
            ty = info.basetype;
            info = TypeEnv::type_info(self.b.env, ty)?;
        }
        self.b.env.snapshot().relation(info.relid)
    }

    /// The collation attribute `field` of the composite type `ty` was declared with.
    fn attribute_collation(&self, ty: Oid, field: i16) -> Option<Oid> {
        let attribute = self.composite_relation(ty)?.columns.iter().find(|c| c.attnum == field)?;
        Some(attribute.collation)
    }

    /// The collation of each column a function returning `ty` contributes to FROM, when those `width`
    /// columns are the attributes of a composite type.
    fn result_attributes(&self, ty: Oid, width: usize) -> Option<Vec<Oid>> {
        let columns = &self.composite_relation(ty)?.columns;
        let mut live: Vec<_> = columns.iter().filter(|c| c.attnum > 0 && !c.dropped).collect();
        live.sort_by_key(|c| c.attnum);
        (live.len() == width).then(|| live.into_iter().map(|c| c.collation).collect())
    }

    /// The query level `levels_up` levels out.
    fn level(&self, levels_up: u32) -> Option<&Level> {
        self.levels.iter().rev().nth(levels_up as usize)
    }

    fn all<'e>(&mut self, args: impl IntoIterator<Item = &'e mut BoundExpr>) -> Result<State> {
        let mut state = State::None;
        for arg in args {
            let arg = self.expr(arg)?;
            state = self.merge(state, arg)?;
        }
        Ok(state)
    }

    /// Expressions that add nothing to the collation of the node around them.
    fn apart<'e>(&mut self, exprs: impl IntoIterator<Item = &'e mut BoundExpr>) -> Result<()> {
        exprs.into_iter().try_for_each(|e| self.expr(e).map(drop))
    }

    /// The strings a user-defined routine compares follow the collation of its call. SQL and PL/pgSQL
    /// bodies are bound with it and an extension's (C) function learns it; the other ways to run a
    /// routine do not pass it on yet.
    fn check_routine(&self, routine: Oid, inputs: State) -> Result<()> {
        let snapshot = self.b.env.snapshot();
        let in_c = |f: Oid| f < FIRST_NORMAL_OID || snapshot.function(f).is_some_and(|f| f.language == LANG_C);
        // An aggregate compares in its support functions.
        let learns = || match snapshot.aggregate_def(routine) {
            Some(a) => [a.transfn, a.finalfn, a.mtransfn, a.minvtransfn, a.mfinalfn].into_iter().all(in_c),
            None => in_c(routine),
        };
        // With no collation or the default one, every routine compares alike.
        let known = matches!(self.stored(inputs), 0 | oids::DEFAULT_COLLATION | oids::INDETERMINATE_COLLATION);
        if known || learns() || self.learns_collation(routine) {
            return Ok(());
        }
        Err(PgError::unimplemented("SQL-14", "user-defined functions and operators with ICU collations"))
    }

    fn learns_collation(&self, routine: Oid) -> bool {
        let catalog = self.b.env.snapshot();
        let Some(f) = catalog.function(routine).filter(|f| f.kind == FuncKind::Function) else { return false };
        let engine = catalog.language(f.language).map(|l| l.engine());
        matches!(engine, Some(LanguageEngine::Sql | LanguageEngine::PlPgSql))
    }

    fn operator(&self, op: &mut OpRef, inputs: State) -> Result<()> {
        self.check_routine(op.proc, inputs)?;
        op.collation = self.input_collation(op.proc, inputs);
        Ok(())
    }

    /// The input collation of a call of `routine`: what [`stored`](Self::stored) keeps, and for the routines
    /// that look at the class or case of characters also a collation in code point order that classifies them
    /// differently than the default one (`C` against `C.UTF-8`).
    fn input_collation(&self, routine: Oid, inputs: State) -> Oid {
        match (self.stored(inputs), inputs.collation()) {
            // A body merges the collation of its call with those it declares, so it has to know of any but
            // the default one.
            (0, c) if c != 0 && c != oids::DEFAULT_COLLATION && routine >= FIRST_NORMAL_OID
                && self.learns_collation(routine) => c,
            (0, c) if c != 0 && c != oids::DEFAULT_COLLATION && uses_ctype(routine) => {
                let ctype = match locale::builtin_ctype(c) {
                    Some(ctype) => ctype,
                    None if c < FIRST_NORMAL_OID => locale::Ctype::Unicode,
                    None => TypeEnv::collation_ctype(self.b.env, c),
                };
                if ctype == TypeEnv::database_text(self.b.env).ctype { 0 } else { c }
            }
            (stored, _) => stored,
        }
    }

    /// PG `assign_collations_walker`.
    fn expr(&mut self, e: &mut BoundExpr) -> Result<State> {
        let own = self.type_collation(e.ty.oid);
        if let ExprKind::FuncCall(f) = &mut e.kind
            && f.func == super::expr_misc::PG_COLLATION_FOR {
                // PG keeps `pg_collation_for` as a call: its collation is the input collation of the call,
                // which the function reads at run time (0 and indeterminate give NULL).
                let inputs = self.all(&mut f.args)?;
                f.input_collation = match inputs.collation() {
                    oids::INDETERMINATE_COLLATION => 0,
                    c => c,
                };
                return Ok(inputs.result(own));
            }
        let state = match &mut e.kind {
            ExprKind::Param(number) if own != 0 => State::implicit(
                super::plhook::param_collation(self.b.src, *number, self.b.env).unwrap_or_else(|| {
                    match super::plhook::call_collation(self.b.src) {
                        0 => own,
                        call => call,
                    }
                }),
            ),
            ExprKind::Const(_)
            | ExprKind::Param(_)
            | ExprKind::SqlValue(_)
            | ExprKind::InputRef(_)
            | ExprKind::OuterRef(_)
            | ExprKind::Grouping(_)
            | ExprKind::SetToDefault { .. } => State::implicit(own),
            ExprKind::CaseTestValue => State::implicit(self.case_operands.last().copied().filter(|c| *c != 0).unwrap_or(own)),
            ExprKind::Column(_) if own == 0 => State::None,
            ExprKind::Column(c) => {
                let column = usize::try_from(c.attnum - 1).ok();
                let range = self.level(c.levels_up).and_then(|l| l.ranges.get((c.rt_index as usize).checked_sub(1)?));
                let known = range.zip(column).and_then(|(range, column)| range.get(column)).copied();
                State::implicit(known.filter(|c| *c != 0).unwrap_or(own))
            }
            ExprKind::Collate(c) => {
                self.expr(&mut c.arg)?;
                State::Explicit(c.collation)
            }
            ExprKind::CoerceToDomain(c) => {
                let arg = self.expr(&mut c.arg)?;
                match own {
                    oids::DEFAULT_COLLATION => arg,
                    c => State::implicit(c),
                }
            }
            ExprKind::FieldSelect(f) => {
                self.expr(&mut f.arg)?;
                let declared = self.attribute_collation(f.arg.ty.oid, f.field);
                State::implicit(declared.filter(|c| *c != 0).unwrap_or(own))
            }
            ExprKind::Row(r) => {
                self.apart(&mut r.args)?;
                State::None
            }
            ExprKind::RowCompare(r) => {
                for (i, (left, right)) in r.left.iter_mut().zip(&mut r.right).enumerate() {
                    let inputs = self.all([left, right])?;
                    for op in [r.ops.get_mut(i), r.eq_ops.get_mut(i)].into_iter().flatten() {
                        self.operator(op, inputs)?;
                    }
                }
                State::None
            }
            ExprKind::SubLink(link) => self.sublink(link)?,
            ExprKind::Case(c) => {
                if let Some(arg) = &mut c.arg {
                    let operand = self.expr(arg)?;
                    self.case_operands.push(operand.collation());
                }
                for arm in &mut c.arms {
                    self.expr(&mut arm.cond)?;
                }
                if c.arg.is_some() {
                    self.case_operands.pop();
                }
                let results = c.arms.iter_mut().map(|arm| &mut arm.result).chain(c.default.as_deref_mut());
                self.all(results)?.result(own)
            }
            ExprKind::Subscript(s) => {
                self.apart(s.subscripts.iter_mut().flat_map(|s| [&mut s.lower, &mut s.upper]).flatten())?;
                self.expr(&mut s.array)?.result(own)
            }
            ExprKind::SubscriptAssign(s) => {
                self.apart(s.subscripts.iter_mut().flat_map(|s| [&mut s.lower, &mut s.upper]).flatten())?;
                self.all([&mut s.container, &mut s.value])?.result(own)
            }
            ExprKind::Aggref(a) => {
                self.apart(a.filter.as_deref_mut())?;
                let mut inputs;
                match a.kind {
                    AggKind::Normal => {
                        inputs = self.all(&mut a.args)?;
                        self.apart(a.order_by.iter_mut().map(|o| &mut o.expr))?;
                    }
                    AggKind::OrderedSet => {
                        inputs = self.all(&mut a.args)?;
                        let sorted = self.all(a.order_by.iter_mut().map(|o| &mut o.expr))?;
                        if a.order_by.len() == 1 {
                            inputs = self.merge(inputs, sorted)?;
                        }
                        let direct = self.all(&mut a.direct_args)?;
                        inputs = self.merge(inputs, direct)?;
                    }
                    // Each direct argument is compared with the values of the sort column in its place, so the pairs
                    // share no collation. The built-in aggregates are variadic, so none passes up to the call
                    // either (PG `assign_hypothetical_collations`).
                    AggKind::Hypothetical => {
                        let extra = a.direct_args.len().saturating_sub(a.order_by.len());
                        let (plain, hypothetical) = a.direct_args.split_at_mut(extra);
                        inputs = self.all(plain)?;
                        for (direct, sort) in hypothetical.iter_mut().zip(&mut a.order_by) {
                            let pair = self.all([direct, &mut sort.expr])?;
                            self.check_routine(a.agg, pair)?;
                            self.relabel(&mut sort.expr, pair);
                        }
                        // `args` repeats the sort columns: these are the values that are collected and ranked.
                        for (arg, sort) in a.args.iter_mut().zip(&a.order_by) {
                            *arg = sort.expr.clone();
                        }
                    }
                }
                self.check_routine(a.agg, inputs)?;
                inputs.result(own)
            }
            ExprKind::WindowFunc(w) => {
                self.apart(w.filter.as_deref_mut())?;
                let inputs = self.all(&mut w.args)?;
                self.check_routine(w.func, inputs)?;
                inputs.result(own)
            }
            ExprKind::FuncCall(f) => {
                let inputs = self.all(&mut f.args)?;
                // The body of a SQL function is analyzed for each call, with the collation of the call.
                let analyzed = |r: &pgarbor_catalog::model::Function| r.language == super::inline::LANG_SQL && !r.retset;
                if !self.b.env.snapshot().function(f.func).is_some_and(analyzed) {
                    self.check_routine(f.func, inputs)?;
                }
                match self.input_collation(f.func, inputs) {
                    0 => {}
                    c => f.input_collation = c,
                }
                inputs.result(own)
            }
            ExprKind::Op(o) => {
                let inputs = self.all(&mut o.args)?;
                self.operator(&mut o.op, inputs)?;
                inputs.result(own)
            }
            ExprKind::ScalarArrayOp(o) => {
                let inputs = self.all([&mut o.left, &mut o.right])?;
                self.operator(&mut o.op, inputs)?;
                State::None
            }
            ExprKind::DistinctFrom(d) => {
                let inputs = self.all([&mut d.left, &mut d.right])?;
                self.operator(&mut d.eq, inputs)?;
                State::None
            }
            ExprKind::NullIf(n) => {
                let inputs = self.all([&mut n.left, &mut n.right])?;
                self.operator(&mut n.eq, inputs)?;
                inputs.result(own)
            }
            _ => {
                let mut state = Ok(State::None);
                e.for_each_child_mut(&mut |child| {
                    state = std::mem::replace(&mut state, Ok(State::None)).and_then(|s| {
                        let child = self.expr(child)?;
                        self.merge(s, child)
                    });
                });
                state?.result(own)
            }
        };
        e.collation = self.stored(state);
        Ok(state)
    }

    /// The test of `x IN (SELECT ...)` compares each field of `x` with the column in its place.
    fn sublink(&mut self, link: &mut SubLink) -> Result<State> {
        let columns = self.query(Arc::make_mut(&mut link.subquery))?;
        let columns = columns.into_iter().map(|c| State::implicit(c.collation()));
        if matches!(link.kind, SubLinkKind::Scalar | SubLinkKind::Array) {
            self.apart(link.test.as_deref_mut())?;
            return Ok(columns.into_iter().next().unwrap_or(State::None));
        }
        let Some(test) = link.test.as_deref_mut() else { return Ok(State::None) };
        let fields = match &mut test.kind {
            ExprKind::Row(r) if r.args.len() == link.ops.len() => {
                let mut fields = Vec::with_capacity(r.args.len());
                for arg in &mut r.args {
                    fields.push(self.expr(arg)?);
                }
                fields
            }
            _ => vec![self.expr(test)?],
        };
        for (i, (field, column)) in fields.into_iter().zip(columns).enumerate() {
            let inputs = self.merge(field, column)?;
            for op in [link.ops.get_mut(i), link.eq_ops.get_mut(i)].into_iter().flatten() {
                self.operator(op, inputs)?;
            }
        }
        Ok(State::None)
    }

    /// Run `f` one query level further in.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.levels.push(Level::default());
        let out = f(self);
        self.levels.pop();
        out
    }

    fn set_ctes(&mut self, ctes: &mut [BoundCte]) -> Result<()> {
        for (i, cte) in ctes.iter_mut().enumerate() {
            let columns = match &mut cte.body {
                CteBody::Query(q) => {
                    let q = Arc::make_mut(q);
                    // The columns of a recursive query are those of its first arm.
                    if let (true, QueryBody::SetOp(s)) = (cte.recursive, &mut q.body) {
                        // A copy: the walk replaces `pg_collation_for` calls, and the whole query is walked next.
                        let mut seed = s.left.clone();
                        let first = self.with(&mut q.ctes, |a| a.arm(&mut seed))?;
                        self.set_cte(i, first);
                    }
                    self.arm(q)?
                }
                CteBody::Modify(s) => self.statement(s)?,
            };
            self.set_cte(i, columns);
        }
        Ok(())
    }

    fn set_cte(&mut self, index: usize, columns: Vec<State>) {
        if let Some(ctes) = self.withs.last_mut() {
            ctes.resize_with(ctes.len().max(index + 1), Vec::new);
            ctes[index] = columns.into_iter().map(State::collation).collect();
        }
    }

    /// Run `f` inside the WITH clause that declares `ctes`, if there is one.
    fn with<T>(&mut self, ctes: &mut [BoundCte], f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if ctes.is_empty() {
            return f(self);
        }
        self.withs.push(Vec::new());
        let out = self.set_ctes(ctes).and_then(|()| f(self));
        self.withs.pop();
        out
    }

    fn set_ranges(&mut self, entries: &mut [RangeEntry]) -> Result<()> {
        for entry in entries {
            let columns = match &mut entry.kind {
                RangeKind::Relation { oid, sample, .. } => {
                    self.apart(sample.iter_mut().flat_map(|s| s.exprs_mut()))?;
                    self.relation_columns(*oid)
                }
                RangeKind::Transition { table, .. } => self.relation_columns(table.relation),
                RangeKind::Computed { exprs, .. } => exprs.iter().map(|(_, e)| e.collation).collect(),
                RangeKind::Subquery { query } => self.query(query)?.into_iter().map(State::collation).collect(),
                RangeKind::Values { values } => self.values(&mut values.rows)?,
                RangeKind::Cte { cte_index, levels_up, collations, .. } => {
                    let with = self.withs.iter().rev().nth(*levels_up as usize);
                    let known = with.and_then(|ctes| ctes.get(*cte_index as usize));
                    known.filter(|c| !c.is_empty()).unwrap_or(collations).clone()
                }
                RangeKind::Function { funcs, .. } => {
                    let mut columns = Vec::new();
                    for func in funcs {
                        let result = self.expr(&mut func.expr)?.collation();
                        let width = func.columns.len();
                        match self.result_attributes(func.expr.ty.oid, width) {
                            Some(declared) => columns.extend(declared),
                            None => columns.extend((0..width).map(|_| if width == 1 { result } else { 0 })),
                        }
                    }
                    columns
                }
            };
            if let Some(level) = self.levels.last_mut() {
                level.ranges.push(columns);
            }
        }
        Ok(())
    }

    /// The collation of each column of a VALUES list.
    fn values(&mut self, rows: &mut [Vec<BoundExpr>]) -> Result<Vec<Oid>> {
        let mut columns: Vec<State> = Vec::new();
        for row in rows {
            columns.resize(columns.len().max(row.len()), State::None);
            for (column, e) in columns.iter_mut().zip(row) {
                let value = self.expr(e)?;
                *column = self.merge(*column, value)?;
            }
        }
        Ok(columns.into_iter().map(State::collation).collect())
    }

    fn walk_from_item(&mut self, item: &mut FromItem) -> Result<()> {
        if let FromItem::Join(j) = item {
            self.walk_from_item(&mut j.left)?;
            self.walk_from_item(&mut j.right)?;
            self.apart(&mut j.quals)?;
        }
        Ok(())
    }

    fn targets(&mut self, targets: &mut [TargetEntry]) -> Result<Vec<State>> {
        let mut columns = Vec::with_capacity(targets.len());
        for t in targets {
            let state = self.expr(&mut t.expr)?;
            if !t.junk {
                columns.push(state);
            }
        }
        Ok(columns)
    }

    /// The states of the output columns.
    fn query(&mut self, q: &mut BoundQuery) -> Result<Vec<State>> {
        self.nested(|a| a.query_here(q))
    }

    fn query_here(&mut self, q: &mut BoundQuery) -> Result<Vec<State>> {
        let (body, limit, offset) = (&mut q.body, &mut q.limit, &mut q.offset);
        self.with(&mut q.ctes, |a| {
            let columns = match body {
                QueryBody::Select(s) => a.select(s)?,
                QueryBody::Values(v) => a.values(&mut v.rows)?.into_iter().map(State::implicit).collect(),
                QueryBody::SetOp(s) => {
                    let left = a.arm(&mut s.left)?;
                    let right = a.arm(&mut s.right)?;
                    let mut columns = Vec::with_capacity(left.len());
                    for (l, r) in left.into_iter().zip(right) {
                        let common = a.merge(l, r)?;
                        if let (State::Conflict(x, y), false) = (common, s.op == SetOpKind::Union && s.all) {
                            let hint = "You can choose the collation by applying the COLLATE clause to one or both expressions.";
                            return Err(a.mismatch("implicit", x, y)?.with_hint(hint));
                        }
                        columns.push(State::implicit(common.collation()));
                    }
                    s.collations = columns.iter().map(|c| a.stored(*c)).collect();
                    columns
                }
            };
            a.apart([limit, offset].into_iter().flatten())?;
            Ok(columns)
        })
    }

    /// Walk an arm of a set operation or the body of a CTE. It is on the level of the query that holds it,
    /// not one further in: the `levels_up` of its outer columns does not count that query.
    fn arm(&mut self, q: &mut BoundQuery) -> Result<Vec<State>> {
        let outer = self.levels.pop();
        self.levels.push(Level::default());
        let columns = self.query_here(q);
        self.levels.pop();
        self.levels.extend(outer);
        columns
    }

    fn select(&mut self, s: &mut BoundSelect) -> Result<Vec<State>> {
        self.set_ranges(&mut s.range_table)?;
        s.from.iter_mut().try_for_each(|item| self.walk_from_item(item))?;
        self.apart(&mut s.where_)?;
        let columns = self.targets(&mut s.target_list)?;
        self.apart(&mut s.having)?;
        for w in &mut s.windows {
            self.apart(&mut w.partition_by)?;
            self.apart(w.order_by.iter_mut().map(|o| &mut o.expr))?;
            for bound in [&mut w.start, &mut w.end] {
                if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                    self.expr(e)?;
                }
            }
        }
        Ok(columns)
    }

    /// The states of the rows the statement returns, which a `WITH` query is made of.
    fn statement(&mut self, statement: &mut BoundStatement) -> Result<Vec<State>> {
        match statement {
            BoundStatement::Query(q) => self.query(q),
            BoundStatement::Insert(i) => self.nested(|a| a.with(&mut i.ctes, |a| {
                    a.set_ranges(&mut i.range_table)?;
                    match &mut i.source {
                        InsertSource::Values(rows) => {
                            let db_is_icu = a.b.env.is_icu_collation(oids::DEFAULT_COLLATION);
                            for row in rows {
                                for e in row {
                                    if e.collation == 0
                                        && matches!(e.kind, ExprKind::Const(_) | ExprKind::SetToDefault { .. })
                                    {
                                        match e.ty.oid {
                                            oids::INT2
                                            | oids::INT4
                                            | oids::INT8
                                            | oids::BOOL
                                            | oids::FLOAT4
                                            | oids::FLOAT8
                                            | oids::OID
                                            | oids::NUMERIC => continue,
                                            oids::TEXT => {
                                                if db_is_icu {
                                                    e.collation = oids::DEFAULT_COLLATION;
                                                }
                                                continue;
                                            }
                                            _ => {}
                                        }
                                    }
                                    a.expr(e)?;
                                }
                            }
                        }
                        InsertSource::Query(q) => a.query(q).map(drop)?,
                        InsertSource::DefaultValues => {}
                    }
                    if let Some(ConflictAction::DoUpdate { assignments, where_ }) = i.on_conflict.as_mut().map(|c| &mut c.action) {
                        a.apart(assignments.iter_mut().map(|x| &mut x.value))?;
                        a.apart(where_)?;
                    }
                    a.targets(&mut i.returning)
            })),
            BoundStatement::Update(u) => self.nested(|a| a.with(&mut u.ctes, |a| {
                    a.set_ranges(&mut u.range_table)?;
                    u.from.iter_mut().try_for_each(|item| a.walk_from_item(item))?;
                    a.apart(u.assignments.iter_mut().map(|x| &mut x.value))?;
                    a.apart(&mut u.policies)?;
                    a.apart(&mut u.where_)?;
                    a.targets(&mut u.returning)
            })),
            BoundStatement::Delete(d) => self.nested(|a| a.with(&mut d.ctes, |a| {
                    a.set_ranges(&mut d.range_table)?;
                    d.using.iter_mut().try_for_each(|item| a.walk_from_item(item))?;
                    a.apart(&mut d.policies)?;
                    a.apart(&mut d.where_)?;
                    a.targets(&mut d.returning)
            })),
            BoundStatement::Merge(m) => self.nested(|a| a.with(&mut m.ctes, |a| {
                    a.set_ranges(&mut m.range_table)?;
                    a.walk_from_item(&mut m.source)?;
                    a.expr(&mut m.join_condition)?;
                    a.apart(&mut m.target_quals)?;
                    for when in &mut m.whens {
                        a.apart(&mut when.condition)?;
                        match &mut when.action {
                            MergeActionKind::Update { assignments } => a.apart(assignments.iter_mut().map(|x| &mut x.value))?,
                            MergeActionKind::Insert { values, .. } => a.apart(values)?,
                            MergeActionKind::Delete | MergeActionKind::DoNothing => {}
                        }
                    }
                    a.targets(&mut m.returning)
            })),
            // The rows returned are those of the one query that has a RETURNING list.
            BoundStatement::Rewritten(r) => r.queries.iter_mut().try_fold(Vec::new(), |returned, q| {
                let states = self.statement(q)?;
                Ok(if states.is_empty() { returned } else { states })
            }),
            BoundStatement::CreateTableAs(c) => self.query(&mut c.query),
            BoundStatement::Explain(e) => self.statement(&mut e.statement),
            BoundStatement::Prepare(p) => self.statement(&mut p.statement),
            BoundStatement::Copy(c) => match &mut c.target {
                CopyTarget::Query(s) => self.statement(s),
                CopyTarget::Table { table, .. } => {
                    let ranges = vec![self.relation_columns(table.oid)];
                    self.levels.push(Level { ranges });
                    let done = self.apart(&mut c.where_);
                    self.levels.pop();
                    done.map(|()| Vec::new())
                }
            },
            _ => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::parser::cursor::{parse_simple, SimpleStatement};
    use crate::source::SourceMap;
    use pgarbor_catalog::ddl::schema::NewDatabase;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::{Datum, TypeId};

    fn make_insert_rows() -> Vec<Vec<BoundExpr>> {
        vec![
            vec![
                BoundExpr::new(ExprKind::Const(Datum::Int2(1)), TypeId::INT2),
                BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4),
                BoundExpr::new(ExprKind::Const(Datum::Int8(3)), TypeId::INT8),
                BoundExpr::new(ExprKind::Const(Datum::Bool(true)), TypeId::BOOL),
                BoundExpr::new(ExprKind::Const(Datum::Float4(1.5)), TypeId::FLOAT4),
                BoundExpr::new(ExprKind::Const(Datum::Float8(2.5)), TypeId::FLOAT8),
                BoundExpr::new(ExprKind::Const(Datum::Oid(42)), TypeId::OID),
                BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::NUMERIC),
                BoundExpr::new(ExprKind::Const(Datum::Text("hello".into())), TypeId::TEXT),
                BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::TEXT),
            ],
            vec![
                BoundExpr::new(ExprKind::SetToDefault { attnum: 1 }, TypeId::INT4),
                BoundExpr::new(ExprKind::SetToDefault { attnum: 2 }, TypeId::TEXT),
                // Pre-populated nonzero collation must fall back to `a.expr`.
                BoundExpr::new(ExprKind::Const(Datum::Int4(9)), TypeId::INT4).collated(oids::DEFAULT_COLLATION),
                BoundExpr::new(ExprKind::Const(Datum::Text("pre".into())), TypeId::TEXT).collated(9999),
                BoundExpr::new(ExprKind::SetToDefault { attnum: 3 }, TypeId::TEXT).collated(9999),
                // Non-fast-path OID (VARCHAR) and non-Const expression (COLLATE).
                BoundExpr::new(ExprKind::Const(Datum::Text("vc".into())), TypeId::VARCHAR),
                BoundExpr::new(
                    ExprKind::Collate(Box::new(CollateExpr {
                        arg: BoundExpr::new(ExprKind::Const(Datum::Text("c".into())), TypeId::TEXT),
                        collation: oids::C_COLLATION,
                    })),
                    TypeId::TEXT,
                ),
            ],
        ]
    }

    fn bind_insert_template(env: &pgarbor_catalog::CatalogEnv, db_name: &str) -> BoundStatement {
        let ins = match parse_simple("INSERT INTO t VALUES (1)").unwrap().pop().unwrap() {
            SimpleStatement::Ordinary(r) => r,
            other => panic!("expected ordinary insert, got {other:?}"),
        };
        let ctx = BindContext {
            env,
            session: BindSession { database: db_name.to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        super::super::bind(&ins, &ctx).unwrap().statement
    }

    fn assert_insert_fast_path_matches_full(env: &pgarbor_catalog::CatalogEnv, db_name: &str, expect_icu: bool) {
        assert_eq!(env.is_icu_collation(oids::DEFAULT_COLLATION), expect_icu);
        let mut fast_stmt = bind_insert_template(env, db_name);
        let rows = make_insert_rows();
        let mut ref_rows = rows.clone();
        if let BoundStatement::Insert(ref mut ins) = fast_stmt {
            ins.source = InsertSource::Values(rows);
        } else {
            panic!("expected BoundStatement::Insert");
        }
        let src = SourceMap::new("");
        let ctx = BindContext {
            env,
            session: BindSession { database: db_name.to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let b = Binder::new(&ctx, &src);
        assign_statement(&b, &mut fast_stmt).unwrap();

        let mut slow = Assign { b: &b, levels: Vec::new(), withs: Vec::new(), case_operands: Vec::new() };
        slow.nested(|a| {
            if let BoundStatement::Insert(ref mut ins) = fast_stmt {
                a.set_ranges(&mut ins.range_table.clone())?;
            }
            for row in &mut ref_rows {
                for e in row {
                    a.expr(e)?;
                }
            }
            Ok(())
        })
        .unwrap();

        let fast_rows = match fast_stmt {
            BoundStatement::Insert(ins) => match ins.source {
                InsertSource::Values(rows) => rows,
                _ => panic!("expected InsertSource::Values"),
            },
            _ => panic!("expected BoundStatement::Insert"),
        };
        assert_eq!(fast_rows, ref_rows);
        // Spot check TEXT collation matches expectation (0 for standard, DEFAULT_COLLATION for ICU).
        let expected_text = if expect_icu { oids::DEFAULT_COLLATION } else { 0 };
        assert_eq!(fast_rows[0][8].collation, expected_text);
        assert_eq!(fast_rows[1][1].collation, expected_text);
    }

    #[test]
    fn insert_values_fast_path_matches_full_expr_standard_and_icu() {
        let (mut kv, env0) = testing::bootstrapped().unwrap();
        let ddl = match parse_simple("CREATE TABLE t (id int)").unwrap().pop().unwrap() {
            SimpleStatement::Ordinary(r) => r,
            other => panic!("expected ordinary ddl, got {other:?}"),
        };
        let ctx0 = BindContext {
            env: &env0,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let spec = match super::super::bind(&ddl, &ctx0).unwrap().statement {
            BoundStatement::CreateTable(spec) => *spec,
            other => panic!("expected CreateTable, got {other:?}"),
        };
        let (_, env_std) = testing::run(&mut kv, &env0, |t| t.create_table(&spec).map(|_| ())).unwrap();
        assert_insert_fast_path_matches_full(&env_std, "postgres", false);

        // Create an ICU-provider database and verify TEXT Const / SetToDefault receive DEFAULT_COLLATION.
        let mut icu_db_oid = 0;
        let (_, env_after_db) = testing::run(&mut kv, &env_std, |t| {
            let (oid, _) = t.create_database(
                &NewDatabase {
                    name: "icu_test",
                    owner: None,
                    template: Some("template0"),
                    encoding: Some(pgarbor_types::text::encoding::UTF8),
                    lc_collate: None,
                    lc_ctype: None,
                    locale: Some("en-US"),
                    is_builtin_locale: false,
                    is_icu_locale: true,
                    icu_rules: None,
                    locale_provider: Some(b'i'),
                    collation_version: None,
                    connection_limit: -1,
                    is_template: false,
                    allow_connections: true,
                    tablespace: None,
                    strategy: None,
                    oid: None,
                },
                None,
            )?;
            icu_db_oid = oid;
            Ok(())
        })
        .unwrap();
        let env_icu = env_after_db.with_session(10, icu_db_oid);
        assert_insert_fast_path_matches_full(&env_icu, "icu_test", true);
    }
}
