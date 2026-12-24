//! Writes to system catalogs (PG: ordinary heap DML on the catalog, for a superuser only). Catalog rows
//! are catalog objects, so a change goes through the catalog transaction, and only some columns can be changed:
//! `collversion` of `pg_collation`; `datacl` of `pg_database`; of `pg_class`, for tables and materialized views,
//! `reloptions` and what the planner knows about the size (`relpages`, `reltuples`, `relallvisible`). Every other
//! write by a superuser is 0A000.

use std::collections::{HashSet, VecDeque};

use pgarbor_catalog::builtin::system_rels::relid;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{MergePlanActionKind, ModifyOp, ModifyTableNode, UpdateSpec};
use pgarbor_sql::ir::{BoundExpr, MergeMatchKind};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::runtime::{Executor, Row, RowSource};
use crate::modify::{push_version, returning_input};

struct CatalogUpdateOp {
    input: Box<dyn RowSource>,
    /// The UPDATE, or each `WHEN MATCHED` clause of a MERGE: the first whose condition holds applies.
    arms: Vec<Arm>,
    /// MERGE: the input slot that is NULL for a row without a source, and the slot of the target's OID.
    merge: Option<(usize, usize)>,
    table: Oid,
    ncols: usize,
    returning: Vec<BoundExpr>,
    returning_extra_from: Option<usize>,
    returning_versions: bool,
    started: bool,
    affected: u64,
    queue: VecDeque<Row>,
}

/// What happens to a matched row.
struct Arm {
    condition: Option<BoundExpr>,
    /// The columns that change, by position in the row, and their new values over the input row. Empty
    /// for DO NOTHING.
    columns: Vec<(usize, Column)>,
    values: Vec<BoundExpr>,
}

/// A row of a catalog: the object's OID, or that of the relation with the number of the attribute.
type RowKey = (Oid, i16);

/// The place of `attnum` in a row of `pg_attribute`.
const ATTNUM: usize = 4;

/// A column that can be changed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Column {
    CollationVersion,
    DatabaseAcl,
    Options,
    AttributeOptions,
    Pages,
    Tuples,
    AllVisible,
}

impl Column {
    fn of(catalog: Oid, name: &str) -> Option<Column> {
        match (catalog, name) {
            (relid::PG_COLLATION, "collversion") => Some(Column::CollationVersion),
            (relid::PG_DATABASE, "datacl") => Some(Column::DatabaseAcl),
            (relid::PG_CLASS, "reloptions") => Some(Column::Options),
            (relid::PG_ATTRIBUTE, "attoptions") => Some(Column::AttributeOptions),
            (relid::PG_CLASS, "relpages") => Some(Column::Pages),
            (relid::PG_CLASS, "reltuples") => Some(Column::Tuples),
            (relid::PG_CLASS, "relallvisible") => Some(Column::AllVisible),
            _ => None,
        }
    }

