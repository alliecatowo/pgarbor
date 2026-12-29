//! Bitmap scans that search btree indexes, one or several of them (PG `indxpath.c`: `generate_bitmap_or_paths`,
//! `choose_bitmap_and`; `createplan.c`: `create_bitmap_subplan`).
//!
//! * [`best`] collects a search per index with a matching condition, and a `BitmapOr` per OR whose arms all have an
//!   index. Conditions next to the OR help to search for each arm.
//! * [`choose_and`] then takes the cheapest of them, or a `BitmapAnd` of several if reading fewer rows of the table
//!   pays for the additional searches.
//! * An arm may use an index of another method than btree (`crate::bitmap`); such a search does not take part in a
//!   `BitmapAnd`, since its costs are only a guess.
use pgarbor_catalog::model::IndexMethod;
use pgarbor_catalog::{CatalogEnv, Index};
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind, OpRef};
use crate::proof::implied;
use pgarbor_types::catalog_data::Volatility;

use crate::bitmap::{bitmap_out, searches, Searched};
use crate::context::PlannerState;
use crate::cost::{self, cpu_operator_cost};
use crate::index::{self, index_ref, Candidate, IndexMatch, MatchedQual};
use crate::logical::LogicalScan;
use crate::plan::{BitmapHeapScan, BitmapIndexScan, Estimate, NodeKind, OutCol, PlanNode, TableRef};
use crate::relstats::{clamp_rows, RelEstimate};
use crate::scan_cost::{self, Cost};
use crate::qual_order::in_order;
use crate::wanted::Wanted;
use crate::simplify::{make_and, split_conjuncts};

/// Combining two bitmaps (PG `cost_bitmap_and_node`).
fn combine_cost() -> f64 {
    100.0 * cpu_operator_cost()
}

/// A way to find rows of a table as a bitmap.
pub(crate) struct Path<'c> {
    tree: Tree<'c>,
    /// Cost of the search, without entering the rows in the bitmap.
    total: f64,
    /// Share of the rows of the table it finds.
    selectivity: f64,
    /// What PG has as the total cost of the path: of one search, that of reading its rows through the index.
    scan: f64,
}

