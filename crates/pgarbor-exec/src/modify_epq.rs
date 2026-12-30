//! EvalPlanQual policy and publication target checks for [`super`].

use pgarbor_common::Result;
use pgarbor_plan::plan::{ConflictPlanAction, MergePlanActionKind, ModifyOp, ModifyTableNode, NodeKind, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use crate::dml_update::{EpqPolicy, MemberQuals};

/// Whether a constant condition shows that `node` produces no row.
fn returns_nothing(node: &PlanNode) -> bool {
    let is_false = |e: &BoundExpr| matches!(e.kind, ExprKind::Const(Datum::Bool(false) | Datum::Null));
    match &node.kind {
        NodeKind::Result(r) => r.one_time_filter.as_ref().is_some_and(is_false),
        NodeKind::Filter(f) => is_false(&f.predicate) || returns_nothing(&f.input),
        NodeKind::Project(p) => returns_nothing(&p.input),
        NodeKind::Append(a) => a.children.iter().all(returns_nothing),
        _ => scan_quals(node).is_some_and(|(_, quals, _)| quals.iter().any(is_false)),
    }
}

/// The tables whose rows `node` reads with their row identity, to change them.
fn target_scans(node: &PlanNode, out: &mut Vec<pgarbor_common::Oid>) {
    if returns_nothing(node) {
        return;
    }
    out.extend(scan_quals(node).map(|(table, ..)| table));
    node.children().into_iter().for_each(|child| target_scans(child, out));
}

/// PG `CheckValidResultRel`: every table the statement may update or delete rows of must be able to
/// replicate the change.
pub(super) fn check_publications(se: &crate::context::SessionEnv, n: &ModifyTableNode) -> Result<()> {
    use pgarbor_catalog::publication_dml::{check_replica_identity, RowChange};
    let mut changes = Vec::new();
    match n.op {
        ModifyOp::Update => changes.push(RowChange::Update),
        ModifyOp::Delete => changes.push(RowChange::Delete),
        ModifyOp::Merge => {
            for action in n.merge.iter().flat_map(|m| &m.actions) {
                match action.kind {
                    MergePlanActionKind::Update(_) => changes.push(RowChange::Update),
                    MergePlanActionKind::Delete => changes.push(RowChange::Delete),
                    MergePlanActionKind::Insert { .. } | MergePlanActionKind::DoNothing => {}
                }
            }
        }
        ModifyOp::Insert => {
            let conflict = n.insert.as_ref().and_then(|i| i.on_conflict.as_ref());
            if conflict.is_some_and(|c| matches!(c.action, ConflictPlanAction::DoUpdate { .. })) {
                changes.push(RowChange::Update);
            }
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let snap = se.env.snapshot();
    // An upsert changes rows of the table it names only: an inheritance child is not a result relation of
    // INSERT (PG `ExecInitModifyTable`). A partitioned target stores nothing itself; each leaf is checked when a
    // row is routed to it (`dml_insert`).
    let mut tables = vec![n.target.table.oid];
    let descend = !matches!(n.op, ModifyOp::Insert);
    let mut next = 0;
    while let Some(&table) = tables.get(next).filter(|_| descend) {
        next += 1;
        let children =
            if snap.is_partitioned(table) { snap.partition_children(table) } else { snap.inheritance_children(table) };
        for child in children {
            if !tables.contains(&child) {
                tables.push(child);
            }
        }
    }
    // An UPDATE or DELETE changes rows of the tables it scans for them: not those left out by ONLY, by pruning or
    // by a constant-false condition.
    if !matches!(n.op, ModifyOp::Insert) {
        let mut scanned = Vec::new();
        target_scans(&n.input, &mut scanned);
        tables.retain(|t| scanned.contains(t));
    }
    for table in tables {
        for &change in &changes {
            check_replica_identity(snap, table, change)?;
        }
    }
    Ok(())
}

/// Derive the EvalPlanQual policy from the ModifyTable input subtree (module docs).
pub fn epq_policy(input: &PlanNode) -> Result<EpqPolicy> {
    // Filters encountered walking down from the top; applied bottom-up below.
    let mut filters: Vec<&BoundExpr> = Vec::new();
    let scan = below_filters(input, &mut filters);
    if let Some((_, quals, _)) = scan_quals(scan) {
        return Ok(EpqPolicy { quals: Some(finish_quals(quals, &filters)), ..EpqPolicy::default() });
    }
    let children = match &scan.kind {
        NodeKind::Append(a) => a.children.as_slice(),
        // The only member that is left.
        NodeKind::Project(_) => std::slice::from_ref(scan),
        _ => &[],
    };
    let members: Vec<_> = children.iter().filter_map(|child| member_quals(child, &filters)).collect();
    Ok(EpqPolicy { members, ..EpqPolicy::default() })
}

fn below_filters<'a>(mut node: &'a PlanNode, filters: &mut Vec<&'a BoundExpr>) -> &'a PlanNode {
    while let NodeKind::Filter(f) = &node.kind {
        filters.push(&f.predicate);
        node = &f.input;
    }
    node
}

/// The table of a scan that returns row ids, its conditions, and the system columns it returns.
fn scan_quals(node: &PlanNode) -> Option<(pgarbor_common::Oid, Vec<BoundExpr>, Vec<i16>)> {
    let (table, with_rowid, mut quals, filter, system) = match &node.kind {
        NodeKind::SeqScan(s) => (s.table.oid, s.with_rowid, s.tid.iter().map(|t| t.cond()).collect(), &s.filter, &s.system),
        NodeKind::BitmapHeapScan(s) => (s.table.oid, s.with_rowid, s.recheck.clone(), &s.filter, &s.system),
        NodeKind::IndexScan(s) => (s.table.oid, s.with_rowid, s.index_cond.clone(), &s.filter, &s.system),
        _ => return None,
    };
    quals.extend(filter.clone());
    with_rowid.then(|| (table, quals, system.clone()))
}

/// The conditions on the rows `child` returns, a scan of one inheritance member whose rows a projection
/// turns into the target's layout. `above`: those on the rows of all members.
fn member_quals(child: &PlanNode, above: &[&BoundExpr]) -> Option<(pgarbor_common::Oid, MemberQuals)> {
    let mut above = above.to_vec();
    let mut own = Vec::new();
    let mut scan = below_filters(child, &mut above);
    if let NodeKind::Project(p) = &scan.kind {
        scan = below_filters(&p.input, &mut own);
    }
    let (table, quals, system) = scan_quals(scan)?;
    Some((table, MemberQuals { scan: finish_quals(quals, &own), system, above: finish_quals(Vec::new(), &above) }))
}

/// Append the filter predicates (collected top-down) to the scan quals, innermost first.
fn finish_quals(mut quals: Vec<BoundExpr>, filters_top_down: &[&BoundExpr]) -> Vec<BoundExpr> {
    for pred in filters_top_down.iter().rev() {
        quals.push((*pred).clone());
    }
    quals
}
