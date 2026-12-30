//! Restricted search_path guard, row spooling, and batch insert helpers for [`super`] (`ctas`).

use std::collections::HashSet;
use std::io::{BufReader, Read, Seek, Write};

use pgarbor_catalog::model::FuncVolatility;
use pgarbor_catalog::search_path::SearchPath;
use pgarbor_catalog::snapshot::CatalogSnapshot;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::plan::Plan;
use pgarbor_types::{tuple, Datum, TypeId};
use tempfile::SpooledTempFile;

use super::{FETCH_BATCH, INTERRUPT_EVERY, SPOOL_MEMORY};
use crate::build::open_plan;
use crate::carried;
use crate::context::ExecContext;
use crate::dml_insert;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::TableDesc;

/// Run `f` with search_path `pg_catalog, pg_temp` (PG `RestrictSearchPath`), as PG does for
/// maintenance operations and index builds. `security_restricted` also marks the statement as a
/// security-restricted operation (PG `SECURITY_RESTRICTED_OPERATION`, used by materialized view
/// maintenance, index builds, VACUUM and ANALYZE). Stored expression text keeps binding with the caller's env (`SessionEnv::stored_env`).
pub(crate) fn with_restricted_search_path<T>(
    cx: &mut ExecContext,
    owner: Oid,
    security_restricted: bool,
    f: impl FnOnce(&mut ExecContext) -> Result<T>,
) -> Result<T> {
    const RESTRICTED: &str = "pg_catalog, pg_temp";
    let caller = cx.se.env.clone();
    let path = SearchPath::parse(RESTRICTED)?;
    let mut restricted = CatalogEnv::new(caller.snapshot().clone(), &path, owner)?;
    if let Some(temp) = caller.path().temp_namespace {
        restricted = restricted.with_temp_namespace(temp, &path)?;
    }
    let restricted = restricted
        .with_session(caller.session_user(), caller.database())
        .with_row_security(caller.row_security())
        .with_replica_role(caller.replica_role())
        .with_io_config(caller.io_config().clone())
        .with_check_function_bodies(caller.check_function_bodies())
        .with_icu_validation_level(caller.icu_validation_level())
        .with_committed(caller.committed().cloned())
        .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
        .with_record_shapes(caller.shared_record_shapes());
    // Embedded test sessions have no GUC store; they keep only the env below.
    cx.se.guc.push_nest()?;
    if cx.se.guc.get("search_path").is_some()
        && let Err(e) = cx.se.guc.set("search_path", RESTRICTED, true) {
            let _ = cx.se.guc.pop_nest();
            return Err(e);
        }
    // Nothing fallible may come between the change above and the guard that undoes it.
    let outer_stored = cx.se.stored_env.clone();
    cx.se.stored_env.get_or_insert_with(|| caller.clone());
    cx.se.env = restricted;
    cx.stmt.tables.borrow_mut().clear();
    let now_restricted = security_restricted || cx.stmt.security_restricted;
    let outer_restricted = std::mem::replace(&mut cx.stmt.security_restricted, now_restricted);
    let guard = RestrictedPath { cx, caller, outer_stored, outer_restricted };
    f(&mut *guard.cx)
}

/// Puts the caller's search_path back when dropped: on success, error and unwind alike.
struct RestrictedPath<'g, 'c> {
    cx: &'g mut ExecContext<'c>,
    caller: CatalogEnv,
    outer_stored: Option<CatalogEnv>,
    outer_restricted: bool,
}

impl Drop for RestrictedPath<'_, '_> {
    fn drop(&mut self) {
        self.cx.se.env = self.caller.with_snapshot(self.cx.se.env.snapshot().clone());
        self.cx.se.stored_env = self.outer_stored.take();
        self.cx.stmt.security_restricted = self.outer_restricted;
        self.cx.stmt.tables.borrow_mut().clear();
        // Closing a level this code opened cannot fail; an error must not replace the one of `f`.
        let _ = self.cx.se.guc.pop_nest();
    }
}

/// Run `plan` in batches and insert every output row into `td` (through `dml_insert::insert_row`, so
/// constraints, indexes and foreign keys are all applied). Returns the number of rows inserted.
pub(super) fn insert_query_rows(
    cx: &mut ExecContext,
    plan: &Plan,
    td: &TableDesc,
    distinct: Option<HashSet<Vec<u8>>>,
) -> Result<(u64, Option<Vec<NodeActual>>)> {
    let mut stream = open_plan(plan, &mut *cx)?;
    let inserted = insert_batches(cx, td, distinct, &carried::slots(&plan.root.out), |cx| stream.fetch(cx, Some(FETCH_BATCH)))?;
    Ok((inserted, stream.actuals()))
}

pub(super) fn calls_volatile_function(cx: &ExecContext, plan: &Plan) -> bool {
    let snapshot = cx.se.env.snapshot();
    plan.deps.functions.iter().any(|f| snapshot.function(*f).is_some_and(|f| f.volatility == FuncVolatility::Volatile))
}