enum Tree<'c> {
    Btree { idx: &'c Index, predicate: Vec<BoundExpr>, m: Box<IndexMatch> },
    Other(Box<Searched<'c>>),
    And(Vec<Path<'c>>),
    Or(Vec<Path<'c>>),
}

/// Whether the recheck of a bitmap scan covers the condition `q` of the query. A row comparison with the key on the
/// right is not known to follow from its mirror image, which is what the index tests.
fn rechecked(m: &IndexMatch, q: &MatchedQual) -> bool {
    q.exact && (!matches!(q.qual.kind, ExprKind::RowCompare(_)) || m.conds.contains(&q.qual))
}

/// PG keeps `key IS TRUE` and `key IS FALSE` as a filter, the index condition made of them notwithstanding, and a
/// condition that filters is not rechecked besides.
fn filtered(q: &MatchedQual) -> bool {
    matches!(q.qual.kind, ExprKind::BooleanTest(_))
}

impl<'c> Path<'c> {
    fn of_index(rel: &RelEstimate, c: Candidate<'c>) -> Option<Path<'c>> {
        // An index that holds all that is read is also read whole for a bitmap, unless it is read for its order.
        let whole = c.only.is_some() && c.ordering.is_empty();
        if c.m.is_none() && c.predicate.is_empty() && !whole {
            return None;
        }
        let m = c.m.unwrap_or_else(|| IndexMatch::whole(c.idx, &[]));
        let search = scan_cost::btree_search(rel, c.idx, &c.predicate, Some(&m));
        let scan = scan_cost::index_scan(rel, &search, [], c.only.is_some()).total;
        let tree = Tree::Btree { idx: c.idx, predicate: c.predicate, m: Box::new(m) };
        Some(Path { tree, total: search.cost.total, selectivity: search.selectivity, scan })
    }

    fn of_other_method(rel: &RelEstimate, s: Searched<'c>) -> Path<'c> {
        let search = scan_cost::method_search(rel, s.index, &s.predicate, &s.conds, 0);
        let scan = scan_cost::index_scan(rel, &search, [], false).total;
        Path { tree: Tree::Other(Box::new(s)), total: search.cost.total, selectivity: search.selectivity, scan }
    }

    fn all_of(rel: &RelEstimate, mut paths: Vec<Path<'c>>) -> Option<Path<'c>> {
        if paths.len() < 2 {
            return paths.pop();
        }
        let (total, selectivity) = and_cost(rel, paths.iter());
        Some(Path { tree: Tree::And(paths), total, selectivity, scan: total })
    }

    fn any_of(rel: &RelEstimate, paths: Vec<Path<'c>>) -> Path<'c> {
        let searches: f64 = paths.iter().map(|p| p.cost(rel)).sum();
        let combined = paths.iter().skip(1).filter(|p| matches!(p.tree, Tree::And(_) | Tree::Or(_))).count();
        let selectivity = paths.iter().map(|p| p.selectivity).sum::<f64>().min(1.0);
        let total = searches + combined as f64 * combine_cost();
        Path { tree: Tree::Or(paths), total, selectivity, scan: total }
    }

    fn rows(&self, rel: &RelEstimate) -> f64 {
        clamp_rows(rel.tuples * self.selectivity)
    }

    /// Cost of the search with the bitmap it makes (PG `cost_bitmap_tree_node`).
    fn cost(&self, rel: &RelEstimate) -> f64 {
        match &self.tree {
            Tree::Btree { .. } | Tree::Other(_) => self.total + 0.1 * cpu_operator_cost() * self.rows(rel),
            Tree::And(_) | Tree::Or(_) => self.total,
        }
    }

    pub(crate) fn selectivity(&self) -> f64 {
        self.selectivity
    }

    /// Cost of reading the rows found, which then pass `quals`.
    pub fn heap_cost(&self, rel: &RelEstimate, quals: &[BoundExpr]) -> Cost {
        scan_cost::bitmap_scan(rel, self.cost(rel), self.selectivity, quals)
    }

    /// The conditions the searches answer, and the predicates of the partial indexes among them.
    pub fn uses(&self) -> Vec<BoundExpr> {
        match &self.tree {
            Tree::Btree { predicate, m, .. } => m.matched.iter().map(|q| &q.qual).chain(predicate).cloned().collect(),
            Tree::Other(s) => s.matched.iter().chain(&s.predicate).cloned().collect(),
            Tree::And(paths) | Tree::Or(paths) => paths.iter().flat_map(Path::uses).collect(),
        }
    }

    fn predicates(&self) -> Vec<&BoundExpr> {
        match &self.tree {
            Tree::Btree { predicate, .. } => predicate.iter().collect(),
            Tree::Other(s) => s.predicate.iter().collect(),
            Tree::And(paths) | Tree::Or(paths) => paths.iter().flat_map(Path::predicates).collect(),
        }
    }

    /// Whether the searches answer all of the conditions in [`Self::uses`], leaving none to the filter.
    fn is_exact(&self) -> bool {
        match &self.tree {
            Tree::Btree { m, .. } => m.matched.iter().all(|q| rechecked(m, q)),
            Tree::Other(_) => true,
            Tree::And(paths) | Tree::Or(paths) => paths.iter().all(Path::is_exact),
        }
    }

    /// What is true of every row found.
    fn proven(&self) -> Vec<BoundExpr> {
        match &self.tree {
            Tree::Btree { predicate, m, .. } => {
                let exact = m.matched.iter().filter(|q| rechecked(m, q) && !filtered(q)).map(|q| &q.qual);
                exact.chain(&m.conds).chain(predicate).cloned().collect()
            }
            Tree::Other(s) => s.recheck.clone(),
            Tree::And(paths) => paths.iter().flat_map(Path::proven).collect(),
            Tree::Or(paths) => vec![BoundExpr::or_all(paths.iter().map(|p| BoundExpr::and_all(p.proven())).collect())],
        }
    }

    /// `Recheck Cond`: the conditions as the query has them, then the parts of a partial index predicate they do not
    /// imply. One that stays in the filter anyway is left out, except in an arm of an OR (`in_arm`).
    fn recheck(&self, env: &CatalogEnv, in_arm: bool) -> Vec<BoundExpr> {
        match &self.tree {
            Tree::Btree { predicate, m, .. } => {
                let mut out: Vec<BoundExpr> = m.matched.iter().filter(|q| (rechecked(m, q) && !filtered(q)) || in_arm).map(|q| q.qual.clone()).collect();
                out.extend(predicate.iter().filter(|p| !implied(env, &m.conds, p)).cloned());
                out
            }
            Tree::Other(s) => s.recheck.clone(),
            Tree::And(paths) => {
                let mut out: Vec<BoundExpr> = Vec::new();
                for q in paths.iter().flat_map(|p| p.recheck(env, in_arm)) {
                    if !out.contains(&q) {
                        out.push(q);
                    }
                }
                out
            }
            Tree::Or(paths) => vec![BoundExpr::or_all(paths.iter().map(|p| BoundExpr::and_all(p.recheck(env, true))).collect())],
        }
    }

    fn node(self, st: &PlannerState, table: &TableRef, vars: &[BoundExpr], rel: &RelEstimate) -> PlanNode {
        let (total, rows) = (self.total, self.rows(rel));
        let combine = |paths: Vec<Path<'c>>| paths.into_iter().map(|p| p.node(st, table, vars, rel)).collect::<Vec<_>>();
        let (kind, startup) = match self.tree {
            Tree::Btree { idx, m, .. } => {
                let m = *m;
                let node = BitmapIndexScan {
                    table: table.clone(),
                    index: index_ref(idx),
                    probes: Vec::new(),
                    bounds: Some(m.bounds),
                    index_cond: m.conds,
                    tested: m.tested,
                };
                (NodeKind::BitmapIndexScan(node), 0.0)
            }
            Tree::Other(s) => {
                let mut node = s.node;
                node.est = Estimate { startup_cost: 0.0, total_cost: total, rows, width: 0 };
                return node;
            }
            Tree::And(paths) => (NodeKind::BitmapAnd(combine(paths)), total),
            Tree::Or(paths) => (NodeKind::BitmapOr(combine(paths)), total),
        };
        let mut n = st.new_node(kind, bitmap_out());
        if matches!(n.kind, NodeKind::BitmapIndexScan(_)) {
            n.vars = vars.to_vec();
        }
        n.est = Estimate { startup_cost: startup, total_cost: total, rows, width: 0 };
        n
    }

    /// The scan of `table` that reads the rows found.
    pub fn heap_scan(
        self,
        st: &PlannerState,
        scan: &LogicalScan,
        table: &TableRef,
        out: Vec<OutCol>,
        vars: Vec<BoundExpr>,
        rel: &RelEstimate,
    ) -> PlanNode {
        let cost = self.heap_cost(rel, &scan.quals);
        let (recheck, proven) = (self.recheck(st.ctx.env, false), self.proven());
        let mut answered = if self.is_exact() { self.recheck(st.ctx.env, true) } else { Vec::new() };
        answered.retain(|q| !matches!(q.kind, ExprKind::BooleanTest(_)));
        let filter = scan
            .quals
            .iter()
            .map(flatten_or)
            .filter(|q| !answered.contains(q) && !proven.contains(q))
            .filter(|q| q.volatility() != Volatility::Immutable || !implied(st.ctx.env, &proven, q))
            .collect();
        let width = cost::output_width(&out);
        let node = BitmapHeapScan {
            table: table.clone(),
            source: self.node(st, table, &vars, rel),
            recheck,
            filter: make_and(in_order(st, &scan.policies, filter)),
            with_rowid: scan.with_rowid,
            system: scan.system.clone(),
            needed: vec![true; out.len()],
        };
        let mut n = st.new_node(NodeKind::BitmapHeapScan(Box::new(node)), out);
        n.vars = vars;
        n.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: rel.rows(&scan.quals), width };
        n
    }
}

/// Cost and selectivity of the rows that all of `paths` find.
fn and_cost<'p, 'c: 'p>(rel: &RelEstimate, paths: impl Iterator<Item = &'p Path<'c>>) -> (f64, f64) {
    let (mut total, mut selectivity) = (-combine_cost(), 1.0);
    for p in paths {
        total += p.cost(rel) + combine_cost();
        selectivity *= p.selectivity;
    }
    (total, selectivity)
}

/// The cheapest bitmap for a scan of `table`, whose usable btree indexes are `all`, some of them in both directions.
pub(crate) fn best<'c>(
    st: &mut PlannerState<'c>,
    scan: &LogicalScan,
    table: &TableRef,
    vars: &[BoundExpr],
    rel: &RelEstimate,
    all: &[Candidate<'c>],
) -> Result<Option<Path<'c>>> {
    let once = all.iter().enumerate().filter(|(i, c)| !all[..*i].iter().any(|b| b.idx.oid == c.idx.oid));
    let mut paths: Vec<Path> = once.filter_map(|(_, c)| Path::of_index(rel, c.clone())).collect();
    let quals = index::allowed(st.ctx.env, scan);
    let covers = |st: &PlannerState, idx: &Index, predicate: &[BoundExpr]| index::index_only(st, scan, idx, predicate).is_some();
    let others = searches(st, table, scan.rt_index, &quals, vars, Some(&covers))?;
    paths.extend(others.into_iter().map(|s| Path::of_other_method(rel, s)));
    let look = Look { scan, table, vars, rel };
    paths.extend(look.or_paths(st, &quals)?);
    Ok(choose_and(st.ctx.env, rel, &scan.quals, paths))
}

/// The table for which [`best`] looks for searches.
struct Look<'l> {
    scan: &'l LogicalScan,
    table: &'l TableRef,
    vars: &'l [BoundExpr],
    rel: &'l RelEstimate<'l>,
}

impl Look<'_> {
    /// A path for each OR among `quals` whose arms all have one.
    fn or_paths<'c>(&self, st: &mut PlannerState<'c>, quals: &[BoundExpr]) -> Result<Vec<Path<'c>>> {
        let mut out = Vec::new();
        'next: for q in quals {
            let ExprKind::Bool(b) = &q.kind else { continue };
            if b.op != BoolOp::Or {
                continue;
            }
            let mut flat = Vec::with_capacity(b.args.len());
            flatten_or_args(&b.args, &mut flat);
            let arms = grouped_arms(st.ctx.env, self.table.oid, self.scan.rt_index, &flat);
            // A group of similar arms is searched as one or apart, without the OR they were taken out of.
            let grouped = arms.len() < flat.len();
            if arms.len() < 2 && !grouped {
                continue;
            }
            let others: Vec<BoundExpr> = self.scan.quals.iter().filter(|other| !grouped || *other != q).cloned().collect();
            let mut paths = Vec::with_capacity(arms.len());
            for arm in arms {
                match &arm.kind {
                    ExprKind::Bool(group) if group.op == BoolOp::Or => {
                        let found = self.group_paths(st, &arm, &group.args, &others)?;
                        if found.is_empty() {
                            continue 'next;
                        }
                        paths.extend(found);
                    }
                    _ => {
                        let Some(path) = self.arm_path(st, arm, &others, true)? else { continue 'next };
                        paths.push(path);
                    }
                }
            }
            // One search for all of them is among the paths of the indexes already.
            if paths.len() > 1 {
                out.push(Path::any_of(self.rel, paths));
            }
        }
        Ok(out)
    }

    /// The cheaper of one search for a group of similar arms and a search for each (PG `make_bitmap_paths_for_or_group`).
    fn group_paths<'c>(&self, st: &mut PlannerState<'c>, group: &BoundExpr, members: &[BoundExpr], others: &[BoundExpr]) -> Result<Vec<Path<'c>>> {
        let joint = self.arm_path(st, group.clone(), others, false)?;
        if joint.is_some() && others.is_empty() {
            return Ok(joint.into_iter().collect());
        }
        let mut split = Vec::with_capacity(members.len());
        for member in members {
            let Some(path) = self.arm_path(st, member.clone(), others, true)? else { return Ok(joint.into_iter().collect()) };
            split.push(path);
        }
        let apart: f64 = split.iter().map(|p| p.scan).sum();
        Ok(match joint {
            Some(joint) if joint.scan < apart => vec![joint],
            _ => split,
        })
    }

    /// The best path for the rows that pass `arm` of an OR and every condition of the scan.
    fn arm_path<'c>(&self, st: &mut PlannerState<'c>, arm: BoundExpr, others: &[BoundExpr], nested: bool) -> Result<Option<Path<'c>>> {
        let conds = split_conjuncts(arm);
        let mut quals = conds.clone();
        quals.extend(others.iter().filter(|q| !conds.contains(q)).cloned());
        // The arm itself may be evaluated before the policies, as the whole OR may.
        let arm_scan = LogicalScan { quals, ..self.scan.clone() };
        let allowed = index::allowed(st.ctx.env, &arm_scan);
        // A group of similar arms may be matched as the array comparison it becomes, which is none of the conditions.
        let tells = |q: &BoundExpr| conds.contains(q) || (!nested && !others.contains(q));
        let mut paths = Vec::new();
        for c in index::candidates(st, &arm_scan, self.table, &Wanted::default())? {
            // The search has to tell this arm from the others.
            let answers_arm = c.m.as_ref().is_some_and(|m| m.matched.iter().any(|q| tells(&q.qual)));
            if answers_arm || !c.predicate.iter().all(|p| implied(st.ctx.env, others, p)) {
                paths.extend(Path::of_index(self.rel, c));
            }
        }
        for s in searches(st, self.table, self.scan.rt_index, &allowed, self.vars, None)? {
            if s.matched.iter().any(tells) || !s.predicate.iter().all(|p| implied(st.ctx.env, others, p)) {
                paths.push(Path::of_other_method(self.rel, s));
            }
        }
        if nested {
            paths.extend(self.or_paths(st, &conds)?);
        }
        Ok(choose_and(st.ctx.env, self.rel, others, paths))
    }
}

