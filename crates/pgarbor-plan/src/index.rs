//! Access path selection for base tables: seq scan vs btree index scan (PLN-05). PG references:
//! `optimizer/path/indxpath.c` (`create_index_paths`, `match_clause_to_index`,
//! `match_clause_to_indexcol`, `build_index_paths`, `index_pathkeys_are_useful`),
//! `optimizer/path/pathkeys.c` (`build_index_pathkeys`), `plancat.c` (`get_relation_info`),
//! `access/nbtree/nbtutils.c` (`_bt_preprocess_keys` for range/equality combination rules).
//!
//! ## `choose_scan(st, scan, wanted)`
//! Input: a [`LogicalScan`] over `ScanSource::Table` (virtual relations: `VirtualScan` with
//! `eq_filters` for `col = const` conjuncts, no indexes), its `quals`, and what the nodes above want of its rows
//! ([`Wanted`]: an order, and how many of them).
//! Output: a `PlanNode` of kind `SeqScan` or `IndexScan` (bind-time exprs; `needed` = all true until
//! setrefs narrows it).
//!
//! ### Qual matching (a conjunct matches key column `k` of btree index `I` when)
//! * shape `key OP value` or `value OP key` (commute with the operator's commutator for the second form),
//!   `OP` one of `=`, `<`, `<=`, `>`, `>=` (by operator name AND being a btree comparison operator of
//!   the key's type family), also `key = ANY(array)` / `key IN (...)` (ScalarArrayOp `use_or`, any array-valued expression, so parameters too), `key IS
//!   [NOT] NULL`, `key = a OR key = b` (as `key = ANY ('{a,b}')`), and for a boolean key `key`, `NOT key`, `key IS TRUE`,
//!   `key IS FALSE`;
//! * range operators must be those of the key's operator class (`~<~` and friends for
//!   `*_pattern_ops`), and the comparison collation must be the index collation;
//! * `LIKE`, `^@` and anchored regex prefixes give bounds under a pattern class or the C collation,
//!   with the pattern kept as a filter;
//! * `key` is exactly `Column{levels_up: 0, rt_index == scan.rt_index, attnum == I.keys[k].column}`
//!   (relabel-only implicit casts allowed), or for an expression key the stored expression bound and
//!   simplified like the quals;
//! * `value` contains no columns of the same level and no volatile functions (constants, params, outer
//!   references, stable functions allowed; evaluated once at scan start);
//! * operand types: same type, or same builtin btree opfamily pair (int2/int4/int8; float4/float8; text/
//!   varchar/bpchar-with-text; date/timestamp/timestamptz; numeric only with numeric); otherwise skip.
//!   When the value type differs, wrap the value in a `Cast` to the key type (planner-created implicit
//!   cast plan via `cast::plan_cast`) so the executor can encode it.
//! * Every conjunct that matches a key column is an index condition ([`build_match`]). An equality on each column of
//!   a leading prefix, then the first `lower` and `upper` end or `IS NOT NULL` on the next one, bound the range that
//!   is read; the others are tested on its entries (`IndexScan::tested`).
//! * Partial indexes (`Index::predicate`): usable when the quals imply the predicate (`crate::predicate`).
//! * Only `valid` btree indexes.
//!
//! ### Choice
//! 1. [`candidates`]: every index with a matching qual, one whose predicate the quals imply, one that holds
//!    every column the scan needs ([`index_only`]), and one that gives the wanted order in either direction.
//! 2. [`best_way`] compares their costs (`crate::scan_cost`), as a plain, index-only or bitmap scan (which may
//!    combine several indexes of any method, `crate::bitmap_paths`), with each other, with a look-up by ctid
//!    (`crate::tid`) and with a sequential scan, each with the sort, grouping and limit above it (`crate::wanted`). A
//!    way that is switched off is used for want of another.
//! 3. The inner side of a nested loop ([`Wanted::loops`]) is any of these but a scan of the whole table.
//!
//! ## Output node details
//! `IndexScan.index_cond` lists the consumed conjuncts (EXPLAIN `Index Cond`), `filter` the rest;
//! `recheck_index_cond = false` for exact bounds. `ordering` of the node is set from the index keys
//! (for the equality-prefix columns the remaining order columns) so `sort_limit` can skip a Sort.
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::{Datum, TypeId};

