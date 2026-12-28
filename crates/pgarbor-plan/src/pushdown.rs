//! Predicate pushdown and outer-join reduction (PLN-03). PG references:
//! `optimizer/plan/initsplan.c` (`distribute_qual_to_rels`, `check_outerjoin_delay`,
//! `deconstruct_recurse`), `optimizer/prep/prepjointree.c` (`reduce_outer_joins`,
//! `find_nonnullable_rels`, `find_forced_null_vars`), `optimizer/path/equivclass.c` (equivalence classes,
//! simplified here to constant propagation), `util/clauses.c` (`contain_nonstrict_functions`).
//!
//! ## `push_down_quals(st, plan, quals)`
//! Distributes AND-ed conjuncts (bind-time expressions) into `plan` (a join tree of scans):
//! * `expr_relids(q)` = the set of `rt_index`es of `Column{levels_up: 0}` nodes in `q` (columns of
//!   enclosing queries and params do not count). A qual with no relids (constant) stays at the top.
//! * A qual may be evaluated at a node whose `rels` is a SUPERSET of its relids, as deep as legal:
//!   - leaf scan: becomes one of `LogicalScan::quals`;
//!   - INNER join: if it references both sides it is a join qual (`LogicalJoin::quals`), else pushed into
//!     the side it references;
//!   - LEFT join: a WHERE qual referencing only the preserved (left) side is pushed to the left; a
//!     qual referencing the nullable (right) side must stay ABOVE the join as a `LogicalFilter` unless
//!     the join is first reduced (below); ON quals referencing only the nullable side are pushed into the
//!     right input; ON quals referencing only the preserved side stay in the join `quals` (they do
//!     not filter preserved rows);
//!   - RIGHT mirrors LEFT; FULL: nothing crosses (all WHERE quals stay above);
//!   - never push a qual containing volatile functions below a point where it would be evaluated a
//!     different number of times (keep volatile quals at/above the lowest join covering their relids
//!     and never below an outer join's nullable side); never push below `Aggregate`/`Limit`/
//!     `Distinct`/`Window`/set-ops here (this function only walks the join tree).
//! * **Outer join reduction**: a WHERE qual that is *strict* (returns NULL/false when all its columns
//!   from the nullable side are NULL: comparison/arithmetic operators and strict functions of such
//!   columns, `x IS NOT NULL`, but NOT `COALESCE`/`IS NULL`/`CASE`/non-strict functions) on a column of
//!   the nullable side converts `LEFT`->`INNER` (`RIGHT`->`INNER`, `FULL`->`LEFT`/`RIGHT`/`INNER`),
//!   after which more pushdown is possible. Apply to fixpoint.
//! * **Constant propagation** (lightweight equivalence classes): from a conjunct set containing
//!   `a = b` and `a = <const>` derive `b = <const>` (same operand types, `=` of a btree family) and push
//!   it to `b`'s relation; join quals `t.a = u.a` plus `t.a = 5` give `u.a = 5` on `u`. Original quals are
//!   kept.
//! * Result keeps all quals exactly once except derived ones; semantics must be identical to the
//!   original query (tests: row-count equality on small fixtures).
//!
//! The helper predicates below are used by `index`, `join` and `subplan` as well.
use pgarbor_types::cast::{CastPlan, CastStep};
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BoundExpr, ColumnRef, ExprKind, OpExpr, OpRef};
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use pgarbor_catalog::CatalogEnv;
use crate::logical::{LogicalFilter, LogicalJoin, LogicalNode, LogicalPlan};
use crate::plan::JoinType;
use crate::simplify::split_conjuncts;

/// Collect `(rt_index, attnum) -> expr` for non-volatile, relid-free, non-SRF expressions exported
/// by non-nullable subquery scans (such as inlined `NOT MATERIALIZED` CTEs projecting `now()`).
pub(crate) fn collect_subquery_pseudoconstants(plan: &LogicalPlan, nullable: bool, out: &mut Vec<((u32, i16), BoundExpr)>) {
    if nullable {
        return;
    }
    match &plan.node {
        LogicalNode::Join(j) => {
            let (ln, rn) = match j.join_type {
                JoinType::Inner => (false, false),
                JoinType::Left | JoinType::Semi | JoinType::Anti => (false, true),
                JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => (true, false),
                JoinType::Full => (true, true),
            };
            collect_subquery_pseudoconstants(&j.left, ln, out);
            collect_subquery_pseudoconstants(&j.right, rn, out);
        }
        LogicalNode::Filter(f) => collect_subquery_pseudoconstants(&f.input, false, out),
        LogicalNode::Scan(s) => {
            let crate::logical::ScanSource::Subquery(sub) = &s.source else { return };
            let mut cur = sub;
            let proj = loop {
                match &cur.node {
                    LogicalNode::Project(p) if !p.has_srf => break p,
                    LogicalNode::Filter(f) => cur = &f.input,
                    _ => return,
                }
            };
            for (i, expr) in proj.exprs.iter().enumerate() {
                if expr.is_const()
                    || expr.contains_srf()
                    || expr.any(&mut |x| {
                        matches!(
                            x.kind,
                            ExprKind::SubLink(_) | ExprKind::SubPlan(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::Grouping(_) | ExprKind::InputRef(_)
                        )
                    })
                    || is_volatile(expr)
                    || !expr_relids(expr).is_empty()
                {
                    continue;
                }
                if let Ok(attnum) = i16::try_from(i + 1) {
                    out.push(((s.rt_index, attnum), expr.clone()));
                }
            }
        }
        _ => {}
    }
}

fn substitute_subquery_pseudoconstants(plan: &LogicalPlan, conj: &mut [BoundExpr]) -> Result<()> {
    let mut map = Vec::new();
    collect_subquery_pseudoconstants(plan, false, &mut map);
    if map.is_empty() {
        return Ok(());
    }
    for q in conj {
        let has_hit = q.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && map.iter().any(|(k, _)| *k == (c.rt_index, c.attnum))));
        if !has_hit {
            continue;
        }
        let taken = std::mem::replace(q, BoundExpr::bool_const(false));
        let replaced = taken.clone().transform(&mut |n| {
            if let ExprKind::Column(c) = &n.kind
                && c.levels_up == 0
                && let Some((_, expr)) = map.iter().find(|(k, _)| *k == (c.rt_index, c.attnum))
            {
                return Ok(expr.clone());
            }
            Ok(n)
        })?;
        // Only apply when the entire conjunct collapses to a pseudoconstant (relid-free) gate qual.
        if expr_relids(&replaced).is_empty() && crate::gating::is_gate(&replaced) {
            *q = replaced;
        } else {
            *q = taken;
        }
    }
    Ok(())
}