/// Flatten nested `BoolOp::Or` expressions into one `BoolOp::Or`, matching PG's
/// `eval_const_expressions` / `extract_restriction_or_clauses`. Keeping the flattened qual when
/// comparing against a grouped `BitmapOr` recheck clause retains `Filter:` as PG 18.7
/// `create_bitmap_scan_plan` does (`join.out:5354,5380,5400`).
fn flatten_or(expr: &BoundExpr) -> BoundExpr {
    let ExprKind::Bool(b) = &expr.kind else { return expr.clone() };
    if b.op != BoolOp::Or {
        return expr.clone();
    }
    let mut flat = Vec::with_capacity(b.args.len());
    flatten_or_args(&b.args, &mut flat);
    if flat.len() == b.args.len() { expr.clone() } else { BoundExpr::or_all(flat) }
}

fn flatten_or_args(args: &[BoundExpr], out: &mut Vec<BoundExpr>) {
    for arg in args {
        match &arg.kind {
            ExprKind::Bool(b) if b.op == BoolOp::Or => flatten_or_args(&b.args, out),
            _ => out.push(arg.clone()),
        }
    }
}

/// The arms of an OR, with those that compare one key column of a btree with a value by the same operator put together, where the first of
/// them is (PG `group_similar_or_args`): one search finds the rows of all of them.
type ArmGroup = (Option<(i16, OpRef, Oid)>, Vec<BoundExpr>);

