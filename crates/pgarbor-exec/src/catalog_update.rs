//! Writes to system catalogs (PG: ordinary heap DML on the catalog, for a superuser only). Catalog rows
//! are made from catalog objects, so a change goes through the catalog transaction, which says which columns
//! and catalogs can be written (`ddl/catalog_dml.rs`). Every other write by a superuser is 0A000.

use std::collections::{HashSet, VecDeque};

use pgarbor_catalog::ddl::catalog_dml::{can_delete, can_insert, can_update, RowWrite};
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{MergePlanActionKind, ModifyOp, ModifyTableNode, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, MergeMatchKind};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::runtime::{Executor, Row, RowSource};
use crate::modify::{push_version, returning_input};

struct CatalogUpdateOp {
    input: Box<dyn RowSource>,
    op: Op,
    /// MERGE: the input slot that is NULL for a row without a source, and the input slots of the columns of
    /// the target's row.
    merge: Option<(usize, Vec<usize>)>,
    table: Oid,
    ncols: usize,
    returning: Vec<BoundExpr>,
    returning_extra_from: Option<usize>,
    returning_versions: bool,
    started: bool,
    affected: u64,
    queue: VecDeque<Row>,
}

enum Op {
    /// The places in the row of the values of the input.
    Insert(Vec<usize>),
    /// The UPDATE or DELETE, or each `WHEN MATCHED` clause of a MERGE: the first whose condition holds applies.
    Change(Vec<Arm>),
}

/// What happens to a matched row.
struct Arm {
    condition: Option<BoundExpr>,
    action: Action,
}

enum Action {
    Nothing,
    Delete,
    /// The columns that change, by position in the row, and their new values over the input row.
    Update(Vec<usize>, Vec<BoundExpr>),
}

/// One row to write.
struct Change {
    old: Option<Vec<Datum>>,
    new: Option<Vec<Datum>>,
    assigned: Vec<usize>,
    input: Row,
}