#[path = "index_types.rs"]
mod index_types;
#[path = "index_classify.rs"]
mod index_classify;
#[path = "index_match.rs"]
mod index_match;
#[path = "index_candidates.rs"]
mod index_candidates;

pub use index_types::{IndexMatch, MatchedQual};
pub(crate) use index_classify::{
    comparison, implied_prefix_test, is_array_condition, op_ref, strip_collate, value_ok,
};
pub(crate) use index_match::coerce_value;
pub(crate) use index_candidates::{
    allowed, candidates, catalog_choices, choices, index_only, is_unread, mark_unread, name_unread,
    unread_attnum, Candidate, Choice, Pick,
};
use index_candidates::{best_way, bitmap_candidates, direct_cost, direct_scans, tids, Way, WayCandidates};
use index_classify::collect_infos;
use index_match::fix_indexqual_operand;
use index_types::{Cmp, KeyIdentity, DEFAULT_EQ_SEL};

use crate::bitmap::Direct;
use crate::bitmap_paths;
use crate::context::PlannerState;
use crate::cost::{self, cpu_index_tuple_cost, cpu_tuple_cost, random_page_cost, seq_page_cost};
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::{
    Estimate, IndexBounds, IndexKeyRef, IndexOnly, IndexRef, IndexScan, NodeKind, OutCol,
    PlanNode, ScanDirection, SeqScan, SortKeySpec, TableRef, TidSearch, TidTest, VirtualScan,
};
use crate::proof::implied;
use crate::qual_order::in_order;
use crate::relstats::RelEstimate;
use crate::scan_cost;
use crate::simplify::make_and;
use crate::tid;
use crate::wanted::Wanted;

/// Type of attribute slot `i` (0-based) of a table reference.
pub(super) fn col_type(table: &TableRef, i: usize) -> TypeId {
    table.col_types.get(i).copied().unwrap_or(TypeId::of(0))
}

/// Placeholder names of dropped attributes (PG `........pg.dropped.N........`).
fn dropped_names(ncols: usize) -> Vec<String> {
    (1..=ncols).map(|i| format!("........pg.dropped.{i}........")).collect()
}

/// Column names of a base table, by slot (dropped columns get PG's placeholder names).
fn table_names(env: &CatalogEnv, oid: Oid, ncols: usize) -> Result<Vec<String>> {
    let rel = env
        .snapshot()
        .relation(oid)
        .ok_or_else(|| PgError::internal(format!("relation {oid} is not in the catalog snapshot")))?;
    let mut names = dropped_names(ncols);
    for c in &rel.columns {
        if c.attnum >= 1 && (c.attnum as usize) <= ncols {
            names[c.attnum as usize - 1] = c.name.clone();
        }
    }
    Ok(names)
}

/// Column names of a virtual catalog relation, by slot.
fn virtual_names(oid: Oid, ncols: usize) -> Result<Vec<String>> {
    let rel = pgarbor_catalog::vrel::lookup(oid)
        .ok_or_else(|| PgError::internal(format!("virtual relation {oid} is not registered")))?;
    let sys = rel.schema()?;
    let mut names = dropped_names(ncols);
    for c in sys.columns.iter() {
        if c.attnum >= 1 && (c.attnum as usize) <= ncols {
            names[c.attnum as usize - 1] = c.name.to_string();
        }
    }
    Ok(names)
}

pub(crate) fn estimate(rows: f64, total_cost: f64, width: u32) -> Estimate {
    Estimate { startup_cost: 0.0, total_cost, rows: rows.max(1.0), width }
}

/// Rows an index scan reads: unique point 1; equality prefix `base * 0.005^cols`; range `1/3`;
/// no bounds (ordering only) the whole table.
fn index_rows(base: f64, m: Option<&IndexMatch>) -> f64 {
    match m {
        Some(x) if x.unique_point => 1.0,
        Some(x) if x.eq_cols > 0 => base * DEFAULT_EQ_SEL.powi(x.eq_cols as i32),
        Some(x) if x.narrows() => base / 3.0,
        _ => base,
    }
}