/// Acquire `AccessShare` locks on every user relation (and its live indexes) referenced by `plan`
/// before creating the CTAS target table, keeping tables before indexes to match the global lock order.
pub(super) fn lock_ctas_query_relations(cx: &mut ExecContext, plan: &Plan) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let mut table_oids: Vec<Oid> = plan
        .deps
        .relations
        .iter()
        .chain(&plan.partitioned)
        .copied()
        .filter(|&oid| oid >= pgarbor_common::FIRST_NORMAL_OID && snap.relation(oid).is_some())
        .collect();
    table_oids.sort_unstable();
    table_oids.dedup();
    for oid in &table_oids {
        crate::rel_locks::lock_relation(cx, *oid, pgarbor_core::locks::LockMode::AccessShare)?;
    }
    let mut index_oids: Vec<Oid> = table_oids
        .iter()
        .flat_map(|&oid| snap.indexes_of(oid))
        .filter(|i| i.state != pgarbor_catalog::model::IndexState::Dead)
        .map(|i| i.oid)
        .collect();
    index_oids.sort_unstable();
    index_oids.dedup();
    for oid in index_oids {
        crate::rel_locks::lock_relation(cx, oid, pgarbor_core::locks::LockMode::AccessShare)?;
    }
    Ok(())
}

/// Fetch a batch from `stream`, masking with `mask_desc` (from `bound.query` origin columns) when
/// present so CTAS masks source columns even though `Plan::output` omits origin metadata.
fn fetch_for_ctas(
    cx: &mut ExecContext,
    stream: &mut crate::runtime::PlanStream,
    max_rows: Option<usize>,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<Vec<Vec<Datum>>> {
    let Some(desc) = mask_desc else {
        return stream.fetch(cx, max_rows);
    };
    let Some(mask) = cx.masking().cloned() else {
        return stream.fetch(cx, max_rows);
    };
    let mut rows = stream.fetch(cx, max_rows)?;
    crate::execute::apply_result_masking(&mask, desc, &mut rows, cx)?;
    Ok(rows)
}

/// [`insert_query_rows`] into a relation this command has just made. The query keeps reading the catalog
/// `before` it. A command run by one of its volatile functions sees the relation and the rows so far, so then
/// each row is inserted before the next one is computed (PG: the `DestIntoRel` receiver).
pub(super) fn insert_beside_nested(
    cx: &mut ExecContext,
    plan: &Plan,
    td: &TableDesc,
    before: &CatalogSnapshot,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<(u64, Option<Vec<NodeActual>>)> {
    let after = cx.se.env.snapshot().clone();
    let behind = cx.stmt.catalog_behind;
    let beside = calls_volatile_function(cx, plan).then(|| {
        cx.stmt.catalog_behind = true;
        cx.stmt.followed_catalog = Some(after.clone());
        crate::in_use::InUse::new(cx.se.services.session_key(), vec![td.oid])
    });
    let batch = if beside.is_some() { 1 } else { FETCH_BATCH };
    cx.se.env = cx.se.env.with_snapshot(before.clone());
    let result = open_plan(plan, &mut *cx).and_then(|mut stream| {
        let inserted = insert_batches(cx, td, None, &carried::slots(&plan.root.out), |cx| {
            cx.se.env = cx.se.env.with_snapshot(before.clone());
            let rows = fetch_for_ctas(cx, &mut stream, Some(batch), mask_desc);
            cx.se.env = cx.se.env.with_snapshot(after.clone());
            rows
        })?;
        Ok((inserted, stream.actuals()))
    });
    cx.se.env = cx.se.env.with_snapshot(after);
    cx.stmt.catalog_behind = behind;
    result
}

/// Every output row of `plan`, spooled.
pub(super) fn spool_query_rows(
    cx: &mut ExecContext,
    plan: &Plan,
    mask_desc: Option<&[pgarbor_plan::plan::ColumnDesc]>,
) -> Result<RowSpool> {
    let mut stream = open_plan(plan, &mut *cx)?;
    let mut spool = RowSpool::new(SPOOL_MEMORY);
    loop {
        let batch = fetch_for_ctas(&mut *cx, &mut stream, Some(FETCH_BATCH), mask_desc)?;
        if batch.is_empty() {
            spool.rewind()?;
            return Ok(spool);
        }
        cx.check_interrupts()?;
        for row in &batch {
            spool.push(row)?;
        }
    }
}

/// Rows written once and then read back in order, in memory up to a limit and in an unnamed temporary
/// file past it. A record is a `u32` length and the row's storage encoding.
pub(crate) struct RowSpool {
    pub(super) file: BufReader<SpooledTempFile>,
    unread: u64,
}

impl RowSpool {
    pub(crate) fn new(memory: usize) -> Self {
        RowSpool { file: BufReader::new(SpooledTempFile::new(memory)), unread: 0 }
    }

    pub(crate) fn push(&mut self, row: &[Datum]) -> Result<()> {
        let bytes = tuple::encode_row(row)?;
        let len = u32::try_from(bytes.len()).map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "row is too big"))?;
        let file = self.file.get_mut();
        file.write_all(&len.to_le_bytes()).and_then(|()| file.write_all(&bytes)).map_err(spool_error)?;
        self.unread += 1;
        Ok(())
    }

    /// End writing: reading starts at the first row.
    pub(crate) fn rewind(&mut self) -> Result<()> {
        self.file.rewind().map_err(spool_error)
    }

    /// The next `max` rows at most; empty after the last one.
    pub(crate) fn next_batch(&mut self, max: usize) -> Result<Vec<Vec<Datum>>> {
        let mut rows = Vec::new();
        let mut bytes = Vec::new();
        while self.unread > 0 && rows.len() < max {
            let mut len = [0; 4];
            self.file.read_exact(&mut len).map_err(spool_error)?;
            bytes.resize(u32::from_le_bytes(len) as usize, 0);
            self.file.read_exact(&mut bytes).map_err(spool_error)?;
            rows.push(tuple::decode_row(&bytes)?);
            self.unread -= 1;
        }
        Ok(rows)
    }
}

