//! Index candidate enumeration, index-only checks, and cost-based access-path choice.
use pgarbor_catalog::index_am::{self, KeyRule};
use pgarbor_catalog::model::{IndexKey, IndexMethod};
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_types::TypeId;

use super::index_classify::collect_infos;
use super::index_match::{build_match, index_ordering, index_usable, IndexOrderSpec};
use super::index_types::IndexMatch;
use crate::bitmap::{self, Direct};
use crate::bitmap_paths::{self, Path};
use crate::context::{PlanOptions, PlannerState};
use crate::logical::LogicalScan;
use crate::paths;
use crate::plan::{
    IndexOnly, IndexScan, KeyEq, NodeKind, PlanNode, ScanDirection, SortKeySpec, TableRef,
    TidSearch, TidTest,
};
use crate::proof::implied;
use crate::qual_order::may_go_first;
use crate::relstats::RelEstimate;
use crate::scan_cost::{self, Cost};
use crate::simplify::{simplify_expr, split_conjuncts};
use crate::tid;
use crate::wanted::Wanted;

/// A btree index that can serve one scan.
#[derive(Clone)]
pub(crate) struct Candidate<'c> {
    pub idx: &'c Index,
    /// Conjuncts of the partial index predicate, which the quals imply.
    pub predicate: Vec<BoundExpr>,
    /// `None` when no condition matches a key.
    pub m: Option<IndexMatch>,
    pub(super) dir: ScanDirection,
    /// The order in which the entries are read.
    pub(crate) ordering: Vec<SortKeySpec>,
    /// The order is the wanted one.
    pub(super) ordered: bool,
    /// The index holds everything the scan reads.
    pub(crate) only: Option<IndexOnly>,
}

impl Candidate<'_> {
    /// The conditions a scan of the index still has to test. The partial predicate guarantees some.
    pub(super) fn left<'q>(&'q self, env: &'q CatalogEnv, quals: &'q [BoundExpr]) -> impl Iterator<Item = &'q BoundExpr> {
        let left = self.m.as_ref().map_or(quals, |m| &m.remaining);
        left.iter().filter(|q| !implied(env, &self.predicate, q))
    }
}

/// The btree indexes worth a look for `scan`, newest first: PostgreSQL's order, which decides between
/// equally good ones.
pub(crate) fn candidates<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: &TableRef,
    wanted: &Wanted,
) -> Result<Vec<Candidate<'c>>> {
    let every = wanted.pick.is_some();
    let env: &'c CatalogEnv = st.ctx.env;
    let rt = scan.rt_index;
    let allowed = allowed(env, scan);
    let infos = collect_infos(env, &allowed, rt, false);
    let mut simplified = Vec::with_capacity(wanted.keys.len());
    for k in &wanted.keys {
        simplified.push(simplify_expr(st, k.expr.clone())?);
    }
    let mut indexes: Vec<&Index> = crate::system_index::indexes_of(env, table.oid);
    indexes.retain(|i| env.index_covers_snapshot(i));
    indexes.sort_by_key(|i| std::cmp::Reverse(i.oid));
    let mut out = Vec::new();
    for idx in indexes {
        if idx.key_columns().iter().any(|k| index_am::is_extension_btree(env, k.opclass)) {
            continue;
        }
        let Some(usable) = index_usable(st, idx, table.oid, rt, &scan.quals)? else { continue };
        // What the partial predicate guarantees is no index condition either, unless rows will be locked or changed
        // (PG `check_index_predicates`).
        let matched: Vec<BoundExpr> =
            allowed.iter().filter(|q| scan.with_rowid || usable.predicate.is_empty() || !implied(env, &usable.predicate, q)).cloned().collect();
        // The descriptions of the conditions say where each one stands among them.
        let own = (matched.len() < allowed.len()).then(|| collect_infos(env, &matched, rt, false));
        let mut m = build_match(env, idx, &usable, &matched, own.as_ref().unwrap_or(&infos), rt, false);
        if let Some(m) = &mut m {
            m.remaining.extend(scan.quals.iter().filter(|q| !allowed.contains(q)).cloned());
        }
        let fixed = m.as_ref().map_or(0, |m| m.bounds.eq.iter().take_while(|e| matches!(e, KeyEq::Value(_))).count());
        // A boolean column that a condition fixes is no member of a class with a constant, so it stays part of the order
        // when rows are wanted in its order (PG `indexcol_is_bool_constant_for_query`).
        let sorted_by = |key: &IndexKey| {
            key.column.is_some_and(|attnum| {
                usize::try_from(attnum - 1).is_ok_and(|i| super::col_type(table, i) == TypeId::BOOL)
                    && wanted.keys.iter().any(|w| matches!(&w.expr.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum))
            })
        };
        let fixed = idx.key_columns().iter().take(fixed).position(sorted_by).unwrap_or(fixed);
        let order_spec = IndexOrderSpec {
            keys: idx.key_columns(),
            exprs: &usable.exprs,
            skip: fixed,
            rt,
            table,
            wanted: &wanted.keys,
            simplified: &simplified,
        };
        let ordering = |dir| index_ordering(env, &order_spec, dir);
        let only = index_only(st, scan, idx, &usable.predicate);
        let forward = ordering(ScanDirection::Forward);
        let mut found = Vec::with_capacity(2);
        let ordered = wanted.given_by(&forward);
        if every || ordered || m.is_some() || only.is_some() || !usable.predicate.is_empty() {
            found.push((ScanDirection::Forward, forward, ordered));
        }
        let backward = ordering(ScanDirection::Backward);
        if every || wanted.given_by(&backward) {
            found.push((ScanDirection::Backward, backward, true));
        }
        for (dir, ordering, ordered) in found {
            out.push(Candidate { idx, predicate: usable.predicate.clone(), m: m.clone(), dir, ordering, ordered, only: only.clone() });
        }
    }
    Ok(out)
}