/// Check the privilege and the shape of a write to a system catalog or TOAST table and build its operator.
pub(crate) fn build(n: &ModifyTableNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    // PG `pg_class_aclmask`: only a superuser may write a system catalog, whatever was granted.
    let env = &b.cx.se.env;
    let table = &n.target.table;
    let user = table.check_as.unwrap_or_else(|| env.current_user());
    if !pgarbor_catalog::acl::RoleGraph::build(env.snapshot(), env.database())?.is_superuser(user) {
        return Err(pgarbor_catalog::errors::permission_denied_for("table", &table.name));
    }
    if env.snapshot().relation(table.oid).is_some_and(|r| r.kind == RelKind::Toast) {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot change TOAST relation \"{}\"", table.name)));
    }
    let catalog = table.oid;
    let unsupported = |what: &str| PgError::unimplemented("CAT-35", format!("{what} system catalog \"{}\"", table.name));
    let place = |attnum: i16| n.target.meta.columns.iter().position(|c| c.attnum == attnum);
    let update = |update: &UpdateSpec| -> Result<Action> {
        let (mut columns, mut values) = (Vec::new(), Vec::new());
        for (attnum, value) in &update.assignments {
            let slot = place(*attnum);
            let name = slot.and_then(|i| n.target.meta.columns.get(i)).map_or("", |c| c.name.as_str());
            let Some(slot) = slot.filter(|_| can_update(catalog, name)) else {
                return Err(unsupported(&format!("updating column \"{name}\" of")));
            };
            columns.push(slot);
            values.push(value.clone());
        }
        Ok(Action::Update(columns, values))
    };
    let delete = || match can_delete(catalog) {
        true => Ok(Action::Delete),
        false => Err(unsupported("deleting from")),
    };
    let (op, merge) = match (n.op, n.update.as_ref(), n.merge.as_ref()) {
        (ModifyOp::Update, Some(spec), _) => (Op::Change(vec![Arm { condition: None, action: update(spec)? }]), None),
        (ModifyOp::Delete, ..) => (Op::Change(vec![Arm { condition: None, action: delete()? }]), None),
        (ModifyOp::Insert, ..) => {
            let spec = n.insert.as_ref().filter(|s| can_insert(catalog) && s.on_conflict.is_none());
            let Some(spec) = spec else { return Err(unsupported("inserting into")) };
            let places = spec.columns.iter().map(|attnum| place(*attnum).ok_or_else(|| unsupported("inserting into")));
            (Op::Insert(places.collect::<Result<_>>()?), None)
        }
        (ModifyOp::Merge, _, Some(spec)) => {
            let mut arms = Vec::new();
            for a in &spec.actions {
                let action = match (&a.kind, a.match_kind) {
                    (MergePlanActionKind::Update(spec), MergeMatchKind::Matched) => update(spec)?,
                    (MergePlanActionKind::Delete, MergeMatchKind::Matched) => delete()?,
                    (MergePlanActionKind::DoNothing, MergeMatchKind::Matched) => Action::Nothing,
                    (MergePlanActionKind::DoNothing, _) => continue,
                    _ => return Err(unsupported("merging into")),
                };
                arms.push(Arm { condition: a.condition.clone(), action });
            }
            let slots = spec.target_slots.iter().map(|s| s.map(|s| s as usize)).collect::<Option<Vec<_>>>();
            let Some(slots) = slots.filter(|_| n.returning_system.is_empty()) else {
                return Err(unsupported("merging into"));
            };
            (Op::Change(arms), Some((spec.source_marker_slot as usize, slots)))
        }
        _ => return Err(unsupported("writing")),
    };
    // PG `ExecutorStart`: a plan that only EXPLAIN reads writes nothing.
    if !b.cx.se.options.explain_only {
        b.cx.txn.check_writable(match n.op {
            ModifyOp::Insert => "INSERT",
            ModifyOp::Update => "UPDATE",
            ModifyOp::Delete => "DELETE",
            ModifyOp::Merge => "MERGE",
        })?;
    }
    Ok(Box::new(CatalogUpdateOp {
        input: b.child(&n.input)?,
        op,
        merge,
        table: n.target.table.oid,
        ncols: n.target.table.ncols as usize,
        returning: n.returning.clone(),
        returning_extra_from: n.returning_extra_from.map(|v| v as usize),
        returning_versions: n.returning_versions,
        started: false,
        affected: 0,
        queue: VecDeque::new(),
    }))
}

impl CatalogUpdateOp {
    /// The row that one input row writes, if it writes one.
    fn change(&self, ex: &mut Executor, input: Row, seen: &mut HashSet<String>) -> Result<Option<Change>> {
        let arms = match &self.op {
            Op::Insert(places) => {
                let mut new = vec![Datum::Null; self.ncols];
                for (place, value) in places.iter().zip(input.iter()) {
                    if let Some(slot) = new.get_mut(*place) {
                        *slot = value.clone();
                    }
                }
                return Ok(Some(Change { old: None, new: Some(new), assigned: Vec::new(), input }));
            }
            Op::Change(arms) => arms,
        };
        let cell = |place: usize| input.get(place).cloned().ok_or_else(|| PgError::internal("catalog row is too narrow"));
        let old: Vec<Datum> = match &self.merge {
            // A source row without a target row, or the other way round, is not matched.
            Some((source, slots))
                if input.get(*source).is_none_or(Datum::is_null)
                    || slots.first().and_then(|s| input.get(*s)).is_none_or(Datum::is_null) =>
            {
                return Ok(None)
            }
            Some((_, slots)) => slots.iter().map(|s| cell(*s)).collect::<Result<_>>()?,
            None => (0..self.ncols).map(cell).collect::<Result<_>>()?,
        };
        let mut chosen = None;
        for arm in arms {
            if crate::eval::eval_opt_qual(ex, &arm.condition, &input)? {
                chosen = Some(&arm.action);
                break;
            }
        }
        let Some(action @ (Action::Delete | Action::Update(..))) = chosen else { return Ok(None) };
        // The first match of a row wins for an UPDATE; MERGE may not change one twice.
        if !seen.insert(format!("{old:?}")) {
            return match self.merge {
                Some(_) => Err(crate::modify::merge_twice()),
                None => Ok(None),
            };
        }
        let (new, assigned) = match action {
            Action::Update(columns, values) => {
                let values = crate::eval::eval_exprs(ex, values, &input)?;
                let mut new = old.clone();
                for (place, value) in columns.iter().zip(values) {
                    if let Some(slot) = new.get_mut(*place) {
                        *slot = value;
                    }
                }
                (Some(new), columns.clone())
            }
            _ => (None, Vec::new()),
        };
        Ok(Some(Change { old: Some(old), new, assigned, input }))
    }