/// Replace non-volatile, relid-free subquery outputs (e.g. `now()`) in `targets` when `plan`
/// contains a top-level pseudoconstant gate filter created by `substitute_subquery_pseudoconstants`.
pub(crate) fn substitute_targets_if_gated(plan: &LogicalPlan, targets: &mut [pgarbor_sql::ir::TargetEntry]) -> Result<()> {
    let gated = matches!(&plan.node, LogicalNode::Filter(f) if f.quals.iter().any(crate::gating::is_gate));
    if !gated {
        return Ok(());
    }
    let mut map = Vec::new();
    collect_subquery_pseudoconstants(plan, false, &mut map);
    if map.is_empty() {
        return Ok(());
    }
    for t in targets {
        let has_hit = t.expr.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && map.iter().any(|(k, _)| *k == (c.rt_index, c.attnum))));
        if !has_hit {
            continue;
        }
        let taken = std::mem::replace(&mut t.expr, BoundExpr::bool_const(false));
        t.expr = taken.transform(&mut |n| {
            if let ExprKind::Column(c) = &n.kind
                && c.levels_up == 0
                && let Some((_, expr)) = map.iter().find(|(k, _)| *k == (c.rt_index, c.attnum))
            {
                return Ok(expr.clone());
            }
            Ok(n)
        })?;
    }
    Ok(())
}

/// Range-table indexes (sorted, unique) of the level-0 columns in `e`. Fully implemented.
pub fn expr_relids(e: &BoundExpr) -> Vec<u32> {
    let mut cols = Vec::new();
    e.collect_columns(0, &mut cols);
    let mut v: Vec<u32> = cols
        .into_iter()
        .filter(|c| c.levels_up == 0)
        .map(|c| c.rt_index)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Does `e` call a volatile function/operator? Fully implemented (delegates to `BoundExpr::volatility`).
pub fn is_volatile(e: &BoundExpr) -> bool {
    e.volatility() == pgarbor_types::catalog_data::Volatility::Volatile
}

/// Is `e` strict with respect to the columns of relation set `rels`: guaranteed not TRUE when every
/// column of those relations is NULL (module docs)?
// The predicate is "not TRUE": a NULL or FALSE result both filter the row out, which is what a WHERE
// qual needs. Strictness of a value expression (`null_forced`) is the building block.
pub fn is_strict_for_rels(e: &BoundExpr, rels: &[u32]) -> Result<bool> {
    Ok(not_true(e, rels))
}

/// Distribute `quals` into `plan` (module docs).
pub fn push_down_quals(
    st: &mut PlannerState,
    plan: LogicalPlan,
    quals: Vec<BoundExpr>,
) -> Result<LogicalPlan> {
    // Split the WHERE conjuncts; these are the quals that hold for every output row of `plan`.
    let mut conj: Vec<BoundExpr> = Vec::new();
    for q in quals {
        conj.extend(split_conjuncts(q));
    }
    // Expand non-volatile relid-free columns from inlined non-nullable subquery scans (e.g.
    // `NOT MATERIALIZED` CTEs projecting `now()`, `subselect:2833`) so pseudoconstant join quals
    // like `now() = now()` become gating `Result (One-Time Filter: ...)` plans instead of joins.
    substitute_subquery_pseudoconstants(&plan, &mut conj)?;
    // Constant propagation: equalities that hold for every output row (WHERE conjuncts and the ON
    // conditions of inner joins that are not under a null-extended side) imply new WHERE conjuncts.
    let mut sources = conj.clone();
    collect_implied_sources(&plan, false, &mut sources);
    let secured = st.row_secured || has_policies(&plan);
    let single_scan = matches!(&plan.node, LogicalNode::Scan(s) if !st.is_inherit_scan(plan.level, s.rt_index));
    let derived = derive_constant_quals_inner(st, &sources, secured, single_scan)?;
    // Over one table the contradiction is all that is left to test. Above more, and above a table with partitions or
    // children, the conditions stay: pruning leaves those out unplanned.
    if single_scan && derived.iter().any(BoundExpr::is_false_const) {
        conj = derived;
    } else {
        conj.extend(derived);
        drop_implied_equalities(st.ctx.env, secured, &mut conj);
    }

    // Constant quals (and quals referencing relations outside this tree) stay at the top.
    let mut top: Vec<BoundExpr> = Vec::new();
    let mut work: Vec<BoundExpr> = Vec::new();
    for q in conj {
        let ids = expr_relids(&q);
        // A volatile condition that reads no column belongs to the only table there is (PG
        // `distribute_qual_to_rels`), where it takes its turn among the other conditions of the scan.
        let of_the_table = ids.is_empty() && matches!(plan.node, LogicalNode::Scan(_)) && is_volatile(&q);
        if !of_the_table && (ids.is_empty() || !subset(&ids, &plan.rels)) {
            top.push(q);
        } else {
            work.push(q);
        }
    }

    // Outer-join reduction, then distribution of the quals through the join tree.
    let mut plan = plan;
    let mut ctx: Vec<BoundExpr> = work.clone();
    reduce_outer_joins(st, &mut plan, &mut ctx);
    let plan = crate::one_row::drop_one_rows(st, plan)?;
    let (push_work, keep_work): (Vec<_>, Vec<_>) = if st.computed.is_empty() {
        (work, Vec::new())
    } else {
        work.into_iter().partition(|q| !refs_lateral_computed(st, plan.level, q))
    };
    let plan = distribute(plan, push_work)?;
    top.extend(keep_work);
    Ok(wrap_residual(plan, top))
}

/// Derive implied constant quals from equalities (module docs); returns the extra quals only.
pub fn derive_constant_quals(st: &mut PlannerState, quals: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
    derive_constant_quals_inner(st, quals, st.row_secured, true)
}

fn derive_constant_quals_inner(
    st: &mut PlannerState,
    quals: &[BoundExpr],
    secured: bool,
    allow_cross_type: bool,
) -> Result<Vec<BoundExpr>> {
    let env = st.ctx.env;
    let mut flat: Vec<&BoundExpr> = Vec::new();
    for q in quals {
        flatten_and(q, &mut flat);
    }

    // Equivalence classes over plain columns (union-find), and `column = constant` bindings.
    let mut keys: Vec<ColKey> = Vec::new();
    let mut parent: Vec<usize> = Vec::new();
    let mut binds: Vec<(usize, BoundExpr, OpRef)> = Vec::new();
    for &q in flat.iter() {
        let o = match &q.kind {
            ExprKind::Op(o) => o,
            _ => continue,
        };
        if o.op.name != "=" || !o.op.strict || o.op.collation != 0 || o.args.len() != 2 || is_volatile(q) {
            continue;
        }
        // Under RLS, PG `process_equivalence` rejects non-leakproof clauses from equivalence classes.
        if secured && !crate::qual_order::leakproof(env, q) {
            continue;
        }
        let a = &o.args[0];
        let b = &o.args[1];
        // Operands of two types are linked only by an equality that a user added to a btree family.
        // Over joins, leave cross-type propagation to `optimizer/equivclass.rs` so premature derived
        // equalities are not duplicated if the equivalence class later breaks.
        if a.ty.oid != b.ty.oid && (!allow_cross_type || added_equality_family(env, o.op.op).is_none()) {
            continue;
        }
        match (plain_column(a), plain_column(b)) {
            (Some(ca), Some(cb)) => {
                let ka = key_index(&mut keys, &mut parent, ca, a.ty);
                let kb = key_index(&mut keys, &mut parent, cb, b.ty);
                union(&mut parent, ka, kb);
            }
            (Some(ca), None) if is_nonnull_const(b) => {
                let ka = key_index(&mut keys, &mut parent, ca, a.ty);
                binds.push((ka, b.clone(), o.op.clone()));
            }
            (None, Some(cb)) if is_nonnull_const(a) => {
                let kb = key_index(&mut keys, &mut parent, cb, b.ty);
                binds.push((kb, a.clone(), o.op.clone()));
            }
            _ => {}
        }
    }
    if binds.is_empty() {
        return Ok(Vec::new());
    }

    let mut roots: Vec<usize> = Vec::with_capacity(keys.len());
    for i in 0..keys.len() {
        roots.push(find(&mut parent, i));
    }

    // Two constants of one class that are not equal leave no row (PG derives `constant = constant` from the class).
    for (i, (ak, a, op)) in binds.iter().enumerate() {
        for (bk, b, _) in &binds[..i] {
            if roots[*ak] == roots[*bk] && a.ty.oid == b.ty.oid && a != b {
                let equal = crate::simplify::simplify_expr(st, make_eq(op.clone(), a.clone(), b.clone()))?;
                if matches!(equal.kind, ExprKind::Const(Datum::Bool(false))) {
                    return Ok(vec![equal]);
                }
            }
        }
    }

    // Every member of a class that holds a constant gets `member = constant`.
    let mut out: Vec<BoundExpr> = Vec::new();
    for (bk, cexpr, op) in binds.iter() {
        let root = roots[*bk];
        for (mk, key) in keys.iter().enumerate() {
            if roots[mk] != root {
                continue;
            }
            let col = BoundExpr::column(0, key.col.rt_index, key.col.attnum, key.ty);
            let cand = if keys.get(*bk).is_some_and(|bound| bound.ty.oid == key.ty.oid) {
                make_eq(op.clone(), col, cexpr.clone())
            } else {
                // PG `select_equality_operator`: the family's equality for the two types, if it has one.
                let Some(cand) = family_equality(env, op.op, col, cexpr.clone(), secured) else { continue };
                cand
            };
            if flat.iter().any(|&q| is_same_eq(q, &cand))
                || out.iter().any(|q| is_same_eq(q, &cand))
            {
                continue;
            }
            out.push(cand);
        }
    }
    Ok(out)
}

/// Does any scan in `plan` carry row-level security policies?
fn has_policies(plan: &LogicalPlan) -> bool {
    match &plan.node {
        LogicalNode::Scan(s) => !s.policies.is_empty(),
        LogicalNode::Filter(f) => has_policies(&f.input),
        LogicalNode::Join(j) => has_policies(&j.left) || has_policies(&j.right),
        _ => false,
    }
}

/// The btree family that has `op` as an equality, if a user added `op` to it.
fn added_equality_family(env: &CatalogEnv, op: Oid) -> Option<Oid> {
    let btree = pgarbor_catalog::model::IndexMethod::Btree.am_oid();
    (op >= FIRST_NORMAL_OID).then(|| env.families_of(op, btree, 3).first().copied()).flatten()
}

/// `left = right` by the equality that the btree family of the equality `like` has for their types.
fn family_equality(env: &CatalogEnv, like: Oid, left: BoundExpr, right: BoundExpr, secured: bool) -> Option<BoundExpr> {
    let btree = pgarbor_catalog::model::IndexMethod::Btree.am_oid();
    let family = *env.families_of(like, btree, 3).first()?;
    let types = (left.ty.oid, right.ty.oid);
    let member = env.family_operators(family).into_iter().find(|m| m.purpose == b's' && m.strategy == 3 && (m.lefttype, m.righttype) == types)?;
    if secured && !crate::qual_order::operator_leakproof(env, member.operator) {
        return None;
    }
    crate::optimizer::equivclass::operation(env, member.operator, 0, left, right)
}

/// Does `q` read a column of a merged subquery (`st.computed`) whose expression references a
/// relation outside that subquery? Keeping such WHERE quals above joins lets `initsplan` process
/// `ON` clauses before `WHERE` clauses, matching PG 18.7 EC member ordering (`partition_join:615,2363`).
fn refs_lateral_computed(st: &PlannerState, level: u32, q: &BoundExpr) -> bool {
    q.any(&mut |e| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => st.computed.get(&(level, c.rt_index)).is_some_and(|comp| {
            comp.exprs.iter().any(|(att, expr)| {
                *att == c.attnum && expr_relids(expr).iter().any(|r| !comp.members.contains(r))
            })
        }),
        _ => false,
    })
}