/// The scans of indexes of other methods than btree that return their rows one at a time.
pub(super) fn direct_scans<'c>(st: &mut PlannerState<'c>, scan: &LogicalScan, table: &TableRef, wanted: &Wanted) -> Result<Vec<Direct<'c>>> {
    let allowed = allowed(st.ctx.env, scan);
    let mut keys = Vec::with_capacity(wanted.keys.len());
    for k in &wanted.keys {
        keys.push(SortKeySpec { expr: simplify_expr(st, k.expr.clone())?, ..k.clone() });
    }
    let covers = |st: &PlannerState, idx: &Index, predicate: &[BoundExpr]| index_only(st, scan, idx, predicate).is_some();
    bitmap::direct_scans(st, table, scan.rt_index, &allowed, &scan.quals, &keys, &covers)
}

/// Adjust cost for pgvector HNSW/IVFFlat KNN scans. Returns `false` if a vector index is offered
/// without an ordering operator (vector indexes only answer `ORDER BY <op> $1`).
fn adjust_vector_cost(env: &CatalogEnv, rel: &RelEstimate, d: &Direct, cost: &mut Cost) -> bool {
    let Some(am) = pgarbor_catalog::index_am::vector_am_of(env, d.index.user_am) else {
        return true;
    };
    if d.search.order_by.is_empty() {
        return false;
    }
    let log_n = rel.tuples.max(2.0).log2();
    let startup = match am {
        pgarbor_catalog::index_am::VectorAm::Hnsw => (log_n * 0.5).max(0.01),
        pgarbor_catalog::index_am::VectorAm::Ivfflat => (rel.tuples.max(1.0).sqrt() * 0.25).max(0.01),
    };
    cost.startup = cost.startup.min(startup);
    cost.total = (cost.startup + rel.tuples.max(1.0) * 0.001).min(cost.total);
    true
}