    fn run(&mut self, ex: &mut Executor) -> Result<()> {
        ex.output_command()?;
        // The whole input is read before anything is written.
        let (mut seen, mut ticks) = (HashSet::new(), 0);
        let mut changes = Vec::new();
        while let Some(input) = self.input.next(ex)? {
            ex.tick(&mut ticks)?;
            changes.extend(self.change(ex, input, &mut seen)?);
        }
        if changes.is_empty() {
            return Ok(());
        }
        let catalog = self.table;
        let (applied, _) = crate::ddl_driver::run_ddl(ex.cx, |ddl| {
            let mut applied = Vec::with_capacity(changes.len());
            for change in &changes {
                let write = match (&change.old, &change.new) {
                    (None, Some(new)) => RowWrite::Insert(new),
                    (Some(old), Some(new)) => RowWrite::Update { old, new, assigned: &change.assigned },
                    (Some(old), None) => RowWrite::Delete(old),
                    (None, None) => return Err(PgError::internal("catalog write without a row")),
                };
                applied.push(ddl.write_catalog_row(catalog, write)?);
            }
            Ok(applied)
        })?;
        for (change, _) in changes.into_iter().zip(applied).filter(|(_, applied)| *applied) {
            self.affected += 1;
            ex.cx.stmt.rows_modified += 1;
            if self.returning.is_empty() {
                continue;
            }
            let Some(shown) = change.new.as_ref().or(change.old.as_ref()) else { continue };
            let mut row = match self.merge {
                // PG `ExecMerge`: the row shown, the old one, the new one, the input row and the action.
                Some(_) => {
                    let nulls = vec![Datum::Null; self.ncols];
                    let action = if change.new.is_some() { "UPDATE" } else { "DELETE" };
                    let mut row = shown.clone();
                    row.extend_from_slice(change.old.as_deref().unwrap_or(&nulls));
                    row.extend_from_slice(change.new.as_deref().unwrap_or(&nulls));
                    row.extend_from_slice(&change.input);
                    row.push(Datum::Text(action.into()));
                    row.push(Datum::Oid(self.table));
                    row.push(if change.new.is_some() { Datum::Oid(self.table) } else { Datum::Null });
                    let out = crate::eval::eval_exprs(ex, &self.returning, &row)?;
                    self.queue.push_back(out);
                    continue;
                }
                None => returning_input(shown.clone(), &change.input, self.returning_extra_from),
            };
            row.push(Datum::Oid(self.table));
            if self.returning_versions {
                push_version(&mut row, change.old.as_deref().map(|r| (r, self.table)), self.ncols);
                push_version(&mut row, change.new.as_deref().map(|r| (r, self.table)), self.ncols);
            }
            let out = crate::eval::eval_exprs(ex, &self.returning, &row)?;
            self.queue.push_back(out);
        }
        Ok(())
    }
}

impl RowSource for CatalogUpdateOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.started {
            self.started = true;
            self.run(ex)?;
        }
        Ok(self.queue.pop_front())
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if self.started {
            return Err(PgError::internal("ModifyTable cannot be rescanned after it has run"));
        }
        Ok(())
    }

    fn affected_rows(&self) -> Option<u64> {
        Some(self.affected)
    }
}
