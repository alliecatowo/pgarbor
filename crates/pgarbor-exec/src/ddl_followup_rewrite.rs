//! Table rewrite and composite-column conformance helpers for [`super`].

use pgarbor_catalog::model::common::StoredExpr;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::later::StorageChange;
use pgarbor_sql::binder::target_table::type_default_of;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::range::{range_subtype_of, Range};
use pgarbor_types::record_version;
use pgarbor_types::registry::base_type;
use pgarbor_types::{Datum, TypeEnv};

use crate::analyze::sizes::BuiltIndex;
use crate::constraints;
use crate::context::SessionEnv;
use crate::error;
use crate::eval;
use crate::index_maint;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{self, TableDesc};

use super::{set_slot, slot_index, ColumnRewrite};

/// One rewrite action with its expression already bound.
enum RewriteStep {
    Using { attnum: i16, expr: BoundExpr },
    /// `None` = the column has no default in the new catalog: NULL.
    Default { attnum: i16, expr: Option<BoundExpr> },
    Generated { attnum: i16, expr: BoundExpr },
}

pub(super) fn rewrite_table_in(ex: &mut Executor, table: Oid, rewrites: &[ColumnRewrite]) -> Result<Vec<BuiltIndex>> {
    // Bind every default / generation expression of the NEW catalog once.
    let mut steps: Vec<RewriteStep> = Vec::with_capacity(rewrites.len());
    let mut old_rows: Option<&TableDesc> = None;
    for rw in rewrites {
        match rw {
            ColumnRewrite::OldRows(td) => old_rows = Some(td),
            ColumnRewrite::Using { attnum, expr } => {
                // The USING expression is bound over the table (rt_index 1): make it executable over the old row.
                let expr = tabledesc::columns_to_input_refs(expr.clone())?;
                steps.push(RewriteStep::Using { attnum: *attnum, expr });
            }
            ColumnRewrite::FromDefault { attnum } => {
                let expr = column_expr(ex.se(), table, *attnum)?;
                steps.push(RewriteStep::Default { attnum: *attnum, expr });
            }
            ColumnRewrite::Generated { attnum } => {
                let expr = column_expr(ex.se(), table, *attnum)?.ok_or_else(|| {
                    PgError::internal(format!("generated column {attnum} of relation {table} has no expression"))
                })?;
                steps.push(RewriteStep::Generated { attnum: *attnum, expr });
            }
        }
    }

    // The new indexes are complete, also in place of one that a concurrent build left invalid (PG
    // `reindex_index`).
    let invalid: Vec<Oid> = ex.se().env.snapshot().indexes_of(table).iter().filter(|i| !i.valid).map(|i| i.oid).collect();
    if !invalid.is_empty() {
        crate::ddl_driver::run_ddl(ex.cx, |ddl| invalid.iter().try_for_each(|index| ddl.set_index_valid(*index, true)))?;
    }
    let mut td = tabledesc::build_table_desc(ex.se(), table)?;
    // A rewrite does not validate a NOT VALID not-null constraint: old NULLs stay (PG `ATRewriteTable`).
    let unvalidated: Vec<i16> = ex
        .se()
        .env
        .snapshot()
        .constraints_of(table)
        .iter()
        .filter(|c| c.kind == pgarbor_catalog::ConstraintKind::NotNull && !c.validated)
        .filter_map(|c| c.columns.first().copied())
        .collect();
    for attnum in unvalidated {
        if let Some(c) = td.cols.get_mut(slot_index(attnum)?) {
            c.not_null = false;
        }
    }
    // Preserve the constraint evaluation order used by the executor.
    td.checks.sort_by(|a, b| a.name.cmp(&b.name));
    rowstore::renumber_rows(ex, table, Some(old_rows.unwrap_or(&td)))?;
    let mut cursor = HeapCursor::new(table);
    let mut counter: u32 = 0;
    while let Some((rowid, version, old)) = cursor.next_version(ex, old_rows.unwrap_or(&td), None)? {
        ex.tick(&mut counter)?;
        let mut new_row: Vec<Datum> = td.complete_row(old.clone());
        for step in &steps {
            match step {
                RewriteStep::Using { attnum, expr } => {
                    let v = eval::eval(ex, expr, &old)?;
                    set_slot(&mut new_row, *attnum, v)?;
                }
                RewriteStep::Default { attnum, expr } => {
                    let v = match expr {
                        Some(e) => eval::eval(ex, e, &old)?,
                        None => Datum::Null,
                    };
                    set_slot(&mut new_row, *attnum, v)?;
                }
                RewriteStep::Generated { .. } => {}
            }
        }
        // Generated columns see the rewritten row (computed after all other slots).
        for step in &steps {
            if let RewriteStep::Generated { attnum, expr } = step {
                let v = eval::eval(ex, expr, &new_row)?;
                set_slot(&mut new_row, *attnum, v)?;
            }
        }
        constraints::check_not_null_on_rewrite(ex, &td, &new_row)?;
        // PostgreSQL tablecmds.c (ATRewriteTable) reports CHECK failures on existing rows.
        for check in &td.checks {
            if eval::eval_bool3(ex, &check.expr, &new_row)? == Some(false) {
                return Err(error::check_violated_by_existing(&td.schema, &td.name, &check.name));
            }
        }
        rowstore::rewrite_row(ex, &td, rowid, &version, &new_row)?;
    }
    // The new rows have other sizes: lay them out again.
    rowstore::renumber_rows(ex, table, None)?;

    for relid in std::iter::once(table).chain(td.indexes.iter().chain(&td.unfinished).map(|i| i.oid)) {
        ex.txn().note_storage_change(relid, StorageChange::Emptied);
    }
    index_maint::rebuild_all(ex, &td)
}