/// Cost of `d`, a scan of an index of another method than btree (`only`: it reads nothing else).
pub(super) fn direct_cost(rel: &RelEstimate, d: &Direct, only: bool) -> Cost {
    let search = scan_cost::method_search(rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
    scan_cost::index_scan(rel, &search, &d.left, only)
}

/// Table columns the entries of `idx` hold (`amcanreturn`), in index order. A column that is also a key whose entries
/// do not lead back to the value is not among them.
fn returned_columns(env: &CatalogEnv, idx: &Index) -> Vec<i16> {
    if idx.key_columns().iter().all(|k| index_am::key_rule(env, k.opclass) == Some(KeyRule::Ordered)) {
        return idx.referenced_columns();
    }
    // Entries ordered by a function of the user are not laid out like the others.
    if idx.method == IndexMethod::Btree {
        return Vec::new();
    }
    let keys = idx.key_columns().len();
    let returned = |i: usize, k: &IndexKey| {
        let opclass = (i < keys).then_some(k.opclass);
        index_am::returnable(env, idx.method, i + 1, opclass).unwrap_or(opclass.is_none())
    };
    let columns = |wanted: bool| {
        let of = idx.keys.iter().enumerate().filter(move |(i, k)| returned(*i, k) == wanted);
        of.filter_map(|(_, k)| k.column).collect::<Vec<i16>>()
    };
    let lost = columns(false);
    let mut out: Vec<i16> = Vec::new();
    for c in columns(true) {
        if !lost.contains(&c) && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// What an index-only scan of `idx` would read, when that is all `scan` needs (PG `check_index_only`).
/// A column needed only for a condition that the partial `predicate` guarantees does not count.
pub(crate) fn index_only(st: &PlannerState, scan: &LogicalScan, idx: &Index, predicate: &[BoundExpr]) -> Option<IndexOnly> {
    if !st.ctx.options.enable_indexonlyscan || scan.with_rowid || !scan.system.is_empty() {
        return None;
    }
    let reads = scan.reads.as_ref()?;
    let columns = returned_columns(st.ctx.env, idx);
    if columns.is_empty() {
        return None;
    }
    let tested_here = !predicate.is_empty() && reads.tested_by.iter().all(|q| scan.quals.contains(q));
    let mut tested: Vec<ColumnRef> = Vec::new();
    for q in scan.quals.iter().filter(|q| !implied(st.ctx.env, predicate, q)) {
        q.collect_columns(0, &mut tested);
    }
    let read = reads.columns.iter().filter(|a| !(tested_here && reads.only_tested.contains(a)));
    let tested = tested.iter().filter(|c| c.rt_index == scan.rt_index).map(|c| &c.attnum);
    let covered = read.chain(tested).all(|a| columns.contains(a));
    // A key that is an expression comes back only from a btree.
    let all_returnable = idx.method == IndexMethod::Btree
        || idx.keys.iter().all(|k| k.column.is_some_and(|c| columns.contains(&c)));
    covered.then_some(IndexOnly { columns, all_returnable, listed: None })
}

/// Attribute number of the variable that stands for column `attnum` where an index-only scan leaves it
/// NULL. No expression names it, so a use of the column that the planner did not foresee is an error.
pub(crate) fn unread_attnum(attnum: i16) -> i16 {
    i16::MIN.saturating_add(attnum)
}

/// Whether `e` is a slot an index-only scan does not fill.
pub(crate) fn is_unread(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum < i16::MIN / 2)
}

/// Give the slots that `node`, a scan of range entry `rt`, does not fill their stand-ins.
pub(crate) fn mark_unread(node: &mut PlanNode, rt: u32) {
    let NodeKind::IndexScan(IndexScan { index_only: Some(only), .. }) = &node.kind else { return };
    for (attnum, var) in (1i16..).zip(node.vars.iter_mut()) {
        if !only.columns.contains(&attnum) {
            *var = BoundExpr::column(0, rt, unread_attnum(attnum), var.ty);
        }
    }
}

/// Make `exprs`, which pass on a whole row, name the unfilled slots of the input `vars` as it does.
pub(crate) fn name_unread(exprs: &mut [BoundExpr], vars: &[BoundExpr]) {
    let unread: Vec<(u32, i16)> = vars.iter().filter(|v| is_unread(v)).filter_map(column_of).collect();
    if unread.is_empty() {
        return;
    }
    for e in exprs {
        let ExprKind::Column(c) = &e.kind else { continue };
        let slot = unread_attnum(c.attnum);
        if c.levels_up == 0 && c.attnum > 0 && unread.contains(&(c.rt_index, slot)) {
            *e = BoundExpr::column(0, c.rt_index, slot, e.ty);
        }
    }
}

fn column_of(e: &BoundExpr) -> Option<(u32, i16)> {
    if let ExprKind::Column(c) = &e.kind { Some((c.rt_index, c.attnum)) } else { None }
}

/// The ways to read a table.
pub(super) enum Way<'c> {
    Seq,
    /// Position of the index among the candidates.
    Index(usize),
    /// Position among the scans of indexes of other methods than btree.
    Direct(usize),
    Bitmap(Path<'c>),
    Tid(TidSearch),
}

/// Order bitmap candidates with parameterized join paths before unparameterized restriction paths,
/// matching PG 18.7 `indxpath.c:406` (`this_path_set = list_concat(join_paths, bitindexpaths)`),
/// so `BitmapAnd` preserves join-index-first order when cost and selectivity tie.
pub(super) fn bitmap_candidates<'c>(all: &[Candidate<'c>], has_wanted_keys: bool) -> Vec<Candidate<'c>> {
    let is_param = |c: &Candidate<'_>| {
        c.m.as_ref().is_some_and(|m| {
            m.conds.iter().any(|q| {
                q.any(&mut |e| matches!(&e.kind, ExprKind::Column(col) if col.levels_up == crate::join::MARK_LEVEL))
            })
        })
    };
    let mut out: Vec<Candidate<'c>> = all.iter().filter(|c| is_param(c)).cloned().collect();
    out.extend(all.iter().filter(|c| !is_param(c)).cloned());
    // `bitmap_paths::Path::of_index` skips whole-index bitmaps when `ordering` is non-empty.
    // Bitmap scans produce no order, so clear irrelevant index ordering when ordering was requested
    // and this candidate does not satisfy it (e.g. `matest2_pkey` in PG 18.7 `inherit.sql`
    // `min(1 - id)`), or when there are no scan quals (e.g. `rescan_bhs` in `join.sql:11483`),
    // while keeping ordering when filtered fallback passes may carry an unpassed plain-column
    // `ORDER BY` (e.g. `pg_proc` in `btree_index.sql:529`).
    for c in &mut out {
        if has_wanted_keys && !c.ordered {
            c.ordering.clear();
        }
    }
    out
}

