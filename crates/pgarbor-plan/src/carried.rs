//! A value that a write takes from a column unchanged stays compressed by the method it has there (PG
//! `toast_tuple_init`). The source query of such a write also returns `pg_column_compression` of the
//! column, under a name that says which column of the target receives the value (amendment
//! `plan-carried-compression`). Only done where the two columns are declared with different methods:
//! otherwise the value is compressed the same way anyway, and the plan stays as it is.

use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{
    BoundExpr, BoundQuery, BoundSelect, ExprKind, FuncCallExpr, OutputColumn, QueryBody, RangeColumn, RangeKind,
    TargetEntry,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeId};

use crate::planner::{PG_COLUMN_COMPRESSION, STORED_FORMS_ATTNUM};

/// The name of a column of a source query that tells a method: this, then the `attnum` of the target.
pub const CARRIED_PREFIX: &str = "\u{1}carried:";

/// The declared method of column `attnum` of `table`.
fn declared(env: &CatalogEnv, table: Oid, attnum: i16) -> Option<u8> {
    env.snapshot().relation(table).and_then(|r| r.column(attnum)).and_then(|c| c.compression)
}

/// `pg_column_compression(column)`, as the binder makes it.
fn method_of(column: BoundExpr) -> BoundExpr {
    let call = FuncCallExpr {
        func: PG_COLUMN_COMPRESSION,
        name: "pg_column_compression".to_string(),
        args: vec![column],
        variadic: false,
        retset: false,
        volatility: Volatility::Stable,
        strict: true,
        is_cast_call: false,
        sql_extract: false,
        sql_normalize: false,
        sql_at_time_zone: false,
        sql_at_local: false,
        identity_next: false,
        input_collation: 0,
        packed_arg: true, written_args: None,
    };
    BoundExpr::new(ExprKind::FuncCall(Box::new(call)), TypeId::of(oids::TEXT))
}

/// [`method_of`] with the arguments the planner adds for a column of a table in FROM, for a statement
/// whose rows it does not rewrite itself.
pub(crate) fn method_from_row(rt: u32, attnum: i16, column: BoundExpr) -> BoundExpr {
    let mut call = method_of(column);
    if let ExprKind::FuncCall(f) = &mut call.kind {
        f.args.push(BoundExpr::column(0, rt, STORED_FORMS_ATTNUM, TypeId::of(oids::BYTEA)));
        f.args.push(BoundExpr::constant(pgarbor_types::Datum::Int2(attnum), TypeId::of(oids::INT2)));
    }
    call
}

/// Whether `value` is column `(rt, attnum)` of a table whose declared method is not `target`.
pub(crate) fn differs(env: &CatalogEnv, sel_entry: &RangeKind, attnum: i16, target: Option<u8>) -> bool {
    let RangeKind::Relation { oid, rel_kind, .. } = sel_entry else { return false };
    matches!(rel_kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable)
        && declared(env, *oid, attnum) != target
}

/// Whether the rows of `sel` are those of its FROM list, so that one more column changes nothing else.
fn row_by_row(sel: &BoundSelect) -> bool {
    !(sel.has_aggs
        || sel.has_windows
        || sel.has_target_srfs
        || !sel.group_by.exprs.is_empty()
        || sel.group_by.sets.is_some()
        || sel.distinct != pgarbor_sql::ir::DistinctSpec::None
        || sel.target_list.iter().any(|t| t.junk))
}

/// Add to `sel` the method of its output column `index`, for a target column declared with `target`.
/// Returns the new output column.
fn add(env: &CatalogEnv, sel: &mut BoundSelect, index: usize, target: Option<u8>, name: String) -> Option<usize> {
    let expr = &sel.target_list.get(index)?.expr;
    let ExprKind::Column(c) = &expr.kind else { return None };
    if c.levels_up != 0 || c.attnum <= 0 {
        return None;
    }
    let (rt, attnum, column) = (c.rt_index, c.attnum, expr.clone());
    let entry = (rt as usize).checked_sub(1).and_then(|i| sel.range_table.get_mut(i))?;
    let value = match &mut entry.kind {
        RangeKind::Subquery { query } => {
            let inner = add_to_query(env, query, attnum as usize - 1, target, name.clone())?;
            let template = entry.columns.get(attnum as usize - 1)?.clone();
            let ty = TypeId::of(oids::TEXT);
            entry.columns.push(RangeColumn { name: name.clone(), ty, ..template });
            BoundExpr::column(0, rt, i16::try_from(inner + 1).ok()?, ty)
        }
        kind if differs(env, kind, attnum, target) => method_of(column),
        _ => return None,
    };
    sel.target_list.push(TargetEntry { expr: value, name, junk: false, origin: None });
    Some(sel.target_list.len() - 1)
}

fn add_to_query(env: &CatalogEnv, q: &mut BoundQuery, index: usize, target: Option<u8>, name: String) -> Option<usize> {
    if !q.ctes.is_empty() {
        return None;
    }
    let QueryBody::Select(sel) = &mut q.body else { return None };
    if !row_by_row(sel) || sel.target_list.len() != q.output.len() {
        return None;
    }
    let at = add(env, sel, index, target, name.clone())?;
    q.output.push(OutputColumn { name, ty: TypeId::of(oids::TEXT), origin: None });
    Some(at)
}

/// `q` with a column for every value it passes into a target column `(attnum, declared method)`, in
/// the order of its first columns. `None` if it needs none.
pub fn carried_query(env: &CatalogEnv, q: &BoundQuery, targets: &[(i16, Option<u8>)]) -> Result<Option<BoundQuery>> {
    let mut out = None;
    for (index, (attnum, target)) in targets.iter().enumerate() {
        let next = out.as_ref().unwrap_or(q);
        let mut with = next.clone();
        if add_to_query(env, &mut with, index, *target, format!("{CARRIED_PREFIX}{attnum}")).is_some() {
            out = Some(with);
        }
    }
    Ok(out)
}
