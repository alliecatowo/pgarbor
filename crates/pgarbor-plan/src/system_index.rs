//! Index scans of the system catalogs. Their indexes are the ones `pg_index` lists, their sizes and
//! statistics those `initdb` leaves. The executor answers such a scan from the rows the catalog shows
//! ([`crate::plan::IndexScan`] on a catalog).

use pgarbor_catalog::builtin::{self, relid, system_statistics};
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::model::Index;
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use pgarbor_types::catalog_data::Volatility;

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
pub fn all_of(conditions: Vec<BoundExpr>) -> Option<BoundExpr> {
    crate::simplify::make_and(conditions)
}

/// The equalities that the producer of a catalog's rows may look up ([`crate::plan::VirtualScan`]'s
/// `eq_filters`), from the conditions of an index or bitmap scan. A plan's conditions read the columns
/// of the scanned row by their position ([`ExprKind::InputRef`]); the other side may be what a nested
/// loop gives from its outer row ([`ExprKind::OuterRef`]), so it is evaluated at each scan.
pub fn equality_hints(conditions: &[BoundExpr]) -> Vec<(i16, BoundExpr)> {
    conditions.iter().filter_map(equality_hint).collect()
}

/// `column = value` with the column's own type, where `value` is the same for every row.
fn equality_hint(condition: &BoundExpr) -> Option<(i16, BoundExpr)> {
    let ExprKind::Op(o) = &condition.kind else { return None };
    if o.op.name != "=" || o.op.op >= FIRST_NORMAL_OID {
        return None;
    }
    let [left, right] = o.args.as_slice() else { return None };
    let (at, key, value) = match (&left.kind, &right.kind) {
        (ExprKind::InputRef(at), _) => (*at, left, right),
        (_, ExprKind::InputRef(at)) => (*at, right, left),
        _ => return None,
    };
    let per_row = value.any(&mut |n| matches!(n.kind, ExprKind::InputRef(_) | ExprKind::Column(_) | ExprKind::SubPlan(_) | ExprKind::SubLink(_)));
    if per_row || value.volatility() == Volatility::Volatile || value.ty.oid != key.ty.oid || value.is_null_const() {
        return None;
    }
    Some((i16::try_from(at + 1).ok()?, value.clone()))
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
        relid::PG_ATTRIBUTE => env.snapshot().user_columns() + 6 * relations + indexes,
        // The row type and its array type.
        relid::PG_TYPE => 2 * relations,
        relid::PG_INDEX => indexes,
        relid::PG_CONSTRAINT => constraints,
        relid::PG_DEPEND => 3 * (relations + indexes + constraints),
        _ => 0,
    };
    added as f64
}

#[cfg(test)]
mod tests {
    use pgarbor_types::catalog_data::operators_named;
    use pgarbor_types::{oids, Datum, TypeId};

    use super::*;

    fn op(name: &str, left: BoundExpr, right: BoundExpr) -> BoundExpr {
        let found = operators_named(name).find(|o| o.left == oids::INT4 && o.right == oids::INT4).expect("int4 operator");
        let op = pgarbor_sql::ir::OpRef { op: found.oid, proc: found.proc, name: name.into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr { op, args: vec![left, right] })), TypeId::BOOL)
    }

    /// Index and bitmap scans of a catalog must not build every row for each lookup: every
    /// `column = value` condition of the plan is looked up, whichever key column of the index it is,
    /// and also when a nested loop gives the value.
    #[test]
    fn catalog_scans_look_up_each_equality() {
        let col = |at| BoundExpr::new(ExprKind::InputRef(at), TypeId::INT4);
        let int4 = |v| BoundExpr::constant(Datum::Int4(v), TypeId::INT4);
        let outer = BoundExpr::new(ExprKind::OuterRef(pgarbor_sql::ir::OuterRef { levels_up: 0, index: 0 }), TypeId::INT4);
        let conditions = [op("=", col(2), int4(7)), op("<", col(1), int4(9)), op("=", int4(5), col(0)), op("=", col(3), outer.clone()), op("=", col(4), col(5))];
        assert_eq!(equality_hints(&conditions), [(3, int4(7)), (1, int4(5)), (4, outer)]);
        assert!(equality_hints(&[]).is_empty());
    }
}
