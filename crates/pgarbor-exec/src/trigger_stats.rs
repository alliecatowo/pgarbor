//! Calls and times of the triggers a query fires, for `EXPLAIN ANALYZE` (PG `ExplainPrintTriggers`).
use std::time::Duration;

use pgarbor_catalog::model::ConstraintKind;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::Oid;
use pgarbor_plan::explain_fmt::{TriggerActual, TriggerReport};
use pgarbor_plan::plan::{CteBodyPlan, ModifyOp, ModifyTableNode, NodeKind, Plan, PlanNode};

/// A trigger of PostgreSQL: one of `CREATE TRIGGER`, or one that enforces a constraint. A foreign key has one for
/// each kind of change, and each is counted on its own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Fired {
    Trigger(Oid),
    FkAction { fk: Oid, update: bool },
    FkCheck { fk: Oid, update: bool },
    Unique(Oid),
}

impl Fired {
    /// The name PostgreSQL gives the trigger. The triggers of a table fire and are listed by it.
    pub(crate) fn name(self, snap: &CatalogSnapshot) -> String {
        let internal = |constraint: Oid, nth: usize| snap.constraint(constraint).map(|c| c.trigger_name(nth));
        match self {
            Fired::Trigger(oid) => snap.trigger(oid).map(|t| t.name.clone()),
            Fired::FkAction { fk, update } => internal(fk, usize::from(update)),
            Fired::FkCheck { fk, update } => internal(fk, 2 + usize::from(update)),
            Fired::Unique(constraint) => internal(constraint, 0),
        }
        .unwrap_or_default()
    }

    /// The constraint it enforces, that of `CREATE CONSTRAINT TRIGGER` included.
    fn constraint(self, snap: &CatalogSnapshot) -> Option<String> {
        let oid = match self {
            Fired::Trigger(oid) => snap.trigger(oid)?.constraint,
            Fired::FkAction { fk, .. } | Fired::FkCheck { fk, .. } => fk,
            Fired::Unique(constraint) => constraint,
        };
        snap.constraint(oid).map(|c| c.name.clone())
    }
}

/// Which of the result relations of a table a call belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FiredFor {
    /// The table the running part of the statement names.
    Statement,
    /// The table whose row it is about to change.
    Row,
    /// AFTER triggers run when all parts are done, for the first part that changes the table.
    After,
}

#[derive(Debug)]
struct Calls {
    trigger: Fired,
    calls: u64,
    time: Duration,
}

/// PG `ResultRelInfo`.
#[derive(Debug)]
struct ResultTable {
    table: Oid,
    /// The part of the statement that changes it, by the number its operator has ([`changes`]).
    part: usize,
    /// It is reached through the table above it that the statement names (PG `ri_RootResultRelInfo`).
    below: bool,
    calls: Vec<Calls>,
}

impl ResultTable {
    fn new(table: Oid, part: usize, below: bool) -> ResultTable {
        ResultTable { table, part, below, calls: Vec::new() }
    }
}

/// The triggers one query has fired.
#[derive(Debug, Default)]
pub(crate) struct TriggerStats {
    /// The tables its parts change, in the order PostgreSQL opens them.
    opened: Vec<ResultTable>,
    /// The partitions rows were routed to.
    routed: Vec<ResultTable>,
    /// Tables only AFTER triggers have asked for: those referential actions changed, and those below a named table.
    targets: Vec<ResultTable>,
    /// The part that runs now.
    part: usize,
}

impl TriggerStats {
    pub(crate) fn new(snap: &CatalogSnapshot, plan: &Plan) -> TriggerStats {
        let mut parts: Vec<(usize, &ModifyTableNode)> = changes(plan).enumerate().collect();
        // Data-modifying CTEs are opened before the statement they belong to.
        if modify_node(&plan.root).is_some() {
            parts.rotate_left(1);
        }
        let mut opened = Vec::new();
        for (part, node) in parts {
            let target = node.target.table.oid;
            opened.push(ResultTable::new(target, part, false));
            if node.op == ModifyOp::Insert {
                continue;
            }
            let mut scanned = Vec::new();
            add_scanned(&node.input, &mut scanned);
            let mut tree = result_tables(snap, target);
            tree.retain(|t| *t == target || scanned.contains(t));
            // PostgreSQL knows the children also if `WHERE false` leaves nothing to scan, unless they are partitions.
            let no_scan = scanned.is_empty() && !snap.is_partitioned(target) && !snap.ordered_children(target).is_empty();
            if tree.iter().any(|t| *t != target) || no_scan {
                opened.extend(tree.into_iter().map(|t| ResultTable::new(t, part, true)));
            }
        }
        TriggerStats { opened, ..TriggerStats::default() }
    }