/// Remove `a = b` among conjuncts that already compare `a` and `b` with the same constant, which leaves nothing for
/// it to decide (PG generates no join clause from an equivalence class that holds a constant).
fn drop_implied_equalities(env: &CatalogEnv, secured: bool, conj: &mut Vec<BoundExpr>) {
    let equality = |q: &BoundExpr| match &q.kind {
        ExprKind::Op(o)
            if o.op.name == "="
                && o.op.strict
                && o.op.collation == 0
                && o.args.len() == 2
                && (!secured || crate::qual_order::leakproof(env, q)) =>
        {
            Some((o.args[0].clone(), o.args[1].clone(), o.op.clone()))
        }
        _ => None,
    };
    let implied: Vec<bool> = conj
        .iter()
        .map(|q| {
            let Some((a, b, op)) = equality(q) else { return false };
            if plain_column(&a).is_none() || plain_column(&b).is_none() {
                return false;
            }
            if a.ty.oid != b.ty.oid && added_equality_family(env, op.op).is_none() {
                return false;
            }
            let compared = |column: &BoundExpr, value: &BoundExpr| {
                conj.iter().filter_map(equality).any(|(left, right, _)| left == *column && right == *value)
            };
            conj.iter().filter_map(equality).any(|(left, value, _)| {
                left == a && is_nonnull_const(&value) && {
                    if a.ty.oid == b.ty.oid && value.ty.oid == b.ty.oid {
                        let other = make_eq(op.clone(), b.clone(), value);
                        conj.iter().any(|q| is_same_eq(q, &other))
                    } else {
                        compared(&b, &value)
                    }
                }
            })
        })
        .collect();
    let mut implied = implied.into_iter();
    conj.retain(|_| !implied.next().unwrap_or(false));
}

// ---------------------------------------------------------------------------------------------
// Strictness
// ---------------------------------------------------------------------------------------------

/// Whether the cast of NULL is NULL: it is, unless it calls a function that is not strict. `of_user` answers for the
/// functions that users made.
pub(crate) fn strict_cast(plan: &CastPlan, of_user: impl Fn(Oid) -> bool) -> bool {
    plan.steps.iter().all(|step| match step {
        CastStep::Func { proc, .. } => builtin_proc(*proc).map_or_else(|| of_user(*proc), |p| p.strict),
        _ => true,
    })
}

