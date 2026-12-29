//! Member planning, run-time pruning trees, and parent-layout projection for [`super`].
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use crate::index;
use crate::logical::{LogicalPlan, LogicalScan, ScanReads};
use crate::narrow;
use crate::partprune::{PartitionBounds, PruneMember, PruneTree};
use crate::plan::{ChangedMember, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, TableRef};
use crate::planner::rowid_slot;
use crate::prune;
use crate::wanted::Wanted;

use super::{member_rowid, member_scan, Member, Translation, Whole};

/// The run-time pruning of the `Append` over the members `tree` of a partitioned table, if there is something to do.
pub(crate) fn prune_tree_of(st: &mut PlannerState, rt: u32, parent: &TableRef, quals: &[BoundExpr], tree: &[Member]) -> Result<Option<Box<PruneTree>>> {
    let snap = st.ctx.env.snapshot().clone();
    let Some(rel) = snap.relation(parent.oid).filter(|r| snap.is_partitioned(r.oid)) else { return Ok(None) };
    let bounds = st.partition_bounds(rel)?;
    // PG `setrefs.c:1783-1788`: `initial_pruning_steps` and `exec_pruning_steps` use `num_exec = 1`.
    let mut prune_quals = quals.to_vec();
    let resolved_alts = resolve_alt_subplans_with_exec(st, None, 1.0, &mut prune_quals)?;
    let mut run = prune::run_time(st, rel, rt, &bounds, &prune_quals)?.unwrap_or_default();
    if run.scan.is_empty() && !resolved_alts.is_empty() {
        run.scan = correlated_alt_prune_steps(st, rel, rt, &bounds, &prune_quals, &resolved_alts);
    }
    let tree = prune_level(st, &snap, rel, run, tree, &mut 0)?;
    Ok((tree.any_steps(true) || tree.any_steps(false)).then(|| Box::new(tree)))
}

/// Build single-column range/list exec-pruning steps for correlated `EXISTS` subplans resolved
/// from `PlannerState::alt_subplans` (since `prune::Builder::usable` skips `!sp.args.is_empty()`).
fn correlated_alt_prune_steps(
    st: &PlannerState,
    rel: &Relation,
    rt: u32,
    bounds: &PartitionBounds,
    quals: &[BoundExpr],
    resolved_alt_ids: &[u32],
) -> Vec<crate::partprune::PruneStep> {
    if !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Vec::new();
    }
    let Some(key) = &rel.partition_key else { return Vec::new() };
    if key.columns.len() != 1 || (key.strategy != b'r' && key.strategy != b'l') {
        return Vec::new();
    }
    let attnum = key.columns[0];
    if attnum <= 0 {
        return Vec::new();
    }
    let env = st.ctx.env;
    let Some(item) = pgarbor_catalog::partition::key_items(env, rel).into_iter().next() else {
        return Vec::new();
    };
    let placed = pgarbor_catalog::partition::placement_collation(env, rel, item.collation);
    let family = pgarbor_catalog::index_am::opclass_family(env, item.opclass).unwrap_or(0);
    let ops = env.family_operators(family);
    let mut steps = Vec::new();
    for q in quals {
        let ExprKind::Op(op) = &q.kind else { continue };
        if !op.op.strict || op.args.len() != 2 {
            continue;
        }
        fn strip(mut e: &BoundExpr) -> &BoundExpr {
            loop {
                e = match &e.kind {
                    ExprKind::Cast(c) if c.plan.is_noop() => &c.arg,
                    ExprKind::Collate(c) => &c.arg,
                    _ => return e,
                };
            }
        }
        let is_key = |e: &BoundExpr| matches!(&strip(e).kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum);
        let (op_oid, rhs) = if is_key(&op.args[0]) && !is_key(&op.args[1]) {
            (op.op.op, &op.args[1])
        } else if is_key(&op.args[1]) && !is_key(&op.args[0]) {
            let comm = env.operator_info(op.op.op).map_or(0, |info| info.commutator);
            if comm == 0 {
                continue;
            }
            (comm, &op.args[0])
        } else {
            continue;
        };
        let Some(entry) = ops.iter().find(|o| o.operator == op_oid && o.purpose == b's') else {
            continue;
        };
        if placed != 0 && op.op.collation != 0 && op.op.collation != placed {
            continue;
        }
        let has_alt = rhs.any(&mut |x| {
            matches!(&x.kind, ExprKind::SubPlan(sp) if sp.test.is_none() && !sp.args.is_empty() && resolved_alt_ids.contains(&sp.plan_id))
        });
        let bad = rhs.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => c.levels_up == 0 && c.rt_index == rt,
            ExprKind::InputRef(_) | ExprKind::SubLink(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::Grouping(_) => true,
            _ => false,
        });
        if !has_alt || bad || rhs.is_volatile_around_sublinks() {
            continue;
        }
        steps.push(crate::partprune::PruneStep::Compare {
            strategy: Some(entry.strategy),
            values: vec![crate::partprune::PruneValue { expr: rhs.clone(), proc: 0 }],
            nulls: Vec::new(),
        });
    }
    steps
}