/// Equality hints of a virtual scan: `column = value` with the column's own type, no NULLs.
fn virtual_eq_filters(env: &CatalogEnv, quals: &[BoundExpr], rt: u32) -> Vec<(i16, BoundExpr)> {
    collect_infos(env, quals, rt, false)
        .into_iter()
        .filter(|q| q.cmp == Some(Cmp::Eq) && q.value.ty.oid == q.key_ty.oid && !q.value.is_null_const())
        .filter_map(|q| match q.key {
            KeyIdentity::Column(attnum) => Some((attnum, q.value)),
            KeyIdentity::Expression(_) => None,
        })
        .collect()
}

/// Sequential scan node over `scan`.
fn seq_scan_node(st: &PlannerState, scan: &LogicalScan, table: &TableRef, out: Vec<OutCol>, vars: Vec<BoundExpr>, base: f64) -> Result<PlanNode> {
    let ncols = out.len();
    let width = cost::output_width(&out);
    let pages = (base * f64::from(width) / 8192.0).max(1.0);
    let node = SeqScan {
        table: table.clone(),
        filter: make_and(in_order(st, &scan.policies, scan.quals.clone())),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        sample: match &scan.source {
            ScanSource::Sample { sample, .. } => Some(sample.clone()),
            _ => None,
        },
        tid: None,
    };
    let mut n = st.new_node(NodeKind::SeqScan(node), out);
    n.vars = vars;
    // Read and filter every input row, but only emit the estimated matches.
    let rows = cost::estimate_scan_rows(st, scan)?;
    let total = match RelEstimate::of(st, table.oid)? {
        Some(rel) => scan_cost::sequential(&rel, &scan.quals).total,
        None => {
            let cpu = cpu_tuple_cost() + scan.quals.len() as f64 * cost::cpu_operator_cost();
            base * cpu + pages * seq_page_cost()
        }
    };
    n.est = estimate(rows, total, width);
    Ok(n)
}

/// Scan node for `TABLESAMPLE`, costed per PG 18.7 `cost_samplescan` (`costsize.c:370`) with
/// `system_samplescangetsamplesize` (`system.c:88`) and `bernoulli_samplescangetsamplesize`
/// (`bernoulli.c:86`).
fn sample_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    sample: &pgarbor_sql::ir::TableSample,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
) -> Result<PlanNode> {
    let is_virtual = table.oid < pgarbor_common::FIRST_NORMAL_OID;
    let mut n = if is_virtual {
        let width = cost::output_width(&out);
        let node = VirtualScan {
            table: table.clone(),
            system: scan.system.clone(),
            eq_filters: Vec::new(),
            filter: crate::qual_order::filter(st, scan.quals.clone()),
            sample: Some(Box::new(sample.clone())),
        };
        let mut n = st.new_node(NodeKind::VirtualScan(node), out);
        n.vars = vars;
        n.est = estimate(base, base * cpu_tuple_cost(), width);
        n
    } else {
        seq_scan_node(st, scan, table, out, vars, base)?
    };
    let rel = RelEstimate::of(st, table.oid)?;
    let (rel_pages, rel_tuples) = match &rel {
        Some(r) => (r.pages, r.tuples),
        None => ((base * f64::from(n.est.width) / 8192.0).max(1.0), base),
    };
    let samplefract = match sample.method {
        pgarbor_sql::ir::SampleMethod::System | pgarbor_sql::ir::SampleMethod::Bernoulli => {
            match strip_relabel(&sample.percent).kind {
                ExprKind::Const(Datum::Float4(v)) if v.is_finite() && (0.0..=100.0).contains(&v) => f64::from(v) / 100.0,
                ExprKind::Const(Datum::Float8(v)) if v.is_finite() && (0.0..=100.0).contains(&v) => v / 100.0,
                _ => 0.1,
            }
        }
        pgarbor_sql::ir::SampleMethod::SystemRows | pgarbor_sql::ir::SampleMethod::SystemTime => 0.1,
    };
    let is_bernoulli = sample.method == pgarbor_sql::ir::SampleMethod::Bernoulli;
    // PG: SYSTEM assumes random block access (`NextSampleBlock != NULL`); BERNOULLI scans all pages sequentially.
    let spc_page_cost = if is_bernoulli { seq_page_cost() } else { random_page_cost() };
    let sample_pages = if is_bernoulli {
        rel_pages
    } else {
        crate::relstats::clamp_rows(rel_pages * samplefract)
    };
    let sample_tuples = crate::relstats::clamp_rows(rel_tuples * samplefract);
    let qual_per_tuple = match &rel {
        Some(r) => scan.quals.iter().map(|q| r.per_row(q)).sum::<f64>() * cost::cpu_operator_cost(),
        None => scan.quals.len() as f64 * cost::cpu_operator_cost(),
    } + scan_cost::subplan_eval_cost(&st.subplans, &scan.quals);
    let sel = match &rel {
        Some(r) => r.conjunction(&scan.quals),
        None => scan.quals.iter().fold(1.0, |acc, q| acc * cost::sel_of(q)),
    };
    let rows = crate::relstats::clamp_rows(sample_tuples * sel);
    let total = spc_page_cost * sample_pages + sample_tuples * (cpu_tuple_cost() + qual_per_tuple);
    n.est = estimate(rows, total, n.est.width);
    Ok(n)
}