/// `e` evaluates to NULL whenever every level-0 column of `rels` is NULL (a strict value expression
/// over such a column). Conservative: `false` when unsure.
fn null_forced(e: &BoundExpr, rels: &[u32]) -> bool {
    match &e.kind {
        ExprKind::Const(d) => matches!(d, Datum::Null),
        // Whole-row (attnum 0) and system columns are not NULL when their table's columns are NULL.
        ExprKind::Column(c) => column_in_rels(c, rels),
        ExprKind::Op(o) => o.op.strict && o.args.iter().any(|a| null_forced(a, rels)),
        ExprKind::FuncCall(f) => {
            f.strict && !f.retset && f.args.iter().any(|a| null_forced(a, rels))
        }
        ExprKind::Cast(c) => strict_cast(&c.plan, |_| false) && null_forced(&c.arg, rels),
        ExprKind::Collate(c) => null_forced(&c.arg, rels),
        ExprKind::NullIf(n) => null_forced(&n.left, rels),
        ExprKind::Bool(b) if b.op == BoolOp::Not => b.args.iter().any(|a| null_forced(a, rels)),
        _ => false,
    }
}

/// The boolean `e` is never TRUE when every level-0 column of `rels` is NULL.
fn not_true(e: &BoundExpr, rels: &[u32]) -> bool {
    if null_forced(e, rels) {
        return true;
    }
    match &e.kind {
        ExprKind::Const(d) => matches!(d, Datum::Bool(false)),
        ExprKind::Bool(b) => match b.op {
            BoolOp::And => b.args.iter().any(|a| not_true(a, rels)),
            BoolOp::Or => !b.args.is_empty() && b.args.iter().all(|a| not_true(a, rels)),
            BoolOp::Not => false,
        },
        // `x IS NOT NULL` is FALSE for a NULL x; `x IS NULL` is TRUE and is not strict.
        ExprKind::NullTest(n) => !n.is_null && null_forced(&n.arg, rels),
        // IS TRUE / IS FALSE / IS NOT UNKNOWN are FALSE for NULL input; the others are TRUE for NULL.
        ExprKind::BooleanTest(t) => {
            matches!(
                t.test,
                BoolTestKind::IsTrue | BoolTestKind::IsFalse | BoolTestKind::IsNotUnknown
            ) && null_forced(&t.arg, rels)
        }
        // `x op ANY (array)` with a strict operator is NULL (or FALSE for an empty array) for NULL x.
        // `ALL` over an empty array is TRUE, so only the ANY form qualifies.
        ExprKind::ScalarArrayOp(s) => s.use_or && s.op.strict && null_forced(&s.left, rels),
        _ => false,
    }
}

fn column_in_rels(c: &ColumnRef, rels: &[u32]) -> bool {
    c.levels_up == 0 && c.attnum > 0 && rels.contains(&c.rt_index)
}

// ---------------------------------------------------------------------------------------------
// Outer-join reduction
// ---------------------------------------------------------------------------------------------

/// Does some non-volatile qual in `ctx` reject rows whose `rels` columns are all NULL?
fn null_rejected(st: &PlannerState, level: u32, ctx: &[BoundExpr], rels: &[u32]) -> bool {
    if rels.is_empty() {
        return false;
    }
    let rejects = |q: &BoundExpr, rels: &[u32]| touches(&expr_relids(q), rels) && not_true(q, rels);
    // A value of a merged sub-query is NULL with the row of its only entry, and otherwise where the expression is (PG
    // `find_nonnullable_rels`).
    let several = |rt: &u32| st.computed.get(&(level, *rt)).is_some_and(|c| c.members.len() > 1);
    let known: Vec<u32> = rels.iter().copied().filter(|rt| !several(rt)).collect();
    ctx.iter().filter(|q| !is_volatile(q)).any(|q| {
        rejects(q, &known) || {
            let reads_value = !st.computed.is_empty() && expr_relids(q).iter().any(|rt| st.computed.contains_key(&(level, *rt)));
            reads_value && crate::placeholder::spread(st, level, q.clone(), &|_| false).is_ok_and(|q| rejects(&q, rels))
        }
    })
}

