//! Leaf operators (lease EXE-12, north-star): `Result`, `SeqScan`, `IndexScan`, `VirtualScan`,
//! `ValuesScan`. Row layouts are those of plan.rs (module docs and each node struct's docs).
//!
//! ## Result
//! Evaluates `exprs` once over the EMPTY row (`&[]`; `Param`/`OuterRef` allowed) and yields that single
//! row; if `one_time_filter` is `Some` and does not evaluate to TRUE yields no row. `rescan` makes
//! it yield again (re-evaluating, parameters may differ).
//!
//! ## SeqScan
//! * Open: `perm::require_relation_privilege(&b.cx.se, oid, ..)` as `perm::require_scan_select` (also for
//!   IndexScan): the columns the statement references, not the ones decoded, then `b.table_desc(table.oid)`. On the first `next` of each scan take `lock_relation(table.oid,
//!   LockMode::AccessShare, WaitPolicy::Block)` (conflicts only with DDL's AccessExclusive).
//! * Rows come from a `rowstore::HeapCursor` (batched; module docs there) decoded with the
//!   `needed` mask (`false` entries stay `Null`). Output row = table row (`ncols` slots; dropped
//!   columns `Null`) and, if `with_rowid`, one trailing row identity (`tid::from_rowid(rowid)`), then the `system` columns. `filter` is evaluated over the produced row (`eval_opt_qual`); non-TRUE rows are skipped.
//! * `ex.check_interrupts()` at least once per 1024 rows examined.
//!
//! ## IndexScan (btree; entry layout in `index_key`)
//! * At (re)start evaluate the bounds over the empty row (parameters allowed): each
//!   `IndexBounds::eq[i]`: `KeyEq::Value(e)` -> one value (NULL => the scan is empty); `KeyEq::AnyOf(e)`
//!   -> the array's non-NULL elements, sorted with `compare::cmp_datums` on the key type and
//!   de-duplicated, each visited in turn (cartesian product with the other eq columns, in key
//!   order; reverse order for `Backward`); `lower`/`upper` values likewise (NULL bound => empty).
//!   Values are cast to the index key column type if their static type differs (assignment cast).
//! * For each value combination compute the byte interval with `index_key::interval_for_bounds`
//!   (key columns from `IndexRef::keys`: `KeyColumn{ty, desc: descending, nulls_first}`), scan it in
//!   batches (re-seek from `Excluded(last_key)`; no iterator is kept between calls) and for every
//!   entry fetch the heap row by the rowid in the entry VALUE (`rowid_of_entry_value`); a missing
//!   heap row (stale entry) is skipped.
//! * `Backward`: interval order is reversed and entries are fetched in descending batches via
//!   `KvRead::scan_rev` (re-seeking with `upper = Excluded(last_key)`). Contiguous runs belonging to
//!   one built posting list are kept intact across batch boundaries and reversed back to ascending
//!   rowid order to match PostgreSQL 18.7 (`nbtsearch.c`). Statement read-view scans (`view.is_some()`)
//!   fall back to forward collection until `ExecTxn` exposes `view_scan_rev_vec`.
//! * Entries that fail a condition of `tested` are passed over, by the columns of the entry where it has them.
//! * If `recheck_index_cond` evaluate every expression of `index_cond` over the produced row (all
//!   must be TRUE), then `filter`. Output row as SeqScan (`with_rowid` appends the rowid).
//! * Expression-index keys are not usable here in v1 (`IndexKeyRef::column == None` => XX000).
//!
//! ## VirtualScan (pg_catalog / information_schema)
//! On the first `next` evaluate `eq_filters` values and call `pgarbor_catalog::vrel::scan(
//! &ScanContext{env: &se.env, session: &ExecSessionInfo::new(&cx.se, &*cx.txn), io_config: &se.io},
//! table.oid, &ScanRequest{eq: [(attnum - 1) as usize, value]})`; buffer the returned rows and apply
//! `filter` (always) while yielding. Relations without a producer fail inside `vrel::scan` with 0A000.
//!
//! ## ValuesScan
//! For each row of `rows` evaluate the cell expressions over the empty row and apply `filter` over
//! the produced row. Cells with sub-plans/volatile functions are evaluated per row, lazily.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::plan::{PlanNode, ResultNode, TableRef};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::cast::CastContext;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::error;
use crate::eval::{eval_exprs, eval_qual};
use crate::perm;
use crate::runtime::{Executor, Row, RowSource};