/// Scan of the rows `search` finds by their ctid.
fn tid_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
    search: TidSearch,
) -> Result<PlanNode> {
    let mut n = seq_scan_node(st, scan, table, out, vars, base)?;
    if let Some(rel) = RelEstimate::of(st, table.oid)? {
        let cost = scan_cost::tid_scan(&rel, &search, &scan.quals);
        n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..n.est };
    }
    if let NodeKind::SeqScan(s) = &mut n.kind {
        s.filter = make_and(in_order(st, &scan.policies, tid::left(&search, &scan.quals)));
        s.tid = Some(Box::new(search));
    }
    Ok(n)
}

/// Plan reference to a catalog index.
pub(crate) fn index_ref(idx: &Index) -> IndexRef {
    IndexRef {
        oid: idx.oid,
        name: idx.name.clone(),
        unique: idx.unique,
        primary: idx.primary,
        nulls_not_distinct: idx.nulls_not_distinct,
        keys: idx
            .key_columns()
            .iter()
            .map(|k| IndexKeyRef { column: k.column, ty: k.type_id, descending: k.descending, nulls_first: k.nulls_first, collation: k.entry_collation })
            .collect(),
    }
}

struct IndexScanSpec<'c> {
    idx: &'c Index,
    m: Option<IndexMatch>,
    direction: ScanDirection,
    ordering: Vec<SortKeySpec>,
    index_only: Option<IndexOnly>,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
    base: f64,
}

/// Index scan node over `idx` with the chosen match (or none: an ordered full index scan).
fn index_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    spec: IndexScanSpec<'_>,
) -> PlanNode {
    let IndexScanSpec { idx, m, direction, ordering, index_only, out, vars, base } = spec;
    let ncols = out.len();
    let width = cost::output_width(&out);
    let index = index_ref(idx);
    let rows = index_rows(base, m.as_ref()).max(1.0);
    let (bounds, index_cond, tested, remaining) = match m {
        Some(m) => (m.bounds, m.conds.into_iter().map(fix_indexqual_operand).collect(), m.tested, m.remaining),
        None => (IndexBounds::default(), Vec::new(), Vec::new(), scan.quals.clone()),
    };
    let node = IndexScan {
        table: table.clone(),
        index,
        bounds,
        index_cond,
        tested,
        recheck_index_cond: false,
        filter: make_and(in_order(st, &scan.policies, remaining)),
        direction,
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; ncols],
        index_only,
        method: None,
    };
    let mut n = st.new_node(NodeKind::IndexScan(node), out);
    n.vars = vars;
    mark_unread(&mut n, scan.rt_index);
    n.ordering = ordering;
    n.est = estimate(rows, rows * (random_page_cost() + cpu_index_tuple_cost()), width);
    n
}

