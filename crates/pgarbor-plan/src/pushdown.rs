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
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BoundExpr, ColumnRef, ExprKind, OpRef};
use pgarbor_types::Datum;

use crate::context::PlannerState;
use pgarbor_catalog::CatalogEnv;
use crate::logical::{LogicalNode, LogicalPlan};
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
pub(super) fn not_true(e: &BoundExpr, rels: &[u32]) -> bool {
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

#[path = "pushdown_distribute.rs"]
mod pushdown_distribute;
pub(crate) use pushdown_distribute::distribute;
use pushdown_distribute::{
    collect_implied_sources, find, flatten_and, is_nonnull_const, is_same_eq, key_index, make_eq,
    plain_column, subset, touches, union, wrap_residual, ColKey,
};

#[cfg(test)]
#[path = "pushdown_tests.rs"]
mod tests;
