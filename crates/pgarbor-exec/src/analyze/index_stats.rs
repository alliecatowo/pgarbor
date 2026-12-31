//! Index statistics computation for `ANALYZE` and `VACUUM`.

use pgarbor_catalog::model::stats::{index_pages, IndexStats};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::physical::{btree_dedup_pages, value_size};
use pgarbor_types::Datum;

use super::column::column_stats;
use super::{evaluate, expression_spec, slot, Rows, Sampler};
use crate::context::ExecContext;
use crate::eval;
use crate::index_method::{self, compared};
use crate::relsize;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{IndexDesc, TableDesc};

/// A sample of the rows of `td` that satisfy `predicate`, and how many do. The rows are read one at
/// a time: a rebuild must not need memory in proportion to the table.
fn matching_rows(cx: &mut ExecContext, td: &TableDesc, predicate: &BoundExpr) -> Result<(Vec<Vec<Datum>>, usize)> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let mut sampler = Sampler::new(SAMPLE_ROWS, u64::from(td.oid));
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((slot, row)) = cursor.next(&mut ex, td, None)? {
        ex.tick(&mut ticks)?;
        if eval::eval(&mut ex, predicate, &row)? == Datum::Bool(true) {
            sampler.push(slot, row, None);
        }
    }
    Ok(sampler.finish())
}

/// Rows sampled where no statistics target asks for more (PG `default_statistics_target` 100).
const SAMPLE_ROWS: usize = 30_000;

/// What the estimates of an index are taken from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Scope {
    /// ANALYZE: the sampled rows.
    Sample,
    /// VACUUM: the sampled rows for an index with an entry for every row, else what is stored of the
    /// index. Expressions and predicates are not evaluated again.
    Entries,
    /// The index was just rebuilt: as [`Scope::Entries`], but the methods without one B-tree entry
    /// for each row are measured by evaluating them.
    Rebuilt,
}

impl Scope {
    /// Whether an index is measured by the rows of its table, outside of ANALYZE.
    fn reads_rows(self, idx: &IndexDesc) -> bool {
        is_plain(idx) || (self == Scope::Rebuilt && index_method::handles(idx))
    }

    /// How many rows [`own_rows`] must keep for this scope, outside of ANALYZE.
    pub(super) fn want(self, td: &TableDesc) -> usize {
        if td.indexes.iter().any(|i| self.reads_rows(i)) {
            SAMPLE_ROWS
        } else {
            0
        }
    }
}

/// An index over columns of all rows: nothing to evaluate, and an entry for every row.
fn is_plain(idx: &IndexDesc) -> bool {
    idx.predicate.is_none() && idx.keys.iter().all(|k| k.expr.is_none())
}

/// An index, its pages, and those the entries of the live rows need.
pub(super) type IndexSize = (Oid, u32, u32);

/// The size of `idx` with `entries` entries of `key_size` bytes for the live rows of `own`.
fn index_size(
    cx: &ExecContext, own: &Rows, idx: &IndexDesc, entries: usize, key_size: usize, groups: Option<&[u64]>,
) -> Result<IndexSize> {
    let needed = match groups {
        Some(groups) => btree_dedup_pages(groups.iter().copied(), key_size),
        None => u32::try_from(index_pages(idx.method, entries as u64, key_size)).unwrap_or(0),
    };
    let pages = match &own.space {
        Some(space) => space.index_pages(cx, idx, entries as u64, key_size, groups)?,
        None => needed,
    };
    Ok((idx.oid, pages, needed))
}

