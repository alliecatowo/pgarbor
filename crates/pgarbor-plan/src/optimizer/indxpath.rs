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

    /// The conditions with the outer rows of `required_outer` that entry `id` can check (PG `get_baserel_parampathinfo`).
    pub(crate) fn get_baserel_parampathinfo(&mut self, st: &PlannerState, id: u32, required_outer: Relids) -> Vec<usize> {
        self.get_baserel_parampathinfo_for(st, None, id, required_outer)
    }

    fn get_baserel_parampathinfo_for(&mut self, st: &PlannerState, child: Option<RelId>, id: u32, required_outer: Relids) -> Vec<usize> {
        let own = Relids::one(id);
        let known = own.or(required_outer);
        let joins = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
        // `required_outer` holds only base relids; include outer-join relids from PHVs laterally
        // read by `id` whose base rels lie within `required_outer` so `is_clone` variants nulled
        // by those joins stay movable (matching PG `join_clause_is_movable_into` with `ph_eval_at`).
        let mut known_with_ojs = known;
        if let Some(e) = self.p.entry(id) {
            for r in &e.reads {
                let r_relids = self.p.relids(r);
                let ojs = r_relids.and(self.p.outer);
                if !ojs.is_empty() && r_relids.and(self.p.base).within(required_outer) {
                    known_with_ojs = known_with_ojs.or(ojs);
                }
            }
        }
        let mut pclauses: Vec<usize> = joins
            .into_iter()
            .filter(|c| {
                let clause = &self.p.clauses[*c];
                let avail = if clause.is_clone && !clause.incompatible.meets(known_with_ojs) {
                    known_with_ojs
                } else {
                    known
                };
                self.join_clause_is_movable_into(*c, own, avail) && !self.redundant_with_ec_const(*c, id, own)
            })
            .collect();
        pclauses.extend(self.p.join_equalities_for(st, child, known, required_outer, own, false));
        pclauses.retain(|c| !self.p.unmovable_plan(*c, own));
        pclauses
    }

    /// True when join clause `c` belongs to a constant-bearing (typically broken) EC and `id`
    /// already carries a base equality from that same EC constraining the same `id`-side operand
    /// to a constant. Leaving `c` as a join filter avoids redundant parameterized index quals
    /// (PG 18.7 `equivclass.sql`: `((ff + 2) + 1) = '42'::bigint` without `AND ... = ec1.f1`).
    fn redundant_with_ec_const(&self, c: usize, id: u32, own: Relids) -> bool {
        let clause = &self.p.clauses[c];
        let (Some(ec_id), Some(rc)) = (clause.left_class, clause.right_class) else { return false };
        if ec_id != rc || !self.p.classes.get(ec_id).has_const {
            return false;
        }
        let Some((lhs, rhs)) = clause.operands() else { return false };
        let own_op = if self.p.relids(lhs) == own {
            lhs
        } else if self.p.relids(rhs) == own {
            rhs
        } else {
            return false;
        };
        let Some(entry) = self.p.entry(id) else { return false };
        entry.quals.iter().any(|&q| {
            let base = &self.p.clauses[q];
            if base.left_class != Some(ec_id) || base.right_class != Some(ec_id) {
                return false;
            }
            let Some((bl, br)) = base.operands() else { return false };
            (self.p.relids(bl).is_empty() && strip_relabel(br) == strip_relabel(own_op))
                || (self.p.relids(br).is_empty() && strip_relabel(bl) == strip_relabel(own_op))
        })
    }

    /// Entry `id` with these conditions. Columns of outer rows are marked in them.
    pub(crate) fn with_checks(&mut self, st: &PlannerState, id: u32, required_outer: Relids) -> Result<(LogicalPlan, Vec<usize>)> {
        let checks = self.get_baserel_parampathinfo(st, id, required_outer);
        let mut plan = match self.p.entry(id) {
            Some(e) => e.plan.clone(),
            None => return Err(PgError::internal("an unknown range entry")),
        };
        // A join leaves out what an entry checks, so every one of these has to be in the scan.
        if let Some(scan) = scan_within(&mut plan) {
            for c in &checks {
                scan.quals.push(self.marked(*c, id, id, required_outer)?);
            }
        } else if !checks.is_empty() {
            return Err(PgError::internal("a range entry without a scan to check a condition in"));
        }
        Ok((plan, checks))
    }

    /// Condition `clause` in a scan of entry `id`, or of the member `rt` of it that is looked at: the columns of outer rows
    /// are marked, and are those of the range entries that the query names.
    pub(crate) fn marked(&self, clause: usize, id: u32, rt: u32, required_outer: Relids) -> Result<BoundExpr> {
        let e = self.p.spread(&self.p.clauses[clause].expr, &|c| {
            c.at.within(required_outer) || (!c.at.has(id) && c.at.and(self.p.base).within(required_outer))
        })?.transform(&mut |mut e: BoundExpr| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 && c.rt_index != id {
                    c.levels_up = MARK_LEVEL;
                }
            }
            Ok::<_, PgError>(e)
        })?;
        if rt == id { Ok(e) } else { self.p.in_view(&e) }
    }

    /// PG `consider_index_join_clauses`: the sets of outer rows whose values could find rows of entry `id`, by its join
    /// conditions, and by the equalities `equal` that follow from others.
    pub(crate) fn consider_index_join_clauses(&self, id: u32, equal: &[usize]) -> Vec<Relids> {
        let relids = Relids::one(id);
        let (read_by, nulled_by) = self.p.entry(id).map(|e| (e.read_by, e.nulled_by)).unwrap_or_default();
        let joins = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
        // `join_clause_is_movable_to`.
        let movable = |c: &usize| {
            let clause = &self.p.clauses[*c];
            clause.relids.has(id) && !clause.outer.has(id) && !clause.relids.meets(nulled_by) && !clause.relids.meets(read_by) && !clause.is_clone
        };
        let searched: Vec<usize> = joins.into_iter().filter(movable).collect();
        let considered_clauses = searched.len() + equal.len();
        let mut considered_relids: Vec<Relids> = Vec::new();
        // `consider_index_join_outer_rels`.
        for c in searched.iter().chain(equal) {
            let clause = &self.p.clauses[*c];
            let clause_relids = clause.relids.minus(relids);
            if clause_relids.is_empty() || considered_relids.contains(&clause_relids) {
                continue;
            }
            let class = clause.made_for;
            for i in 0..considered_relids.len() {
                let Some(oldrelids) = considered_relids.get(i).copied() else { break };
                if clause_relids.within(oldrelids) || oldrelids.within(clause_relids) {
                    continue;
                }
                // `eclass_already_used`: one condition of a class is enough.
                let used = |e: &usize| self.p.clauses[*e].made_for == class && self.p.clauses[*e].relids.minus(relids).within(oldrelids);
                if class.is_some() && equal.iter().any(used) {
                    continue;
                }
                if considered_relids.len() >= 10 * considered_clauses {
                    break;
                }
                let both = oldrelids.or(clause_relids);
                if !considered_relids.contains(&both) {
                    considered_relids.push(both);
                }
            }
            considered_relids.push(clause_relids);
        }
        considered_relids
    }

    /// PG `match_eclass_clauses_to_index`, `ec_member_matches_indexcol`: the equalities of the classes with an index key of
    /// the table, or with its `ctid`.
    fn generate_implied_equalities_for_columns(&mut self, st: &mut PlannerState, rel: RelId, id: u32, table: &TableRef, banned: Relids) -> Result<Vec<usize>> {
        let member = self.rels[rel].member.clone();
        let child = member.is_some().then_some(rel);
        let rt = self.rels[rel].relid;
        let own = |e: &BoundExpr| match &member {
            Some(m) => m.member.columns.apply(e.clone()).unwrap_or_else(|_| e.clone()),
            None => e.clone(),
        };
        let ctid = |e: &BoundExpr, _: Oid, _: &Class| matches!(&strip_relabel(e).kind, ExprKind::Column(c) if c.attnum == CTID_ATTNUM);
        let mut out = self.p.column_equalities_for(st, child, id, banned, &ctid);
        let index_keys: Vec<_> = {
            let env = st.ctx.env;
            crate::system_index::indexes_of(env, table.oid)
                .into_iter()
                .map(|index| {
                    let keys: Vec<_> = index
                        .key_columns()
                        .iter()
                        .map(|key| {
                            let family = pgarbor_catalog::index_am::opclass_family(env, key.opclass);
                            (key.column, key.expr.clone(), family)
                        })
                        .collect();
                    (index.method, keys)
                })
                .collect()
        };
        for (method, keys) in index_keys {
            for (column, stored, family) in keys {
                // `Index::referenced_columns()` omits expression keys, so bind expression keys directly to match PG 18.7
                // `ec_member_matches_indexcol` / `match_index_to_operand`.
                let key_expr = match (column, stored.as_ref()) {
                    (None, Some(stored)) => crate::bitmap::key_expr(st, stored, table.oid, rt)?,
                    _ => None,
                };
                if column.is_none() && key_expr.is_none() {
                    continue;
                }
                let matches = |e: &BoundExpr, _: Oid, class: &Class| {
                    // Only a btree index has to agree with the order of the class.
                    if method == IndexMethod::Btree && !family.is_some_and(|f| class.families.contains(&f)) {
                        return false;
                    }
                    let e = own(e);
                    let e = index::strip_collate(&e);
                    match (&e.kind, column, key_expr.as_ref()) {
                        (ExprKind::Column(c), Some(attnum), _) => c.attnum == attnum,
                        (_, None, Some(idx_expr)) => strip_relabel(&e) == strip_relabel(index::strip_collate(idx_expr)),
                        _ => false,
                    }
                };
                for c in self.p.column_equalities_for(st, child, id, banned, &matches) {
                    if !out.contains(&c) {
                        out.push(c);
                    }
                }
            }
        }
        Ok(out)
    }

    /// PG `get_join_index_paths`: the indexes that find the rows of `rel` by the values of outer rows.
    fn get_join_index_paths(&mut self, st: &mut PlannerState, rel: RelId, id: u32, names: &Rc<Vec<SortKeySpec>>, required_outer: Relids) -> Result<()> {
        let own = Relids::one(id);
        let (lateral, rt) = (self.rels[rel].lateral_relids, self.rels[rel].relid);
        let child = self.rels[rel].member.is_some().then_some(rel);
        let ppi_clauses = self.get_baserel_parampathinfo_for(st, child, id, required_outer);
        let mut checks = Vec::with_capacity(ppi_clauses.len());
        for c in &ppi_clauses {
            checks.push(self.marked(*c, id, rt, required_outer)?);
        }
        // PG `createplan.c:2924` (`create_seqscan_plan`): keep `baserestrictinfo` ahead of `ppi_clauses`.
        let Some((scan, of)) = self.scanned(rel, id, checks.clone())? else { return Ok(()) };
        let ScanSource::Table { table, .. } = &scan.source else { return Ok(()) };
        let table = table.clone();
        let loops = self.get_loop_count(st, id, required_outer)?;
        let marked = |q: &BoundExpr| q.any(&mut |e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == MARK_LEVEL));
        let catalog = crate::system_index::scans_by_index(&scan, &table);
        let estimate = match catalog {
            true => crate::system_index::estimate(st, table.oid),
            false => RelEstimate::of(st, table.oid)?,
        };
        let rows = estimate.map_or(self.rels[rel].rows, |found| clamp_rows(found.rows(&scan.quals)).min(self.rels[rel].rows));
        let choices = match catalog {
            true => index::catalog_choices(st, &scan, &table, names, Some(loops))?,
            false => index::choices(st, &scan, &table, names, Some(loops))?,
        };
        let reading = Reading { scan, of, names: Rc::clone(names), loops: Some(loops), rows, required_outer, ppi_clauses };
        for choice in choices {
            let used: Vec<bool> = checks.iter().map(|c| choice.by.contains(c)).collect();
            let by_outer = reading.ppi_clauses.iter().zip(&used).filter(|(_, used)| **used).fold(Relids::EMPTY, |all, (c, _)| all.or(self.p.clauses[*c].relids));
            if required_outer != lateral && (!choice.by.iter().any(marked) || by_outer.minus(own).or(lateral) != required_outer) {
                continue;
            }
            if reading.ppi_clauses.iter().zip(&used).filter(|(_, used)| **used).any(|(c, _)| self.reads_dropped_semijoin_col(id, *c, required_outer)) {
                continue;
            }
            // `has_indexed_join_quals`.
            let one = match &choice.pick {
                Pick::Bitmap => choice.by.iter().all(|q| reading.scan.quals.contains(q)),
                pick => matches!(pick, Pick::Index(..) | Pick::Direct(_)),
            };
            let searches = one && used.iter().all(|u| *u);
            if matches!(choice.pick, Pick::Index(..)) && !checks.is_empty() && used.iter().any(|u| *u) {
                if let Some(idx_of) = self.scanned_for_index(rel, id, &checks, &choice.by)? {
                    let idx_reading = Reading {
                        scan: reading.scan.clone(),
                        of: idx_of,
                        names: Rc::clone(&reading.names),
                        loops: reading.loops,
                        rows: reading.rows,
                        required_outer: reading.required_outer,
                        ppi_clauses: reading.ppi_clauses.clone(),
                    };
                    self.create_scan_paths(st, rel, &idx_reading, choice, searches)?;
                    continue;
                }
            }
            self.create_scan_paths(st, rel, &reading, choice, searches)?;
        }
        Ok(())
    }

    /// Whether `clause` reads a column of a unique-ified semijoin RHS that `create_unique_plan`'s
    /// `HashAggregate` omits from its targetlist (`by.exprs`, `by.same`, and same-EC RHS expressions
    /// that `make_unique_path` adds to `by.same`).
    fn reads_dropped_semijoin_col(&self, id: u32, clause: usize, required_outer: Relids) -> bool {
        let Ok(expr) = self.p.spread(&self.p.clauses[clause].expr, &|c| c.at.within(required_outer)) else {
            return false;
        };
        self.p.specials.iter().any(|s| {
            if s.kind != Kind::Semi || !s.left.has(id) {
                return false;
            }
            let Some(by) = &s.unique else { return false };
            // `create_unique_plan` keeps all input vars when it falls back to `DistinctNode`.
            if !by.hashes || !by.exprs.iter().all(|e| matches!(strip_relabel(e).kind, ExprKind::Column(_))) {
                return false;
            }
            let kept_expr = |cand: &BoundExpr| {
                let bare = strip_relabel(cand);
                if by.exprs.iter().chain(&by.same).any(|e| strip_relabel(e) == bare) {
                    return true;
                }
                self.p.classes.each().any(|(_, class)| {
                    class.members.iter().any(|m| strip_relabel(&m.expr) == bare && !m.relids.is_empty() && m.relids.within(s.right))
                        && by.exprs.iter().any(|ke| {
                            let kb = strip_relabel(ke);
                            class.members.iter().any(|m| strip_relabel(&m.expr) == kb)
                        })
                })
            };
            let mut dropped = false;
            let _ = expr.clone().transform_down(&mut |e| {
                if dropped {
                    return Ok::<_, PgError>((e, false));
                }
                if kept_expr(&e) {
                    return Ok((e, false));
                }
                if let ExprKind::Column(c) = &e.kind
                    && c.levels_up == 0
                {
                    let rt = super::relids::NullSets::entry(c.rt_index);
                    if rt != id && s.right.has(rt) {
                        dropped = true;
                    }
                    return Ok((e, false));
                }
                Ok((e, true))
            });
            dropped
        })
    }

    /// PG `get_loop_count`: how often a scan is repeated for the rows of `outer_relids`.
    /// Uses the parent base rel's rows (never a partition child's smaller count) and ignores dummy rels
    /// (PG `indxpath.c:2352`).
    pub(crate) fn get_loop_count(&self, st: &PlannerState, id: u32, outer_relids: Relids) -> Result<f64> {
        let mut result: Option<f64> = None;
        for outer in outer_relids.and(self.p.base).iter() {
            let mut rows = match self.find_join_rel(Relids::one(outer)) {
                Some(outer_rel) if self.rels[outer_rel].is_dummy() => continue,
                Some(outer_rel) if self.rels[outer_rel].rows > 0.0 => self.rels[outer_rel].rows,
                _ => match self.p.entry(outer) {
                    Some(entry) => entry.rows,
                    None => continue,
                },
            };
            if let Some(parent_rows) = crate::partitionwise::parent_outer_rows(self.p.level, outer) {
                rows = rows.max(parent_rows);
            }
            // `adjust_rowcount_for_semijoins`.
            for s in self.p.specials.iter().filter(|s| s.kind == Kind::Semi && s.left.has(id) && s.right.has(outer)) {
                if let Some(by) = &s.unique {
                    let raw = s.right.iter().filter_map(|e| self.p.entry(e)).map(|e| e.rows).product::<f64>();
                    let exprs: Vec<BoundExpr> = by.exprs.iter().map(|e| self.p.plain(e)).collect::<Result<_>>()?;
                    rows = rows.min(crate::join_size::groups(st, &self.from, &exprs, raw)?.0);
                }
            }
            result = Some(result.map_or(rows, |l| l.min(rows)));
        }
        Ok(result.unwrap_or(1.0).max(1.0))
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
                let path = self.create_append_path(st, rel, subpaths, Vec::new(), path.pathkeys.clone(), required_outer, path.parallel_workers, path.parallel_aware, None);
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
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::optimizer::initsplan::{Entry, Problem};
    use crate::optimizer::pathnodes::{RelOptInfo, RelOptKind};

    #[test]
    fn get_loop_count_skips_dummy_and_uses_parent_rel_rows() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let mk_entry = |rows| {
            Some(Entry {
                plan: (*lp).clone(),
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })
        };
        let p = Problem {
            level: 0,
            entries: vec![None, mk_entry(1.0), mk_entry(25.0), mk_entry(50.0)],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2).with(3),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
        let r2 = root.add_rel(RelOptInfo::new(RelOptKind::BaseRel, Relids::one(2), 12.0, 8.0));
        root.join_rel_hash.insert(Relids::one(2), r2);
        root.mark_dummy_rel(r2);
        let r3 = root.add_rel(RelOptInfo::new(RelOptKind::BaseRel, Relids::one(3), 8.0, 8.0));
        root.join_rel_hash.insert(Relids::one(3), r3);
        // Dummy rel 2 must be ignored instead of falling back to entry.rows (25.0),
        // and non-dummy rel 3 uses parent rel rows (8.0) rather than stale entry.rows (50.0).
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(2))?, 1.0);
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(2).with(3))?, 8.0);
        // Active parent_outer_rows frame raises child loop count (8.0 -> 20.0) without shrinking it.
        {
            let mut frame = std::collections::HashMap::new();
            frame.insert((0, 3), 20.0);
            let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
            assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 20.0);
        }
        {
            let mut frame = std::collections::HashMap::new();
            frame.insert((0, 3), 3.0);
            let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
            assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 8.0);
        }
        Ok(())
    }

    #[test]
    fn reads_dropped_semijoin_col_drops_non_key_and_keeps_key() -> Result<()> {
        use super::super::initsplan::{Clause, Special, UniqueBy};
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let mk_clause = |expr: BoundExpr, relids: Relids| Clause {
            expr,
            relids,
            required: Relids::EMPTY,
            incompatible: Relids::EMPTY,
            outer: Relids::EMPTY,
            filters: false,
            has_clone: false,
            is_clone: false,
            constant: false,
            security: 0,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            joins: true,
            families: Rc::new(Vec::new()),
            hashes: true,
            left_class: None,
            right_class: None,
            made_for: None,
            serial: 0,
            selectivity: None,
        };
        let kept_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let same_col = BoundExpr::column(0, 2, 2, TypeId::INT4);
        let dropped_col = BoundExpr::column(0, 3, 1, TypeId::INT4);
        let mk_special = |hashes: bool| Special {
            kind: Kind::Semi,
            id: 0,
            min_left: Relids::one(1),
            read_left: Relids::one(1),
            min_right: Relids::one(2).with(3),
            left: Relids::one(1),
            right: Relids::one(2).with(3),
            above_left: Relids::EMPTY,
            above_right: Relids::EMPTY,
            below_left: Relids::EMPTY,
            below_right: Relids::EMPTY,
            strict: true,
            unique: Some(UniqueBy {
                exprs: vec![kept_col.clone()],
                ops: vec![0],
                sorts: false,
                hashes,
                same: vec![same_col.clone()],
            }),
        };
        let mk_root = |hashes: bool| {
            let p = Problem {
                level: 0,
                entries: vec![None, None, None, None],
                nulls: super::super::relids::NullSets::new(),
                base: Relids::one(1).with(2).with(3),
                outer: Relids::EMPTY,
                specials: vec![mk_special(hashes)],
                fixed: Relids::EMPTY,
                clauses: vec![
                    mk_clause(kept_col.clone(), Relids::one(1).with(2)),
                    mk_clause(same_col.clone(), Relids::one(1).with(2)),
                    mk_clause(dropped_col.clone(), Relids::one(1).with(3)),
                ],
                domains: Vec::new(),
                classes: Default::default(),
                ops: Default::default(),
                computed: Vec::new(),
                join_scopes: Vec::new(),
                seen: Default::default(),
                needed: Default::default(),
                needed_order: Vec::new(),
                security: 0,
                last_serial: 0,
                waiting: [Vec::new(), Vec::new(), Vec::new()],
                limits: (0, 0),
                shares: None,
                view: None,
            };
            let _ = &env;
            PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default())
        };
        let hash_root = mk_root(true);
        let rhs = Relids::one(2).with(3);
        assert!(!hash_root.reads_dropped_semijoin_col(1, 0, rhs));
        assert!(!hash_root.reads_dropped_semijoin_col(1, 1, rhs));
        assert!(hash_root.reads_dropped_semijoin_col(1, 2, rhs));
        // When `by.hashes` is false (`DistinctNode` fallback keeps all input vars), do not reject.
        let sort_root = mk_root(false);
        assert!(!sort_root.reads_dropped_semijoin_col(1, 2, rhs));
        Ok(())
    }

    #[test]
    fn get_baserel_parampathinfo_skips_redundant_broken_const_ec_join() -> Result<()> {
        use super::super::initsplan::Entry;
        use pgarbor_types::Datum;

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let mk_entry = |quals: Vec<usize>, joins: Vec<usize>| {
            Some(Entry {
                plan: (*lp).clone(),
                quals,
                joins,
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })
        };
        let mut p = Problem {
            level: 0,
            entries: vec![None, mk_entry(vec![], vec![0]), mk_entry(vec![1], vec![0])],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let ec1_f1 = BoundExpr::column(0, 1, 2, TypeId::INT8);
        let ss1_x = BoundExpr::column(0, 2, 1, TypeId::INT8);
        let c42 = BoundExpr::constant(Datum::Int8(42), TypeId::INT8);
        let join_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x.clone(), ec1_f1)
            .ok_or_else(|| PgError::internal("missing int8eq"))?;
        let const_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x, c42)
            .ok_or_else(|| PgError::internal("missing int8eq"))?;
        let j = p.condition(&st, join_expr, Relids::one(1).with(2));
        let k = p.condition(&st, const_expr, Relids::one(2));
        assert!(p.equate(&st, j, 0)?.is_none());
        assert!(p.equate(&st, k, 0)?.is_none());
        p.clauses[0].left_class = Some(0);
        p.clauses[0].right_class = Some(0);
        p.clauses[1].left_class = Some(0);
        p.clauses[1].right_class = Some(0);
        p.entries[1].as_mut().expect("e1").joins = vec![0];
        p.entries[2].as_mut().expect("e2").joins = vec![0];
        p.entries[2].as_mut().expect("e2").quals = vec![1];
        let root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
        // Rel 2 already has `ss1.x = 42` in the same has_const EC -> join clause 0 is redundant.
        assert!(root.redundant_with_ec_const(0, 2, Relids::one(2)));
        // Rel 1 has no base qual from that EC -> join clause 0 must NOT be dropped (equivclass:210).
        assert!(!root.redundant_with_ec_const(0, 1, Relids::one(1)));
        Ok(())
    }

    #[test]
    fn generate_implied_equalities_for_columns_matches_expression_index() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
        use pgarbor_catalog::model::index::IndexMethod;
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::model::StoredExpr;
        use pgarbor_catalog::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let tspec = CreateTableSpec {
            namespace: 2200,
            name: "prt1_e_test".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut table_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let tbl = t.create_table(&tspec)?.expect("table").table;
            table_oid = tbl;
            t.create_index(&IndexSpec {
                table: tbl,
                name: Some("prt1_e_test_expr_idx".to_string()),
                method: IndexMethod::Btree,
                user_am: 0,
                unique: false,
                keys: vec![IndexKeySpec {
                    column: None,
                    expr: Some(StoredExpr::new("((a + b) / 2)")),
                    expr_func_name: None,
                    expr_type: Some(TypeId::INT4),
                    opclass: None,
                    opclass_options: Vec::new(),
                    collation: None,
                    expr_collation: 0,
                    descending: false,
                    sort_written: false,
                    nulls_first: None,
                }],
                include: Vec::new(),
                predicate: None,
                options: Vec::new(),
                nulls_not_distinct: false,
                if_not_exists: false,
                concurrently: false,
                only: false,
                tablespace: None,
            })?;
            Ok(())
        })?;
        let indexes = crate::system_index::indexes_of(&env, table_oid);
        assert_eq!(indexes.len(), 1);
        assert!(indexes[0].referenced_columns().is_empty());

        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let stored = StoredExpr::new("((a + b) / 2)");
        let expr = crate::bitmap::key_expr(&mut st, &stored, table_oid, 1)?.expect("bound key expr");
        let rhs = BoundExpr::column(0, 2, 2, TypeId::INT4);
        let eq_expr = super::super::equivclass::operation(&env, 96, 0, expr.clone(), rhs.clone())
            .ok_or_else(|| PgError::internal("missing int4eq"))?;

        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let mk_entry = |rt: u32| {
            let mut plan = (*lp).clone();
            if let LogicalNode::Scan(s) = &mut plan.node {
                s.rt_index = rt;
            }
            plan.rels = vec![rt];
            Some(Entry {
                plan,
                quals: Vec::new(),
                joins: Vec::new(),
                nulled_by: Relids::EMPTY,
                reads: Vec::new(),
                reads_directly: Relids::EMPTY,
                reads_all: Relids::EMPTY,
                read_by: Relids::EMPTY,
                rows: 1.0,
                node: None,
                others: Vec::new(),
                partial: Vec::new(),
                inherits: false,
            })
        };
        let mut p = Problem {
            level: 0,
            entries: vec![None, mk_entry(1), mk_entry(2)],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: vec![Relids::one(1).with(2)],
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let c = p.condition(&st, eq_expr, Relids::one(1).with(2));
        assert!(p.equate(&st, c, 0)?.is_none());
        let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
        let mut r1 = RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 10.0, 8.0);
        r1.relid = 1;
        let rel1 = root.add_rel(r1);
        let table_ref = TableRef {
            oid: table_oid,
            schema: "public".to_string(),
            name: "prt1_e_test".to_string(),
            alias: "prt1_e_test".to_string(),
            ncols: 2,
            col_types: vec![TypeId::INT4, TypeId::INT4],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let matched = root.generate_implied_equalities_for_columns(&mut st, rel1, 1, &table_ref, Relids::EMPTY)?;
        assert_eq!(matched.len(), 1);
        assert_eq!(root.p.clauses[matched[0]].operands(), Some((&expr, &rhs)));
        Ok(())
    }

    #[test]
    fn scanned_for_index_orders_join_cond_first_and_base_filter_first() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let base_cond = super::super::equivclass::operation(
            &env,
            97,
            0,
            BoundExpr::column(0, 1, 1, TypeId::INT4),
            BoundExpr::constant(pgarbor_types::Datum::Int4(42), TypeId::INT4),
        )
        .ok_or_else(|| PgError::internal("missing int4lt"))?;
        let base_filter = BoundExpr::new(
            ExprKind::NullTest(Box::new(pgarbor_sql::ir::NullTest {
                arg: BoundExpr::column(0, 1, 2, TypeId::INT4),
                is_null: false,
                row_semantics: false,
            })),
            TypeId::BOOL,
        );
        let join_cond = super::super::equivclass::operation(
            &env,
            96,
            0,
            BoundExpr::column(0, 1, 1, TypeId::INT4),
            BoundExpr::constant(pgarbor_types::Datum::Int4(11), TypeId::INT4),
        )
        .ok_or_else(|| PgError::internal("missing int4eq"))?;
        let join_filter = super::super::equivclass::operation(
            &env,
            96,
            0,
            BoundExpr::column(0, 1, 2, TypeId::INT4),
            BoundExpr::column(0, 2, 2, TypeId::INT4),
        )
        .ok_or_else(|| PgError::internal("missing int4eq"))?;
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: vec![base_cond.clone(), base_filter.clone()],
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let p = Problem {
            level: 0,
            entries: vec![
                None,
                Some(Entry {
                    plan: (*lp).clone(),
                    quals: Vec::new(),
                    joins: Vec::new(),
                    nulled_by: Relids::EMPTY,
                    reads: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    read_by: Relids::EMPTY,
                    rows: 1.0,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    inherits: false,
                }),
            ],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1),
            outer: Relids::EMPTY,
            specials: Vec::new(),
            fixed: Relids::EMPTY,
            clauses: Vec::new(),
            domains: Vec::new(),
            classes: Default::default(),
            ops: Default::default(),
            computed: Vec::new(),
            join_scopes: Vec::new(),
            seen: Default::default(),
            needed: Default::default(),
            needed_order: Vec::new(),
            security: 0,
            last_serial: 0,
            waiting: [Vec::new(), Vec::new(), Vec::new()],
            limits: (0, 0),
            shares: None,
            view: None,
        };
        let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
        let rel = root.add_rel(RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 1.0, 4.0));
        let checks = vec![join_cond.clone(), join_filter.clone()];
        let by = vec![base_cond.clone(), join_cond.clone()];
        let Some(Scanned::Table(plan)) = root.scanned_for_index(rel, 1, &checks, &by)? else {
            return Err(PgError::internal("expected table scan"));
        };
        let LogicalNode::Scan(scan) = &plan.node else {
            return Err(PgError::internal("expected scan node"));
        };
        assert_eq!(scan.quals, vec![join_cond, base_cond, base_filter, join_filter]);
        Ok(())
    }

    #[test]
    fn skip_unselective_bitmap_only_when_forward_index_has_useful_pathkeys() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let col_a_1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let col_a_2 = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let eq = super::super::equivclass::operation(&env, 96, 0, col_a_1.clone(), col_a_2)
            .ok_or_else(|| PgError::internal("missing int4eq"))?;
        let scan = LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan.clone())),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        });
        let mk_root = |with_ec: bool| -> Result<(PlannerInfo, RelId)> {
            let mut p = Problem {
                level: 0,
                entries: vec![None, None, None],
                nulls: super::super::relids::NullSets::new(),
                base: Relids::one(1).with(2),
                outer: Relids::EMPTY,
                specials: Vec::new(),
                fixed: Relids::EMPTY,
                clauses: Vec::new(),
                domains: vec![Relids::one(1).with(2)],
                classes: Default::default(),
                ops: Default::default(),
                computed: Vec::new(),
                join_scopes: Vec::new(),
                seen: Default::default(),
                needed: Default::default(),
                needed_order: Vec::new(),
                security: 0,
                last_serial: 0,
                waiting: [Vec::new(), Vec::new(), Vec::new()],
                limits: (8, 8),
                shares: None,
                view: None,
            };
            if with_ec {
                let c = p.condition(&st, eq.clone(), Relids::one(1).with(2));
                assert!(p.equate(&st, c, 0)?.is_none());
            }
            let mut root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
            let mut r = RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 10.0, 4.0);
            r.has_eclass_joins = with_ec;
            let rel = root.add_rel(r);
            Ok((root, rel))
        };
        let key = SortKeySpec { expr: col_a_1, descending: false, nulls_first: false, collation: 0, using_op: None };
        let choices = vec![
            Choice {
                pick: Pick::Index(100, ScanDirection::Forward),
                disabled: 0,
                cost: Cost::default(),
                order: vec![key],
                by: Vec::new(),
                narrows: true,
                shared: None,
            },
            Choice {
                pick: Pick::Bitmap,
                disabled: 0,
                cost: Cost::default(),
                order: Vec::new(),
                by: Vec::new(),
                narrows: true,
                shared: None,
            },
        ];
        let (mut root_ec, rel_ec) = mk_root(true)?;
        assert!(root_ec.skip_unselective_bitmap(&st, rel_ec, &scan, &choices)?);
        let (mut root_no_ec, rel_no_ec) = mk_root(false)?;
        assert!(!root_no_ec.skip_unselective_bitmap(&st, rel_no_ec, &scan, &choices)?);
        Ok(())
    }
}
