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
        match self {
            Fired::Trigger(oid) => snap.trigger(oid).map(|t| t.name.clone()).unwrap_or_default(),
            Fired::FkAction { fk, .. } => format!("RI_ConstraintTrigger_a_{fk}"),
            Fired::FkCheck { fk, .. } => format!("RI_ConstraintTrigger_c_{fk}"),
            Fired::Unique(constraint) => {
                let primary = snap.constraint(constraint).is_some_and(|c| c.kind == ConstraintKind::PrimaryKey);
                format!("{}_ConstraintTrigger_{constraint}", if primary { "PK" } else { "Unique" })
            }
        }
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

    /// The trigger for UPDATE is the younger one of two with the same name here.
    fn is_update(self) -> bool {
        matches!(self, Fired::FkAction { update: true, .. } | Fired::FkCheck { update: true, .. })
    }
}

#[derive(Debug)]
struct Calls {
    table: Oid,
    trigger: Fired,
    calls: u64,
    time: Duration,
}

/// The triggers one query has fired.
#[derive(Debug, Default)]
pub(crate) struct TriggerStats {
    calls: Vec<Calls>,
    /// The partitions its rows were routed to.
    routed: Vec<Oid>,
}

impl TriggerStats {
    pub(crate) fn count(&mut self, table: Oid, trigger: Fired, time: Duration) {
        match self.calls.iter_mut().find(|c| c.table == table && c.trigger == trigger) {
            Some(found) => {
                found.calls += 1;
                found.time += time;
            }
            None => self.calls.push(Calls { table, trigger, calls: 1, time }),
        }
    }

    pub(crate) fn routed_to(&mut self, table: Oid) {
        if !self.routed.contains(&table) {
            self.routed.push(table);
        }
    }

    /// The triggers that were called: those of the tables `plan` changes, then of the partitions rows were routed to,
    /// then of the tables referential actions changed.
    pub(crate) fn report(&self, snap: &CatalogSnapshot, plan: &Plan) -> TriggerReport {
        let mut tables = changed_tables(snap, plan);
        for table in self.routed.iter().copied().chain(self.calls.iter().map(|c| c.table)) {
            if !tables.contains(&table) {
                tables.push(table);
            }
        }
        let name_tables = tables.len() > 1;
        let mut triggers = Vec::new();
        for (_, table) in tables.iter().enumerate().filter(|(i, t)| !tables[..*i].contains(t)) {
            let Some(relation) = snap.relation(*table) else { continue };
            let mut calls: Vec<(String, &Calls)> =
                self.calls.iter().filter(|c| c.table == *table).map(|c| (c.trigger.name(snap), c)).collect();
            calls.sort_by(|(a, x), (b, y)| a.cmp(b).then(x.trigger.is_update().cmp(&y.trigger.is_update())));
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

/// The result tables of the plan as PostgreSQL opens them: data-modifying CTEs first. A table two of them change is
/// there twice.
fn changed_tables(snap: &CatalogSnapshot, plan: &Plan) -> Vec<Oid> {
    let bodies = plan.ctes.iter().filter_map(|c| match &c.body {
        CteBodyPlan::Modify(node) => modify_node(node),
        CteBodyPlan::Query(_) | CteBodyPlan::Recursive { .. } => None,
    });
    let mut tables = Vec::new();
    for node in bodies.chain(modify_node(&plan.root)) {
        let target = node.target.table.oid;
        if node.op == ModifyOp::Insert {
            tables.push(target);
        } else {
            add_tree(snap, target, &mut tables);
        }
    }
    tables
}

fn modify_node(node: &PlanNode) -> Option<&ModifyTableNode> {
    match &node.kind {
        NodeKind::ModifyTable(n) => Some(n),
        _ => None,
    }
}

/// `table` and the tables below it whose rows an UPDATE or DELETE of it reaches, in the order they are planned.
fn add_tree(snap: &CatalogSnapshot, table: Oid, out: &mut Vec<Oid>) {
    if snap.relation(table).is_some_and(|r| r.partition_key.is_none()) {
        out.extend(snap.inheritance_tree(table));
        return;
    }
    out.push(table);
    for child in snap.ordered_children(table) {
        add_tree(snap, child, out);
    }
}