    /// Change the row `oid` of the catalog. `false` when it is gone.
    fn set(self, ddl: &mut CatalogTxn, (oid, attnum): RowKey, value: &Datum) -> Result<bool> {
        let unexpected = || PgError::internal(format!("unexpected value {value:?} for a catalog column"));
        // The columns of `pg_class` it can be are NOT NULL, but for the options.
        let not_null = |name: &str| {
            let e = format!("null value in column \"{name}\" of relation \"pg_class\" violates not-null constraint");
            PgError::new(SqlState::NOT_NULL_VIOLATION, e)
        };
        match (self, value) {
            (Column::CollationVersion, Datum::Null) => ddl.set_collation_version(oid, None),
            (Column::CollationVersion, Datum::Text(s)) => ddl.set_collation_version(oid, Some(s.to_string())),
            (Column::DatabaseAcl, value) => ddl.set_database_acl(oid, value),
            (Column::AttributeOptions, Datum::Null) => ddl.replace_column_options(oid, attnum, Vec::new()),
            (Column::Options, Datum::Null) => ddl.replace_relation_options(oid, Vec::new()),
            (Column::Options | Column::AttributeOptions, Datum::Array(a)) => {
                let text = |d: &Datum| if let Datum::Text(s) = d { Ok(s.to_string()) } else { Err(unexpected()) };
                let options = a.items.iter().map(text).collect::<Result<_>>()?;
                match self {
                    Column::AttributeOptions => ddl.replace_column_options(oid, attnum, options),
                    _ => ddl.replace_relation_options(oid, options),
                }
            }
            (Column::Pages, Datum::Int4(n)) => ddl.replace_relation_size(oid, |s| s.pages = *n),
            (Column::Pages, Datum::Null) => Err(not_null("relpages")),
            (Column::Tuples, Datum::Float4(n)) => ddl.replace_relation_size(oid, |s| s.tuples = *n),
            (Column::Tuples, Datum::Null) => Err(not_null("reltuples")),
            (Column::AllVisible, Datum::Int4(n)) => ddl.replace_relation_size(oid, |s| s.all_visible = *n),
            (Column::AllVisible, Datum::Null) => Err(not_null("relallvisible")),
            _ => Err(unexpected()),
        }
    }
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
    let arm = |condition: &Option<BoundExpr>, update: &UpdateSpec| -> Result<Arm> {
        let (mut columns, mut values) = (Vec::new(), Vec::new());
        for (attnum, value) in &update.assignments {
            let slot = n.target.meta.columns.iter().position(|c| c.attnum == *attnum);
            let name = slot.and_then(|i| n.target.meta.columns.get(i)).map_or("", |c| c.name.as_str());
            let (Some(slot), Some(column)) = (slot, Column::of(catalog, name)) else {
                return Err(unsupported(&format!("updating column \"{name}\" of")));
            };
            columns.push((slot, column));
            values.push(value.clone());
        }
        Ok(Arm { condition: condition.clone(), columns, values })
    };
    let (arms, merge) = match (n.op, n.update.as_ref(), n.merge.as_ref()) {
        (ModifyOp::Update, Some(update), _) => (vec![arm(&None, update)?], None),
        (ModifyOp::Insert, ..) => return Err(unsupported("inserting into")),
        (ModifyOp::Delete, ..) => return Err(unsupported("deleting from")),
        (ModifyOp::Merge, _, Some(spec)) if n.returning.is_empty() => {
            let mut arms = Vec::new();
            for action in &spec.actions {
                match (&action.kind, action.match_kind) {
                    (MergePlanActionKind::Update(update), MergeMatchKind::Matched) => {
                        arms.push(arm(&action.condition, update)?);
                    }
                    (MergePlanActionKind::DoNothing, MergeMatchKind::Matched) => {
                        arms.push(Arm { condition: action.condition.clone(), columns: Vec::new(), values: Vec::new() });
                    }
                    (MergePlanActionKind::DoNothing, _) => {}
                    _ => return Err(unsupported("merging into")),
                }
            }
            let Some(Some(oid)) = spec.target_slots.first() else { return Err(unsupported("merging into")) };
            (arms, Some((spec.source_marker_slot as usize, *oid as usize)))
        }
        _ => return Err(unsupported("merging into")),
    };
    // PG `ExecutorStart`: a plan that only EXPLAIN reads writes nothing.
    if !b.cx.se.options.explain_only {
        b.cx.txn.check_writable("UPDATE")?;
    }
    Ok(Box::new(CatalogUpdateOp {
        input: b.child(&n.input)?,
        arms,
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
    fn run(&mut self, ex: &mut Executor) -> Result<()> {
        ex.output_command()?;
        // The whole input is read before anything is written; the first match of a row wins.
        let (mut seen, mut ticks) = (HashSet::new(), 0);
        let mut changes = Vec::new();
        while let Some(input) = self.input.next(ex)? {
            ex.tick(&mut ticks)?;
            let first = self.merge.map_or(0, |(_, slot)| slot);
            let oid = match self.merge {
                // A source row without a target row, or the other way round, is not matched.
                Some((source, _)) if input.get(source).is_none_or(Datum::is_null) => continue,
                Some((_, slot)) if input.get(slot).is_none_or(Datum::is_null) => continue,
                Some((_, slot)) => input.get(slot),
                None => input.first(),
            };
            let Some(&Datum::Oid(oid)) = oid else {
                return Err(PgError::internal("catalog row without an OID"));
            };
            let attnum = match input.get(first + ATTNUM) {
                Some(Datum::Int2(attnum)) if self.table == relid::PG_ATTRIBUTE => *attnum,
                _ => 0,
            };
            let oid = (oid, attnum);
            let mut arm = None;
            for (i, a) in self.arms.iter().enumerate() {
                if crate::eval::eval_opt_qual(ex, &a.condition, &input)? {
                    arm = Some((i, a));
                    break;
                }
            }
            let Some((arm, Arm { values, columns, .. })) = arm else { continue };
            if columns.is_empty() {
                continue;
            }
            // The first match of a row wins for an UPDATE; MERGE may not change one twice.
            if !seen.insert(oid) {
                if self.merge.is_some() {
                    return Err(crate::modify::merge_twice());
                }
                continue;
            }
            let values = crate::eval::eval_exprs(ex, values, &input)?;
            changes.push((oid, arm, values, input));
        }
        let arms = &self.arms;
        let (applied, _) = crate::ddl_driver::run_ddl(ex.cx, |ddl| {
            let mut applied = Vec::with_capacity(changes.len());
            for (oid, arm, values, _) in &changes {
                let mut there = true;
                for ((_, column), value) in arms.iter().nth(*arm).into_iter().flat_map(|a| &a.columns).zip(values) {
                    there &= column.set(ddl, *oid, value)?;
                }
                applied.push(there);
            }
            Ok(applied)
        })?;
        for ((_, arm, values, input), _) in changes.into_iter().zip(applied).filter(|(_, applied)| *applied) {
            self.affected += 1;
            ex.cx.stmt.rows_modified += 1;
            if self.returning.is_empty() {
                continue;
            }
            let old = input.get(..self.ncols).ok_or_else(|| PgError::internal("catalog row is too narrow"))?;
            let mut new = old.to_vec();
            for ((slot, _), value) in self.arms.iter().nth(arm).into_iter().flat_map(|a| &a.columns).zip(values) {
                if let Some(slot) = new.get_mut(*slot) {
                    *slot = value;
                }
            }
            let mut row = returning_input(new.clone(), &input, self.returning_extra_from);
            row.push(Datum::Oid(self.table));
            if self.returning_versions {
                push_version(&mut row, Some((old, self.table)), self.ncols);
                push_version(&mut row, Some((&new, self.table)), self.ncols);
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
