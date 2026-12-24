//! A superuser's `UPDATE` of a system catalog (PG: ordinary heap DML on the catalog). Only
//! `pg_collation.collversion` can be changed: the rows are catalog objects, so the change goes through
//! the catalog transaction. Every other write to `pg_collation` is 0A000.

use std::collections::{HashSet, VecDeque};

use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{ModifyOp, ModifyTableNode};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::runtime::{Executor, Row, RowSource};
use crate::modify::{push_version, returning_input};

struct CatalogUpdateOp {
    input: Box<dyn RowSource>,
    /// `collversion`: its position in the row and the new value over the input row.
    column: usize,
    value: BoundExpr,
    table: pgarbor_common::Oid,
    ncols: usize,
    returning: Vec<BoundExpr>,
    returning_extra_from: Option<usize>,
    returning_versions: bool,
    started: bool,
    affected: u64,
    queue: VecDeque<Row>,
}

/// Check the privilege and the shape of a write to `pg_collation` and build its operator.
pub(crate) fn build(n: &ModifyTableNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    // PG `pg_class_aclmask`: only a superuser may write a system catalog, whatever was granted.
    let env = &b.cx.se.env;
    let user = n.target.table.check_as.unwrap_or_else(|| env.current_user());
    if !pgarbor_catalog::acl::RoleGraph::build(env.snapshot(), env.database())?.is_superuser(user) {
        return Err(pgarbor_catalog::errors::permission_denied_for("table", &n.target.table.name));
    }
    let unsupported = || PgError::unimplemented("CAT-35", "writing pg_collation other than UPDATE of collversion");
    let (ModifyOp::Update, Some(update)) = (n.op, n.update.as_ref()) else { return Err(unsupported()) };
    let column = n.target.meta.columns.iter().position(|c| c.name == "collversion");
    let (Some(column), [(attnum, value)]) = (column, update.assignments.as_slice()) else { return Err(unsupported()) };
    if n.target.meta.columns.get(column).map(|c| c.attnum) != Some(*attnum) {
        return Err(unsupported());
    }
    // PG `ExecutorStart`: a plan that only EXPLAIN reads writes nothing.
    if !b.cx.se.options.explain_only {
        b.cx.txn.check_writable("UPDATE")?;
    }
    Ok(Box::new(CatalogUpdateOp {
        input: b.child(&n.input)?,
        column,
        value: value.clone(),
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
            let Some(Datum::Oid(oid)) = input.first() else {
                return Err(PgError::internal("pg_collation row without an OID"));
            };
            let oid = *oid;
            if !seen.insert(oid) {
                continue;
            }
            let value = crate::eval::eval_exprs(ex, std::slice::from_ref(&self.value), &input)?;
            let version = match value.into_iter().next() {
                Some(Datum::Text(s)) => Some(s.to_string()),
                Some(Datum::Null) => None,
                _ => return Err(PgError::internal("collversion value is not text")),
            };
            changes.push((oid, version, input));
        }
        let (applied, _) = crate::ddl_driver::run_ddl(ex.cx, |ddl| {
            changes.iter().map(|(oid, version, _)| ddl.set_collation_version(*oid, version.clone())).collect::<Result<Vec<_>>>()
        })?;
        for ((_, version, input), _) in changes.into_iter().zip(applied).filter(|(_, applied)| *applied) {
            self.affected += 1;
            ex.cx.stmt.rows_modified += 1;
            if self.returning.is_empty() {
                continue;
            }
            let old = input.get(..self.ncols).ok_or_else(|| PgError::internal("pg_collation row is too narrow"))?;
            let mut new = old.to_vec();
            if let Some(slot) = new.get_mut(self.column) {
                *slot = version.map_or(Datum::Null, |v| Datum::Text(v.as_str().into()));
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