#[path = "node_scan_seq.rs"]
mod node_scan_seq;
#[path = "node_scan_index.rs"]
mod node_scan_index;
#[path = "node_scan_index_build.rs"]
mod node_scan_index_build;
#[path = "node_scan_virtual.rs"]
mod node_scan_virtual;
#[path = "node_scan_values.rs"]
mod node_scan_values;
#[cfg(test)]
#[path = "node_scan_tests.rs"]
mod tests;

pub use node_scan_index_build::build_index_scan;
pub(crate) use node_scan_index_build::RowidSource;
pub use node_scan_seq::build_seq_scan;
pub(crate) use node_scan_seq::rows_by_slot;
pub use node_scan_values::{build_transition_scan, build_values_scan};
pub(crate) use node_scan_values::{build_values_scan_draining, extract_const_values_rows};
pub use node_scan_virtual::build_virtual_scan;
pub(crate) use node_scan_virtual::build_catalog_bitmap_scan;

/// One stored index entry or heap entry as read from the KV layer: `(key, value)`.
pub(super) type Entry = (Vec<u8>, Vec<u8>);

/// Attribute numbers (1-based) of the slots flagged in `needed` (`needed[i]` = attnum `i + 1`).
#[cfg(test)]
pub(crate) fn needed_attnums(needed: &[bool]) -> Vec<i16> {
    let mut out = Vec::new();
    for (i, flag) in needed.iter().enumerate() {
        if *flag {
            if let Ok(attnum) = i16::try_from(i + 1) {
                out.push(attnum);
            }
        }
    }
    out
}

/// The `needed` mask as a decode mask: `None` when every slot is needed (decode everything).
pub(crate) fn needed_mask(needed: &[bool]) -> Option<Vec<bool>> {
    if needed.iter().all(|f| *f) {
        None
    } else {
        Some(needed.to_vec())
    }
}

/// Take the scan lock on the table (module docs), waiting for DDL only: `AccessShare`, or the lock the statement
/// already has on it as a target. PG's planner opens every index of the table in the same mode.
pub(crate) fn lock_scan_relation(ex: &mut Executor, relid: Oid, table_name: &str) -> Result<()> {
    // PG refuses when the rows are read, which a plain EXPLAIN never does.
    if !ex.cx.se.options.explain_only {
        crate::temp::check_not_other_temp(&ex.cx.se.env, relid, "access")?;
    }
    let mut stale = false;
    let mode = match ex.target_lock(relid) {
        Some(mode) => {
            stale |= ex.txn().lock_more(relid, mode)?;
            mode
        }
        None => match ex.txn().lock_relation(relid, LockMode::AccessShare, WaitPolicy::Block) {
            Ok(true) => LockMode::AccessShare,
            Ok(false) => return Err(error::relation_lock_not_available(table_name)),
            Err(e) => {
                if error::is_catalog_retry(&e) {
                    keep_members(ex, relid);
                }
                return Err(e);
            }
        },
    };
    let env = ex.cx.se.env.clone();
    // A dead index is waiting for its removal: nobody opens it any more (PG `indislive`).
    for index in env.snapshot().indexes_of(relid).into_iter().filter(|i| i.state != pgarbor_catalog::model::IndexState::Dead) {
        stale |= ex.txn().lock_more(index.oid, mode)?;
    }
    // Read again what the holder committed.
    if stale && !ex.txn().output_left() {
        keep_members(ex, relid);
        Err(error::catalog_retry())
    } else {
        Ok(())
    }
}