fn grouped_arms(env: &CatalogEnv, table: Oid, rt: u32, arms: &[BoundExpr]) -> Vec<BoundExpr> {
    let is_key = |attnum: i16| {
        let has_key = |i: &Index| i.key_columns().iter().any(|k| k.column == Some(attnum));
        crate::system_index::indexes_of(env, table).iter().any(|i| i.valid && i.stale_keys(env).is_none() && i.method == IndexMethod::Btree && has_key(i))
    };
    let mut groups: Vec<ArmGroup> = Vec::new();
    for arm in arms {
        let key = index::comparison(env, arm, rt).filter(|(attnum, ..)| is_key(*attnum));
        match groups.iter_mut().find(|(k, _)| key.is_some() && *k == key) {
            Some((_, members)) => members.push(arm.clone()),
            None => groups.push((key, vec![arm.clone()])),
        }
    }
    let one_search = |members: &[BoundExpr]| index::is_array_condition(env, members, rt);
    groups
        .into_iter()
        .flat_map(|(_, members)| if members.len() > 1 && one_search(&members) { vec![BoundExpr::or_all(members)] } else { members })
        .collect()
}

/// The cheapest of `paths`, or of the ways to combine those that use different conditions. PostgreSQL's heuristic:
/// start with each path in turn and add each more expensive one that makes the scan cheaper.
fn choose_and<'c>(env: &CatalogEnv, rel: &RelEstimate, quals: &[BoundExpr], paths: Vec<Path<'c>>) -> Option<Path<'c>> {
    // Of several searches for the same conditions only the cheapest counts.
    let mut all: Vec<(Path, Vec<BoundExpr>)> = Vec::new();
    for path in paths {
        let uses = path.uses();
        let same = |other: &[BoundExpr]| uses.iter().all(|u| other.contains(u)) && other.iter().all(|u| uses.contains(u));
        match all.iter_mut().find(|(_, other)| same(other)) {
            Some(kept) if path.cost(rel) < kept.0.cost(rel) => *kept = (path, uses),
            Some(_) => {}
            None => all.push((path, uses)),
        }
    }
    if all.len() < 2 {
        return all.pop().map(|(path, _)| path);
    }
    all.sort_by(|(a, _), (b, _)| a.cost(rel).total_cmp(&b.cost(rel)).then(a.selectivity.total_cmp(&b.selectivity)));
    let cost_of = |chosen: &[usize]| {
        let (total, selectivity) = and_cost(rel, chosen.iter().map(|&i| &all[i].0));
        scan_cost::bitmap_scan(rel, total, selectivity, quals).total
    };
    let mut best: Option<(f64, Vec<usize>)> = None;
    for first in 0..all.len() {
        let mut chosen = vec![first];
        let mut cost = cost_of(&chosen);
        let mut uses = all[first].1.clone();
        for (i, (path, more)) in all.iter().enumerate().skip(first + 1) {
            let repeats = more.iter().any(|u| uses.contains(u));
            if repeats || path.predicates().iter().any(|p| implied(env, &uses, p)) {
                continue;
            }
            chosen.push(i);
            let with = cost_of(&chosen);
            if with < cost {
                cost = with;
                uses.extend(more.iter().cloned());
            } else {
                chosen.pop();
            }
        }
        if best.as_ref().is_none_or(|(least, _)| cost < *least) {
            best = Some((cost, chosen));
        }
    }
    let (_, chosen) = best?;
    let picked = all.into_iter().enumerate().filter(|(i, _)| chosen.contains(i)).map(|(_, (path, _))| path).collect();
    Path::all_of(rel, picked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::{BoolExpr, OpExpr};
    use pgarbor_types::{Datum, TypeId};

    fn eq_col(attnum: i16, val: i32) -> BoundExpr {
        let col = BoundExpr::column(0, 1, attnum, TypeId::INT4);
        let c = BoundExpr::constant(Datum::Int4(val), TypeId::INT4);
        let op = OpRef { op: 96, proc: 65, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![col, c] })), TypeId::BOOL)
    }

    #[test]
    fn flatten_or_flattens_nested_disjuncts_only() {
        let a = eq_col(1, 1);
        let b = eq_col(2, 3);
        let c = eq_col(2, 7);
        let nested = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr {
                op: BoolOp::Or,
                args: vec![a.clone(), BoundExpr::or_all(vec![b.clone(), c.clone()])],
            })),
            TypeId::BOOL,
        );
        let flat = flatten_or(&nested);
        let ExprKind::Bool(fb) = &flat.kind else { panic!("expected BoolExpr") };
        assert_eq!(fb.op, BoolOp::Or);
        assert_eq!(fb.args, vec![a, b, c]);
        assert_ne!(flat, nested);
        // Already flat OR is returned unchanged.
        assert_eq!(flatten_or(&flat), flat);
    }
}
