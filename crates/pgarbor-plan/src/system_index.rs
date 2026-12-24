//! Index scans of the system catalogs. Their indexes are the ones `pg_index` lists, their sizes and
//! statistics those `initdb` leaves. The executor answers such a scan from the rows the catalog shows
//! ([`crate::plan::IndexScan`] on a catalog).

use pgarbor_catalog::builtin::{self, relid, system_statistics};
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::model::Index;
use pgarbor_common::{Oid, FIRST_NORMAL_OID};

use crate::context::PlannerState;
use crate::logical::LogicalScan;
use crate::plan::TableRef;
use crate::relstats::RelEstimate;

/// Whether `table` is a system catalog that has indexes to scan.
pub fn is_indexed_catalog(table: Oid) -> bool {
    table < FIRST_NORMAL_OID
        && builtin::system_rel(table).is_some_and(|r| r.kind == b'r')
        && pgarbor_catalog::vrel::lookup(table).is_some()
        && pgarbor_catalog::system_objects::has_index(table)
}

/// Whether an index may answer `scan` of the catalog `table`. Row ids and system columns are numbered
/// over the whole catalog, which only a sequential scan reads.
pub(crate) fn scans_by_index(scan: &LogicalScan, table: &TableRef) -> bool {
    !scan.with_rowid && scan.system.is_empty() && is_indexed_catalog(table.oid)
}

/// The conjunction of `conditions`.
pub fn all_of(conditions: Vec<pgarbor_sql::ir::BoundExpr>) -> Option<pgarbor_sql::ir::BoundExpr> {
    crate::simplify::make_and(conditions)
}

/// The equalities that the producer of a catalog's rows may look up ([`crate::plan::VirtualScan`]'s
/// `eq_filters`), from the conditions of an index or bitmap scan.
pub fn equality_hints(env: &CatalogEnv, conditions: &[pgarbor_sql::ir::BoundExpr]) -> Vec<(i16, pgarbor_sql::ir::BoundExpr)> {
    crate::index::catalog_equalities(env, conditions)
}

/// The indexes of `table`, of the user's or of a system catalog.
pub(crate) fn indexes_of(env: &CatalogEnv, table: Oid) -> Vec<&Index> {
    if is_indexed_catalog(table) {
        return pgarbor_catalog::system_objects::indexes().iter().filter(|i| i.table == table).collect();
    }
    env.snapshot().indexes_of(table)
}

/// What is known of the size and the values of the catalog `table`.
pub(crate) fn estimate<'a>(st: &PlannerState<'a>, table: Oid) -> Option<RelEstimate<'a>> {
    if !is_indexed_catalog(table) {
        return None;
    }
    let stats = system_statistics::system_relation_stats(table)?;
    Some(RelEstimate::of_catalog(st, table, stats, added_rows(st.ctx.env, table)))
}

/// About the rows the user's objects have added to the catalog `table` since `initdb`.
fn added_rows(env: &CatalogEnv, table: Oid) -> f64 {
    let data = env.snapshot().data();
    let (relations, indexes, constraints) = (data.relations.len(), data.indexes.len(), data.constraints.len());
    let added = match table {
        relid::PG_CLASS => relations + indexes,
        // Six system columns besides the user's.
        relid::PG_ATTRIBUTE => data.relations.values().map(|r| r.columns.len() + 6).sum::<usize>() + indexes,
        // The row type and its array type.
        relid::PG_TYPE => 2 * relations,
        relid::PG_INDEX => indexes,
        relid::PG_CONSTRAINT => constraints,
        relid::PG_DEPEND => 3 * (relations + indexes + constraints),
        _ => 0,
    };
    added as f64
}