fn spool_error(e: std::io::Error) -> PgError {
    PgError::io("could not use temporary file", &e)
}

/// Insert the rows `fetch` returns, batch by batch, until it returns an empty one.
pub(super) fn insert_batches(
    cx: &mut ExecContext,
    td: &TableDesc,
    mut distinct: Option<HashSet<Vec<u8>>>,
    carried: &[(usize, i16)],
    mut fetch: impl FnMut(&mut ExecContext) -> Result<Vec<Vec<Datum>>>,
) -> Result<u64> {
    let dropped = live_mask(td);
    let mut rt = Runtime::default();
    let mut inserted: u64 = 0;
    // With a duplicate check, every row is checked before any reaches an index, as PG does.
    let mut staged = Vec::new();
    loop {
        let batch = fetch(&mut *cx)?;
        if batch.is_empty() {
            break;
        }
        for row in batch {
            // The stored encoding tells apart values that are equal but differ in image, as PG's `*=` does.
            if let Some(seen) = distinct.as_mut().filter(|_| !row.iter().any(Datum::is_null))
                && !seen.insert(pgarbor_types::tuple::encode_row(&row)?) {
                    // Only the error shows the row, in its output form.
                    let types: Vec<TypeId> = td.cols.iter().filter(|c| !c.dropped).map(|c| c.ty).collect();
                    let text = pgarbor_types::record::output_record(&cx.se.io_ctx(), &types, &row)?;
                    return Err(PgError::new(
                        SqlState::CARDINALITY_VIOLATION,
                        format!("new data for materialized view \"{}\" contains duplicate rows without any null columns", td.name),
                    )
                    .with_detail(format!("Row: {text}")));
                }
            if distinct.is_some() {
                staged.push(row);
                continue;
            }
            insert_output_row(cx, &mut rt, td, &dropped, carried, inserted, row)?;
            inserted += 1;
        }
    }
    for row in staged {
        insert_output_row(cx, &mut rt, td, &dropped, carried, inserted, row)?;
        inserted += 1;
    }
    Ok(inserted)
}

fn insert_output_row(
    cx: &mut ExecContext,
    rt: &mut Runtime,
    td: &TableDesc,
    dropped: &[bool],
    carried: &[(usize, i16)],
    inserted: u64,
    mut row: Vec<Datum>,
) -> Result<()> {
    if inserted.is_multiple_of(INTERRUPT_EVERY) {
        cx.check_interrupts()?;
    }
    // The columns that tell a method follow those of the table.
    rt.carried.clear();
    for &(slot, attnum) in carried {
        let value = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| row.get(i));
        if let Some(method) = row.get(slot) {
            crate::carried::note(&mut rt.carried, td, attnum, value, method);
        }
    }
    if let Some(&(first, _)) = carried.first() {
        row.truncate(first);
    }
    let full = expand_row(dropped, &td.name, row)?;
    let mut ex = Executor::new(rt, cx);
    dml_insert::insert_row(&mut ex, td, full)?;
    Ok(())
}

/// `dropped[i]` for every stored column slot of `td` (attnum order).
fn live_mask(td: &TableDesc) -> Vec<bool> {
    td.cols.iter().map(|c| c.dropped).collect()
}

/// Map a query output row (one value per live column, in order) onto the stored image of
/// `dropped.len()` slots: dropped slots are NULL. A width mismatch is an internal error.
pub(super) fn expand_row(dropped: &[bool], table: &str, row: Vec<Datum>) -> Result<Vec<Datum>> {
    let live = dropped.iter().filter(|d| !**d).count();
    if live != row.len() {
        return Err(PgError::internal(format!(
            "query produced {} columns for relation \"{table}\" which has {live} live columns",
            row.len()
        )));
    }
    if live == dropped.len() {
        return Ok(row);
    }
    let mut out: Vec<Datum> = Vec::with_capacity(dropped.len());
    let mut values = row.into_iter();
    for is_dropped in dropped {
        if *is_dropped {
            out.push(Datum::Null);
        } else {
            out.push(values.next().unwrap_or(Datum::Null));
        }
    }
    Ok(out)
}