struct DirectScanSpec<'c> {
    d: Direct<'c>,
    ordering: Vec<SortKeySpec>,
    index_only: Option<IndexOnly>,
    out: Vec<OutCol>,
    vars: Vec<BoundExpr>,
}

fn direct_scan_node(
    st: &PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    spec: DirectScanSpec<'_>,
) -> PlanNode {
    let DirectScanSpec { d, ordering, index_only, out, vars } = spec;
    let width = cost::output_width(&out);
    // Rows that will be locked or changed keep the conditions of a partial predicate, since they are checked again
    // against newer row versions.
    let guaranteed = scan.quals.iter().filter(|q| scan.with_rowid && !d.left.contains(q) && implied(st.ctx.env, &d.predicate, q));
    let filter = d.left.iter().chain(guaranteed).cloned().collect();
    let node = IndexScan {
        table: table.clone(),
        index: index_ref(d.index),
        bounds: IndexBounds::default(),
        index_cond: d.conds,
        tested: Vec::new(),
        recheck_index_cond: false,
        filter: make_and(in_order(st, &scan.policies, filter)),
        direction: ScanDirection::Forward,
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        needed: vec![true; out.len()],
        index_only,
        method: Some(d.search),
    };
    let mut n = st.new_node(NodeKind::IndexScan(node), out);
    n.vars = vars;
    mark_unread(&mut n, scan.rt_index);
    n.ordering = ordering;
    n.est.width = width;
    n
}

/// Pick the access path for a base-table scan (module docs).
pub fn choose_scan(st: &mut PlannerState, scan: &LogicalScan, wanted: &Wanted) -> Result<PlanNode> {
    let plan = choose(st, scan, wanted)?;
    plan.ok_or_else(|| PgError::internal("a table has no access path"))
}

/// The first row in the order `keys`, if an index has it (PG `build_minmax_path`).
pub(crate) fn first_in_order(st: &mut PlannerState, scan: &LogicalScan, keys: Vec<SortKeySpec>) -> Result<Option<PlanNode>> {
    choose(st, scan, &Wanted { keys, first: true, ..Wanted::default() })
}