/// The statement waited for `relid` and begins again. If that is an inheritance child, the next attempt reads
/// the children listed before the wait as this one did. PG `find_all_inheritors` lists and locks level by
/// level: by the time it waits for `relid` it has listed the children of the tables before it, not of `relid`
/// and what comes after.
pub(crate) fn keep_members(ex: &mut Executor, relid: Oid) {
    let env = ex.cx.se.env.clone();
    let snap = env.snapshot();
    let parents = |oid: Oid| snap.relation(oid).map(|r| r.inherits.clone()).unwrap_or_default();
    let mut roots: Vec<Oid> = parents(relid).into_iter().filter(|p| !snap.is_partitioned(*p)).collect();
    let mut next = 0;
    while let Some(&table) = roots.get(next) {
        let above = parents(table);
        if above.is_empty() {
            next += 1;
        } else {
            roots.remove(next);
            roots.extend(above.into_iter().filter(|p| !roots.contains(p)).collect::<Vec<_>>());
        }
    }
    for tree in roots.into_iter().map(|root| env.inheritance_members(root)) {
        let Some(waited) = tree.iter().position(|m| *m == relid) else { continue };
        for (place, &member) in tree.iter().enumerate().take(waited) {
            // The parent of `relid` was listed before it, and so was every table ahead of that parent.
            let listed = parents(relid).iter().any(|p| tree.iter().skip(place).any(|m| m == p));
            if listed && !ex.cx.stmt.kept_members.iter().any(|(p, _)| *p == member) {
                let mut children = env.inheritance_members(member);
                // Only the direct ones: the others are in the list of their own parent.
                children.retain(|c| parents(*c).contains(&member));
                ex.cx.stmt.kept_members.push((member, children));
            }
        }
    }
}

/// The lock of a scan of a catalog or a sequence.
pub(crate) fn lock_virtual_relation(ex: &mut Executor, relid: Oid) -> Result<()> {
    if ex.txn().lock_relation(relid, LockMode::AccessShare, WaitPolicy::Block)? {
        return Ok(());
    }
    let name = ex.cx.se.env.snapshot().relation(relid).map(|r| r.name.to_string()).unwrap_or_default();
    Err(error::relation_lock_not_available(&name))
}

/// PG `ExecOpenScanRelation`: a materialized view created or last refreshed `WITH NO DATA` is not
/// scannable (55000, hint) until a plain `REFRESH MATERIALIZED VIEW` populates it. Checked when the
/// scan node is opened, so plain EXPLAIN (which never opens the plan) is unaffected.
pub(crate) fn require_scannable(b: &BuildCtx, relid: Oid, table_name: &str) -> Result<()> {
    let snap = b.cx.se.env.snapshot();
    let populated = snap.relation(relid).and_then(|r| r.view.as_ref()).is_none_or(|v| v.populated);
    if populated {
        Ok(())
    } else {
        Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("materialized view \"{table_name}\" has not been populated"),
        )
        .with_hint("Use the REFRESH MATERIALIZED VIEW command."))
    }
}

/// Assignment cast of `v` from `from` to `to` (no-op when the types are equal).
pub(crate) fn assign_cast(ex: &mut Executor, v: Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if from == to {
        return Ok(v);
    }
    // `record_ops` compares any two composite types using each datum's own descriptor.
    if ex.cx.se.env.type_info(from.oid).is_some_and(|t| t.is_composite())
        && ex.cx.se.env.type_info(to.oid).is_some_and(|t| t.is_composite())
    {
        return crate::record_check::readable(ex.cx, from.oid, v);
    }
    crate::eval_cast::cast_value(ex.cx, v, from, to, CastContext::Assignment)
}


pub(super) fn passes(ex: &mut Executor, conds: &[BoundExpr], row: &[Datum]) -> Result<bool> {
    for cond in conds {
        if !eval_qual(ex, cond, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn require_virtual_select(b: &BuildCtx, table: &TableRef) -> Result<()> {
    // `SELECT ... FROM seq` needs SELECT on the sequence (USAGE alone is not enough).
    if b.cx.se.env.snapshot().sequence(table.oid).is_some() {
        perm::require_select(&b.cx.se, table.oid, &table.select_cols, table.check_as)?;
    }
    perm::require_catalog_select(&b.cx.se, table.oid, &table.name, &table.select_cols, table.check_as)
}


// ---------------------------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------------------------

struct ResultSource {
    exprs: Vec<BoundExpr>,
    one_time_filter: Option<BoundExpr>,
    done: bool,
}

impl RowSource for ResultSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        if let Some(filter) = &self.one_time_filter
            && !eval_qual(ex, filter, &[])? {
                return Ok(None);
            }
        let row = eval_exprs(ex, &self.exprs, &[])?;
        Ok(Some(row))
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.done = false;
        Ok(())
    }
}

pub fn build_result(_node: &PlanNode, n: &ResultNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    for relation in &n.unscanned {
        let table = &relation.table;
        if relation.is_virtual {
            require_virtual_select(b, table)?;
        } else {
            perm::require_scan_select(&b.cx.se, table)?;
        }
    }
    Ok(Box::new(ResultSource {
        exprs: n.exprs.clone(),
        one_time_filter: n.one_time_filter.clone(),
        done: false,
    }))
}
