//! Logical replication message conversion and local row decoding/matching for `sub_apply`.
use std::rc::Rc;

use pgarbor_catalog::model::ReplicaIdentity;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_core::logical_changes::{
    LogicalChangeKind, LogicalColumnValue, LogicalCommitRecord, LogicalReplicaIdentity,
};
use pgarbor_types::compare::not_distinct;
use pgarbor_types::{io, Datum};

use crate::context::ExecContext;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};

use super::{IncomingColumn, IncomingMessage, IncomingRelation, IncomingValue};

fn convert_value(v: &LogicalColumnValue) -> IncomingValue {
    match v {
        LogicalColumnValue::Null => IncomingValue::Null,
        LogicalColumnValue::UnchangedToast => IncomingValue::UnchangedToast,
        LogicalColumnValue::Text(s) => IncomingValue::Text(s.clone()),
        LogicalColumnValue::Binary(b) => IncomingValue::Binary(b.clone()),
    }
}

fn convert_replident(r: LogicalReplicaIdentity) -> ReplicaIdentity {
    match r {
        LogicalReplicaIdentity::Default => ReplicaIdentity::Default,
        LogicalReplicaIdentity::Nothing => ReplicaIdentity::Nothing,
        LogicalReplicaIdentity::Full => ReplicaIdentity::Full,
        LogicalReplicaIdentity::Index => ReplicaIdentity::Index,
    }
}

/// Convert a core [`LogicalCommitRecord`] into the exact ordered `pgoutput` message sequence.
pub fn messages_from_commit(rec: &LogicalCommitRecord) -> Vec<IncomingMessage> {
    let mut out = Vec::with_capacity(rec.changes.len().saturating_add(3));
    out.push(IncomingMessage::Begin {
        final_lsn: rec.end_lsn,
        commit_time_us: rec.commit_time_us,
        xid: rec.xid as u32,
    });
    if let Some(origin) = &rec.origin {
        out.push(IncomingMessage::Origin {
            origin_lsn: origin.origin_lsn,
            origin_name: origin.origin_name.clone(),
        });
    }
    for ev in &rec.changes {
        match &ev.kind {
            LogicalChangeKind::Relation(rel) => {
                out.push(IncomingMessage::Relation(IncomingRelation {
                    remote_rel_id: rel.rel_id,
                    namespace: rel.namespace.clone(),
                    name: rel.name.clone(),
                    replica_identity: convert_replident(rel.replica_identity),
                    columns: rel
                        .columns
                        .iter()
                        .filter(|c| !c.dropped)
                        .map(|c| IncomingColumn {
                            name: c.name.clone(),
                            type_oid: c.type_oid,
                            type_mod: c.type_mod,
                            is_key: c.is_key,
                        })
                        .collect(),
                }));
            }
            LogicalChangeKind::Insert { rel_id, new_tuple } => {
                out.push(IncomingMessage::Insert {
                    remote_rel_id: *rel_id,
                    new_tuple: new_tuple.values.iter().map(convert_value).collect(),
                });
            }
            LogicalChangeKind::Update { rel_id, old_key, old_tuple, new_tuple } => {
                out.push(IncomingMessage::Update {
                    remote_rel_id: *rel_id,
                    old_key: old_key.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    old_tuple: old_tuple.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    new_tuple: new_tuple.values.iter().map(convert_value).collect(),
                });
            }
            LogicalChangeKind::Delete { rel_id, old_key, old_tuple } => {
                out.push(IncomingMessage::Delete {
                    remote_rel_id: *rel_id,
                    old_key: old_key.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                    old_tuple: old_tuple.as_ref().map(|t| t.values.iter().map(convert_value).collect()),
                });
            }
            LogicalChangeKind::Truncate { rel_ids, cascade, restart_identity } => {
                out.push(IncomingMessage::Truncate {
                    remote_rel_ids: rel_ids.clone(),
                    cascade: *cascade,
                    restart_identity: *restart_identity,
                });
            }
            LogicalChangeKind::Origin(origin) => {
                out.push(IncomingMessage::Origin {
                    origin_lsn: origin.origin_lsn,
                    origin_name: origin.origin_name.clone(),
                });
            }
            LogicalChangeKind::Message { .. } => {}
        }
    }
    out.push(IncomingMessage::Commit {
        commit_lsn: rec.lsn,
        end_lsn: rec.end_lsn,
        commit_time_us: rec.commit_time_us,
    });
    out
}