fn choose(st: &mut PlannerState, scan: &LogicalScan, wanted: &Wanted) -> Result<Option<PlanNode>> {
    let (table, is_virtual) = match &scan.source {
        ScanSource::Table { table, is_virtual } => (table, *is_virtual),
        ScanSource::Sample { table, .. } => (table, table.oid < pgarbor_common::FIRST_NORMAL_OID),
        _ => return Err(PgError::internal("access path selection needs a base table scan")),
    };
    let rt = scan.rt_index;
    let ncols = table.ncols as usize;
    let names = if is_virtual && st.ctx.env.snapshot().sequence(table.oid).is_some() {
        // `SELECT * FROM seq` (sequence.c): last_value, log_cnt, is_called.
        vec!["last_value".to_string(), "log_cnt".to_string(), "is_called".to_string()]
    } else if is_virtual && table.oid < pgarbor_common::FIRST_NORMAL_OID {
        virtual_names(table.oid, ncols)?
    } else {
        table_names(st.ctx.env, table.oid, ncols)?
    };
    let out: Vec<OutCol> = names
        .into_iter()
        .enumerate()
        .map(|(i, name)| OutCol { name, ty: col_type(table, i) })
        .collect();
    let vars: Vec<BoundExpr> = out
        .iter()
        .enumerate()
        .map(|(i, c)| BoundExpr::column(0, rt, (i + 1) as i16, c.ty))
        .collect();
    let base = if is_virtual { cost::VIRTUAL_REL_ROWS } else { cost::table_rows(st, scan)? };
    let quals = &scan.quals;

    // Nothing but an index will do.
    let only_index = wanted.first;
    if only_index && (is_virtual || matches!(scan.source, ScanSource::Sample { .. })) {
        return Ok(None);
    }
    if let ScanSource::Sample { sample, .. } = &scan.source {
        return sample_scan_node(st, scan, table, sample, out, vars, base).map(Some);
    }
    if let Some(n) = crate::foreign::scan_node(st, scan, table, &out, &vars, base) {
        return Ok(Some(n));
    }

    if is_virtual {
        if let Some(n) = catalog_index_scan(st, scan, table, &out, &vars, wanted)? {
            return Ok(Some(n));
        }
        let width = cost::output_width(&out);
        let node = VirtualScan {
            table: table.clone(),
            system: scan.system.clone(),
            eq_filters: virtual_eq_filters(st.ctx.env, quals, rt),
            filter: crate::qual_order::filter(st, quals.clone()),
            sample: None,
        };
        let mut n = st.new_node(NodeKind::VirtualScan(node), out);
        n.vars = vars;
        // Virtual relations retain their fixed cardinality. Applying table
        // selectivity here also changes which side of catalog joins builds.
        n.est = estimate(base, base * cpu_tuple_cost(), width);
        return Ok(Some(n));
    }

    let mut tids = tids(st, scan, false);
    if tids.iter().any(|t| t.tests.contains(&TidTest::Current)) {
        return tid_scan_node(st, scan, table, out, vars, base, tids.remove(0)).map(Some);
    }
    if wanted.loops.is_some() {
        // PostgreSQL takes nothing but `ctid = value` from another table.
        tids.retain(|t| matches!(t.tests[..], [TidTest::Equal(_)]));
    }
    let mut all = candidates(st, scan, table, wanted)?;
    let direct = direct_scans(st, scan, table, wanted)?;
    let mut direct: Vec<(Direct, Option<IndexOnly>)> =
        direct.into_iter().map(|d| (index_only(st, scan, d.index, &d.predicate), d)).map(|(only, d)| (d, only)).collect();
    let options = &st.ctx.options;
    let mut rel = RelEstimate::of(st, table.oid)?;
    if let (Some(rel), Some(loops)) = (&mut rel, wanted.loops) {
        rel.loops = loops.max(1.0);
    }
    let way = match &rel {
        Some(rel) => {
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || quals.is_empty());
            let mut bitmap = || bitmap_paths::best(st, scan, table, &vars, rel, &b_all);
            match &wanted.pick {
                None => {
                    let bitmap = bitmap()?;
                    best_way(
                        st.ctx.env,
                        options,
                        &st.subplans,
                        scan,
                        wanted,
                        rel,
                        WayCandidates { all: &all, direct: &direct, bitmap, tids },
                    )
                }
                Some(Pick::Seq) => Some(Way::Seq),
                Some(Pick::Index(oid, dir)) => all.iter().position(|c| c.idx.oid == *oid && c.dir == *dir).map(Way::Index),
                Some(Pick::Bitmap) => bitmap()?.map(Way::Bitmap),
                Some(Pick::Tid(i)) if *i < tids.len() => Some(Way::Tid(tids.swap_remove(*i))),
                Some(Pick::Tid(_)) => None,
                Some(Pick::Direct(i)) => Some(Way::Direct(*i)),
            }
        }
        None => Some(Way::Seq),
    };
    let i = match (way, &rel) {
        (Some(Way::Index(i)), _) if i < all.len() => i,
        (Some(Way::Direct(i)), Some(rel)) if i < direct.len() => {
            let (d, only) = direct.swap_remove(i);
            let cost = direct_cost(rel, &d, only.is_some());
            let rows = cost::estimate_scan_rows(st, scan)?;
            let ordering = if d.search.order_by.is_empty() { Vec::new() } else { wanted.keys.clone() };
            let mut n = direct_scan_node(
                st,
                scan,
                table,
                DirectScanSpec { d, ordering, index_only: only, out, vars },
            );
            n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: n.est.width };
            return Ok(Some(n));
        }
        (Some(Way::Tid(search)), _) => return tid_scan_node(st, scan, table, out, vars, base, search).map(Some),
        (Some(Way::Bitmap(path)), Some(rel)) => return Ok(Some(path.heap_scan(st, scan, table, out, vars, rel))),
        _ if only_index => return Ok(None),
        _ => return seq_scan_node(st, scan, table, out, vars, base).map(Some),
    };
    let c = all.swap_remove(i);
    let search = rel.as_ref().map(|r| scan_cost::btree_search(r, c.idx, &c.predicate, c.m.as_ref()));
    let cost = rel.as_ref().zip(search.as_ref()).map(|(rel, search)| scan_cost::index_scan(rel, search, c.left(st.ctx.env, quals), c.only.is_some()));
    // A condition the partial predicate already guarantees needs no filter. Rows that will be locked or
    // changed keep it, since it is rechecked against newer row versions.
    let Candidate { idx, predicate, mut m, dir, ordering, only, .. } = c;
    let rows = cost::estimate_scan_rows(st, scan)?;
    let mut scan = scan.clone();
    if !scan.with_rowid && !predicate.is_empty() {
        match &mut m {
            Some(m) => m.remaining.retain(|q| !implied(st.ctx.env, &predicate, q)),
            None => scan.quals.retain(|q| !implied(st.ctx.env, &predicate, q)),
        }
    }
    let mut n = index_scan_node(
        st,
        &scan,
        table,
        IndexScanSpec { idx, m, direction: dir, ordering, index_only: only, out, vars, base },
    );
    if let Some(c) = cost {
        n.est = Estimate { startup_cost: c.startup, total_cost: c.total, rows, width: n.est.width };
    }
    Ok(Some(n))
}