/// The change of one composite type's attribute list.
pub(super) struct CompositeShape<'a> {
    pub(super) type_oid: Oid,
    pub(super) old_dropped: &'a [bool],
    pub(super) new_dropped: &'a [bool],
}

impl CompositeShape<'_> {
    /// Move `fields` to the new attribute positions, NULL in dropped and added ones.
    fn apply(&self, mut fields: Vec<Datum>) -> Vec<Datum> {
        let live = self.old_dropped.iter().filter(|d| !**d).count();
        // A value built at run time may carry the live attributes only.
        if fields.len() == live && live < self.old_dropped.len() {
            let mut values = fields.into_iter();
            fields = self
                .old_dropped
                .iter()
                .map(|dropped| if *dropped { Datum::Null } else { values.next().unwrap_or(Datum::Null) })
                .collect();
        }
        fields.resize(self.new_dropped.len(), Datum::Null);
        for (value, dropped) in fields.iter_mut().zip(self.new_dropped) {
            if *dropped {
                *value = Datum::Null;
            }
        }
        fields
    }

    /// Reshape every value of the composite inside `value`, which has type `ty`, that has no stamp to tell
    /// which attributes it holds (it was written before attribute versions). Whether there was one.
    fn walk(&self, env: &dyn TypeEnv, value: &mut Datum, ty: Oid) -> Result<bool> {
        let mut changed = false;
        let ty = base_type(env, ty);
        match value {
            Datum::Record(fields) => {
                if ty == self.type_oid && fields.stamp().is_none() {
                    *fields = record_version::stamped(env, ty, self.apply(std::mem::take(fields).into_fields()));
                    changed = true;
                }
                if let Some(defs) = env.composite_fields(ty) {
                    for (field, def) in fields.fields_mut().iter_mut().zip(defs.iter()) {
                        if !def.dropped {
                            changed |= self.walk(env, field, def.type_id.oid)?;
                        }
                    }
                }
            }
            Datum::Array(array) => {
                let elem = array.elem;
                for item in &mut array.items {
                    changed |= self.walk(env, item, elem)?;
                }
            }
            Datum::Range(range) => changed = self.walk_range(env, range)?,
            Datum::Multirange(multirange) => {
                for range in &mut multirange.ranges {
                    changed |= self.walk_range(env, range)?;
                }
            }
            _ => {}
        }
        Ok(changed)
    }

    fn walk_range(&self, env: &dyn TypeEnv, range: &mut Range) -> Result<bool> {
        let mut changed = false;
        let Some(subtype) = range_subtype_of(env, range.type_oid) else {
            return Err(PgError::internal(format!("cache lookup failed for range type {}", range.type_oid)));
        };
        if let Some((lower, upper)) = &mut range.bounds {
            for bound in [lower, upper] {
                if let Some(value) = &mut bound.value {
                    changed |= self.walk(env, value, subtype)?;
                }
            }
        }
        Ok(changed)
    }
}

