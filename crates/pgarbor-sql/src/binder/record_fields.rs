//! The fields of a `record` value whose structure only the query below shows (PG
//! `expandRecordVariable`): a column of a sub-SELECT or WITH query is followed to the expression
//! that makes it, and a whole-row reference has the columns of its range entry.

use pgarbor_types::{oids, TypeId};

use super::context::Binder;
use crate::ir::{BoundExpr, BoundQuery, ExprKind, QueryBody, RangeEntry, RangeKind};

pub(super) type Fields = Vec<(String, TypeId)>;

/// The range tables from the outermost query down to the one the expression belongs to.
type Levels<'a> = Vec<&'a [RangeEntry]>;

/// The fields of `value`, an expression of the query being bound.
pub(super) fn fields_of(b: &Binder<'_>, value: &BoundExpr) -> Option<Fields> {
    let levels: Levels<'_> = b.scopes.iter().map(|s| s.range_table.as_slice()).collect();
    expand(b, &levels, value).or_else(|| super::cte_search::depth_record_fields(b, &levels, value))
}

/// The fields of each `record` output column of a WITH query, by column position.
pub(super) fn of_outputs(b: &Binder<'_>, query: &BoundQuery) -> Vec<(usize, Fields)> {
    let QueryBody::Select(select) = &query.body else { return Vec::new() };
    let mut levels: Levels<'_> = b.scopes.iter().map(|s| s.range_table.as_slice()).collect();
    levels.push(&select.range_table);
    let outputs = select.target_list.iter().filter(|t| !t.junk);
    outputs
        .enumerate()
        .filter(|(_, t)| t.expr.ty.oid == oids::RECORD)
        .filter_map(|(i, t)| Some((i, expand(b, &levels, &t.expr)?)))
        .collect()
}

fn expand(b: &Binder<'_>, levels: &Levels<'_>, value: &BoundExpr) -> Option<Fields> {
    match &value.kind {
        ExprKind::Row(row) => Some(row.names.iter().cloned().zip(row.args.iter().map(|a| a.ty)).collect()),
        ExprKind::FuncCall(call) => {
            let outs = super::from::function_out_columns(b, Some(call.func), value);
            (!outs.is_empty()).then(|| outs.into_iter().map(|(name, ty)| (name, TypeId::of(ty))).collect())
        }
        ExprKind::Cast(cast) if value.ty.oid == oids::RECORD => expand(b, levels, &cast.arg),
        ExprKind::Column(var) => {
            let level = levels.len().checked_sub(1 + var.levels_up as usize)?;
            let entry = levels.get(level)?.get((var.rt_index as usize).checked_sub(1)?)?;
            if var.attnum == 0 {
                let columns = entry.columns.iter().filter(|c| !c.dropped);
                return Some(columns.map(|c| (c.name.clone(), c.ty)).collect());
            }
            let column = usize::try_from(var.attnum).ok()?.checked_sub(1)?;
            match &entry.kind {
                RangeKind::Subquery { query } => {
                    let QueryBody::Select(select) = &query.body else { return None };
                    let output = select.target_list.iter().filter(|t| !t.junk).nth(column)?;
                    let mut below: Levels<'_> = levels.get(..=level)?.to_vec();
                    below.push(&select.range_table);
                    expand(b, &below, &output.expr)
                }
                RangeKind::Cte { cte_index, levels_up, .. } => {
                    let owner = level.checked_sub(*levels_up as usize)?;
                    let frame = b.cte_frames.iter().rev().find(|f| f.scope == owner)?;
                    let cte = frame.entries.iter().find(|e| e.index == *cte_index)?;
                    cte.record_fields.iter().find(|(i, _)| *i == column).map(|(_, f)| f.clone())
                }
                _ => None,
            }
        }
        _ => None,
    }
}