/// The index or bitmap scan of a system catalog, where one with a condition or in the wanted order is
/// cheapest.
fn catalog_index_scan(
    st: &mut PlannerState,
    scan: &LogicalScan,
    table: &TableRef,
    out: &[OutCol],
    vars: &[BoundExpr],
    wanted: &Wanted,
) -> Result<Option<PlanNode>> {
    // Row ids and system columns are numbered over the whole catalog.
    if !crate::system_index::scans_by_index(scan, table) {
        return Ok(None);
    }
    let Some(mut rel) = crate::system_index::estimate(st, table.oid) else { return Ok(None) };
    if let Some(loops) = wanted.loops {
        rel.loops = loops.max(1.0);
    }
    let mut all = candidates(st, scan, table, wanted)?;
    let i = match &wanted.pick {
        // The search over paths has chosen.
        Some(Pick::Bitmap) => {
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || scan.quals.is_empty());
            let bitmap = bitmap_paths::best(st, scan, table, vars, &rel, &b_all)?;
            return Ok(bitmap.map(|path| path.heap_scan(st, scan, table, out.to_vec(), vars.to_vec(), &rel)));
        }
        Some(Pick::Index(oid, dir)) => all.iter().position(|c| c.idx.oid == *oid && c.dir == *dir).unwrap_or(all.len()),
        Some(_) => return Ok(None),
        None => {
            all.retain(|c| c.ordered && !wanted.keys.is_empty() || c.m.as_ref().is_some_and(IndexMatch::narrows));
            let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || scan.quals.is_empty());
            let bitmap = bitmap_paths::best(st, scan, table, vars, &rel, &b_all)?;
            if all.is_empty() && bitmap.is_none() {
                return Ok(None);
            }
            match best_way(
                st.ctx.env,
                &st.ctx.options,
                &st.subplans,
                scan,
                wanted,
                &rel,
                WayCandidates { all: &all, direct: &[], bitmap, tids: Vec::new() },
            ) {
                Some(Way::Index(i)) => i,
                Some(Way::Bitmap(path)) => return Ok(Some(path.heap_scan(st, scan, table, out.to_vec(), vars.to_vec(), &rel))),
                _ => return Ok(None),
            }
        }
    };
    if i >= all.len() {
        return Ok(None);
    }
    let c = all.swap_remove(i);
    let search = scan_cost::btree_search(&rel, c.idx, &c.predicate, c.m.as_ref());
    let cost = scan_cost::index_scan(&rel, &search, c.left(st.ctx.env, &scan.quals), c.only.is_some());
    let rows = rel.rows(&scan.quals);
    let Candidate { idx, m, dir, ordering, only, .. } = c;
    let mut n = index_scan_node(
        st,
        scan,
        table,
        IndexScanSpec {
            idx,
            m,
            direction: dir,
            ordering,
            index_only: only,
            out: out.to_vec(),
            vars: vars.to_vec(),
            base: rows,
        },
    );
    n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: n.est.width };
    Ok(Some(n))
}

#[cfg(test)]
#[path = "index_tests.rs"]
mod tests;