pub(super) fn resolve_local_table(cx: &ExecContext, remote: &IncomingRelation) -> Result<Rc<TableDesc>> {
    let ns_name = remote.resolved_namespace();
    let rel_oid = {
        let snap = cx.se.env.snapshot();
        let ns = snap.namespace_by_name(ns_name).ok_or_else(|| {
            PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("logical replication target relation \"{ns_name}.{}\" does not exist", remote.name),
            )
        })?;
        let ns_oid = ns.oid;
        snap.user_relations()
            .find(|r| r.namespace == ns_oid && r.name == remote.name)
            .map(|r| r.oid)
            .ok_or_else(|| {
                PgError::new(
                    SqlState::UNDEFINED_TABLE,
                    format!("logical replication target relation \"{ns_name}.{}\" does not exist", remote.name),
                )
            })?
    };
    tabledesc::table_desc(cx, rel_oid)
}

fn decode_datum(cx: &ExecContext, col_ty: pgarbor_types::TypeId, val: &IncomingValue) -> Result<Datum> {
    let io_ctx = cx.se.io_ctx();
    match val {
        IncomingValue::Null => Ok(Datum::Null),
        IncomingValue::UnchangedToast => Err(PgError::internal(
            "unchanged TOAST column cannot be decoded without existing row",
        )),
        IncomingValue::Text(s) => io::input(&io_ctx, col_ty, s),
        IncomingValue::Binary(b) => io::recv(&io_ctx, col_ty, b),
    }
}

pub(super) fn decode_full_row(
    cx: &ExecContext,
    td: &TableDesc,
    remote: &IncomingRelation,
    values: &[IncomingValue],
    existing: Option<&[Datum]>,
) -> Result<Vec<Datum>> {
    if values.len() != remote.columns.len() {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!(
                "logical replication tuple column count {} does not match relation \"{}\" ({})",
                values.len(),
                remote.name,
                remote.columns.len()
            ),
        ));
    }
    let mut row: Vec<Datum> = td
        .cols
        .iter()
        .enumerate()
        .map(|(slot, col)| {
            if let Some(old) = existing.and_then(|r| r.get(slot)) {
                old.clone()
            } else {
                col.missing.clone().unwrap_or(Datum::Null)
            }
        })
        .collect();

    for (rcol, rval) in remote.columns.iter().zip(values.iter()) {
        let Some((slot, lcol)) = td
            .cols
            .iter()
            .enumerate()
            .find(|(_, c)| !c.dropped && c.name == rcol.name)
        else {
            continue;
        };
        if matches!(rval, IncomingValue::UnchangedToast) {
            if let Some(old) = existing.and_then(|r| r.get(slot)) {
                row[slot] = old.clone();
            }
            continue;
        }
        row[slot] = decode_datum(cx, lcol.ty, rval)?;
    }
    Ok(row)
}

pub(super) fn decode_match_pairs(
    cx: &ExecContext,
    td: &TableDesc,
    remote: &IncomingRelation,
    values: &[IncomingValue],
    key_only: bool,
) -> Result<Vec<(usize, Datum)>> {
    let mut pairs = Vec::new();
    let cols_iter: Vec<&IncomingColumn> = if key_only && values.len() != remote.columns.len() {
        remote.columns.iter().filter(|c| c.is_key).collect()
    } else {
        remote.columns.iter().collect()
    };
    if cols_iter.len() != values.len() {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!(
                "logical replication key/old tuple length {} does not match expected {} columns for \"{}\"",
                values.len(),
                cols_iter.len(),
                remote.name
            ),
        ));
    }
    for (rcol, rval) in cols_iter.into_iter().zip(values.iter()) {
        if key_only && !rcol.is_key {
            continue;
        }
        if matches!(rval, IncomingValue::UnchangedToast) {
            continue;
        }
        let Some((slot, lcol)) = td
            .cols
            .iter()
            .enumerate()
            .find(|(_, c)| !c.dropped && c.name == rcol.name)
        else {
            continue;
        };
        pairs.push((slot, decode_datum(cx, lcol.ty, rval)?));
    }
    Ok(pairs)
}

pub(super) fn find_matching_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    match_pairs: &[(usize, Datum)],
) -> Result<Option<(u64, Vec<Datum>)>> {
    if match_pairs.is_empty() {
        return Ok(None);
    }
    let mut cur = HeapCursor::by_rowid(td.oid);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    while let Some((rowid, row)) = cur.next(&mut ex, td, None)? {
        let mut all_match = true;
        for &(slot, ref expected) in match_pairs {
            let actual = row.get(slot).unwrap_or(&Datum::Null);
            let col_ty = td.cols[slot].ty;
            if !not_distinct(&ex.se().env, col_ty, actual, expected)? {
                all_match = false;
                break;
            }
        }
        if all_match {
            return Ok(Some((rowid, row)));
        }
    }
    Ok(None)
}
