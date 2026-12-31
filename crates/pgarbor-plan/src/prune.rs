//! Partitions that cannot have a row a query asks for (PG `partprune.c`): the conditions on a partitioned table become
//! [`PruneStep`]s, which [`PartitionBounds`] answers.
//!
//! * [`matching`] does it while planning, with constants.
//! * [`run_time`] makes the steps for the values that are known only when the plan runs.
use std::collections::BTreeSet;

use pgarbor_catalog::model::common::StoredExpr;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{self, KeyItem};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, ExprKind, FuncCallExpr};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{Datum, TypeId};

use crate::bitmap::key_expr;
use crate::context::{PlanContext, PlannerState};
use crate::plan::{NodeKind, PlanNode};
use pgarbor_catalog::CatalogEnv;
use crate::partprune::{PartitionBounds, PruneCalls, PruneStep};
use crate::simplify::{fold_call, simplify_node, split_conjuncts};

#[path = "prune_steps.rs"]
mod steps;
use steps::{generate, When};

/// `pg_collation` row `default`.
const DEFAULT_COLLATION: Oid = 100;

/// The partitions of `rel`, range entry `rt`, that can have rows passing `quals`: places in `bounds.parts`.
pub(crate) fn matching(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr]) -> Result<BTreeSet<usize>> {
    let all = || (0..bounds.parts.len()).collect();
    if quals.is_empty() || bounds.parts.is_empty() || !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Ok(all());
    }
    let Some(steps) = generate(st, rel, rt, bounds, quals, When::Planning)? else { return Ok(BTreeSet::new()) };
    let mut calls = Constants { ctx: st.ctx, unknown: false };
    let found = bounds.matching(st.ctx.env, &steps.steps, &mut calls);
    // A support function that cannot be called here leaves the choice to the executor.
    if calls.unknown {
        return Ok(all());
    }
    found
}

/// Steps for the executor.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RunTimeSteps {
    pub start: Vec<PruneStep>,
    pub scan: Vec<PruneStep>,
}

/// The steps by which the executor can leave out partitions of `rel` that [`matching`] had to keep, if there are any.
pub(crate) fn run_time(st: &mut PlannerState, rel: &Relation, rt: u32, bounds: &PartitionBounds, quals: &[BoundExpr]) -> Result<Option<RunTimeSteps>> {
    if quals.is_empty() || bounds.parts.is_empty() || !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Ok(Some(RunTimeSteps::default()));
    }
    let Some(at_start) = generate(st, rel, rt, bounds, quals, When::Start)? else { return Ok(None) };
    let mut out = RunTimeSteps::default();
    if at_start.mutable {
        out.start = at_start.steps;
    }
    if at_start.reads_plan {
        let Some(in_scan) = generate(st, rel, rt, bounds, quals, When::Scan)? else { return Ok(None) };
        if in_scan.steps.iter().flat_map(PruneStep::exprs).any(reads_plan) {
            out.scan = in_scan.steps;
        }
    }
    Ok(Some(out))
}

/// The conditions that all rows of partition `rel` pass by its bound and those of the tables above it.
pub(crate) fn partition_qual(st: &mut PlannerState, rel: &Relation, rt: u32) -> Result<Vec<BoundExpr>> {
    let Some(text) = partition::constraint_def(st.ctx.env, rel.oid)? else { return Ok(Vec::new()) };
    Ok(key_expr(st, &StoredExpr::new(text), rel.oid, rt)?.map(split_conjuncts).unwrap_or_default())
}

/// Whether `e` reads a value of another part of the plan (PG: a `PARAM_EXEC` parameter).
fn reads_plan(e: &BoundExpr) -> bool {
    e.any(&mut |e| matches!(&e.kind, ExprKind::OuterRef(_) | ExprKind::SubPlan(_)) || matches!(&e.kind, ExprKind::Column(c) if c.levels_up > 0))
}

/// `e` without what only gives it another type or collation.
fn strip(e: &BoundExpr) -> &BoundExpr {
    let mut e = e;
    loop {
        e = match &e.kind {
            ExprKind::Cast(c) if c.plan.is_noop() => &c.arg,
            ExprKind::Collate(c) => &c.arg,
            _ => return e,
        };
    }
}

/// Whether an operator compares under the collation of the key item. An operator without a collation of its own uses
/// the default one.
pub(crate) fn same_collation(item: &KeyItem, collation: Oid) -> bool {
    let collation = if collation == 0 { DEFAULT_COLLATION } else { collation };
    item.collation == 0 || item.collation == collation
}