    /// Part `part` of the statement runs from now on. Returns the one that ran.
    pub(crate) fn enter(&mut self, part: usize) -> usize {
        std::mem::replace(&mut self.part, part)
    }

    pub(crate) fn count(&mut self, table: Oid, trigger: Fired, fired_for: FiredFor, time: Duration) {
        let calls = &mut self.result_table(table, fired_for).calls;
        match calls.iter_mut().find(|c| c.trigger == trigger) {
            Some(found) => {
                found.calls += 1;
                found.time += time;
            }
            None => calls.push(Calls { trigger, calls: 1, time }),
        }
    }

    /// The running part sent a row to partition `table`.
    pub(crate) fn routed_to(&mut self, table: Oid) {
        self.result_table(table, FiredFor::Row);
    }

    fn result_table(&mut self, table: Oid, fired_for: FiredFor) -> &mut ResultTable {
        let part = self.part;
        let is_it = |r: &ResultTable| match fired_for {
            FiredFor::Statement => r.part == part && !r.below && r.table == table,
            FiredFor::Row => r.part == part && r.table == table,
            FiredFor::After => !r.below && r.table == table,
        };
        // A table that is also one of the tables below itself comes after itself there.
        let opened = match fired_for {
            FiredFor::Row => self.opened.iter().rposition(is_it),
            FiredFor::Statement | FiredFor::After => self.opened.iter().position(is_it),
        };
        if let Some(i) = opened {
            return &mut self.opened[i];
        }
        let others = if fired_for == FiredFor::After { &mut self.targets } else { &mut self.routed };
        let i = others.iter().position(is_it).unwrap_or_else(|| {
            others.push(ResultTable::new(table, part, fired_for == FiredFor::Row));
            others.len() - 1
        });
        &mut others[i]
    }

    /// The triggers that were called: those of the tables the plan changes, then of the partitions rows were routed to,
    /// then of the other tables of AFTER triggers.
    pub(crate) fn report(&self, snap: &CatalogSnapshot) -> TriggerReport {
        let name_tables = self.opened.len() > 1 || !self.routed.is_empty() || !self.targets.is_empty();
        let mut triggers = Vec::new();
        for result in self.opened.iter().chain(&self.routed).chain(&self.targets) {
            let Some(relation) = snap.relation(result.table) else { continue };
            let mut calls: Vec<(String, &Calls)> = result.calls.iter().map(|c| (c.trigger.name(snap), c)).collect();
            calls.sort_by(|(a, _), (b, _)| a.cmp(b));
            triggers.extend(calls.into_iter().map(|(name, c)| TriggerActual {
                name,
                constraint: c.trigger.constraint(snap),
                table: relation.name.to_string(),
                calls: c.calls,
                total_ms: c.time.as_secs_f64() * 1000.0,
            }));
        }
        TriggerReport { triggers, name_tables }
    }
}

/// The parts of `plan` that change a table, in the order their operators are built: the statement itself, then its CTEs.
fn changes(plan: &Plan) -> impl Iterator<Item = &ModifyTableNode> {
    let bodies = plan.ctes.iter().filter_map(|c| match &c.body {
        CteBodyPlan::Modify(node) => modify_node(node),
        CteBodyPlan::Query(_) | CteBodyPlan::Recursive { .. } => None,
    });
    modify_node(&plan.root).into_iter().chain(bodies)
}

fn modify_node(node: &PlanNode) -> Option<&ModifyTableNode> {
    match &node.kind {
        NodeKind::ModifyTable(n) => Some(n),
        _ => None,
    }
}

/// The tables that hold the rows of `table`, itself or those below it, in the order they are planned.
fn result_tables(snap: &CatalogSnapshot, table: Oid) -> Vec<Oid> {
    if !snap.is_partitioned(table) {
        return snap.inheritance_tree(table);
    }
    snap.ordered_children(table).into_iter().flat_map(|child| result_tables(snap, child)).collect()
}

/// The tables `node` and its inputs scan. Pruned ones are not there.
pub(crate) fn add_scanned(node: &PlanNode, out: &mut Vec<Oid>) {
    out.extend(match &node.kind {
        NodeKind::SeqScan(n) => Some(n.table.oid),
        NodeKind::IndexScan(n) => Some(n.table.oid),
        NodeKind::BitmapHeapScan(n) => Some(n.table.oid),
        _ => None,
    });
    for child in node.children() {
        add_scanned(child, out);
    }
}