fn prune_level(
    st: &mut PlannerState,
    snap: &CatalogSnapshot,
    rel: &Relation,
    run: prune::RunTimeSteps,
    members: &[Member],
    next: &mut usize,
) -> Result<PruneTree> {
    let bounds = std::sync::Arc::new(PartitionBounds::clone(&*st.partition_bounds(rel)?));
    let mut out = Vec::with_capacity(members.len());
    for member in members {
        let below = snap.relation(member.table).filter(|r| snap.is_partitioned(r.oid));
        let node = match below {
            Some(child) => PruneMember::Below(Box::new(prune_level(st, snap, child, member.run.clone(), &member.parts, next)?)),
            // In the order of [`Member::leaves`].
            None => {
                *next += 1;
                PruneMember::Child(*next - 1)
            }
        };
        out.push((member.place, node));
    }
    Ok(PruneTree { bounds, start: run.start, scan: run.scan, members: out })
}

/// What the scan of a tree gives: the columns of `lp`, and the identity of each row if that is asked for.
pub(crate) fn layout(lp: &LogicalPlan, scan: &LogicalScan) -> (Vec<BoundExpr>, Vec<OutCol>) {
    let (mut vars, mut out) = (lp.vars.clone(), lp.out.clone());
    if scan.with_rowid {
        let (var, col) = rowid_slot(scan.rt_index);
        vars.push(var);
        out.push(col);
    }
    (vars, out)
}

/// The members `tree` of the table `parent` with the conditions `extra` too, which are in the terms of that table and are
/// not known before the statement runs.
pub(crate) fn with_conditions(st: &mut PlannerState, tree: &[Member], extra: &[BoundExpr]) -> Result<Vec<Member>> {
    pgarbor_common::stack::check()?;
    let mut out = Vec::with_capacity(tree.len());
    for m in tree {
        let mut member = m.clone();
        let own = m.from_parent.all(extra)?;
        member.quals.extend(own.iter().cloned());
        if !m.parts.is_empty() {
            member.parts = with_conditions(st, &m.parts, &own)?;
            let snap = st.ctx.env.snapshot().clone();
            if let Some(rel) = snap.relation(m.table) {
                let bounds = st.partition_bounds(rel)?;
                member.run = prune::run_time(st, rel, m.rt, &bounds, &member.quals)?.unwrap_or_default();
            }
        }
        out.push(member);
    }
    Ok(out)
}

/// The scan of one member, projected to the columns of the table the query names.
pub(super) fn plan_member(st: &mut PlannerState, whole: &Whole, member: &Member, wanted: Wanted) -> Result<PlanNode> {
    let node = member_node(st, whole, member, wanted)?;
    in_parent_layout(st, node, whole, &member.columns, member.table, &[])
}

/// The scan of one member of the table `whole`, with the member's own columns.
pub(crate) fn member_node(st: &mut PlannerState, whole: &Whole, member: &Member, wanted: Wanted) -> Result<PlanNode> {
    let (lp, scan, parent) = whole;
    let snap = st.ctx.env.snapshot().clone();
    let mrel = snap.relation(member.table).ok_or_else(|| PgError::internal(format!("could not open relation with OID {}", member.table)))?;
    let mut mscan = member_scan(st, scan, parent, member)?;
    resolve_alt_subplans(st, member, &mut mscan)?;
    let (width, shown) = shown_columns(lp, scan);
    let mut node = index::choose_scan(st, &mscan, &wanted)?;
    // Mirror PG 18.7 `setrefs.c:1385` / `676`: resolve `indexqual` with `num_exec = 1` while
    // leaving `bounds` (the executable counterpart of `recheckqual` / `indexqualorig`) resolved
    // with `rel_rows` (`NUM_EXEC_QUAL`).
    if let NodeKind::IndexScan(idx_scan) = &mut node.kind && !idx_scan.index_cond.is_empty() {
        resolve_alt_subplans_with_exec(st, Some(&member.columns), 1.0, &mut idx_scan.index_cond)?;
    }
    narrow::set_scan_width(st, &mut node, member.table, &mscan)?;
    let ty = |c: &pgarbor_catalog::model::Column| if c.dropped { TypeId::of(0) } else { c.type_id };
    node.vars = mrel.columns.iter().map(|c| BoundExpr::column(0, member.rt, c.attnum, ty(c))).collect();
    node.out = mrel.columns.iter().map(|c| OutCol { name: c.name.clone(), ty: ty(c) }).collect();
    index::mark_unread(&mut node, member.rt);
    if scan.with_rowid {
        let (rowid, rowid_col) = rowid_slot(member.rt);
        node.vars.push(rowid);
        node.out.push(rowid_col);
    }
    node.vars.extend(member.columns.all(&lp.vars[width..shown])?);
    node.out.extend_from_slice(&lp.out[width..shown]);
    Ok(node)
}