/// Whether a comparison under `collation` can rule partitions of `column` out. PG asks for the key's own collation.
/// Rows of an older build sit in byte order, and equal values under a deterministic collation are equal bytes, so an
/// equality under any deterministic collation finds the partition of the bytes as well.
fn collation_fits(column: &steps::KeyColumn, collation: Oid, equality: bool, env: &CatalogEnv) -> bool {
    if same_collation(&column.item, collation) {
        return true;
    }
    let collation = if collation == 0 { DEFAULT_COLLATION } else { collation };
    column.byte_placed && equality && env.collation_info(collation).is_some_and(|c| c.deterministic)
}

/// Values and support functions while planning.
struct Constants<'a, 'c> {
    ctx: &'a PlanContext<'c>,
    /// A function could not be called.
    unknown: bool,
}

/// Leave out of every `Append` below `node` the children that its start steps rule out.
pub fn prune_at_start(env: &CatalogEnv, node: &mut PlanNode, calls: &mut dyn PruneCalls) -> Result<()> {
    if let NodeKind::Append(a) = &mut node.kind
        && let Some(tree) = a.prune.as_mut().filter(|p| p.any_steps(true)) {
            let mut kept = BTreeSet::new();
            tree.matching(env, true, calls, &mut kept)?;
            if calls.left_unknown() {
                tree.keep_undecided(&kept);
            } else {
                tree.keep(&kept);
            }
            a.removed += a.children.len() - kept.len();
            let mut i = 0;
            a.children.retain(|_| {
                i += 1;
                kept.contains(&(i - 1))
            });
        }
    for child in node.children_mut() {
        prune_at_start(env, child, calls)?;
    }
    Ok(())
}

/// Values for EXPLAIN of a generic plan: the parameters are known, functions are not called.
pub(crate) struct Parameters<'a, 'c> {
    pub ctx: &'a PlanContext<'c>,
    pub values: &'a [Datum],
    /// A value was not known: a stable function is not called while planning.
    pub unknown: bool,
}

impl PruneCalls for Parameters<'_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        let known = e.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Param(n) = x.kind
                && let Some(v) = (n as usize).checked_sub(1).and_then(|i| self.values.get(i)) {
                    return Ok(BoundExpr::constant(v.clone(), x.ty).collated(x.collation));
                }
            simplify_node(self.ctx, x)
        })?;
        // Not constant when a function that is not folded (a stable one) takes it: left to the executor.
        let value = strip(&known).as_const().cloned();
        self.unknown |= value.is_none();
        Ok(value)
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        let mut constants = Constants { ctx: self.ctx, unknown: false };
        let value = constants.call(proc, collation, args, result)?;
        self.unknown |= constants.unknown;
        Ok(value)
    }

    fn left_unknown(&self) -> bool {
        self.unknown
    }
}

/// The call of support function `proc` with these values.
pub fn support_call(env: &CatalogEnv, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> BoundExpr {
    let args = args.into_iter().map(|(d, ty)| BoundExpr::constant(d, ty)).collect();
    let function = env.snapshot().function(proc);
    let call = FuncCallExpr {
        func: proc,
        name: function.map(|f| f.name.clone()).unwrap_or_default(),
        args,
        variadic: false,
        retset: false,
        volatility: function.map_or(Volatility::Immutable, |f| f.volatility.to_types()),
        strict: function.is_none_or(|f| f.strict),
        is_cast_call: false,
        sql_extract: false,
        sql_normalize: false,
        input_collation: collation,
        packed_arg: false,
        identity_next: false,
        sql_at_time_zone: false,
        sql_at_local: false, written_args: None,
    };
    BoundExpr::new(ExprKind::FuncCall(Box::new(call)), result)
}

impl PruneCalls for Constants<'_, '_> {
    fn value(&mut self, e: &BoundExpr) -> Result<Option<Datum>> {
        strip(e).as_const().cloned().map(Some).ok_or_else(|| PgError::internal("a value to prune partitions with is not constant"))
    }

    fn call(&mut self, proc: Oid, collation: Oid, args: [(Datum, TypeId); 2], result: TypeId) -> Result<Option<Datum>> {
        let value = if proc < FIRST_NORMAL_OID {
            let args: Vec<BoundExpr> = args.into_iter().map(|(d, ty)| BoundExpr::constant(d, ty)).collect();
            fold_call(self.ctx, proc, collation, &args, result)?
        } else {
            simplify_node(self.ctx, support_call(self.ctx.env, proc, collation, args, result))?.as_const().cloned()
        };
        if value.is_none() {
            self.unknown = true;
        }
        Ok(value)
    }
}