/// Whether `expr` is an `OR` qual whose every arm is represented in `uses` (including arms merged into
/// a grouped sub-`OR` by `bitmap_paths::grouped_arms`), collecting the matched entries of `uses`.
fn or_covered(expr: &BoundExpr, uses: &[BoundExpr], quals: &[BoundExpr]) -> Option<Vec<BoundExpr>> {
    let ExprKind::Bool(b) = &expr.kind else { return None };
    if b.op != BoolOp::Or || b.args.is_empty() {
        return None;
    }
    let mut matched = Vec::new();
    for arm in &b.args {
        if let Some(u) = uses.iter().find(|u| *u == arm) {
            matched.push(u.clone());
            continue;
        }
        if let Some(sub) = or_covered(arm, uses, quals) {
            matched.extend(sub);
            continue;
        }
        let mut found = false;
        for u in uses {
            if let ExprKind::Bool(ub) = &u.kind
                && ub.op == BoolOp::Or
                && ub.args.contains(arm)
            {
                matched.push(u.clone());
                found = true;
                break;
            }
        }
        if found {
            continue;
        }
        let conjuncts = split_conjuncts(arm.clone());
        let conj_hits: Vec<BoundExpr> = conjuncts.into_iter().filter(|c| uses.contains(c)).collect();
        if conj_hits.is_empty() {
            return None;
        }
        matched.extend(conj_hits);
    }
    // Require at least one matched item not already standing as a top-level qual so unrelated
    // top-level equalities cannot masquerade as a BitmapOr covering a separate OR clause.
    matched.iter().any(|u| !quals.contains(u)).then_some(matched)
}