/// `pg_class` estimates and expression statistics of every index of `td`, and its size.
pub(super) fn index_stats(
    cx: &mut ExecContext, td: &TableDesc, own: &Rows, target: Option<usize>, scope: Scope,
) -> Result<(Vec<IndexStats>, Vec<IndexSize>)> {
    let rows = &own.rows;
    let mut out = Vec::new();
    let mut sizes = Vec::new();
    for idx in &td.indexes {
        let has_expr = idx.keys.iter().any(|k| k.expr.is_some());
        // ANALYZE evaluates a partial index's predicate whether or not it collects expression
        // statistics (PG `compute_index_stats`); without one it has nothing to count.
        let from_rows = match scope {
            Scope::Sample => idx.predicate.is_some() || !(rows.is_empty() || (target.is_none() && has_expr)),
            Scope::Entries | Scope::Rebuilt => scope.reads_rows(idx) && (own.total == 0 || !rows.is_empty()),
        };
        if !from_rows {
            let (stats, size) = stored_index_stats(cx, td.oid, own, idx)?;
            out.push(stats);
            sizes.push(size);
            continue;
        }
        // A rebuilt partial index holds an exact number of entries, which no sample tells.
        let (kept, matching) = match &idx.predicate {
            Some(p) if scope == Scope::Rebuilt => {
                let (kept, matching) = matching_rows(cx, td, p)?;
                (kept, Some(matching))
            }
            Some(p) => {
                let verdicts = evaluate(cx, p, rows)?;
                let kept = rows.iter().zip(verdicts).filter(|(_, v)| *v == Datum::Bool(true)).map(|(r, _)| r.clone());
                (kept.collect(), None)
            }
            None => (rows.clone(), None),
        };
        let entries = matching
            .unwrap_or_else(|| (kept.len() as f64 * own.total as f64 / rows.len().max(1) as f64).ceil() as usize);
        // No rows, or expression keys that are not to be evaluated: only the count is new.
        if scope == Scope::Sample && (rows.is_empty() || (target.is_none() && has_expr)) {
            let (stats, size) = stored_index_stats(cx, td.oid, own, idx)?;
            out.push(IndexStats { tuples: entries as f32, ..stats });
            sizes.push(size);
            continue;
        }
        let mut columns = Vec::new();
        let mut key_size = 0;
        for (i, key) in idx.keys.iter().enumerate() {
            let values = match (&key.expr, key.column) {
                (Some(e), _) => evaluate(cx, e, &kept)?,
                (None, Some(attnum)) => kept.iter().map(|r| slot(r, attnum)).collect(),
                (None, None) => Vec::new(),
            };
            let mut widths = 0;
            for v in values.iter().filter(|v| !v.is_null()) {
                widths += value_size(&cx.se.env, key.ty.oid, v)?;
            }
            key_size += widths / values.len().max(1);
            if let (Some(target), Some(_), false) = (target, &key.expr, kept.is_empty()) {
                let attnum = i16::try_from(i + 1).map_err(|_| PgError::internal("too many index columns"))?;
                let spec = expression_spec(cx, attnum, key.ty, false, target);
                columns.push(column_stats(&cx.se.env, &spec, &values, entries as f64)?);
            }
        }
        for attnum in idx.include.iter().filter_map(|k| k.column) {
            let mut widths = 0;
            for v in kept.iter().map(|r| slot(r, attnum)).filter(|v| !v.is_null()) {
                let ty = td.col(attnum).map_or(0, |c| c.ty.oid);
                widths += value_size(&cx.se.env, ty, &v)?;
            }
            key_size += widths / kept.len().max(1);
        }
        let groups = (relsize::deduplicates(&cx.se.env, idx)
            && idx.keys.iter().all(|k| k.expr.is_none())
            && kept.len() == entries
            && !kept.is_empty())
        .then(|| {
            let mut map: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            for r in &kept {
                *map.entry(relsize::key_hash(&cx.se.env, idx, r, None)?).or_default() += 1;
            }
            Ok::<Vec<u64>, PgError>(map.into_values().collect())
        })
        .transpose()?;
        let size = index_size(cx, own, idx, entries, key_size, groups.as_deref())?;
        sizes.push(size);
        out.push(IndexStats {
            index: idx.oid,
            pages: i32::try_from(size.1).unwrap_or(i32::MAX),
            tuples: entries as f32,
            columns,
        });
    }
    Ok((out, sizes))
}

/// The estimates of an index whose expressions or predicate are not evaluated again: from its stored
/// entries, or the existing ones for an access method that does not store one entry for each row. A
/// compared btree does store one, with its keys in the value.
fn stored_index_stats(cx: &ExecContext, table: Oid, own: &Rows, idx: &IndexDesc) -> Result<(IndexStats, IndexSize)> {
    let (size, tuples) = if index_method::handles(idx) && !idx.is_compared() {
        let snap = cx.se.env.snapshot();
        let old = snap.relation_stats(table).and_then(|s| s.index(idx.oid));
        let pages = u32::try_from(old.map_or_else(|| index_pages(idx.method, 0, 0), |s| s.pages)).unwrap_or(0);
        let tuples = if idx.predicate.is_none() { own.total as f32 } else { old.map_or(0.0, |s| s.tuples) };
        ((idx.oid, pages, pages), tuples)
    } else {
        let mut bytes = 0;
        let mut entries = 0;
        for entry in cx.txn.scan_prefix(&idx.oid.to_be_bytes())? {
            let (key, value) = entry?;
            bytes += if idx.is_compared() {
                let mut width = 0;
                for (v, k) in compared::decode(&value)?.keys.iter().zip(&idx.keys).filter(|(v, _)| !v.is_null()) {
                    width += value_size(&cx.se.env, k.ty.oid, v)?;
                }
                width
            } else {
                key.len().saturating_sub(if idx.unique { 4 } else { 12 })
            };
            entries += 1;
        }
        (index_size(cx, own, idx, entries, bytes / entries.max(1), None)?, entries as f32)
    };
    let pages = i32::try_from(size.1).unwrap_or(i32::MAX);
    Ok((IndexStats { index: idx.oid, pages, tuples, columns: Vec::new() }, size))
}
