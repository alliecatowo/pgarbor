use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::Bound;

use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{BitmapIndexScan, IndexBounds, IndexScan, KeyEq, PlanNode, RangeEnd, ScanDirection};
use pgarbor_sql::ir::ExprKind as IrKind;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::eval;
use crate::index_key::rowid_of_entry_value;
use crate::perm;
use crate::rowstore;
use crate::runtime::{Executor, RowSource};

use super::node_scan_index::IndexScanSource;
use super::node_scan_virtual::build_catalog_index_scan;
use super::{assign_cast, lock_scan_relation, require_scannable};

/// Sort `vals` by the key type, drop duplicates and, for a DESC key column, reverse so that the
/// result is in index (byte) order. Values must be non-NULL.
pub(super) fn sort_dedup(env: &dyn TypeEnv, col: &KeyColumn, mut vals: Vec<Datum>) -> Result<Vec<Datum>> {
    let mut err: Option<PgError> = None;
    vals.sort_by(|a, b| match with_collation(env, col.collation, |env| cmp_datums(env, col.ty, a, b)) {
        Ok(ord) => ord,
        Err(e) => {
            if err.is_none() {
                err = Some(e);
            }
            Ordering::Equal
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    let mut out: Vec<Datum> = Vec::with_capacity(vals.len());
    for v in vals {
        let duplicate = match out.last() {
            Some(last) => with_collation(env, col.collation, |env| cmp_datums(env, col.ty, last, &v))? == Ordering::Equal,
            None => false,
        };
        if !duplicate {
            out.push(v);
        }
    }
    if col.desc {
        out.reverse();
    }
    Ok(out)
}

/// Cartesian product of the per-column value lists, lexicographic in column order (the first
/// column varies slowest). An empty list yields no combination.
pub(super) fn cartesian(lists: Vec<Vec<Datum>>) -> Vec<Vec<Datum>> {
    let mut acc: Vec<Vec<Datum>> = vec![Vec::new()];
    for list in lists {
        let mut next: Vec<Vec<Datum>> = Vec::with_capacity(acc.len() * list.len());
        for prefix in &acc {
            for v in &list {
                let mut combo = prefix.clone();
                combo.push(v.clone());
                next.push(combo);
            }
        }
        acc = next;
    }
    acc
}

/// Values of one equality column, in index order when `sorted`. `Ok(None)` = no row can match (a NULL value).
pub(super) fn eq_column_values(ex: &mut Executor, eq: &KeyEq, col: &KeyColumn, sorted: bool) -> Result<Option<Vec<Datum>>> {
    match eq {
        KeyEq::IsNull => Ok(Some(vec![Datum::Null])),
        KeyEq::Value(e) => {
            let v = eval(ex, e, &[])?;
            if matches!(v, Datum::Null) {
                return Ok(None);
            }
            let v = assign_cast(ex, v, e.ty, col.ty)?;
            Ok(Some(vec![v]))
        }
        KeyEq::AnyOf(e) => {
            let v = eval(ex, e, &[])?;
            let arr = match v {
                Datum::Null => return Ok(None),
                Datum::Array(a) => *a,
                other => {
                    return Err(PgError::internal(format!(
                        "index scan = ANY argument is not an array: {other:?}"
                    )));
                }
            };
            let elem_ty = TypeId::of(arr.elem);
            let mut vals: Vec<Datum> = Vec::with_capacity(arr.items.len());
            for item in arr.items {
                if matches!(item, Datum::Null) {
                    continue;
                }
                vals.push(assign_cast(ex, item, elem_ty, col.ty)?);
            }
            Ok(Some(if sorted { sort_dedup(&ex.cx.se.env, col, vals)? } else { vals }))
        }
    }
}

/// SQL-level range bound value and inclusiveness. `Ok(None)` = NULL bound (no row can match).
pub(super) fn range_bound(ex: &mut Executor, end: &RangeEnd, col: &KeyColumn) -> Result<Option<(Datum, bool)>> {
    let v = eval(ex, &end.value, &[])?;
    if matches!(v, Datum::Null) {
        return Ok(None);
    }
    let v = assign_cast(ex, v, end.value.ty, col.ty)?;
    Ok(Some((v, end.inclusive)))
}

/// Borrowed view of a KV bound.
pub(super) fn bound_ref(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}


/// The rowids a btree range leads to, for a bitmap scan.
pub(crate) struct RowidSource(IndexScanSource);

impl RowidSource {
    pub fn new(n: &BitmapIndexScan, bounds: &IndexBounds, b: &mut BuildCtx) -> Result<RowidSource> {
        let scan = IndexScan {
            table: n.table.clone(),
            index: n.index.clone(),
            bounds: bounds.clone(),
            index_cond: n.index_cond.clone(),
            tested: n.tested.clone(),
            recheck_index_cond: false,
            filter: None,
            direction: ScanDirection::Forward,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![false; n.table.ncols as usize],
            index_only: None,
            method: None,
        };
        index_scan_source(&scan, b).map(RowidSource)
    }

    /// All of them, ascending. The bounds are evaluated anew on every call.
    pub fn rowids(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        let scan = &mut self.0;
        if !scan.locked {
            lock_scan_relation(ex, scan.relid, &scan.table_name)?;
            scan.locked = true;
        }
        scan.start(ex)?;
        let mut rowids = Vec::new();
        while let Some((key, value)) = scan.next_entry(ex)? {
            ex.tick(&mut scan.counter)?;
            let rowid = rowid_of_entry_value(&value)?;
            let passes = match scan.entry_passes(ex, &key, &value)? {
                Some(passes) => passes,
                None => match rowstore::get_row_for_query(ex, &scan.td, rowid)? {
                    Some((_, row)) => scan.row_passes(ex, &row)?,
                    None => false, // stale index entry
                },
            };
            if passes {
                rowids.push(rowid);
            }
        }
        rowids.sort_unstable();
        rowids.dedup();
        Ok(rowids)
    }

    /// Searches made by all calls of [`Self::rowids`].
    pub fn searches(&self) -> u64 {
        self.0.searches
    }
}

pub fn build_index_scan(node: &PlanNode, n: &IndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    if pgarbor_plan::system_index::is_indexed_catalog(n.table.oid) {
        return build_catalog_index_scan(node, n, b);
    }
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    if let Some(search) = &n.method {
        return crate::node_method_scan::build(n, search, b);
    }
    let mut source = index_scan_source(n, b)?;
    source.claim = b.participant.as_ref().and_then(|p| p.share(node)).map(crate::node_gather::Claim::new);
    Ok(Box::new(source))
}

fn index_scan_source(n: &IndexScan, b: &mut BuildCtx) -> Result<IndexScanSource> {
    let td = b.table_desc(n.table.oid)?;
    let nkeys = n.index.keys.len();
    let nrange = usize::from(n.bounds.lower.is_some() || n.bounds.upper.is_some() || n.bounds.not_null);
    let nused = n.bounds.eq.len() + nrange;
    if nused > nkeys {
        return Err(PgError::internal(format!(
            "index scan on {} constrains {} key columns but the index has {}",
            n.index.name, nused, nkeys
        )));
    }
    let entries = match &n.index_only {
        Some(_) if n.with_rowid || !n.system.is_empty() => {
            return Err(PgError::internal("an index-only scan has no row versions"));
        }
        Some(_) => Some(td.indexes.iter().position(|i| i.oid == n.index.oid).ok_or_else(|| {
            PgError::internal(format!("cache lookup failed for index {}", n.index.oid))
        })?),
        None => None,
    };
    let tested = n
        .tested
        .iter()
        .map(|&i| n.index_cond.get(i).cloned())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| PgError::internal(format!("index scan on {} tests a condition it does not have", n.index.name)))?;
    let test_entries = td.indexes.iter().position(|i| {
        let holds = |slot: usize| i.keys.iter().chain(&i.include).any(|k| k.column.map(usize::try_from) == Some(Ok(slot + 1)));
        i.oid == n.index.oid && !i.is_compared() && tested.iter().all(|c| !c.any(&mut |e| matches!(e.kind, IrKind::InputRef(s) if !holds(s as usize))))
    });
    let key_cols: Vec<KeyColumn> = n
        .index
        .keys
        .iter()
        .map(|k| KeyColumn { ty: k.ty, desc: k.descending, nulls_first: k.nulls_first, collation: k.collation })
        .collect();
    Ok(IndexScanSource {
        reads: None,
        table_reads: None,
        trail: None,
        last: None,
        relid: n.table.oid,
        table_name: n.table.name.clone(),
        td,
        index_oid: n.index.oid,
        key_cols,
        eq: n.bounds.eq.clone(),
        lower: n.bounds.lower.clone(),
        upper: n.bounds.upper.clone(),
        not_null: n.bounds.not_null,
        index_cond: n.index_cond.clone(),
        tested,
        test_entries,
        recheck: n.recheck_index_cond,
        filter: n.filter.clone(),
        backward: matches!(n.direction, ScanDirection::Backward),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        entries,
        visibility: None,
        marked: false,
        heap_fetches: 0,
        started: false,
        locked: false,
        done: false,
        counter: 0,
        removed: 0,
        searches: 0,
        claim: None,
        rechecked: 0,
        order: Vec::new(),
        range_lo: None,
        range_hi: None,
        pos: 0,
        cur: None,
        cur_done: false,
        after: None,
        tuple_bound: None,
        emitted: 0,
        stale_seen: 0,
        buf: VecDeque::new(),
    })
}