/// Map `Path::uses()` arm conditions back to any top-level `OR` quals in `quals` that they satisfy,
/// so `optimizer::indxpath::get_join_index_paths` recognizes parameterized `BitmapOr` join paths.
pub(super) fn bitmap_by(quals: &[BoundExpr], uses: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let mut out = uses.clone();
    let mut replaced = Vec::new();
    for q in quals {
        if out.contains(q) {
            continue;
        }
        if let Some(hits) = or_covered(q, &uses, quals) {
            replaced.extend(hits);
            out.push(q.clone());
        }
    }
    if !replaced.is_empty() {
        out.retain(|u| quals.contains(u) || !replaced.contains(u));
    }
    out
}

/// Candidate access paths compared by [`best_way`].
pub(super) struct WayCandidates<'a, 'c> {
    pub all: &'a [Candidate<'c>],
    pub direct: &'a [(Direct<'c>, Option<IndexOnly>)],
    pub bitmap: Option<Path<'c>>,
    pub tids: Vec<TidSearch>,
}

/// The cheapest way to read the table for what is `wanted` of its rows, `None` if there is none.
pub(super) fn best_way<'c>(
    env: &CatalogEnv,
    options: &PlanOptions,
    subplans: &[crate::plan::SubPlanDef],
    scan: &LogicalScan,
    wanted: &Wanted,
    rel: &RelEstimate,
    candidates: WayCandidates<'_, 'c>,
) -> Option<Way<'c>> {
    let WayCandidates { all, direct, bitmap, tids } = candidates;
    let quals = &scan.quals;
    let rows = rel.rows(quals);
    let mut best: Option<(u32, Cost, Way<'c>)> = None;
    let mut offer = |on: bool, cost: Cost, ordered: bool, way: Way<'c>| {
        let disabled = u32::from(!on);
        let wins = |(old_disabled, old, _): &(u32, Cost, Way<'c>)| {
            if wanted.first {
                // Only the part up to the first row counts.
                disabled.cmp(old_disabled).then(cost.part(1.0 / rows).total_cmp(&old.part(1.0 / rows))).is_lt()
            } else if let Some(frac) = wanted.fraction {
                let share = (frac / rows).clamp(0.0, 1.0);
                disabled.cmp(old_disabled).then(cost.part(share).total_cmp(&old.part(share))).is_lt()
            } else {
                paths::replaces((disabled, cost), (*old_disabled, *old))
            }
        };
        if (ordered || !wanted.first) && best.as_ref().is_none_or(wins) {
            best = Some((disabled, cost, way));
        }
    };
    let all_sub = scan_cost::subplan_eval_cost(subplans, quals);
    for tid in tids {
        let mut cost = scan_cost::tid_scan(rel, &tid, quals);
        let tid_rows = if tid.is_range() { rel.tuples * rel.conjunction(&tid.conds) } else { tid.tests.len() as f64 };
        cost.total += tid_rows * all_sub;
        offer(options.enable_tidscan, cost, false, Way::Tid(tid));
    }
    let mut cost = scan_cost::sequential(rel, quals);
    cost.total += rel.tuples * all_sub;
    offer(options.enable_seqscan, cost, false, Way::Seq);
    for (i, c) in all.iter().enumerate() {
        let search = scan_cost::btree_search(rel, c.idx, &c.predicate, c.m.as_ref());
        let mut cost = scan_cost::index_scan(rel, &search, c.left(env, quals), c.only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(subplans, c.left(env, quals));
        offer(options.enable_indexscan, cost, c.ordered, Way::Index(i));
    }
    for (i, (d, only)) in direct.iter().enumerate() {
        let search = scan_cost::method_search(rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
        let mut cost = scan_cost::index_scan(rel, &search, &d.left, only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(subplans, &d.left);
        if adjust_vector_cost(env, rel, d, &mut cost) {
            offer(options.enable_indexscan, cost, !d.search.order_by.is_empty(), Way::Direct(i));
        }
    }
    if let Some(path) = bitmap {
        let mut cost = path.heap_cost(rel, quals);
        cost.total += crate::relstats::clamp_rows(rel.tuples * path.selectivity()) * all_sub;
        offer(options.enable_bitmapscan, cost, false, Way::Bitmap(path));
    }
    best.map(|(_, _, way)| way)
}

/// The conditions of `scan` that may be evaluated before its row security conditions.
pub(crate) fn allowed(env: &CatalogEnv, scan: &LogicalScan) -> Vec<BoundExpr> {
    scan.quals.iter().filter(|q| may_go_first(env, &scan.policies, q)).cloned().collect()
}

/// A way to read a table, by name.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Pick {
    Seq,
    Index(Oid, ScanDirection),
    Bitmap,
    /// Position among the searches by row id.
    Tid(usize),
    /// Position among the scans of indexes of other methods ([`direct_scans`]).
    Direct(usize),
}

/// What a way to read a table costs, and the order it gives.
#[derive(Clone, Debug)]
pub(crate) struct Choice {
    pub pick: Pick,
    pub disabled: u32,
    pub cost: Cost,
    pub order: Vec<SortKeySpec>,
    /// The conditions it searches by.
    pub by: Vec<BoundExpr>,
    /// It reads less than the table: there are conditions, a partial index, or everything is in the index.
    pub narrows: bool,
    /// Set if workers can share it.
    pub shared: Option<scan_cost::Shared>,
}

/// Every way to read the table of `scan`; a scan with one of them as `Wanted::pick` takes it. `names` are sort keys that an index may have as expressions. With `loops`, the
/// scan is repeated that often, with other values in its conditions.
pub(crate) fn choices(st: &mut PlannerState, scan: &LogicalScan, table: &TableRef, names: &[SortKeySpec], loops: Option<f64>) -> Result<Vec<Choice>> {
    let rel = RelEstimate::of(st, table.oid)?;
    choices_of(st, scan, table, names, loops, rel)
}

/// The ways to read a system catalog that is alone in its query. In a join it is read in one way.
pub(crate) fn catalog_choices(st: &mut PlannerState, scan: &LogicalScan, table: &TableRef, names: &[SortKeySpec], loops: Option<f64>) -> Result<Vec<Choice>> {
    let rel = crate::system_index::estimate(st, table.oid);
    choices_of(st, scan, table, names, loops, rel)
}

fn choices_of<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: &TableRef,
    names: &[SortKeySpec],
    loops: Option<f64>,
    mut rel: Option<RelEstimate<'c>>,
) -> Result<Vec<Choice>> {
    let wanted = Wanted { keys: names.to_vec(), loops, pick: Some(Pick::Seq), ..Wanted::default() };
    let quals = &scan.quals;
    if let (Some(rel), Some(loops)) = (&mut rel, loops) {
        rel.loops = loops.max(1.0);
    }
    let zero = Cost::default();
    let mut out = Vec::new();
    let plain = |pick, on: bool, cost| Choice { pick, disabled: u32::from(!on), cost, order: Vec::new(), by: Vec::new(), narrows: false, shared: None };
    let (seq, by_index, by_bitmap, by_tid) = {
        let o = &st.ctx.options;
        (o.enable_seqscan, o.enable_indexscan, o.enable_bitmapscan, o.enable_tidscan)
    };
    let all_sub = scan_cost::subplan_eval_cost(&st.subplans, quals);
    for (i, tid) in tids(st, scan, loops.is_some()).iter().enumerate() {
        let cost = rel.as_ref().map_or(zero, |r| {
            let mut c = scan_cost::tid_scan(r, tid, quals);
            let tid_rows = if tid.is_range() { r.tuples * r.conjunction(&tid.conds) } else { tid.tests.len() as f64 };
            c.total += tid_rows * all_sub;
            c
        });
        out.push(Choice { by: tid.conds.clone(), narrows: true, ..plain(Pick::Tid(i), by_tid, cost) });
    }
    if out.iter().any(|c| c.by.iter().any(|q| q.any(&mut |e| matches!(e.kind, ExprKind::CurrentOf(_))))) {
        return Ok(out);
    }
    let shared = rel.as_ref().map(|r| scan_cost::shared_sequential(r, quals));
    let seq_cost = rel.as_ref().map_or(zero, |r| {
        let mut c = scan_cost::sequential(r, quals);
        c.total += r.tuples * all_sub;
        c
    });
    out.push(Choice { shared, ..plain(Pick::Seq, seq, seq_cost) });
    let Some(rel) = rel else { return Ok(out) };
    let all = candidates(st, scan, table, &wanted)?;
    for c in &all {
        let search = scan_cost::btree_search(&rel, c.idx, &c.predicate, c.m.as_ref());
        let mut cost = scan_cost::index_scan(&rel, &search, c.left(st.ctx.env, quals), c.only.is_some());
        cost.total += search.rows * scan_cost::subplan_eval_cost(&st.subplans, c.left(st.ctx.env, quals));
        let by = c.m.iter().flat_map(|m| m.matched.iter().map(|q| q.qual.clone())).collect();
        let narrows = c.m.is_some() || c.only.is_some() || !c.predicate.is_empty();
        let shared = loops.is_none().then(|| scan_cost::shared_index_scan(&rel, &search, c.left(st.ctx.env, quals), c.only.is_some()));
        out.push(Choice { order: c.ordering.clone(), by, narrows, shared, ..plain(Pick::Index(c.idx.oid, c.dir), by_index, cost) });
    }
    // Hash, GiST and SP-GiST indexes, read one row at a time.
    for (i, d) in direct_scans(st, scan, table, &wanted)?.iter().enumerate() {
        let only = index_only(st, scan, d.index, &d.predicate).is_some();
        let by = scan.quals.iter().filter(|q| !d.left.contains(q)).cloned().collect();
        let order = if d.search.order_by.is_empty() { Vec::new() } else { names.to_vec() };
        let search = scan_cost::method_search(&rel, d.index, &d.predicate, &d.conds, d.search.order_by.len());
        let mut cost = scan_cost::index_scan(&rel, &search, &d.left, only);
        cost.total += search.rows * scan_cost::subplan_eval_cost(&st.subplans, &d.left);
        if !adjust_vector_cost(st.ctx.env, &rel, d, &mut cost) {
            continue;
        }
        out.push(Choice { order, by, narrows: true, ..plain(Pick::Direct(i), by_index, cost) });
    }
    let columns: Vec<BoundExpr> = (0..table.ncols as usize).map(|i| BoundExpr::column(0, scan.rt_index, (i + 1) as i16, super::col_type(table, i))).collect();
    let b_all = bitmap_candidates(&all, !wanted.keys.is_empty() || quals.is_empty());
    if let Some(path) = bitmap_paths::best(st, scan, table, &columns, &rel, &b_all)? {
        let mut cost = path.heap_cost(&rel, quals);
        cost.total += crate::relstats::clamp_rows(rel.tuples * path.selectivity()) * all_sub;
        let shared = loops.is_none().then(|| scan_cost::shared_bitmap(&rel, path.selectivity(), quals));
        let by = bitmap_by(quals, path.uses());
        out.push(Choice { by, narrows: true, shared, ..plain(Pick::Bitmap, by_bitmap, cost) });
    }
    Ok(out)
}

pub(super) fn tids(st: &PlannerState, scan: &LogicalScan, repeated: bool) -> Vec<TidSearch> {
    // PG takes `CURRENT OF` as a TID condition whatever row security says.
    let current_of = |q: &&BoundExpr| matches!(q.kind, ExprKind::CurrentOf(_)) || may_go_first(st.ctx.env, &scan.policies, q);
    let usable: Vec<BoundExpr> = scan.quals.iter().filter(current_of).cloned().collect();
    let mut tids = tid::searches(&usable, scan.rt_index);
    if repeated {
        // PostgreSQL takes nothing but `ctid = value` from another table.
        tids.retain(|t| matches!(t.tests[..], [TidTest::Equal(_)]));
    }
    tids
}