/// Reduce outer joins that are null-rejected by a qual applied above them (module docs). `ctx` holds
/// the quals that a row of `plan` must pass to count (WHERE conjuncts, quals of enclosing filters and
/// of enclosing joins of which `plan` is not a preserved side). Top-down.
pub(crate) fn reduce_outer_joins(st: &PlannerState, plan: &mut LogicalPlan, ctx: &mut Vec<BoundExpr>) {
    match &mut plan.node {
        LogicalNode::Filter(f) => {
            let mark = ctx.len();
            ctx.extend(f.quals.iter().cloned());
            reduce_outer_joins(st, &mut f.input, ctx);
            ctx.truncate(mark);
        }
        LogicalNode::Join(j) => {
            let kill_left = null_rejected(st, plan.level, ctx.as_slice(), &j.left.rels);
            let kill_right = null_rejected(st, plan.level, ctx.as_slice(), &j.right.rels);
            j.join_type = match j.join_type {
                JoinType::Left if kill_right => JoinType::Inner,
                JoinType::Right if kill_left => JoinType::Inner,
                JoinType::Full => match (kill_left, kill_right) {
                    (true, true) => JoinType::Inner,
                    (true, false) => JoinType::Left,
                    (false, true) => JoinType::Right,
                    (false, false) => JoinType::Full,
                },
                other => other,
            };
            // The join's own condition filters the rows of an inner side as a WHERE does. A side that is
            // only matched against the condition loses nothing but partners, so it holds for that side too.
            // A side whose every row is kept is not filtered by it.
            let (for_left, for_right) = match j.join_type {
                JoinType::Inner | JoinType::Semi | JoinType::RightSemi => (true, true),
                JoinType::Left | JoinType::Anti => (false, true),
                JoinType::Right | JoinType::RightAnti => (true, false),
                JoinType::Full => (false, false),
            };
            let mark = ctx.len();
            for (child, own) in [(&mut j.left, for_left), (&mut j.right, for_right)] {
                if own {
                    ctx.extend(j.quals.iter().cloned());
                }
                reduce_outer_joins(st, child, ctx);
                ctx.truncate(mark);
            }
        }
        // Leaves and every other node are boundaries: sub-plans are separate query levels.
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Distribution
// ---------------------------------------------------------------------------------------------

/// Push `quals` (WHERE-level: each holds for every output row of `plan`) as deep as legal. Quals that
/// cannot move are returned as a `Filter` above the node.
pub(crate) fn distribute(plan: LogicalPlan, quals: Vec<BoundExpr>) -> Result<LogicalPlan> {
    let LogicalPlan {
        node,
        vars,
        out,
        rels,
        level,
    } = plan;
    let (node, residual) = match node {
        LogicalNode::Scan(mut s) => {
            let mut keep: Vec<BoundExpr> = Vec::new();
            for q in quals {
                let ids = expr_relids(&q);
                if (ids.is_empty() && !is_volatile(&q)) || !subset(&ids, &rels) {
                    keep.push(q);
                } else {
                    s.quals.push(q);
                }
            }
            (LogicalNode::Scan(s), keep)
        }
        LogicalNode::Filter(f) => {
            let LogicalFilter { input, quals: fq, .. } = *f;
            let joinish = matches!(
                input.node,
                LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_)
            );
            let mut down: Vec<BoundExpr> = Vec::new();
            let mut keep: Vec<BoundExpr> = Vec::new();
            if joinish {
                for q in quals {
                    if pushable_ids(&q).is_some() {
                        down.push(q);
                    } else {
                        keep.push(q);
                    }
                }
            } else {
                keep = quals;
            }
            let input = distribute(input, down)?;
            (
                LogicalNode::Filter(Box::new(LogicalFilter { input, quals: fq, above: None })),
                keep,
            )
        }
        LogicalNode::Join(j) => {
            let (j, keep) = distribute_join(*j, quals)?;
            (LogicalNode::Join(Box::new(j)), keep)
        }
        LogicalNode::Project(mut p) => {
            // `build::compute_group_keys` places a `Project` over the scan/join below `Aggregate`;
            // push safe non-volatile quals through it so they run as scan/join filters (matching
            // PG 18.7, e.g. `subselect:1883` evaluating stable `tattle` in both Filter and Output).
            let joinish = !p.has_srf
                && matches!(
                    p.input.node,
                    LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_) | LogicalNode::Project(_)
                );
            let mut down: Vec<BoundExpr> = Vec::new();
            let mut keep: Vec<BoundExpr> = Vec::new();
            if joinish {
                for q in quals {
                    let can_push = !is_volatile(&q)
                        && !q.contains_srf()
                        && !q.any(&mut |x| {
                            matches!(
                                x.kind,
                                ExprKind::SubLink(_)
                                    | ExprKind::SubPlan(_)
                                    | ExprKind::Aggref(_)
                                    | ExprKind::WindowFunc(_)
                                    | ExprKind::Grouping(_)
                                    | ExprKind::InputRef(_)
                            )
                        })
                        && {
                            let ids = expr_relids(&q);
                            !ids.is_empty() && subset(&ids, &p.input.rels)
                        }
                        && {
                            let mut cols = Vec::new();
                            q.collect_columns(0, &mut cols);
                            cols.into_iter().all(|c| {
                                c.levels_up != 0
                                    || p.input.vars.iter().any(|v| {
                                        matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == c.attnum)
                                    })
                            })
                        };
                    if can_push {
                        down.push(q);
                    } else {
                        keep.push(q);
                    }
                }
            } else {
                keep = quals;
            }
            if !down.is_empty() {
                p.input = distribute(p.input, down)?;
            }
            (LogicalNode::Project(p), keep)
        }
        other => (other, quals),
    };
    let plan = LogicalPlan {
        node,
        vars,
        out,
        rels,
        level,
    };
    Ok(wrap_residual(plan, residual))
}