/// Re-evaluate deferred `EXISTS` vs hashed `ANY` alternatives (`PlannerState::alt_subplans`)
/// using this child partition's row count (PG `setrefs.c` `fix_alternative_subplan`, `subselect:1138`).
fn resolve_alt_subplans(st: &mut PlannerState, member: &Member, mscan: &mut LogicalScan) -> Result<()> {
    if st.alt_subplans.is_empty() || mscan.quals.is_empty() {
        return Ok(());
    }
    let has_alt = mscan.quals.iter().any(|q| {
        q.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if st.alt_subplans.contains_key(&sp.plan_id)))
    });
    if !has_alt {
        return Ok(());
    }
    let rel_rows = crate::relstats::RelEstimate::of(st, member.table)?
        .map_or(st.ctx.options.default_table_rows, |r| r.rows(&[]))
        .max(1.0);
    resolve_alt_subplans_with_exec(st, Some(&member.columns), rel_rows, &mut mscan.quals)?;
    Ok(())
}

/// Re-evaluate deferred `EXISTS` vs hashed `ANY` alternatives (`PlannerState::alt_subplans`) in
/// `exprs` for an estimated `num_exec` executions, returning the `plan_id`s of resolved `EXISTS`
/// subplans.
fn resolve_alt_subplans_with_exec(
    st: &mut PlannerState,
    translate: Option<&Translation>,
    num_exec: f64,
    exprs: &mut [BoundExpr],
) -> Result<Vec<u32>> {
    if st.alt_subplans.is_empty() || exprs.is_empty() {
        return Ok(Vec::new());
    }
    let has_alt = exprs.iter().any(|q| {
        q.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if st.alt_subplans.contains_key(&sp.plan_id)))
    });
    if !has_alt {
        return Ok(Vec::new());
    }
    let mut resolved = Vec::new();
    for q in exprs {
        let taken = std::mem::replace(q, BoundExpr::bool_const(false));
        *q = taken.transform(&mut |e| {
            let ExprKind::SubPlan(sp) = &e.kind else { return Ok(e) };
            let hash_id = sp.plan_id;
            let Some(alt) = st.alt_subplans.get(&hash_id) else { return Ok(e) };
            let exists_total = num_exec * alt.exists_per_probe;
            let hash_total = alt.hash_build + num_exec * alt.hash_per_probe;
            if hash_total < exists_total {
                return Ok(e);
            }
            let (exists_id, raw_args) = {
                let alt_mut = match st.alt_subplans.get_mut(&hash_id) {
                    Some(a) => a,
                    None => return Ok(e),
                };
                let id = match alt_mut.assigned_exists_id {
                    Some(id) => id,
                    None => {
                        let id = st.subplans.len() as u32;
                        let mut def = alt_mut.exists_def.clone();
                        def.id = id;
                        st.subplans.push(def);
                        alt_mut.assigned_exists_id = Some(id);
                        id
                    }
                };
                (id, alt_mut.exists_args.clone())
            };
            if !resolved.contains(&exists_id) {
                resolved.push(exists_id);
            }
            let args = match translate {
                Some(cols) => cols.all(&raw_args)?,
                None => raw_args,
            };
            let exists_ref = pgarbor_sql::ir::SubPlanRef {
                plan_id: exists_id,
                kind: pgarbor_sql::ir::SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args,
                use_hash: false,
                unknown_eq_false: false,
            };
            Ok(BoundExpr { collation: e.collation, ..BoundExpr::new(ExprKind::SubPlan(Box::new(exists_ref)), e.ty) })
        })?;
    }
    Ok(resolved)
}