/// Write the rows of `table` again whose column `attnum` holds values without a stamp, reshaped and with
/// one, then rebuild its indexes.
pub(super) fn conform_composite(ex: &mut Executor, table: Oid, attnum: i16, shape: &CompositeShape) -> Result<()> {
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let slot = slot_index(attnum)?;
    let Some(column) = td.col(attnum) else {
        return Err(PgError::internal(format!("attnum {attnum} of relation {table} does not exist")));
    };
    let column_type = column.ty.oid;
    let mut cursor = HeapCursor::new(table);
    let mut counter: u32 = 0;
    let dropped = shape.new_dropped.contains(&true);
    while let Some((rowid, version, mut row)) = if dropped { cursor.next_version(ex, &td, None)? } else { None } {
        ex.tick(&mut counter)?;
        let Some(value) = row.get_mut(slot) else {
            return Err(PgError::internal("row is shorter than its table"));
        };
        if shape.walk(&ex.se().env, value, column_type)? {
            rowstore::store_version(ex, &td, rowid, &version, &row)?;
        }
    }
    index_maint::rebuild_unchecked(ex, &td)?;
    for idx in &td.indexes {
        crate::vector_index::invalidate_node_cache(idx.oid);
    }
    Ok(())
}

/// Bound expression of the default (or generation expression) of column `attnum` of `rel` in the
/// session's catalog, executable over a table row. `None` when the column has no default.
fn type_default(se: &SessionEnv, ty: Oid) -> Option<StoredExpr> {
    let null = || StoredExpr { sql: "NULL".to_string(), ..StoredExpr::default() };
    let is_domain = se.env.type_info(ty).is_some_and(|t| t.is_domain());
    type_default_of(se.env.snapshot(), ty).or_else(|| is_domain.then(null))
}

fn column_expr(se: &SessionEnv, rel: Oid, attnum: i16) -> Result<Option<BoundExpr>> {
    let snap = se.env.snapshot();
    let relation = snap.relation(rel).ok_or_else(|| error::relation_vanished(rel))?;
    let column = relation.columns.iter().find(|c| c.attnum == attnum);
    let stored = match column.and_then(|c| c.default.as_ref()) {
        Some(d) => d.expr.clone(),
        None => match column.and_then(|c| c.identity) {
            // PG `build_column_default`: an identity column's per-row value is `nextval` of its sequence,
            // which pg_attrdef never stores. Written as schema-qualified regclass text, like the catalog does.
            Some(identity) => {
                let seq = snap.sequence(identity.sequence).ok_or_else(|| error::relation_vanished(identity.sequence))?;
                let schema = snap.namespace(seq.namespace).ok_or_else(|| error::relation_vanished(seq.namespace))?;
                let qualified = format!("{}.{}", pgarbor_types::text::format::quote_identifier(&schema.name)?, pgarbor_types::text::format::quote_identifier(&seq.name)?);
                StoredExpr { sql: format!("nextval('{}'::regclass)", qualified.replace('\'', "''")), ..StoredExpr::default() }
            }
            // The type's own default, or NULL, which a domain may refuse.
            None => match column.and_then(|c| type_default(se, c.type_id.oid)) {
                Some(default) => default,
                None => return Ok(None),
            },
        },
    };
    let (name, ty) = relation
        .columns
        .iter()
        .find(|c| c.attnum == attnum)
        .map(|c| (c.name.clone(), c.type_id))
        .ok_or_else(|| PgError::internal(format!("attnum {attnum} of relation {rel} does not exist")))?;
    let bound = tabledesc::bind_column_default_text(se, &stored, rel, &name, ty)?;
    Ok(Some(tabledesc::columns_to_input_refs(bound)?))
}