/// Distribute quals through a join. Returns the rebuilt join and the quals that must stay above it.
fn distribute_join(j: LogicalJoin, quals: Vec<BoundExpr>) -> Result<(LogicalJoin, Vec<BoundExpr>)> {
    let LogicalJoin {
        join_type,
        left,
        right,
        quals: own,
        lateral,
        above,
        from_list,
    } = j;
    let lrels = left.rels.clone();
    let rrels = right.rels.clone();
    let mut to_left: Vec<BoundExpr> = Vec::new();
    let mut to_right: Vec<BoundExpr> = Vec::new();
    let mut keep: Vec<BoundExpr> = Vec::new();
    let mut residual: Vec<BoundExpr> = Vec::new();

    match join_type {
        JoinType::Inner => {
            // Both the WHERE-level quals and the ON quals are conditions on the output rows.
            for q in quals.into_iter().chain(own) {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    Some(ids) if subset(&ids, &rrels) => to_right.push(q),
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Left | JoinType::Semi | JoinType::Anti => {
            // The left side is preserved: WHERE quals on it move left; ON quals on the right move right.
            for q in quals {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    _ => residual.push(q),
                }
            }
            for q in own {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &rrels) => {
                        // Do not prematurely push an outer LEFT JOIN's ON qual referencing only the
                        // left side of a nested LEFT JOIN (`t1 LJ (t2 LJ t3 ON P23) ON P12`,
                        // `join:2561`) so `optimizer/initsplan.rs` can still apply outer-join
                        // identity 3 when `P23` is strict on `t2`.
                        let delay_for_oj3 = join_type == JoinType::Left
                            && matches!(&right.node, LogicalNode::Join(rj)
                                if rj.join_type == JoinType::Left
                                    && subset(&ids, &rj.left.rels)
                                    && rj.quals.iter().any(|rq| not_true(rq, &rj.left.rels)));
                        if delay_for_oj3 {
                            keep.push(q);
                        } else {
                            to_right.push(q);
                        }
                    }
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => {
            for q in quals {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &rrels) => to_right.push(q),
                    _ => residual.push(q),
                }
            }
            for q in own {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Full => {
            // Nothing crosses a FULL join.
            residual.extend(quals);
            keep.extend(own);
        }
    }

    let left = distribute(left, to_left)?;
    let right = distribute(right, to_right)?;
    Ok((
        LogicalJoin {
            join_type,
            left,
            right,
            quals: keep,
            lateral,
            above,
            from_list,
        },
        residual,
    ))
}

/// Wrap `plan` in a `Filter` holding `residual` (no-op when empty). The filter exposes the same slots.
fn wrap_residual(plan: LogicalPlan, residual: Vec<BoundExpr>) -> LogicalPlan {
    if residual.is_empty() {
        return plan;
    }
    let vars = plan.vars.clone();
    let out = plan.out.clone();
    let rels = plan.rels.clone();
    let level = plan.level;
    LogicalPlan {
        node: LogicalNode::Filter(Box::new(LogicalFilter {
            input: plan,
            quals: residual,
            above: None,
        })),
        vars,
        out,
        rels,
        level,
    }
}

/// `Some(relids)` when `q` is deterministic and references at least one relation.
fn pushable_ids(q: &BoundExpr) -> Option<Vec<u32>> {
    if is_volatile(q) {
        return None;
    }
    let ids = expr_relids(q);
    if ids.is_empty() {
        None
    } else {
        Some(ids)
    }
}

/// Collect the quals that hold for every output row of `p` (not under a null-extended side) so their
/// equalities can feed constant propagation.
fn collect_implied_sources(p: &LogicalPlan, nullable: bool, out: &mut Vec<BoundExpr>) {
    match &p.node {
        LogicalNode::Filter(f) => {
            if !nullable {
                out.extend(f.quals.iter().cloned());
            }
            collect_implied_sources(&f.input, nullable, out);
        }
        LogicalNode::Join(j) => {
            if !nullable && j.join_type == JoinType::Inner {
                out.extend(j.quals.iter().cloned());
            }
            let (ln, rn) = match j.join_type {
                JoinType::Inner => (nullable, nullable),
                JoinType::Left | JoinType::Semi | JoinType::Anti => (nullable, true),
                JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => (true, nullable),
                JoinType::Full => (true, true),
            };
            collect_implied_sources(&j.left, ln, out);
            collect_implied_sources(&j.right, rn, out);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Constant propagation helpers
// ---------------------------------------------------------------------------------------------

/// A plain (non-volatile-sensitive) column key of the equivalence structure.
struct ColKey {
    col: ColumnRef,
    ty: TypeId,
}

fn key_index(keys: &mut Vec<ColKey>, parent: &mut Vec<usize>, col: ColumnRef, ty: TypeId) -> usize {
    for (i, k) in keys.iter().enumerate() {
        if k.col == col {
            return i;
        }
    }
    keys.push(ColKey { col, ty });
    parent.push(parent.len());
    keys.len() - 1
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    loop {
        let p = parent[x];
        if p == x {
            return x;
        }
        let gp = parent[p];
        parent[x] = gp;
        x = gp;
    }
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let ra = find(parent, a);
    let rb = find(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}

fn plain_column(e: &BoundExpr) -> Option<ColumnRef> {
    match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 => Some(*c),
        _ => None,
    }
}

fn is_nonnull_const(e: &BoundExpr) -> bool {
    e.is_const() && !e.is_null_const()
}

fn make_eq(op: OpRef, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: ExprKind::Op(Box::new(OpExpr {
            op,
            args: vec![left, right],
        })),
        ty: TypeId::BOOL,
        collation: 0,
    }
}

/// Structural equality, also accepting the operands in swapped order for a binary operator.
fn is_same_eq(x: &BoundExpr, cand: &BoundExpr) -> bool {
    if x == cand {
        return true;
    }
    match (&x.kind, &cand.kind) {
        (ExprKind::Op(xo), ExprKind::Op(co)) => {
            xo.op == co.op
                && xo.args.len() == 2
                && co.args.len() == 2
                && xo.args[0] == co.args[1]
                && xo.args[1] == co.args[0]
        }
        _ => false,
    }
}

fn flatten_and<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => {
            for a in &b.args {
                flatten_and(a, out);
            }
        }
        _ => out.push(e),
    }
}

fn subset(ids: &[u32], rels: &[u32]) -> bool {
    ids.iter().all(|i| rels.contains(i))
}

fn touches(ids: &[u32], rels: &[u32]) -> bool {
    ids.iter().any(|i| rels.contains(i))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalScan, ScanSource};
    use crate::plan::OutCol;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::NullTest;
    use pgarbor_types::catalog_data::Volatility;

    fn col(rt: u32, attnum: i16) -> BoundExpr {
        BoundExpr::column(0, rt, attnum, TypeId::INT4)
    }

    fn int(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn opref(name: &str, strict: bool, volatility: Volatility) -> OpRef {
        OpRef {
            op: 96,
            proc: 65,
            name: name.to_string(),
            volatility,
            strict,
            collation: 0,
        }
    }

    fn bin_with(op: OpRef, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        BoundExpr {
            kind: ExprKind::Op(Box::new(OpExpr {
                op,
                args: vec![l, r],
            })),
            ty: TypeId::BOOL,
            collation: 0,
        }
    }

    fn bin(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        bin_with(opref(name, true, Volatility::Immutable), l, r)
    }

    fn scan(rt: u32) -> LogicalPlan {
        let out = (1..=3)
            .map(|i| OutCol {
                name: format!("c{i}"),
                ty: TypeId::INT4,
            })
            .collect::<Vec<_>>();
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Values { rows: Vec::new() },
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            })),
            vars: vec![col(rt, 1), col(rt, 2), col(rt, 3)],
            out,
            rels: vec![rt],
            level: 0,
        }
    }

    fn join(jt: JoinType, l: LogicalPlan, r: LogicalPlan, quals: Vec<BoundExpr>) -> LogicalPlan {
        let mut vars = l.vars.clone();
        vars.extend(r.vars.iter().cloned());
        let mut out = l.out.clone();
        out.extend(r.out.iter().cloned());
        let mut rels = l.rels.clone();
        rels.extend(r.rels.iter().copied());
        rels.sort_unstable();
        LogicalPlan {
            node: LogicalNode::Join(Box::new(LogicalJoin {
                join_type: jt,
                left: l,
                right: r,
                quals,
                lateral: false,
                above: None,
                from_list: None,
            })),
            vars,
            out,
            rels,
            level: 0,
        }
    }

    /// Standard fixture: t (rt 1: a, b, c) and u (rt 2: a, b, c) joined on t.a = u.a.
    fn t_join_u(jt: JoinType) -> LogicalPlan {
        join(jt, scan(1), scan(2), vec![bin("=", col(1, 1), col(2, 1))])
    }

    fn run_push(plan: LogicalPlan, quals: Vec<BoundExpr>) -> Result<LogicalPlan> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        push_down_quals(&mut st, plan, quals)
    }

    fn run_derive(quals: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        derive_constant_quals(&mut st, quals)
    }

    fn join_of(p: &LogicalPlan) -> &LogicalJoin {
        match &p.node {
            LogicalNode::Join(j) => &**j,
            _ => unreachable!("test expects a join at this node"),
        }
    }

    fn scan_quals(p: &LogicalPlan) -> Vec<BoundExpr> {
        match &p.node {
            LogicalNode::Scan(s) => s.quals.clone(),
            _ => unreachable!("test expects a scan at this node"),
        }
    }

    #[test]
    fn where_on_one_side_of_inner_join_pushes_to_scan() -> Result<()> {
        let q = bin("=", col(1, 2), int(1));
        let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Inner);
        assert_eq!(j.quals, vec![bin("=", col(1, 1), col(2, 1))]);
        assert_eq!(scan_quals(&j.left), vec![q]);
        assert!(scan_quals(&j.right).is_empty());
        Ok(())
    }

    #[test]
    fn where_across_inner_join_becomes_join_qual() -> Result<()> {
        let q = bin(">", col(1, 2), col(2, 2));
        let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
        let j = join_of(&out);
        assert_eq!(j.quals.len(), 2);
        assert!(j.quals.contains(&q));
        Ok(())
    }

    #[test]
    fn left_join_where_on_nullable_side_reduces_to_inner_and_pushes() -> Result<()> {
        let q = bin(">", col(2, 3), int(5));
        let out = run_push(t_join_u(JoinType::Left), vec![q.clone()])?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Inner);
        assert_eq!(scan_quals(&j.right), vec![q]);
        Ok(())
    }

    #[test]
    fn left_join_where_is_null_stays_above_the_join() -> Result<()> {
        let q = BoundExpr {
            kind: ExprKind::NullTest(Box::new(NullTest {
                arg: col(2, 3),
                is_null: true,
                row_semantics: false,
            })),
            ty: TypeId::BOOL,
            collation: 0,
        };
        let out = run_push(t_join_u(JoinType::Left), vec![q.clone()])?;
        let filter = match &out.node {
            LogicalNode::Filter(f) => f,
            _ => unreachable!("IS NULL qual must stay above the LEFT join"),
        };
        assert_eq!(filter.quals, vec![q]);
        let j = join_of(&filter.input);
        assert_eq!(j.join_type, JoinType::Left);
        assert!(scan_quals(&j.right).is_empty());
        Ok(())
    }

    #[test]
    fn left_join_on_qual_on_nullable_side_pushes_into_right() -> Result<()> {
        let on_nullable = bin(">", col(2, 3), int(5));
        let plan = join(
            JoinType::Left,
            scan(1),
            scan(2),
            vec![bin("=", col(1, 1), col(2, 1)), on_nullable.clone()],
        );
        let out = run_push(plan, Vec::new())?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Left);
        assert_eq!(j.quals, vec![bin("=", col(1, 1), col(2, 1))]);
        assert_eq!(scan_quals(&j.right), vec![on_nullable]);
        Ok(())
    }

    #[test]
    fn left_join_on_qual_on_preserved_side_stays_in_join() -> Result<()> {
        let on_preserved = bin("=", col(1, 1), int(5));
        let plan = join(
            JoinType::Left,
            scan(1),
            scan(2),
            vec![on_preserved.clone(), bin("=", col(1, 1), col(2, 1))],
        );
        let out = run_push(plan, Vec::new())?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Left);
        assert!(j.quals.contains(&on_preserved));
        assert_eq!(j.quals.len(), 2);
        assert!(scan_quals(&j.left).is_empty());
        assert!(scan_quals(&j.right).is_empty());
        Ok(())
    }

    #[test]
    fn full_join_keeps_non_strict_where_quals_above() -> Result<()> {
        // IS NULL is not null-rejecting, so the FULL join is not reduced and nothing crosses it.
        let q = BoundExpr {
            kind: ExprKind::NullTest(Box::new(NullTest {
                arg: col(2, 3),
                is_null: true,
                row_semantics: false,
            })),
            ty: TypeId::BOOL,
            collation: 0,
        };
        let out = run_push(t_join_u(JoinType::Full), vec![q.clone()])?;
        let filter = match &out.node {
            LogicalNode::Filter(f) => f,
            _ => unreachable!("WHERE qual must stay above the FULL join"),
        };
        assert_eq!(filter.quals, vec![q]);
        assert_eq!(join_of(&filter.input).join_type, JoinType::Full);
        Ok(())
    }

    #[test]
    fn full_join_strict_where_on_left_reduces_to_left() -> Result<()> {
        // A strict qual on the left side rejects the left-NULL rows, leaving a LEFT join.
        let q = bin("=", col(1, 2), int(1));
        let out = run_push(t_join_u(JoinType::Full), vec![q.clone()])?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Left);
        assert_eq!(scan_quals(&j.left), vec![q]);
        Ok(())
    }

    #[test]
    fn constant_qual_stays_at_top() -> Result<()> {
        let q = BoundExpr::bool_const(true);
        let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
        let filter = match &out.node {
            LogicalNode::Filter(f) => f,
            _ => unreachable!("constant qual stays at the top"),
        };
        assert_eq!(filter.quals, vec![q]);
        Ok(())
    }

    #[test]
    fn constant_is_propagated_across_join_equality() -> Result<()> {
        let q = bin("=", col(1, 1), int(5));
        let out = run_push(t_join_u(JoinType::Inner), vec![q.clone()])?;
        let j = join_of(&out);
        assert_eq!(scan_quals(&j.left), vec![q]);
        assert_eq!(scan_quals(&j.right), vec![bin("=", col(2, 1), int(5))]);
        Ok(())
    }

    #[test]
    fn derive_constant_quals_transitively() -> Result<()> {
        // a = b, b = c, c = 7 derive a = 7 and b = 7 (original quals are not returned).
        let quals = vec![
            bin("=", col(1, 1), col(2, 1)),
            bin("=", col(2, 1), col(3, 1)),
            bin("=", col(3, 1), int(7)),
        ];
        let derived = run_derive(&quals)?;
        assert!(derived.contains(&bin("=", col(1, 1), int(7))));
        assert!(derived.contains(&bin("=", col(2, 1), int(7))));
        assert!(!derived.contains(&bin("=", col(3, 1), int(7))));
        Ok(())
    }

    #[test]
    fn volatile_qual_is_not_pushed_below_join() -> Result<()> {
        let vol = bin_with(opref(">", true, Volatility::Volatile), col(1, 2), int(0));
        let out = run_push(t_join_u(JoinType::Inner), vec![vol.clone()])?;
        let j = join_of(&out);
        assert!(scan_quals(&j.left).is_empty());
        assert!(scan_quals(&j.right).is_empty());
        assert!(j.quals.contains(&vol));
        Ok(())
    }

    #[test]
    fn strictness_rules() {
        let rels = [2u32];
        assert!(is_strict_for_rels(&bin("=", col(2, 3), int(1)), &rels).unwrap_or(false));
        assert!(!is_strict_for_rels(
            &bin_with(opref("=", false, Volatility::Immutable), col(2, 3), int(1)),
            &rels
        )
        .unwrap_or(true));
        assert!(!is_strict_for_rels(&bin("=", col(1, 3), int(1)), &rels).unwrap_or(true));

        let is_null = BoundExpr {
            kind: ExprKind::NullTest(Box::new(NullTest {
                arg: col(2, 3),
                is_null: true,
                row_semantics: false,
            })),
            ty: TypeId::BOOL,
            collation: 0,
        };
        assert!(!is_strict_for_rels(&is_null, &rels).unwrap_or(true));
        let is_not_null = BoundExpr {
            kind: ExprKind::NullTest(Box::new(NullTest {
                arg: col(2, 3),
                is_null: false,
                row_semantics: false,
            })),
            ty: TypeId::BOOL,
            collation: 0,
        };
        assert!(is_strict_for_rels(&is_not_null, &rels).unwrap_or(false));

        let coalesce = BoundExpr {
            kind: ExprKind::Coalesce(vec![col(2, 3), int(0)]),
            ty: TypeId::INT4,
            collation: 0,
        };
        let coalesce_pred = bin("=", coalesce, int(0));
        assert!(!is_strict_for_rels(&coalesce_pred, &rels).unwrap_or(true));

        let or = BoundExpr::or_all(vec![
            bin("=", col(2, 3), int(1)),
            bin("=", col(1, 1), int(1)),
        ]);
        assert!(!is_strict_for_rels(&or, &rels).unwrap_or(true));
        let and = BoundExpr::and_all(vec![
            bin("=", col(2, 3), int(1)),
            bin("=", col(1, 1), int(1)),
        ]);
        assert!(is_strict_for_rels(&and, &rels).unwrap_or(false));

        let not = BoundExpr::not(bin("=", col(2, 3), int(1)));
        assert!(is_strict_for_rels(&not, &rels).unwrap_or(false));
    }

    #[test]
    fn derive_constant_quals_respects_rls_leakproof() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let non_leakproof_eq = OpRef {
            op: FIRST_NORMAL_OID + 1,
            proc: FIRST_NORMAL_OID + 1,
            name: "=".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let join_eq = bin("=", col(1, 1), col(2, 1));
        let const_eq = bin_with(non_leakproof_eq, col(1, 1), int(43));

        // Without RLS, the non-leakproof equality propagates across the join equality.
        let mut st_open = PlannerState::new(&ctx);
        let derived_open = derive_constant_quals(&mut st_open, &[join_eq.clone(), const_eq.clone()])?;
        assert!(derived_open.iter().any(|q| matches!(&q.kind, ExprKind::Op(o) if o.args[0] == col(2, 1) && o.args[1] == int(43))));

        // With `st.row_secured = true`, the non-leakproof clause is excluded.
        let mut st_rls = PlannerState::new(&ctx);
        st_rls.row_secured = true;
        let derived_rls = derive_constant_quals(&mut st_rls, &[join_eq.clone(), const_eq.clone()])?;
        assert!(derived_rls.is_empty());

        // Policies on a scan inside `plan` also suppress non-leakproof propagation even if `st.row_secured` is false.
        let mut plan = t_join_u(JoinType::Inner);
        if let LogicalNode::Join(j) = &mut plan.node {
            if let LogicalNode::Scan(s) = &mut j.right.node {
                s.policies.push(crate::logical::Policy {
                    level: 0,
                    qual: bin("<", col(2, 2), int(5)),
                    merged: false,
                });
            }
        }
        let mut st_scan_rls = PlannerState::new(&ctx);
        let out = push_down_quals(&mut st_scan_rls, plan, vec![const_eq])?;
        let j = join_of(&out);
        assert!(scan_quals(&j.right).is_empty());
        assert!(j.quals.contains(&join_eq));
        Ok(())
    }

    #[test]
    fn left_join_on_qual_over_nested_left_join_delays_for_oj_identity_3() -> Result<()> {
        // t1 LJ (t2 LJ t3 ON t2.f1 > 0) ON t2.f1 > 1: keep t2.f1 > 1 on the outer LEFT JOIN so
        // `optimizer/initsplan.rs` can commute via outer-join identity 3 (`join:2561`).
        let p23 = bin(">", col(2, 1), int(0));
        let p12 = bin(">", col(2, 1), int(1));
        let inner = join(JoinType::Left, scan(2), scan(3), vec![p23.clone()]);
        let outer = join(JoinType::Left, scan(1), inner, vec![p12.clone()]);
        let out = run_push(outer, Vec::new())?;
        let j = join_of(&out);
        assert_eq!(j.join_type, JoinType::Left);
        assert!(j.quals.contains(&p12), "expected outer ON qual kept for OJ identity 3: {:?}", j.quals);
        let inner_j = join_of(&j.right);
        assert!(scan_quals(&inner_j.left).is_empty(), "t2 must not receive t2.f1 > 1 prematurely");
        Ok(())
    }

    #[test]
    fn distribute_pushes_safe_qual_through_project_for_subselect_1883() -> Result<()> {
        // `build::compute_group_keys` wraps the scan in a `LogicalProject`; safe non-volatile quals
        // must push through into the scan so stable calls run in both Filter and Output.
        let s = scan(1);
        let stable_call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: FIRST_NORMAL_OID + 1,
                name: "tattle".into(),
                args: vec![int(3), col(1, 2)],
                variadic: false,
                retset: false,
                volatility: Volatility::Stable,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::BOOL,
        );
        let volatile_call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: FIRST_NORMAL_OID + 2,
                name: "tattle_v".into(),
                args: vec![int(3), col(1, 2)],
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::BOOL,
        );
        let proj = LogicalPlan {
            node: LogicalNode::Project(Box::new(crate::logical::LogicalProject {
                input: s,
                exprs: vec![stable_call.clone(), col(1, 1), col(1, 2)],
                n_visible: 3,
                has_srf: false,
            })),
            vars: vec![stable_call.clone(), col(1, 1), col(1, 2)],
            out: vec![
                OutCol { name: "v".into(), ty: TypeId::BOOL },
                OutCol { name: "c1".into(), ty: TypeId::INT4 },
                OutCol { name: "c2".into(), ty: TypeId::INT4 },
            ],
            rels: vec![1],
            level: 0,
        };
        let out = run_push(proj, vec![stable_call.clone(), volatile_call.clone()])?;
        let LogicalNode::Filter(f) = &out.node else {
            return Err(pgarbor_common::PgError::internal("expected volatile qual kept above Project"));
        };
        assert_eq!(f.quals, vec![volatile_call]);
        let LogicalNode::Project(p) = &f.input.node else {
            return Err(pgarbor_common::PgError::internal("expected Project under Filter"));
        };
        assert_eq!(scan_quals(&p.input), vec![stable_call]);
        Ok(())
    }

    #[test]
    fn push_down_expands_subquery_pseudoconstant_join_qual() -> Result<()> {
        let now_call = BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: 1299,
                name: "now".into(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Stable,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::TIMESTAMPTZ,
        );
        let sub_scan = |rt: u32| {
            let inner = scan(1);
            let proj = LogicalPlan {
                node: LogicalNode::Project(Box::new(crate::logical::LogicalProject {
                    input: inner,
                    exprs: vec![col(1, 1), now_call.clone()],
                    n_visible: 2,
                    has_srf: false,
                })),
                vars: vec![col(1, 1), now_call.clone()],
                out: vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "n".into(), ty: TypeId::TIMESTAMPTZ }],
                rels: vec![1],
                level: rt,
            };
            LogicalPlan {
                node: LogicalNode::Scan(Box::new(LogicalScan {
                    rt_index: rt,
                    source: ScanSource::Subquery(proj),
                    quals: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    policies: Vec::new(),
                    reads: None,
                })),
                vars: vec![col(rt, 1), BoundExpr::column(0, rt, 2, TypeId::TIMESTAMPTZ)],
                out: vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "n".into(), ty: TypeId::TIMESTAMPTZ }],
                rels: vec![rt],
                level: 0,
            }
        };
        let plan = join(JoinType::Inner, sub_scan(1), sub_scan(2), Vec::new());
        let eq = bin(
            "=",
            BoundExpr::column(0, 1, 2, TypeId::TIMESTAMPTZ),
            BoundExpr::column(0, 2, 2, TypeId::TIMESTAMPTZ),
        );
        let out = run_push(plan, vec![eq])?;
        let LogicalNode::Filter(f) = &out.node else {
            return Err(pgarbor_common::PgError::internal("expected top gate Filter for now() = now()"));
        };
        assert_eq!(f.quals, vec![bin("=", now_call.clone(), now_call)]);
        assert!(join_of(&f.input).quals.is_empty());
        Ok(())
    }
}
