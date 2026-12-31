//! Ported from PostgreSQL's `src/backend/optimizer/path/indxpath.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md),
//! with `set_plain_rel_pathlist` of `allpaths.c`.
//!
//! The ways to read one table: which indexes there are, what they match and what they cost comes from [`crate::index`].
use std::rc::Rc;

use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::equivclass::Class;
use super::initsplan::{is_column, Kind};
use super::pathnode::{add_partial_path, add_path};
use super::pathnodes::{Path, PathNode, PlannerInfo, RelId, ScanPath, Scanned};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::index::{self, Choice, Pick};
use crate::join::MARK_LEVEL;
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::{ScanDirection, SortKeySpec, TableRef};
use crate::planner::CTID_ATTNUM;
use crate::pushdown::is_volatile;
use crate::relstats::{clamp_rows, RelEstimate};
use crate::scan_cost::Cost;

#[path = "indxpath_join.rs"]
mod indxpath_join;

/// One table as it is scanned for some set of outer rows.
struct Reading {
    scan: LogicalScan,
    of: Scanned,
    names: Rc<Vec<SortKeySpec>>,
    loops: Option<f64>,
    rows: f64,
    required_outer: Relids,
    ppi_clauses: Vec<usize>,
}

impl PlannerInfo {
    /// PG `set_plain_rel_pathlist`.
    pub(crate) fn set_plain_rel_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        let Some((scan, of)) = self.scanned(rel, id, Vec::new())? else { return Ok(()) };
        let ScanSource::Table { table, .. } = &scan.source else { return self.set_sampled_pathlist(st, rel, id, &scan) };
        let table = table.clone();
        st.note_relation(table.oid)?;
        if crate::planner::is_const_false(&scan.quals) && !scan.with_rowid {
            // What is computed over the rows that are not there may still read others.
            let path = self.create_dummy_path(rel, self.rels[rel].lateral_relids);
            let r = &mut self.rels[rel];
            r.rows = 0.0;
            r.pathlist = vec![Rc::new(path)];
            return Ok(());
        }
        let names = Rc::new(self.names(rel, id)?);
        let lateral = self.rels[rel].lateral_relids;
        let catalog = crate::system_index::scans_by_index(&scan, &table);
        let mut current = false;
        if lateral.is_empty() {
            let non_indexable = self.phv_non_indexable_quals(rel, id)?;
            let idx_scan = if non_indexable.is_empty() {
                None
            } else {
                let mut filtered = scan.clone();
                filtered.quals.retain(|q| !non_indexable.contains(q));
                Some(filtered)
            };
            let scan_for_choices = idx_scan.as_ref().unwrap_or(&scan);
            let choices = match catalog {
                true => index::catalog_choices(st, scan_for_choices, &table, &names, None)?,
                false => index::choices(st, scan_for_choices, &table, &names, None)?,
            };
            current = matches!(choices.as_slice(), [only] if matches!(only.pick, Pick::Tid(_)));
            let rows = self.rels[rel].rows;
            let skip_bitmap = self.skip_unselective_bitmap(st, rel, &scan, &choices)?;
            let reading = Reading { scan, of, names: Rc::clone(&names), loops: None, rows, required_outer: Relids::EMPTY, ppi_clauses: Vec::new() };
            // PostgreSQL adds the sequential scan first, then the index scans, and the TID scans last.
            let (tids, others): (Vec<Choice>, Vec<Choice>) = choices.into_iter().partition(|c| matches!(c.pick, Pick::Tid(_)));
            for choice in others.into_iter().chain(tids) {
                if skip_bitmap && matches!(choice.pick, Pick::Bitmap) && choice.by.is_empty() {
                    continue;
                }
                self.create_scan_paths(st, rel, &reading, choice, false)?;
            }
        } else {
            // What is computed over its rows reads others, so these come first in any case.
            self.get_join_index_paths(st, rel, id, &names, lateral)?;
        }
        // A catalog whose row ids or system columns are read has only its sequential scan.
        if current || (!catalog && crate::system_index::is_indexed_catalog(table.oid)) {
            return Ok(());
        }
        let banned = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let equal = self.generate_implied_equalities_for_columns(st, rel, id, &table, banned)?;
        for required_outer in self.consider_index_join_clauses(id, &equal) {
            if lateral.is_empty() || !required_outer.within(lateral) {
                self.get_join_index_paths(st, rel, id, &names, required_outer.or(lateral))?;
            }
        }
        Ok(())
    }

    /// Base-rel `Op` quals whose non-key operand is a `PlaceHolderVar` (`Computed`) evaluated at
    /// `id` without referencing `id` itself. PG 18.7 `match_opclause_to_indexcol`
    /// (`indxpath.c:2946`) rejects these via `!bms_is_member(index_relid, rinfo->right_relids)`
    /// (`join:7982, 8073, 11538`).
    fn phv_non_indexable_quals(&self, rel: RelId, id: u32) -> Result<Vec<BoundExpr>> {
        let Some(entry) = self.p.entry(id) else { return Ok(Vec::new()) };
        let own = Relids::one(id);
        let is_const_phv_at_id = |e: &BoundExpr| -> bool {
            let ExprKind::Column(c) = &strip_relabel(e).kind else { return false };
            if c.levels_up != 0 {
                return false;
            }
            let rt = super::relids::NullSets::entry(c.rt_index);
            self.p
                .computed(rt, c.attnum)
                .is_some_and(|comp| comp.at.has(id) && !self.p.relids(&comp.expr).meets(own))
        };
        let columns = self.rels[rel].member.as_ref().map(|m| &m.member.columns);
        let mut out = Vec::new();
        for &cid in &entry.quals {
            let raw = &self.p.clauses[cid].expr;
            let ExprKind::Op(o) = &raw.kind else { continue };
            if o.args.len() != 2 {
                continue;
            }
            let lhs_phv = is_const_phv_at_id(&o.args[0]);
            let rhs_phv = is_const_phv_at_id(&o.args[1]);
            if lhs_phv == rhs_phv {
                continue;
            }
            let mut q = self.p.spread(raw, &|_| false)?;
            if let Some(cols) = columns {
                q = cols.apply(q)?;
            }
            out.push(q);
        }
        Ok(out)
    }

    /// PG `set_tablesample_rel_pathlist`, for a member of a sampled table: a sample is read in one way.
    fn set_sampled_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32, scan: &LogicalScan) -> Result<()> {
        let Some(member) = self.rels[rel].member.clone() else { return Err(PgError::internal(format!("range entry {id} has no table"))) };
        if crate::planner::is_const_false(&scan.quals) {
            self.mark_dummy_rel(rel);
            return Ok(());
        }
        let lateral = self.rels[rel].lateral_relids;
        let rt = self.rels[rel].relid;
        let ppi_clauses = if lateral.is_empty() {
            Vec::new()
        } else {
            let child = self.rels[rel].member.is_some().then_some(rel);
            self.get_baserel_parampathinfo_for(st, child, id, lateral)
        };
        let mut member_rel = member.member.as_ref().clone();
        for c in &ppi_clauses {
            member_rel.quals.push(self.marked(*c, id, rt, lateral)?);
        }
        let node = crate::inherit::member_node(st, &member.root.whole, &member_rel, crate::wanted::Wanted::default())?;
        let r = &self.rels[rel];
        let above = r.target_cost * r.rows;
        let cost = Cost { startup: node.est.startup_cost, total: node.est.total_cost + above };
        let path = Path {
            cost,
            rescan: cost,
            required_outer: lateral,
            ppi_clauses,
            disabled_nodes: crate::join::disabled(st, &node),
            parallel_safe: false,
            ..self.blank_path(rel, PathNode::Planned(Box::new(node)))
        };
        add_path(&mut self.rels[rel], path);
        Ok(())
    }

    /// The scan of `rel`, range entry `id` or a member of it, with the conditions `more` too.
    fn scanned(&self, rel: RelId, id: u32, more: Vec<BoundExpr>) -> Result<Option<(LogicalScan, Scanned)>> {
        let r = &self.rels[rel];
        if let Some(of) = &r.member {
            let Some((scan, _)) = r.child.as_ref().and_then(|c| c.members.get(&id)) else { return Ok(None) };
            let mut scan = scan.as_ref().clone();
            let mut member = of.member.as_ref().clone();
            scan.quals.extend(more.iter().cloned());
            member.quals.extend(more);
            return Ok(Some((scan, Scanned::Member(Rc::new(member)))));
        }
        let Some(entry) = self.p.entry(id) else { return Ok(None) };
        let mut plan = entry.plan.clone();
        let LogicalNode::Scan(scan) = &mut plan.node else { return Ok(None) };
        scan.quals.extend(more);
        let scan = (**scan).clone();
        Ok(Some((scan, Scanned::Table(Rc::new(plan)))))
    }

    /// Reorder quals for an `IndexScan` / `IndexOnlyScan` so join clauses consumed by `Index Cond`
    /// precede restriction clauses (`indxpath.c:625-665`), while residual `Filter` clauses keep
    /// restriction clauses before join clauses (`createplan.c:2924`).
    fn scanned_for_index(&self, rel: RelId, id: u32, checks: &[BoundExpr], by: &[BoundExpr]) -> Result<Option<Scanned>> {
        let reorder = |base: Vec<BoundExpr>| {
            let (join_by, join_rest): (Vec<_>, Vec<_>) = checks.iter().cloned().partition(|q| by.contains(q));
            let (base_by, base_rest): (Vec<_>, Vec<_>) = base.into_iter().partition(|q| by.contains(q));
            let mut out = Vec::with_capacity(join_by.len() + base_by.len() + base_rest.len() + join_rest.len());
            out.extend(join_by);
            out.extend(base_by);
            out.extend(base_rest);
            out.extend(join_rest);
            out
        };
        let r = &self.rels[rel];
        if let Some(of) = &r.member {
            let Some((scan, _)) = r.child.as_ref().and_then(|c| c.members.get(&id)) else { return Ok(None) };
            let _ = scan;
            let mut member = of.member.as_ref().clone();
            member.quals = reorder(member.quals);
            return Ok(Some(Scanned::Member(Rc::new(member))));
        }
        let Some(entry) = self.p.entry(id) else { return Ok(None) };
        let mut plan = entry.plan.clone();
        let LogicalNode::Scan(scan) = &mut plan.node else { return Ok(None) };
        let base = std::mem::take(&mut scan.quals);
        scan.quals = reorder(base);
        Ok(Some(Scanned::Table(Rc::new(plan))))
    }

    /// PG `indxpath.c:752-755`: skip an unselective whole-index bitmap scan (`indexselectivity == 1.0`)
    /// when every forward plain index choice has useful (non-empty truncated) pathkeys.
    fn skip_unselective_bitmap(&mut self, st: &PlannerState, rel: RelId, scan: &LogicalScan, choices: &[Choice]) -> Result<bool> {
        if !scan.quals.is_empty() {
            return Ok(false);
        }
        let mut saw_forward = false;
        for c in choices {
            if !matches!(c.pick, Pick::Index(_, ScanDirection::Forward)) {
                continue;
            }
            saw_forward = true;
            if !c.by.is_empty() {
                return Ok(false);
            }
            let mut order = c.order.clone();
            if let Some(member) = &self.rels[rel].member {
                let mut known = Vec::with_capacity(order.len());
                for spec in order {
                    let Some(expr) = member.member.columns.back(spec.expr.clone())? else { break };
                    known.push(SortKeySpec { expr, ..spec });
                }
                order = known;
            }
            let keys = self.p.known_keys(st, &order)?;
            if self.truncate_useless_pathkeys(&self.rels[rel], &keys).is_empty() {
                return Ok(false);
            }
        }
        Ok(saw_forward)
    }

    /// Expressions of entry `id` that an order could be made of, in the terms of `rel`.
    fn names(&self, rel: RelId, id: u32) -> Result<Vec<SortKeySpec>> {
        let own = Relids::one(id);
        let columns = self.rels[rel].member.as_ref().map(|m| &m.member.columns);
        let mut out: Vec<SortKeySpec> = Vec::new();
        for (_, class) in self.p.classes.each() {
            for m in class.members.iter().filter(|m| m.relids == own && (!is_column(&m.expr) || m.expr.ty == TypeId::BOOL) && !is_volatile(&m.expr)) {
                if let Ok(expr) = self.p.plain(&m.expr).map(|e| crate::join::sort_key(&e, class.collation)) {
                    let expr = match columns {
                        Some(columns) => columns.apply(expr)?,
                        None => expr,
                    };
                    out.push(SortKeySpec { expr, descending: false, nulls_first: false, collation: class.collation, using_op: None });
                }
            }
        }
        Ok(out)
    }

    /// PG `create_seqscan_path`, `create_index_path`, `create_bitmap_heap_path`, `create_tidscan_path`, and
    /// `create_plain_partial_paths`: the path for one way to read `rel`, and the one that workers share.
    fn create_scan_paths(&mut self, st: &PlannerState, rel: RelId, reading: &Reading, choice: Choice, searches: bool) -> Result<()> {
        let mut order = choice.order.clone();
        if let Some(member) = &self.rels[rel].member {
            // Orders are in the terms of the table that the query names.
            let mut known = Vec::with_capacity(order.len());
            for spec in order {
                let Some(expr) = member.member.columns.back(spec.expr.clone())? else { break };
                known.push(SortKeySpec { expr, ..spec });
            }
            order = known;
        }
        let index_pathkeys = self.p.known_keys(st, &order)?;
        let r = &self.rels[rel];
        let pathkeys = self.truncate_useless_pathkeys(r, &index_pathkeys);
        if let Pick::Index(_, dir) = &choice.pick {
            let backward = *dir == ScanDirection::Backward;
            if pathkeys.is_empty() && (backward || !choice.narrows) {
                return Ok(());
            }
        }
        let cost = Cost { total: choice.cost.total + r.target_cost * reading.rows, ..choice.cost };
        let node = PathNode::Scan(ScanPath { of: reading.of.clone(), names: Rc::clone(&reading.names), loops: reading.loops, pick: choice.pick, searches: searches && !reading.required_outer.is_empty() });
        let path = Path {
            rows: reading.rows,
            cost,
            rescan: cost,
            disabled_nodes: choice.disabled,
            pathkeys,
            required_outer: reading.required_outer,
            ppi_clauses: reading.ppi_clauses.clone(),
            parallel_safe: r.consider_parallel,
            ..self.blank_path(rel, node)
        };
        let shared = choice.shared.filter(|_| r.consider_parallel && reading.required_outer.is_empty());
        let mut partial = None;
        if let Some(shared) = shared {
            let parallel_workers = self.workers_for(st, rel, shared.heap_pages, shared.index_pages);
            if parallel_workers > 0 {
                let (cost, rows) = self.share_among(st, rel, choice.cost, shared.cpu, parallel_workers);
                partial = Some(Path { rows, cost, rescan: cost, parallel_workers, parallel_aware: true, ..path.clone() });
            }
        }
        add_path(&mut self.rels[rel], path);
        if let Some(path) = partial {
            add_partial_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    /// PG `reparameterize_path`: `path` for more outer rows, which check more conditions.
    pub(crate) fn reparameterize_path(&mut self, st: &PlannerState, path: &Rc<Path>, required_outer: Relids) -> Result<Option<Rc<Path>>> {
        if !path.required_outer.within(required_outer) {
            return Ok(None);
        }
        let rel = path.parent;
        match &path.node {
            PathNode::Scan(s) if self.rels[rel].is_simple() && matches!(s.pick, Pick::Seq | Pick::Index(..) | Pick::Bitmap | Pick::Direct(_)) => {
                let Some(id) = path.relids.iter().next() else { return Ok(None) };
                let before = self.enter(rel);
                let made = self.reparameterize_scan(st, path, s, rel, id, required_outer);
                self.leave(before);
                made
            }
            PathNode::Append(a) => {
                let mut subpaths = Vec::with_capacity(a.subpaths.len());
                for (i, spath) in a.subpaths.iter().enumerate() {
                    let Some(spath) = self.reparameterize_path(st, spath, required_outer)? else { return Ok(None) };
                    if i >= a.first_partial_path {
                        return Ok(None);
                    }
                    subpaths.push(spath);
                }
                let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths, pathkeys: path.pathkeys.clone(), required_outer, parallel_workers: path.parallel_workers, parallel_aware: path.parallel_aware, ..Default::default() });
                Ok(Some(Rc::new(path)))
            }
            PathNode::Material(subpath) => {
                let Some(spath) = self.reparameterize_path(st, subpath, required_outer)? else { return Ok(None) };
                Ok(Some(Rc::new(self.create_material_path(st, &spath))))
            }
            _ => Ok(None),
        }
    }

    /// The same way to read a table, with the conditions that more outer rows make possible as a filter.
    fn reparameterize_scan(&mut self, st: &PlannerState, path: &Path, s: &ScanPath, rel: RelId, id: u32, required_outer: Relids) -> Result<Option<Rc<Path>>> {
        let child = self.rels[rel].member.is_some().then_some(rel);
        let ppi_clauses = self.get_baserel_parampathinfo_for(st, child, id, required_outer);
        if ppi_clauses.iter().any(|c| self.reads_dropped_semijoin_col(id, *c, required_outer)) {
            return Ok(None);
        }
        let rt = self.rels[rel].relid;
        let mut checks = Vec::with_capacity(ppi_clauses.len());
        for c in &ppi_clauses {
            checks.push(self.marked(*c, id, rt, required_outer)?);
        }
        let more = checks.len().saturating_sub(path.ppi_clauses.len());
        let Some((scan, of)) = self.scanned(rel, id, checks)? else { return Ok(None) };
        let ScanSource::Table { table, .. } = &scan.source else { return Ok(None) };
        let Some(found) = RelEstimate::of(st, table.oid)? else { return Ok(None) };
        let rows = clamp_rows(found.rows(&scan.quals)).min(self.rels[rel].rows);
        // Each more condition is an operator for each row that the scan finds.
        let per_row = more as f64 * crate::cost::cpu_operator_cost();
        let read = if matches!(s.pick, Pick::Seq) { found.tuples } else { path.rows };
        let target = self.rels[rel].target_cost;
        let total = path.cost.total - target * path.rows + per_row * read + target * rows;
        let loops = Some(self.get_loop_count(st, id, required_outer)?);
        let cost = Cost { total, ..path.cost };
        let node = PathNode::Scan(ScanPath { of, loops, searches: false, ..s.clone() });
        Ok(Some(Rc::new(Path { node, rows, cost, rescan: cost, required_outer, ppi_clauses, ..path.clone() })))
    }
}

/// The scan in `plan`, below what is computed over its rows.
pub(crate) fn scan_within(plan: &mut LogicalPlan) -> Option<&mut LogicalScan> {
    match &mut plan.node {
        LogicalNode::Scan(scan) => Some(scan),
        LogicalNode::Filter(f) => scan_within(&mut f.input),
        LogicalNode::Project(p) => scan_within(&mut p.input),
        _ => None,
    }
}

#[cfg(test)]
#[path = "indxpath_tests.rs"]
mod tests;