/// How many of the columns of `lp`, the scan `scan`, are those of the table, and how many are there with system columns.
fn shown_columns(lp: &LogicalPlan, scan: &LogicalScan) -> (usize, usize) {
    let shown = lp.vars.len() - usize::from(shows_identity(lp));
    (shown.saturating_sub(scan.system.len()), shown)
}

fn shows_identity(lp: &LogicalPlan) -> bool {
    lp.vars.last().is_some_and(|e| matches!(&e.kind, ExprKind::Column(c) if c.attnum == -6))
}

/// `node`, rows of `table` with their own columns, which `columns` leads to, with the columns of the table `whole` above it
/// and then the columns `more`.
pub(crate) fn in_parent_layout(st: &mut PlannerState, node: PlanNode, whole: &Whole, columns: &Translation, table: Oid, more: &[(BoundExpr, OutCol)]) -> Result<PlanNode> {
    let (lp, scan, parent) = whole;
    let (width, shown) = shown_columns(lp, scan);
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(lp.vars.len() + 1);
    for (i, v) in lp.vars[..width].iter().enumerate() {
        match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && c.attnum > 0 => exprs.push(columns.apply(v.clone())?),
            _ => exprs.push(BoundExpr::null(lp.out.get(i).map(|o| o.ty).unwrap_or(v.ty))),
        }
    }
    index::name_unread(&mut exprs, &node.vars);
    exprs.extend(columns.all(&lp.vars[width..shown])?);
    if shows_identity(lp) {
        exprs.push(BoundExpr::constant(Datum::Oid(table), TypeId::OID));
    }
    if scan.with_rowid {
        let (rowid, _) = rowid_slot(columns.entry());
        exprs.push(if table == parent.oid { rowid } else { member_rowid(table, rowid) });
    }
    let (mut vars, mut out) = layout(lp, scan);
    for (var, col) in more {
        exprs.push(var.clone());
        vars.push(var.clone());
        out.push(col.clone());
    }
    let est = node.est;
    let mut projected = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out);
    projected.vars = vars;
    projected.est = est;
    Ok(projected)
}

/// A node without rows in place of one with these columns.
pub(crate) fn no_rows(st: &PlannerState, vars: Vec<BoundExpr>, out: Vec<OutCol>) -> PlanNode {
    let exprs: Vec<BoundExpr> = out.iter().map(|c| BoundExpr::null(c.ty)).collect();
    let mut node = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned: Vec::new() }), out);
    node.vars = vars;
    node.est.rows = 0.0;
    node
}

/// The tables that a statement with the range entry `target` as its target changes, with their range entries, as `input`
/// reads them.
pub(crate) fn changed_members(st: &PlannerState, input: &PlanNode, target: u32, out: &mut Vec<ChangedMember>) {
    members_at(st, input, (input.level, target), out);
}

/// Range entries are numbered for each query level: a sub-query's entry can have the number of the target.
fn members_at(st: &PlannerState, input: &PlanNode, (level, target): (u32, u32), out: &mut Vec<ChangedMember>) {
    if let Some((table, rt)) = crate::explain_names::scanned_table(input) {
        let below = |mut rt: u32| loop {
            match st.append_rels.get(&(input.level, rt)) {
                Some(rel) if rel.parent == target => break true,
                Some(rel) => rt = rel.parent,
                None => break false,
            }
        };
        if input.level == level && below(rt) && !out.iter().any(|m| m.rt == rt) {
            out.push(ChangedMember { rt, table: table.clone() });
        }
    }
    input.children().into_iter().for_each(|child| members_at(st, child, (level, target), out));
}

/// What a query that reads `reads` of the parent reads of a member.
pub(super) fn member_reads(reads: &ScanReads, columns: &Translation) -> Result<ScanReads> {
    let of_member = |attnums: &[i16]| -> Vec<i16> {
        let mut out: Vec<i16> = attnums
            .iter()
            .filter_map(|&a| match usize::try_from(a - 1) {
                Ok(i) => columns.map.get(i).copied().flatten(),
                Err(_) => Some(a),
            })
            .collect();
        out.sort_unstable();
        out
    };
    Ok(ScanReads {
        columns: of_member(&reads.columns),
        only_tested: of_member(&reads.only_tested),
        above: of_member(&reads.above),
        tested_by: columns.all(&reads.tested_by)?,
    })
}
