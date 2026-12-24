//! `currtid2(relation, tid)`: the latest version of the row at `tid` (PostgreSQL `utils/adt/tid.c`).
//!
//! PGArbor records no chain from a row version to its successor, so only a tid that holds a live row
//! can be answered; for any other valid tid the latest version is unknown (0A000).

use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_catalog::errors::operation_not_supported_for;
use pgarbor_catalog::sysfuncs::info::resolve_relation_text;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundStatement, ExprKind, QueryBody, RangeKind};
use pgarbor_sql::{BindContext, BindSession};
use pgarbor_types::{oids, tid, Datum};

use crate::runtime::Executor;

pub(crate) const NAME: &str = "currtid2";

pub(crate) fn call(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
    let (Some(text), Some(at)) = (args.first().and_then(Datum::as_str), args.get(1)) else {
        return Ok(Datum::Null);
    };
    let (rel, _) = resolve_relation_text(&ex.cx.se.env, text)?;
    latest(ex, rel, at)
}

fn latest(ex: &mut Executor, rel: Oid, at: &Datum) -> Result<Datum> {
    let snapshot = ex.cx.se.env.snapshot().clone();
    let Some((_, name, kind)) = snapshot.class_identity(rel) else {
        return Err(PgError::internal("relation vanished"));
    };
    let name = name.to_string();
    let cannot_open = |plural| operation_not_supported_for(&format!("cannot open relation \"{name}\""), plural);
    match kind {
        RelKind::Index => return Err(cannot_open("indexes")),
        RelKind::PartitionedIndex => return Err(cannot_open("partitioned indexes")),
        RelKind::CompositeType => return Err(cannot_open("composite types")),
        _ => {}
    }
    crate::perm::require_relation_privilege_as(&ex.cx.se, rel, acl_mode::SELECT, &[], None)?;
    match kind {
        RelKind::View => through_view(ex, rel, at),
        RelKind::Table | RelKind::MatView | RelKind::Sequence | RelKind::Toast => {
            let (block, offset) = tid::block_and_offset(at)?;
            let pages = match kind {
                RelKind::Sequence => 1,
                _ => crate::relsize::heap_pages(ex, rel)?,
            };
            if offset == 0 || block >= pages {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("tid ({block}, {offset}) is not valid for relation \"{name}\""),
                ));
            }
            // A sequence has one row, updated in place. A row's ctid is not always its storage row id
            // (a table that was truncated numbers its new rows from 1 again), so look the slot up.
            let live = kind == RelKind::Sequence || {
                let slot = tid::to_rowid(at)?;
                let td = crate::tabledesc::build_table_desc(ex.se(), rel)?;
                crate::node_scan::rows_by_slot(ex, &td, &|s| s == slot)?.contains_key(&slot)
            };
            if !live {
                return Err(PgError::unimplemented("TYP-42", "currtid2 of a tid that holds no live row"));
            }
            Ok(at.clone())
        }
        _ => {
            let namespace = snapshot
                .class_identity(rel)
                .and_then(|(namespace, _, _)| snapshot.namespace(namespace))
                .map(|n| n.name.clone())
                .unwrap_or_default();
            Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot look at latest visible tid for relation \"{namespace}.{name}\""),
            ))
        }
    }
}

/// A view's `ctid` column has to be the `ctid` of a relation the view reads.
fn through_view(ex: &mut Executor, rel: Oid, at: &Datum) -> Result<Datum> {
    let snapshot = ex.cx.se.env.snapshot().clone();
    let relation = snapshot.relation(rel).ok_or_else(|| PgError::internal("view vanished"))?;
    let columns = relation.columns.iter().filter(|c| !c.dropped);
    let Some((index, column)) = columns.enumerate().find(|(_, c)| c.name == "ctid") else {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "currtid cannot handle views with no CTID"));
    };
    if column.type_id.oid != oids::TID {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "ctid isn't of type TID"));
    }
    let view = relation.view.as_ref().ok_or_else(|| PgError::internal("view has no definition"))?;
    let env = ex.cx.se.env.clone().for_stored_text(&view.query.sql, &view.query.depends_on);
    let raw = pgarbor_sql::parse_one(&view.query.sql)?;
    let bound = {
        let _casts = env.enter_stored_casts(&view.query);
        let context = BindContext {
            env: &env,
            session: BindSession { database: ex.cx.se.services.database_name() },
            io_config: ex.cx.se.io.clone(),
            statement_timestamp: ex.cx.se.txn_ts,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        pgarbor_sql::bind(&raw, &context)?
    };
    match base_relation(&bound.statement, index) {
        Some(base) => latest(ex, base, at),
        None => Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "currtid cannot handle this view")),
    }
}

/// The relation whose `ctid` is the column at `index` of a view's bound query.
fn base_relation(statement: &BoundStatement, index: usize) -> Option<Oid> {
    let BoundStatement::Query(query) = statement else { return None };
    let QueryBody::Select(select) = &query.body else { return None };
    let target = select.target_list.iter().filter(|t| !t.junk).nth(index)?;
    let ExprKind::Column(column) = &target.expr.kind else { return None };
    if column.levels_up != 0 || column.attnum != crate::rowver::CTID {
        return None;
    }
    let entry = select.range_table.get((column.rt_index as usize).checked_sub(1)?)?;
    match &entry.kind {
        RangeKind::Relation { oid, .. } => Some(*oid),
        _ => None,
    }
}
