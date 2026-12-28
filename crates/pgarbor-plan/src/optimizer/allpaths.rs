//! Ported from PostgreSQL's `src/backend/optimizer/path/allpaths.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The ways to read each range entry, those to read the members of an append relation as one, and the search for the best
//! order of joins.
use std::collections::BTreeMap;
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};

use super::costsize::{compute_gather_rows, compute_parallel_worker, get_parallel_divisor};
use super::initsplan::{Group, Kind};
use super::pathkeys::{get_cheapest_fractional_path_for_pathkeys, get_cheapest_parallel_safe_total_inner, get_cheapest_path_for_pathkeys, pathkeys_contained_in, pathkeys_count_contained_in};
use super::pathnode::{add_partial_path, add_path, compare_fractional_path_costs, compare_path_costs, compare_pathkeys, set_cheapest, Comparison, CostSelector};
use super::pathnodes::{AppendInfo, ChildRel, MemberRel, Path, PathKey, PathNode, PlannerInfo, RelId, RelOptInfo, RelOptKind};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::paths::Goal;
use crate::plan::{PlanNode, SortKeySpec};
use crate::relstats::{clamp_rows, RelEstimate};
use crate::scan_cost::Cost;

impl PlannerInfo {
    // -----------------------------------------------------------------------------------------
    // Rels of range entries
    // -----------------------------------------------------------------------------------------

    /// PG `add_base_rels_to_query`, `build_simple_rel`.
    pub(crate) fn add_base_rels_to_query(&mut self, st: &mut PlannerState) -> Result<()> {
        for id in self.p.base.iter() {
            let relids = Relids::one(id);
            let Some(entry) = self.p.entry(id) else { continue };
            let table = entry.table().cloned();
            let mut rel = RelOptInfo::new(RelOptKind::BaseRel, relids, entry.rows, self.p.width(st, relids));
            rel.relid = id;
            rel.joininfo.clone_from(&entry.joins);
            rel.lateral_relids = entry.reads_all;
            rel.direct_lateral_relids = entry.reads_directly;
            rel.target_cost = self.p.computed_cost(st, relids, &[]);
            rel.has_eclass_joins = self.p.classes_leave(relids);
            // `set_base_rel_consider_startup`.
            rel.consider_startup = self.tuple_fraction > 0.0;
            rel.consider_param_startup = self.p.specials.iter().any(|s| matches!(s.kind, Kind::Semi | Kind::Anti) && s.right == relids);
            if let Some(table) = &table {
                if let Some(found) = RelEstimate::of(st, table.oid)?.filter(|_| !entry.inherits) {
                    rel.width = found.width(Some(&self.read_columns(id))) + self.p.computed_width(st, relids);
                    (rel.pages, rel.tuples) = (found.pages, found.tuples);
                }
                rel.rel_parallel_workers = crate::parallel::table_in_worker(st, table.oid).1;
            }
            rel.consider_parallel = self.rel_consider_parallel(st, id);
            rel.target_order = self.p.needed_order.iter().copied().filter(|&(e, _)| e == id).collect();
            let rel = self.add_rel(rel);
            self.join_rel_hash.insert(relids, rel);
        }
        // The rows of every range entry have to be known before the first path is made: they say how often an index is
        // searched (`set_base_rel_sizes`).
        for id in self.p.base.iter() {
            if self.p.entry(id).is_some_and(|e| e.inherits) {
                self.set_append_rel_size(st, id)?;
            }
        }
        Ok(())
    }

    /// The columns of range entry `id` that are read above its scan.
    fn read_columns(&self, id: u32) -> Vec<i16> {
        let relids = Relids::one(id);
        self.p.columns_of(relids).filter(|c| !self.p.needed.get(c).copied().unwrap_or_default().minus(relids).is_empty()).map(|c| c.1).collect()
    }

    /// PG `set_rel_consider_parallel`.
    fn rel_consider_parallel(&self, st: &PlannerState, id: u32) -> bool {
        if !self.parallel_mode_ok {
            return false;
        }
        let Some(entry) = self.p.entry(id) else { return false };
        let scan = entry.scan();
        let reads = match (scan.map(|s| &s.source), &entry.node) {
            (Some(ScanSource::Table { table, is_virtual: false }), None) => entry.inherits || crate::parallel::table_in_worker(st, table.oid).0,
            (Some(ScanSource::Subquery(child)), Some(node)) => !needs_limit(child) && (!entry.partial.is_empty() || crate::parallel::is_node_safe(st, node)),
            (_, Some(node)) => crate::parallel::is_node_safe(st, node),
            _ => false,
        };
        if !reads {
            return false;
        }
        let quals = scan.map(|s| s.quals.as_slice()).unwrap_or_default();
        let computed = self.p.computed.iter().filter(|c| c.at == Relids::one(id)).map(|c| &c.expr);
        quals.iter().chain(computed).all(|e| crate::parallel::is_parallel_safe(st, e))
    }

    /// PG `set_append_rel_size`, with `expand_inherited_rtentry`.
    fn set_append_rel_size(&mut self, st: &mut PlannerState, id: u32) -> Result<()> {
        let Some(rel) = self.find_join_rel(Relids::one(id)) else { return Ok(()) };
        let Some(entry) = self.p.entry(id) else { return Ok(()) };
        let (Some(scan), Some(table)) = (entry.scan().cloned(), entry.table().cloned()) else { return Ok(()) };
        let lp = entry.plan.clone();
        let (tree, quals) = crate::planner::at_level(st, self.p.level, |st| inherit::members_and_conditions(st, &scan, &table))?;
        let consider = self.rels[rel].consider_parallel && quals.iter().all(|q| crate::parallel::is_parallel_safe(st, q));
        self.rels[rel].consider_parallel = consider;
        let root = Rc::new(AppendInfo { whole: (lp, scan.clone(), table.clone()), tree, quals });
        self.rels[rel].append = Some(Rc::clone(&root));
        // The columns of a whole row cannot be told apart by partition (`attr_needed[InvalidAttrNumber]`).
        let whole_row = scan.with_rowid || !scan.system.is_empty() || self.p.columns_of(Relids::one(id)).any(|(_, attnum)| attnum <= 0);
        let partitioned = st.ctx.env.snapshot().is_partitioned(table.oid);
        self.rels[rel].consider_partitionwise_join = st.ctx.options.enable_partitionwise_join && partitioned && !whole_row;
        self.set_relation_partition_info(st, rel, table.oid, id, None)?;
        self.add_member_rels(st, rel, id, &root, &root.tree, &[])?;
        if !self.rels[rel].live_children.is_empty() && st.ctx.options.enable_partitionwise_aggregate && partitioned {
            crate::partition_agg::note_scan(st, self.p.level, scan.rt_index, table.oid, &root.tree)?;
        }
        let rows = self.rels[rel].rows;
        if let Some(entry) = self.p.entry_mut(id) {
            entry.rows = rows.max(1.0);
        }
        Ok(())
    }

    /// PG `set_relation_partition_info`, `set_baserel_partition_key_exprs`: the keys are in the terms of the topmost parent,
    /// which `columns` leads from.
    fn set_relation_partition_info(&mut self, st: &mut PlannerState, rel: RelId, table: pgarbor_common::Oid, rt: u32, columns: Option<&Translation>) -> Result<()> {
        let snap = st.ctx.env.snapshot().clone();
        let Some(relation) = snap.relation(table).filter(|r| snap.is_partitioned(r.oid)) else { return Ok(()) };
        let Some(key) = &relation.partition_key else { return Ok(()) };
        let bounds = st.partition_bounds(relation)?;
        let mut exprs = key.exprs.iter();
        let mut partexprs = Vec::with_capacity(key.columns.len());
        for attnum in &key.columns {
            let expr = match *attnum {
                0 => match exprs.next() {
                    Some(stored) => crate::bitmap::key_expr(st, stored, table, rt)?,
                    None => None,
                },
                a => relation.columns.iter().find(|c| c.attnum == a).map(|c| BoundExpr::column(0, rt, a, c.type_id).collated(c.collation)),
            };
            let expr = match (expr, columns) {
                (Some(e), Some(columns)) => columns.back(e)?,
                (e, _) => e,
            };
            partexprs.push(expr.into_iter().collect::<Vec<_>>());
        }
        let scheme = super::relnode::find_partition_scheme(st, relation);
        let r = &mut self.rels[rel];
        r.nullable_partexprs = vec![Vec::new(); partexprs.len()];
        r.partexprs = partexprs;
        r.nparts = Some(bounds.parts.len());
        r.part_rels = vec![None; bounds.parts.len()];
        r.boundinfo = Some(bounds);
        r.part_scheme = scheme.map(Rc::new);
        Ok(())
    }

    /// The rels of the members `tree` of `parent`, and what they make of its size.
    fn add_member_rels(&mut self, st: &mut PlannerState, parent: RelId, id: u32, root: &Rc<AppendInfo>, tree: &[Member], above: &[(RelId, Rc<Translation>)]) -> Result<()> {
        pgarbor_common::stack::check()?;
        let relids = Relids::one(id);
        let read = self.read_columns(id);
        let (read_by, nulled_by) = self.p.entry(id).map(|e| (e.read_by, e.nulled_by)).unwrap_or_default();
        let (mut parent_tuples, mut parent_rows, mut parent_size) = (0.0, 0.0, 0.0);
        let mut consider_parallel = self.rels[parent].consider_parallel;
        for m in tree {
            let scan = inherit::member_scan(st, &root.whole.1, &root.whole.2, m)?;
            if crate::planner::is_const_false(&scan.quals) && !scan.with_rowid {
                continue;
            }
            let mut parents: Vec<(RelId, Rc<Translation>)> = above.iter().map(|(rel, t)| (*rel, Rc::new(t.then(&m.from_parent)))).collect();
            parents.push((parent, Rc::new(m.from_parent.clone())));
            let p = &self.rels[parent];
            let mut child = RelOptInfo::new(RelOptKind::OtherMemberRel, relids, 0.0, 0.0);
            child.relid = m.rt;
            child.consider_startup = p.consider_startup;
            child.consider_param_startup = p.consider_param_startup;
            child.lateral_relids = p.lateral_relids;
            child.direct_lateral_relids = p.direct_lateral_relids;
            child.target_cost = p.target_cost;
            child.has_eclass_joins = p.has_eclass_joins;
            child.consider_partitionwise_join = p.consider_partitionwise_join;
            child.consider_parallel = p.consider_parallel;
            child.joininfo = p.joininfo.iter().copied().filter(|c| !self.p.clauses[*c].relids.meets(nulled_by.or(read_by))).collect();
            child.member = Some(Rc::new(MemberRel { member: Rc::new(m.clone()), root: Rc::clone(root), parents: parents.clone() }));
            let partitioned = st.ctx.env.snapshot().is_partitioned(m.table);
            let translations = vec![Rc::new(m.columns.clone())];
            if partitioned {
                // Its own columns, for an append that is not merged into the one above.
                let vars: Vec<BoundExpr> = match &scan.source {
                    ScanSource::Table { table, .. } => (1i16..).zip(&table.col_types).map(|(a, ty)| BoundExpr::column(0, m.rt, a, *ty)).collect(),
                    _ => Vec::new(),
                };
                let names = st.ctx.env.snapshot().relation(m.table).map(|r| r.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>()).unwrap_or_default();
                let out = vars.iter().zip(names).map(|(v, name)| crate::plan::OutCol { name, ty: v.ty }).collect();
                let mut own = root.whole.0.clone();
                (own.vars, own.out, own.node) = (vars, out, LogicalNode::Scan(Box::new(scan.clone())));
                let table = match &scan.source {
                    ScanSource::Table { table, .. } | ScanSource::Sample { table, .. } => table.clone(),
                    _ => root.whole.2.clone(),
                };
                child.append = Some(Rc::new(AppendInfo { whole: (own, scan.clone(), table), tree: m.parts.clone(), quals: m.quals.clone() }));
                child.child = Some(Rc::new(ChildRel { translations, members: BTreeMap::from([(id, (Rc::new(scan), 1.0))]) }));
                let child = self.add_rel(child);
                self.set_relation_partition_info(st, child, m.table, m.rt, Some(&m.columns))?;
                self.add_member_rels(st, child, id, root, &m.parts, &parents)?;
                let rows = self.rels[child].rows;
                if self.rels[child].live_children.is_empty() {
                    continue;
                }
                if let Some(c) = &mut self.rels[child].child {
                    if let Some(entry) = Rc::make_mut(c).members.get_mut(&id) {
                        entry.1 = rows;
                    }
                }
                self.add_live_child(parent, child, m.place);
            } else {
                let (stored, workers) = crate::parallel::table_in_worker(st, m.table);
                child.consider_parallel &= stored;
                child.rel_parallel_workers = workers;
                child.rows = clamp_rows(crate::cost::estimate_scan_rows(st, &scan)?);
                let mut own = Vec::with_capacity(read.len());
                for attnum in &read {
                    if let ExprKind::Column(c) = &m.columns.apply(BoundExpr::column(0, id, *attnum, pgarbor_types::TypeId::of(0)))?.kind {
                        own.push(c.attnum);
                    }
                }
                if let Some(found) = RelEstimate::of(st, m.table)? {
                    child.width = found.width(Some(&own)) + self.p.computed_width(st, relids);
                    (child.pages, child.tuples) = (found.pages, found.tuples);
                }
                // What can be read in one way only is planned with the conditions of the member alone.
                child.child = Some(Rc::new(ChildRel { translations, members: BTreeMap::from([(id, (Rc::new(scan), child.rows))]) }));
                let child = self.add_rel(child);
                self.add_live_child(parent, child, m.place);
            }
            let Some(child) = self.rels[parent].live_children.last().map(|c| &self.rels[*c]) else { continue };
            consider_parallel &= child.consider_parallel;
            parent_tuples += child.tuples;
            parent_rows += child.rows;
            parent_size += child.width * child.rows;
        }
        let r = &mut self.rels[parent];
        r.consider_parallel = consider_parallel;
        r.tuples = parent_tuples;
        r.rows = parent_rows;
        if parent_rows > 0.0 {
            r.width = (parent_size / parent_rows).round_ties_even();
        }
        Ok(())
    }

    fn add_live_child(&mut self, parent: RelId, child: RelId, place: usize) {
        let r = &mut self.rels[parent];
        r.live_children.push(child);
        if let Some(slot) = r.part_rels.get_mut(place).filter(|_| r.boundinfo.is_some()) {
            *slot = Some(child);
        }
    }

    /// PG `set_base_rel_pathlists`.
    pub(crate) fn set_base_rel_pathlists(&mut self, st: &mut PlannerState) -> Result<()> {
        self.warm_pre_pathlist_ec_clauses(st);
        for id in self.p.base.iter() {
            let relids = Relids::one(id);
            let Some(rel) = self.find_join_rel(relids) else { continue };
            self.set_rel_pathlist(st, rel, id)?;
            if relids != self.p.base {
                self.generate_useful_gather_paths(st, rel, false)?;
            }
            set_cheapest(&mut self.rels[rel]);
        }
        Ok(())
    }

    /// Match PG 18.7 `ec_derives` creation order before `set_rel_pathlist`:
    /// 1. `analyzejoins.c:1912` (`remove_self_joins_one_group`) derives `(rrel, krel)` equalities for same-table pairs
    ///    on the same side of every outer join.
    /// 2. `allpaths.c:582` -> `indxpath.c:4009` (`check_index_predicates`) derives `(otherrels, rel)` equalities for
    ///    base relations carrying partial indexes.
    fn warm_pre_pathlist_ec_clauses(&mut self, st: &PlannerState) {
        let plain: Vec<(u32, pgarbor_common::Oid, Relids, bool)> = self
            .p
            .base
            .iter()
            .filter_map(|id| {
                let entry = self.p.entry(id)?;
                if entry.inherits {
                    return None;
                }
                let Some(ScanSource::Table { table, is_virtual: false }) = entry.scan().map(|s| &s.source) else {
                    return None;
                };
                let has_partial = crate::system_index::indexes_of(st.ctx.env, table.oid).into_iter().any(|idx| idx.valid && idx.predicate.is_some());
                Some((id, table.oid, entry.nulled_by, has_partial))
            })
            .collect();
        if st.ctx.options.enable_self_join_elimination {
            for (i, &(r, r_oid, _, _)) in plain.iter().enumerate() {
                for &(k, k_oid, _, _) in &plain[i + 1..] {
                    if r_oid != k_oid {
                        continue;
                    }
                    let same_oj_side = self.p.specials.iter().all(|s| {
                        (s.left.has(r) == s.left.has(k)) && (s.right.has(r) == s.right.has(k))
                    });
                    if same_oj_side {
                        let (r_set, k_set) = (Relids::one(r), Relids::one(k));
                        self.p.join_equalities(st, r_set.or(k_set), r_set, k_set, false);
                    }
                }
            }
        }
        for &(id, _, nulled_by, has_partial) in &plain {
            if !has_partial {
                continue;
            }
            let otherrels = self.p.base.without(id).minus(nulled_by);
            if !otherrels.is_empty() {
                let own = Relids::one(id);
                self.p.join_equalities(st, otherrels.or(own), otherrels, own, false);
            }
        }
    }

    /// PG `set_rel_pathlist`.
    fn set_rel_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        if self.rels[rel].append.is_some() {
            return self.set_append_rel_pathlist(st, rel, id);
        }
        if self.rels[rel].member.is_some() || self.p.entry(id).is_some_and(|e| e.table().is_some()) {
            return self.set_plain_rel_pathlist(st, rel, id);
        }
        self.set_planned_pathlist(st, rel, id)?;
        self.set_subquery_pathlist(st, rel, id)
    }

    /// PG `set_append_rel_pathlist`.
    fn set_append_rel_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        pgarbor_common::stack::check()?;
        let children = self.rels[rel].live_children.clone();
        let mut live_childrels = Vec::with_capacity(children.len());
        for child in children {
            if !self.rels[rel].consider_parallel {
                self.rels[child].consider_parallel = false;
            }
            let before = self.enter(child);
            let done = self.set_rel_pathlist(st, child, id);
            self.leave(before);
            done?;
            set_cheapest(&mut self.rels[child]);
            if !self.rels[child].is_dummy() {
                live_childrels.push(child);
            }
        }
        if live_childrels.is_empty() {
            if let Some(append) = &self.rels[rel].append {
                crate::unscanned::require_scan(st, &append.whole.2);
            }
            self.mark_dummy_rel(rel);
            return Ok(());
        }
        self.add_paths_to_append_rel(st, rel, &live_childrels)
    }

    // -----------------------------------------------------------------------------------------
    // Append paths
    // -----------------------------------------------------------------------------------------

    /// PG `add_paths_to_append_rel`.
    pub(crate) fn add_paths_to_append_rel(&mut self, st: &PlannerState, rel: RelId, live_childrels: &[RelId]) -> Result<()> {
        let (mut subpaths, mut subpaths_valid) = (Vec::new(), true);
        let (mut startup_subpaths, mut startup_subpaths_valid) = (Vec::new(), true);
        let (mut partial_subpaths, mut partial_subpaths_valid) = (Vec::new(), true);
        let (mut pa_partial_subpaths, mut pa_nonpartial_subpaths) = (Vec::new(), Vec::new());
        let enable_parallel_append = st.ctx.options.parallel.append;
        let mut pa_subpaths_valid = enable_parallel_append && self.rels[rel].consider_parallel;
        let mut all_child_pathkeys: Vec<Vec<PathKey>> = Vec::new();
        let mut all_child_outers: Vec<Relids> = Vec::new();
        for childrel in live_childrels.iter().map(|c| &self.rels[*c]) {
            match childrel.cheapest_total_path.as_ref().filter(|p| p.required_outer.is_empty()) {
                Some(path) => accumulate_append_subpath(path, &mut subpaths, None),
                None => subpaths_valid = false,
            }
            match childrel.cheapest_startup_path.as_ref().filter(|_| self.rels[rel].consider_startup) {
                Some(startup) => {
                    let cheapest_path = if self.tuple_fraction > 0.0 { get_cheapest_fractional_path(childrel, self.tuple_fraction) } else { None };
                    accumulate_append_subpath(cheapest_path.as_ref().unwrap_or(startup), &mut startup_subpaths, None);
                }
                None => startup_subpaths_valid = false,
            }
            let cheapest_partial_path = childrel.partial_pathlist.first();
            match cheapest_partial_path {
                Some(path) => accumulate_append_subpath(path, &mut partial_subpaths, None),
                None => partial_subpaths_valid = false,
            }
            if pa_subpaths_valid {
                // A worker takes the whole of a path that is not partial, which the executor has to know how to give out.
                let nppath = get_cheapest_parallel_safe_total_inner(&childrel.pathlist).filter(|p| splits(p));
                match (cheapest_partial_path, nppath) {
                    (None, None) => pa_subpaths_valid = false,
                    (Some(partial), nppath) if nppath.as_ref().is_none_or(|np| partial.cost.total < np.cost.total) => {
                        accumulate_append_subpath(partial, &mut pa_partial_subpaths, Some(&mut pa_nonpartial_subpaths));
                    }
                    (_, Some(np)) => accumulate_append_subpath(&np, &mut pa_nonpartial_subpaths, None),
                    (Some(partial), None) => accumulate_append_subpath(partial, &mut pa_partial_subpaths, Some(&mut pa_nonpartial_subpaths)),
                }
            }
            for childpath in &childrel.pathlist {
                if !childpath.pathkeys.is_empty() && !all_child_pathkeys.iter().any(|k| compare_pathkeys(k, &childpath.pathkeys) == Comparison::Equal) {
                    all_child_pathkeys.push(childpath.pathkeys.clone());
                }
                if !childpath.required_outer.is_empty() && !all_child_outers.contains(&childpath.required_outer) {
                    all_child_outers.push(childpath.required_outer);
                }
            }
        }
        if subpaths_valid {
            let path = self.create_append_path(st, rel, subpaths, Vec::new(), Vec::new(), Relids::EMPTY, 0, false, None);
            add_path(&mut self.rels[rel], path);
        }
        if startup_subpaths_valid {
            let path = self.create_append_path(st, rel, startup_subpaths, Vec::new(), Vec::new(), Relids::EMPTY, 0, false, None);
            add_path(&mut self.rels[rel], path);
        }
        let most = st.ctx.options.parallel.workers_per_gather;
        // `pg_leftmost_one_pos32(n) + 1`.
        let for_children = u32::BITS - (live_childrels.len() as u32).leading_zeros();
        let mut partial_rows = None;
        if partial_subpaths_valid && !partial_subpaths.is_empty() {
            let mut parallel_workers = partial_subpaths.iter().map(|p| p.parallel_workers).max().unwrap_or(0);
            if enable_parallel_append {
                parallel_workers = parallel_workers.max(for_children).min(most);
            }
            let path = self.create_append_path(st, rel, Vec::new(), partial_subpaths, Vec::new(), Relids::EMPTY, parallel_workers, enable_parallel_append, None);
            partial_rows = Some(path.rows);
            add_partial_path(&mut self.rels[rel], path);
        }
        if pa_subpaths_valid && !pa_nonpartial_subpaths.is_empty() {
            let parallel_workers = pa_partial_subpaths.iter().map(|p| p.parallel_workers).max().unwrap_or(0).max(for_children).min(most);
            let path = self.create_append_path(st, rel, pa_nonpartial_subpaths, pa_partial_subpaths, Vec::new(), Relids::EMPTY, parallel_workers, true, partial_rows);
            add_partial_path(&mut self.rels[rel], path);
        }
        if subpaths_valid {
            self.generate_orderedappend_paths(st, rel, live_childrels, &all_child_pathkeys)?;
        }
        for required_outer in all_child_outers {
            let mut subpaths = Vec::with_capacity(live_childrels.len());
            let mut valid = true;
            for childrel in live_childrels {
                match self.get_cheapest_parameterized_child_path(st, *childrel, required_outer)? {
                    Some(subpath) => accumulate_append_subpath(&subpath, &mut subpaths, None),
                    None => {
                        valid = false;
                        break;
                    }
                }
            }
            if valid {
                let path = self.create_append_path(st, rel, subpaths, Vec::new(), Vec::new(), required_outer, 0, false, None);
                add_path(&mut self.rels[rel], path);
            }
        }
        if let [childrel] = live_childrels {
            for path in self.rels[*childrel].partial_pathlist.iter().skip(1).filter(|p| !p.pathkeys.is_empty()).cloned().collect::<Vec<_>>() {
                let parallel_workers = path.parallel_workers;
                let path = self.create_append_path(st, rel, Vec::new(), vec![path], Vec::new(), Relids::EMPTY, parallel_workers, true, partial_rows);
                add_partial_path(&mut self.rels[rel], path);
            }
        }
        Ok(())
    }

    /// PG `build_partition_pathkeys`: the order of the rows of partitions that are read one after the other, and whether it
    /// is only that of the first keys.
    fn build_partition_pathkeys(&mut self, st: &PlannerState, rel: RelId, backward: bool) -> Result<(Vec<PathKey>, bool)> {
        let r = &self.rels[rel];
        let Some(bounds) = r.boundinfo.clone() else { return Ok((Vec::new(), true)) };
        let exprs: Vec<Option<BoundExpr>> = r.partexprs.iter().map(|e| e.first().cloned()).collect();
        let quals: Vec<BoundExpr> = r.append.as_ref().map(|a| a.quals.clone()).unwrap_or_default();
        let member = r.member.clone();
        let mut retval: Vec<PathKey> = Vec::new();
        for (expr, collation) in exprs.into_iter().zip(bounds.collations()) {
            let Some(keyexpr) = expr else { return Ok((retval, true)) };
            let spec = SortKeySpec { expr: crate::join::sort_key(&keyexpr, collation), descending: backward, nulls_first: backward, collation, using_op: None };
            match self.p.key(st, &spec, false)? {
                Some(key) => {
                    if !self.p.is_redundant(&key, &retval) {
                        retval.push(key);
                    }
                }
                None => {
                    // `partkey_is_bool_constant_for_query`.
                    let own = match &member {
                        Some(m) => m.member.columns.apply(keyexpr)?,
                        None => keyexpr,
                    };
                    if !quals.iter().any(|q| inherit::fixes_boolean(q, &own)) {
                        return Ok((retval, true));
                    }
                }
            }
        }
        Ok((retval, false))
    }

    /// PG `generate_orderedappend_paths`.
    fn generate_orderedappend_paths(&mut self, st: &PlannerState, rel: RelId, live_childrels: &[RelId], all_child_pathkeys: &[Vec<PathKey>]) -> Result<()> {
        if all_child_pathkeys.is_empty() {
            return Ok(());
        }
        let (mut partition_pathkeys, mut partition_pathkeys_desc) = ((Vec::new(), true), (Vec::new(), true));
        let r = &self.rels[rel];
        let live: Vec<usize> = r.part_rels.iter().enumerate().filter(|(_, p)| p.is_some()).map(|(i, _)| i).collect();
        if r.is_simple() && r.part_scheme.is_some() && r.boundinfo.as_ref().is_some_and(|b| b.by_type() && b.in_order(&live)) {
            partition_pathkeys = self.build_partition_pathkeys(st, rel, false)?;
            partition_pathkeys_desc = self.build_partition_pathkeys(st, rel, true)?;
        }
        let matches = |pathkeys: &[PathKey], (keys, partial): &(Vec<PathKey>, bool)| pathkeys_contained_in(pathkeys, keys) || (!partial && pathkeys_contained_in(keys, pathkeys));
        for pathkeys in all_child_pathkeys {
            let forward = matches(pathkeys, &partition_pathkeys);
            let backward = !forward && matches(pathkeys, &partition_pathkeys_desc);
            let match_partition_order = forward || backward;
            let (mut startup_subpaths, mut total_subpaths, mut fractional_subpaths) = (Vec::new(), Vec::new(), Vec::new());
            let mut startup_neq_total = false;
            let mut children = live_childrels.to_vec();
            if backward {
                children.reverse();
            }
            for childrel in children {
                let childrel = &self.rels[childrel];
                let of = |criterion| get_cheapest_path_for_pathkeys(&childrel.pathlist, pathkeys, Relids::EMPTY, criterion, false);
                let (cheapest_startup, cheapest_total) = match (of(CostSelector::Startup), of(CostSelector::Total), &childrel.cheapest_total_path) {
                    (Some(startup), Some(total), _) => (startup, total),
                    (_, _, Some(total)) => (Rc::clone(total), Rc::clone(total)),
                    _ => return Ok(()),
                };
                let mut cheapest_fractional = None;
                if self.tuple_fraction > 0.0 {
                    let mut path_fraction = self.tuple_fraction;
                    if path_fraction >= 1.0 {
                        path_fraction /= cheapest_total.rows.max(1.0);
                    }
                    let found = get_cheapest_fractional_path_for_pathkeys(&childrel.pathlist, pathkeys, Relids::EMPTY, path_fraction);
                    cheapest_fractional = Some(found.unwrap_or_else(|| Rc::clone(&cheapest_total)));
                }
                startup_neq_total |= !Rc::ptr_eq(&cheapest_startup, &cheapest_total);
                let take = |path: &Rc<Path>, to: &mut Vec<Rc<Path>>| {
                    if match_partition_order {
                        to.push(get_singleton_append_subpath(path));
                    } else {
                        accumulate_append_subpath(path, to, None);
                    }
                };
                take(&cheapest_startup, &mut startup_subpaths);
                take(&cheapest_total, &mut total_subpaths);
                if let Some(path) = &cheapest_fractional {
                    take(path, &mut fractional_subpaths);
                }
            }
            let mut all = vec![startup_subpaths];
            if startup_neq_total {
                all.push(total_subpaths);
            }
            if !fractional_subpaths.is_empty() {
                all.push(fractional_subpaths);
            }
            for subpaths in all {
                let path = if match_partition_order {
                    self.create_append_path(st, rel, subpaths, Vec::new(), pathkeys.clone(), Relids::EMPTY, 0, false, None)
                } else {
                    self.create_merge_append_path(st, rel, subpaths, pathkeys.clone())
                };
                add_path(&mut self.rels[rel], path);
            }
        }
        Ok(())
    }

    /// PG `get_cheapest_parameterized_child_path`.
    fn get_cheapest_parameterized_child_path(&mut self, st: &PlannerState, rel: RelId, required_outer: Relids) -> Result<Option<Rc<Path>>> {
        let pathlist = self.rels[rel].pathlist.clone();
        let Some(cheapest) = get_cheapest_path_for_pathkeys(&pathlist, &[], required_outer, CostSelector::Total, false) else { return Ok(None) };
        if cheapest.required_outer == required_outer {
            return Ok(Some(cheapest));
        }
        let mut cheapest: Option<Rc<Path>> = None;
        for path in &pathlist {
            let dearer = |path: &Path, cheapest: &Option<Rc<Path>>| cheapest.as_ref().is_some_and(|c| compare_path_costs(c, path, CostSelector::Total).is_le());
            if !path.required_outer.within(required_outer) || dearer(path, &cheapest) {
                continue;
            }
            if path.required_outer == required_outer {
                cheapest = Some(Rc::clone(path));
                continue;
            }
            if let Some(path) = self.reparameterize_path(st, path, required_outer)?.filter(|p| !dearer(p, &cheapest)) {
                cheapest = Some(path);
            }
        }
        Ok(cheapest)
    }

    // -----------------------------------------------------------------------------------------
    // Sub-queries and what is read in one way only
    // -----------------------------------------------------------------------------------------

    /// A range entry that is not a table is read in one way, for each set of outer rows it depends on.
    fn set_planned_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        let required_outer = self.rels[rel].lateral_relids;
        let mut ppi_clauses = Vec::new();
        let mut node = self.p.entry(id).and_then(|e| e.node.clone());
        if !required_outer.is_empty() {
            // PG `allpaths.c:4006` (`qual_is_pushdown_safe`): do not push parameterized join quals
            // referencing outer rels into a `SetOp` (`UNION ALL`) subquery that reads tables (`join:10090`),
            // while keeping pushdown into FROM-less `Result` branches (`join:9993, 10027`).
            fn logical_reads_table(plan: &LogicalPlan) -> bool {
                match &plan.node {
                    LogicalNode::Scan(s) => !matches!(s.source, ScanSource::OneRow),
                    LogicalNode::Join(j) => logical_reads_table(&j.left) || logical_reads_table(&j.right),
                    LogicalNode::Filter(f) => logical_reads_table(&f.input),
                    LogicalNode::Project(p) => logical_reads_table(&p.input),
                    LogicalNode::SetOp(s) => logical_reads_table(&s.left) || logical_reads_table(&s.right),
                    _ => true,
                }
            }
            let is_setop = self
                .p
                .entry(id)
                .and_then(|e| e.scan())
                .is_some_and(|s| match &s.source {
                    ScanSource::Subquery(q) => {
                        let is_union = matches!(q.node, LogicalNode::SetOp(_)) || crate::append::is_append_rel(st, q);
                        is_union && logical_reads_table(q)
                    }
                    _ => false,
                });
            if !is_setop {
                let (plan, checks) = self.with_checks(st, id, required_outer)?;
                if !checks.is_empty() {
                    if let Some(prev) = node.take()
                        && let Some(filtered) = self.attach_checks_without_replan(st, id, required_outer, &checks, prev)?
                    {
                        node = Some(filtered);
                    } else {
                        let mut built = crate::planner::plan_logical(st, &plan)?;
                        simplify_never_null_gates(&self.p, &mut built);
                        node = Some(built);
                    }
                }
                ppi_clauses = checks;
            }
        }
        let Some(node) = node else { return Ok(()) };
        let r = &self.rels[rel];
        let crate::join_cost::Input { cost, again, .. } = crate::join_cost::Input::of(&node);
        if returns_nothing(&node) {
            // What is computed over the rows that are not there may still read others.
            let path = Path { cost, rescan: again, ..self.create_dummy_path(rel, required_outer) };
            let r = &mut self.rels[rel];
            r.rows = 0.0;
            r.partial_pathlist.clear();
            r.pathlist = vec![Rc::new(path)];
            return Ok(());
        }
        let ordering = self.p.known_keys(st, &node.ordering)?;
        let rows = node.est.rows.max(1.0).min(r.rows);
        let above = r.target_cost * rows;
        // PG `set_subquery_pathlist` keeps the subquery's converted pathkeys without truncating
        // by `right_merge_direction`, so an already-DESC-sorted subquery can feed a Merge Full
        // Join without an extra re-sort.
        let path = Path {
            rows,
            cost: Cost { total: cost.total + above, ..cost },
            rescan: Cost { total: again.total + above, ..again },
            disabled_nodes: crate::join::disabled(st, &node),
            pathkeys: ordering,
            parallel_safe: required_outer.is_empty() && r.consider_parallel && crate::parallel::is_node_safe(st, &node),
            required_outer,
            ppi_clauses,
            ..self.blank_path(rel, PathNode::Planned(Box::new(node)))
        };
        add_path(&mut self.rels[rel], path);
        Ok(())
    }

    /// Attach parameterized `checks` directly to an already-planned `ValuesScan` or unpushable
    /// `SubqueryScan` (e.g. a `minmax` `Result` InitPlan) so candidate replanning does not burn
    /// extra `SubPlan`/`InitPlan` numbers in `st.next_plan_num` (`subselect:3112, 3355`).
    fn attach_checks_without_replan(
        &mut self,
        st: &mut PlannerState,
        id: u32,
        required_outer: Relids,
        checks: &[usize],
        mut prev: crate::plan::PlanNode,
    ) -> Result<Option<crate::plan::PlanNode>> {
        let node_has_subplan = |n: &crate::plan::PlanNode| -> bool {
            fn walk(node: &crate::plan::PlanNode) -> bool {
                let mut exprs = Vec::new();
                crate::setrefs::collect_exprs(&node.kind, &mut exprs);
                exprs.iter().any(|e| e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_))))
                    || node.children().into_iter().any(walk)
            }
            walk(n)
        };
        let can_attach = matches!(&prev.kind, crate::plan::NodeKind::ValuesScan(_))
            || match &prev.kind {
                crate::plan::NodeKind::Project(p) if p.scan.is_some() => {
                    let mut cur = &p.input;
                    while let crate::plan::NodeKind::Project(inner) = &cur.kind && inner.shown.is_none() {
                        cur = &inner.input;
                    }
                    let is_result = matches!(&cur.kind, crate::plan::NodeKind::Result(_));
                    let sub_barrier = node_has_subplan(&p.input)
                        && (crate::join::reads_volatile(&p.input)
                            || st.subplans.iter().any(|sp| {
                                sp.volatility == pgarbor_types::catalog_data::Volatility::Volatile
                                    && {
                                        let mut found = false;
                                        fn uses(n: &crate::plan::PlanNode, id: u32, found: &mut bool) {
                                            let mut exprs = Vec::new();
                                            crate::setrefs::collect_exprs(&n.kind, &mut exprs);
                                            if exprs.iter().any(|e| e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(s) if s.plan_id == id))) {
                                                *found = true;
                                                return;
                                            }
                                            for c in n.children() {
                                                uses(c, id, found);
                                            }
                                        }
                                        uses(&p.input, sp.id, &mut found);
                                        found
                                    }
                            }));
                    is_result || sub_barrier
                }
                _ => false,
            };
        if !can_attach {
            return Ok(None);
        }
        let mut raw_quals = Vec::with_capacity(checks.len());
        for c in checks {
            raw_quals.push(self.marked(*c, id, id, required_outer)?);
        }
        let quals = crate::subplan::process_sublinks_in(st, raw_quals)?;
        let Some(predicate) = crate::qual_order::filter(st, quals.clone()) else {
            return Ok(Some(prev));
        };
        let sel = crate::cost::selectivity(&predicate)?;
        match &mut prev.kind {
            crate::plan::NodeKind::ValuesScan(v) => {
                let combined = match v.filter.take() {
                    Some(existing) => BoundExpr::and_all(vec![existing, predicate]),
                    None => predicate,
                };
                v.filter = Some(combined);
                prev.est.rows = (prev.est.rows * sel).max(1.0);
                Ok(Some(prev))
            }
            _ => {
                let (out, vars, mut est, ordering, level) = (
                    prev.out.clone(),
                    prev.vars.clone(),
                    prev.est,
                    prev.ordering.clone(),
                    prev.level,
                );
                est.rows = (est.rows * sel).max(1.0);
                let mut filtered = st.new_node(
                    crate::plan::NodeKind::Filter(Box::new(crate::plan::FilterNode {
                        input: prev,
                        predicate,
                        gate: false,
                    })),
                    out,
                );
                filtered.vars = vars;
                filtered.est = est;
                filtered.ordering = ordering;
                filtered.level = level;
                Ok(Some(filtered))
            }
        }
    }

    /// PG `set_subquery_pathlist`: the ways to read a sub-select, or the inputs of `UNION ALL`, in an order that is of use,
    /// for given outer rows, or by workers.
    fn set_subquery_pathlist(&mut self, st: &mut PlannerState, rel: RelId, id: u32) -> Result<()> {
        let Some(entry) = self.p.entry(id) else { return Ok(()) };
        if !entry.reads_all.is_empty() || self.rels[rel].is_dummy() {
            return Ok(());
        }
        let (plan, others, partial) = (entry.plan.clone(), entry.others.clone(), entry.partial.clone());
        for path in others {
            self.add_subquery_path(st, rel, path, false)?;
        }
        for path in partial {
            self.add_subquery_path(st, rel, path, true)?;
        }
        if !crate::append::is_append_rel(st, &plan) {
            return Ok(());
        }
        for order in self.useful_orders(st, rel, id) {
            let goal = Goal { order, fraction: self.tuple_fraction, ..Goal::default() };
            let found = crate::upper::paths(st, &plan, goal)?;
            for path in found.paths.into_iter().filter(|p| !p.order.is_empty()) {
                self.add_subquery_path(st, rel, path, false)?;
            }
            for path in found.partial.into_iter().filter(|p| !p.order.is_empty()) {
                self.add_subquery_path(st, rel, path, true)?;
            }
        }
        let banned = self.p.entry(id).map(|e| e.read_by).unwrap_or_default();
        let any = |_: &BoundExpr, _: pgarbor_common::Oid, _: &super::equivclass::Class| true;
        let equal = self.p.column_equalities(st, id, banned, &any);
        for required_outer in self.consider_index_join_clauses(id, &equal) {
            let (plan, ppi_clauses) = self.with_checks(st, id, required_outer)?;
            let goal = Goal { loops: Some(self.get_loop_count(st, id, required_outer)?), ..Goal::default() };
            let best = Rc::clone(crate::upper::paths(st, &plan, goal)?.cheapest()?);
            let mut node = best.build(st)?;
            simplify_never_null_gates(&self.p, &mut node);
            self.outer_first_result_gates(st, &mut node);
            if !crate::join::searches_by_outer(&node) {
                continue;
            }
            let rows = best.rows.max(1.0).min(self.rels[rel].rows);
            let cost = Cost { total: best.cost.total + self.rels[rel].target_cost * rows, ..best.cost };
            let parallel_safe = self.rels[rel].consider_parallel && crate::parallel::is_node_safe(st, &node);
            let path = Path { rows, cost, rescan: cost, disabled_nodes: best.disabled, required_outer, ppi_clauses, parallel_safe, ..self.blank_path(rel, PathNode::Planned(Box::new(node))) };
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    /// PG `create_subqueryscan_path`.
    fn add_subquery_path(&mut self, st: &PlannerState, rel: RelId, upper: Rc<crate::paths::Path>, partial: bool) -> Result<()> {
        let ordering = self.p.known_keys(st, &upper.order)?;
        let r = &self.rels[rel];
        let pathkeys = self.truncate_useless_pathkeys(r, &ordering);
        if pathkeys.is_empty() && !partial {
            return Ok(());
        }
        let rows = if partial { upper.rows } else { r.rows };
        let cost = Cost { total: upper.cost.total + r.target_cost * rows, ..upper.cost };
        let (parallel_workers, parallel_safe) = (if partial { upper.workers } else { 0 }, r.consider_parallel && upper.safe);
        let disabled_nodes = upper.disabled;
        let path = Path { rows, cost, rescan: cost, disabled_nodes, pathkeys, parallel_workers, parallel_safe, ..self.blank_path(rel, PathNode::Subquery(upper)) };
        if partial {
            add_partial_path(&mut self.rels[rel], path);
        } else {
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    /// The orders of entry `id` that something above it could use: that of the result, and those of join keys.
    fn useful_orders(&mut self, st: &PlannerState, rel: RelId, id: u32) -> Vec<Vec<SortKeySpec>> {
        let own = Relids::one(id);
        let mut out: Vec<Vec<SortKeySpec>> = Vec::new();
        let wanted: Vec<PathKey> = self.query_pathkeys.clone();
        let whole: Vec<SortKeySpec> = wanted.iter().map_while(|k| self.p.sort_key(st, k, own).ok()).collect();
        if !whole.is_empty() {
            out.push(whole);
        }
        let mut keys: Vec<PathKey> = Vec::new();
        for (class, c) in self.p.classes.each() {
            if c.members.iter().any(|m| m.relids == own) {
                keys.push(PathKey { class, family: c.families.first().copied().unwrap_or_default(), descending: false, nulls_first: false });
            }
        }
        for key in keys {
            if self.truncate_useless_pathkeys(&self.rels[rel], std::slice::from_ref(&key)).is_empty() {
                continue;
            }
            if let Ok(spec) = self.p.sort_key(st, &key, own) {
                if !out.iter().any(|o| o.first() == Some(&spec)) {
                    out.push(vec![spec]);
                }
            }
        }
        out
    }

    // -----------------------------------------------------------------------------------------
    // Gather
    // -----------------------------------------------------------------------------------------

    /// PG `generate_gather_paths`.
    pub(crate) fn generate_gather_paths(&mut self, st: &PlannerState, rel: RelId, override_rows: bool) {
        let partial_pathlist = self.rels[rel].partial_pathlist.clone();
        let Some(cheapest_partial_path) = partial_pathlist.first() else { return };
        let rows = |p: &Path| override_rows.then(|| compute_gather_rows(st, p.rows, p.parallel_workers));
        let path = self.create_gather_path(st, rel, cheapest_partial_path, rows(cheapest_partial_path));
        add_path(&mut self.rels[rel], path);
        for subpath in partial_pathlist.iter().filter(|p| !p.pathkeys.is_empty()) {
            let path = self.create_gather_merge_path(st, rel, subpath, rows(subpath));
            add_path(&mut self.rels[rel], path);
        }
    }

    /// PG `get_useful_pathkeys_for_relation`: the first keys of the order that is wanted that the rows of `rel` can be sorted
    /// by already, in a worker.
    fn get_useful_pathkeys_for_relation(&mut self, st: &PlannerState, rel: RelId) -> Vec<PathKey> {
        let relids = self.rels[rel].relids;
        let mut out = Vec::new();
        for pathkey in self.query_pathkeys.clone() {
            // `relation_can_be_sorted_early`.
            match self.p.sort_key(st, &pathkey, relids) {
                Ok(spec) if crate::parallel::is_parallel_safe(st, &spec.expr) && !crate::pushdown::is_volatile(&spec.expr) => out.push(pathkey),
                _ => break,
            }
        }
        out
    }

    /// PG `generate_useful_gather_paths`.
    pub(crate) fn generate_useful_gather_paths(&mut self, st: &PlannerState, rel: RelId, override_rows: bool) -> Result<()> {
        if self.rels[rel].partial_pathlist.is_empty() {
            return Ok(());
        }
        self.generate_gather_paths(st, rel, override_rows);
        let useful_pathkeys = self.get_useful_pathkeys_for_relation(st, rel);
        if useful_pathkeys.is_empty() {
            return Ok(());
        }
        let enable_incremental_sort = st.ctx.options.enable_incremental_sort;
        for (i, subpath) in self.rels[rel].partial_pathlist.clone().iter().enumerate() {
            let (is_sorted, presorted_keys) = pathkeys_count_contained_in(&useful_pathkeys, &subpath.pathkeys);
            if is_sorted || (i > 0 && (presorted_keys == 0 || !enable_incremental_sort)) {
                continue;
            }
            let subpath = Rc::new(if presorted_keys == 0 || !enable_incremental_sort {
                self.create_sort_path(st, subpath, useful_pathkeys.clone(), -1.0)
            } else {
                self.create_incremental_sort_path(st, subpath, useful_pathkeys.clone(), presorted_keys, -1.0)?
            });
            let rows = override_rows.then(|| compute_gather_rows(st, subpath.rows, subpath.parallel_workers));
            let path = self.create_gather_merge_path(st, rel, &subpath, rows);
            add_path(&mut self.rels[rel], path);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // The order of joins
    // -----------------------------------------------------------------------------------------

    /// PG `make_rel_from_joinlist`.
    pub(crate) fn make_rel_from_joinlist(&mut self, st: &mut PlannerState, joinlist: &[Group]) -> Result<RelId> {
        pgarbor_common::stack::check()?;
        let mut initial_rels = Vec::with_capacity(joinlist.len());
        for jlnode in joinlist {
            initial_rels.push(match jlnode {
                Group::Entry(id) => self.find_join_rel(Relids::one(*id)).ok_or_else(|| PgError::internal("a range entry has no paths"))?,
                Group::Of(sublist) => self.make_rel_from_joinlist(st, sublist)?,
            });
        }
        self.initial_rels.clone_from(&initial_rels);
        match initial_rels.as_slice() {
            [] => Err(PgError::internal("nothing to join")),
            [one] => Ok(*one),
            _ if initial_rels.len() >= st.ctx.options.geqo_threshold.max(2) => {
                let top = self.all_base_rels();
                self.join_greedily(st, initial_rels, top)
            }
            _ => self.standard_join_search(st, initial_rels),
        }
    }

    fn all_base_rels(&self) -> Relids {
        self.p.base
    }

    /// What is done with a rel once all joins that make it are looked at.
    pub(crate) fn finish_join_rel(&mut self, st: &mut PlannerState, rel: RelId, top: Relids) -> Result<()> {
        self.generate_partitionwise_join_paths(st, rel)?;
        if self.rels[rel].relids.and(self.p.base) != top {
            self.generate_useful_gather_paths(st, rel, false)?;
        }
        set_cheapest(&mut self.rels[rel]);
        Ok(())
    }

    /// PG `standard_join_search`.
    fn standard_join_search(&mut self, st: &mut PlannerState, initial_rels: Vec<RelId>) -> Result<RelId> {
        let levels_needed = initial_rels.len();
        let outer_levels = std::mem::take(&mut self.join_rel_level);
        self.join_rel_level = vec![Vec::new(); levels_needed + 1];
        self.join_rel_level[1] = initial_rels;
        let top = self.all_base_rels();
        for lev in 2..=levels_needed {
            self.join_search_one_level(st, lev)?;
            for rel in self.join_rel_level[lev].clone() {
                self.finish_join_rel(st, rel, top)?;
            }
        }
        let found = self.join_rel_level[levels_needed].first().copied();
        self.join_rel_level = outer_levels;
        found.ok_or_else(|| PgError::internal(format!("failed to build any {levels_needed}-way joins")))
    }

    /// PG `generate_partitionwise_join_paths`.
    pub(crate) fn generate_partitionwise_join_paths(&mut self, st: &mut PlannerState, rel: RelId) -> Result<()> {
        if !self.rels[rel].is_join() || !self.rels[rel].is_partitioned() {
            return Ok(());
        }
        pgarbor_common::stack::check()?;
        let mut live_children = Vec::new();
        for child_rel in self.rels[rel].part_rels.clone().into_iter().flatten() {
            let before = self.enter(child_rel);
            let done = self.generate_partitionwise_join_paths(st, child_rel);
            self.leave(before);
            done?;
            if self.rels[child_rel].pathlist.is_empty() {
                self.rels[rel].nparts = Some(0);
                return Ok(());
            }
            set_cheapest(&mut self.rels[child_rel]);
            if !self.rels[child_rel].is_dummy() {
                live_children.push(child_rel);
            }
        }
        if live_children.is_empty() {
            self.mark_dummy_rel(rel);
            return Ok(());
        }
        self.add_paths_to_append_rel(st, rel, &live_children)
    }

    /// The cost and the rows of a path that `workers` share, of which `cpu` is what each has a share of.
    pub(crate) fn share_among(&self, st: &PlannerState, rel: RelId, cost: Cost, cpu: f64, workers: u32) -> (Cost, f64) {
        let r = &self.rels[rel];
        let divisor = get_parallel_divisor(st, workers);
        let total = cost.total - cpu + (cpu + r.target_cost * r.rows) / divisor;
        (Cost { startup: cost.startup, total }, clamp_rows(r.rows / divisor))
    }

    /// How many workers a scan of `rel` that reads so many pages is worth.
    pub(crate) fn workers_for(&self, st: &PlannerState, rel: RelId, heap_pages: Option<f64>, index_pages: Option<f64>) -> u32 {
        compute_parallel_worker(st, &self.rels[rel], heap_pages, index_pages, st.ctx.options.parallel.workers_per_gather)
    }
    /// Order `const = outer_param` as `outer_param = const` on `Result::one_time_filter` nodes inside
    /// parameterized append subqueries (matching PG `equivclass.c:generate_join_implied_equalities`
    /// placing the outer member on the left when no index scan commutes it; `join:4728`).
    fn outer_first_result_gates(&mut self, st: &PlannerState, node: &mut crate::plan::PlanNode) {
        match &mut node.kind {
            crate::plan::NodeKind::Result(r) => {
                if let Some(filter) = &mut r.one_time_filter
                    && let ExprKind::Op(op) = &mut filter.kind
                    && op.args.len() == 2
                    && matches!(op.args[0].kind, ExprKind::Const(_))
                    && matches!(&op.args[1].kind, ExprKind::Column(c) if c.levels_up > 0)
                    && self.p.ops.facts(st, op.op.op).is_some_and(|f| f.commutator == op.op.op)
                {
                    op.args.swap(0, 1);
                }
            }
            _ => {
                for child in node.children_mut() {
                    self.outer_first_result_gates(st, child);
                }
            }
        }
    }
}

/// PG `get_cheapest_fractional_path`.
pub(crate) fn get_cheapest_fractional_path(rel: &RelOptInfo, tuple_fraction: f64) -> Option<Rc<Path>> {
    let mut best_path = rel.cheapest_total_path.as_ref()?;
    if tuple_fraction <= 0.0 {
        return Some(Rc::clone(best_path));
    }
    let tuple_fraction = if tuple_fraction >= 1.0 && best_path.rows > 0.0 { tuple_fraction / best_path.rows } else { tuple_fraction };
    for path in rel.pathlist.iter().filter(|p| p.required_outer.is_empty()) {
        if !Rc::ptr_eq(path, best_path) && compare_fractional_path_costs(best_path, path, tuple_fraction).is_gt() {
            best_path = path;
        }
    }
    Some(Rc::clone(best_path))
}

/// PG `accumulate_append_subpath`.
fn accumulate_append_subpath(path: &Rc<Path>, subpaths: &mut Vec<Rc<Path>>, special_subpaths: Option<&mut Vec<Rc<Path>>>) {
    match &path.node {
        PathNode::Append(apath) if !path.parallel_aware || apath.first_partial_path == 0 => {
            subpaths.extend(apath.subpaths.iter().cloned());
            return;
        }
        PathNode::Append(apath) => {
            if let Some(special) = special_subpaths {
                subpaths.extend(apath.subpaths[apath.first_partial_path..].iter().cloned());
                special.extend(apath.subpaths[..apath.first_partial_path].iter().cloned());
                return;
            }
        }
        PathNode::MergeAppend(mpath) => {
            subpaths.extend(mpath.subpaths.iter().cloned());
            return;
        }
        _ => {}
    }
    subpaths.push(Rc::clone(path));
}

/// PG `get_singleton_append_subpath`.
fn get_singleton_append_subpath(path: &Rc<Path>) -> Rc<Path> {
    match &path.node {
        PathNode::Append(super::pathnodes::AppendPath { subpaths, .. }) | PathNode::MergeAppend(super::pathnodes::MergeAppendPath { subpaths, .. }) => match subpaths.as_slice() {
            [only] => Rc::clone(only),
            _ => Rc::clone(path),
        },
        _ => Rc::clone(path),
    }
}

/// Whether the executor can give the whole of `path` to one of several workers ([`crate::plan::GatherNode::serial`]).
fn splits(path: &Path) -> bool {
    use super::pathnodes::JoinType;
    use crate::index::Pick;
    match &path.node {
        PathNode::Scan(s) => matches!(s.pick, Pick::Seq | Pick::Index(..)),
        PathNode::Sort(s) | PathNode::IncrementalSort(s) => splits(&s.subpath),
        PathNode::Append(a) => a.subpaths.iter().all(|p| splits(p)),
        PathNode::NestLoop(_) | PathNode::MergeJoin(_) | PathNode::HashJoin(_) => {
            path.join().is_some_and(|j| matches!(j.jointype, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&j.outer))
        }
        _ => false,
    }
}

/// PG `limit_needed`, for the query of a range entry.
fn needs_limit(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Limit(_) => true,
        LogicalNode::Project(p) => needs_limit(&p.input),
        LogicalNode::Filter(f) => needs_limit(&f.input),
        _ => false,
    }
}

/// Strip redundant `col IS NOT NULL` conjuncts from `Result::one_time_filter` inside
/// pushed-down `UNION ALL` branches when the referenced outer column is provably non-null
/// and not nulled by an enclosing outer join (matching PG `join:5076`).
pub(super) fn simplify_never_null_gates(p: &super::initsplan::Problem, node: &mut crate::plan::PlanNode) {
    let strip = |filter: BoundExpr| -> Option<BoundExpr> {
        let mut kept = Vec::new();
        for conj in crate::simplify::split_conjuncts(filter) {
            let redundant = matches!(
                &conj.kind,
                ExprKind::NullTest(nt)
                    if !nt.is_null
                        && !nt.row_semantics
                        && matches!(&nt.arg.kind, ExprKind::Column(c) if (c.levels_up == crate::join::MARK_LEVEL || c.levels_up == 0 || c.levels_up == 1 || c.levels_up == 2)
                            && p.entry(super::relids::NullSets::entry(c.rt_index)).is_some_and(|e| e.nulled_by.is_empty())
                            && p.never_null(&BoundExpr::new(
                                ExprKind::Column(pgarbor_sql::ir::ColumnRef { levels_up: 0, ..*c }),
                                nt.arg.ty,
                            )))
            );
            if !redundant {
                kept.push(conj);
            }
        }
        match kept.len() {
            0 => None,
            1 => kept.pop(),
            _ => Some(BoundExpr::and_all(kept)),
        }
    };
    match &mut node.kind {
        crate::plan::NodeKind::Result(r) => {
            if let Some(filter) = r.one_time_filter.take() {
                r.one_time_filter = strip(filter);
            }
        }
        crate::plan::NodeKind::Filter(f) if f.gate => {
            let pred = std::mem::replace(&mut f.predicate, BoundExpr::bool_const(true));
            simplify_never_null_gates(p, &mut f.input);
            match strip(pred) {
                Some(remaining) => f.predicate = remaining,
                None => {
                    let placeholder = crate::plan::PlanNode::new(crate::plan::NodeKind::BitmapOr(Vec::new()), Vec::new());
                    let inner = std::mem::replace(&mut f.input, placeholder);
                    *node = inner;
                }
            }
        }
        crate::plan::NodeKind::Append(a) => {
            for child in &mut a.children {
                simplify_never_null_gates(p, child);
            }
        }
        crate::plan::NodeKind::Project(pr) => simplify_never_null_gates(p, &mut pr.input),
        _ => {}
    }
}

/// PG `is_dummy_rel`: a `Result` that never runs, also with set-returning functions computed over it.
pub(crate) fn returns_nothing(node: &PlanNode) -> bool {
    use crate::plan::NodeKind;
    match &node.kind {
        NodeKind::Result(r) => r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const),
        NodeKind::ProjectSet(p) => returns_nothing(&p.input),
        NodeKind::Project(p) => returns_nothing(&p.input),
        _ => false,
    }
}

/// The conditions that `e` consists of.
pub(crate) fn conjuncts(e: &BoundExpr) -> Vec<&BoundExpr> {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => b.args.iter().flat_map(conjuncts).collect(),
        _ => vec![e],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::optimizer::initsplan::Problem;
    use crate::optimizer::pathnodes::ScanPath;
    use crate::optimizer::pathnodes::Scanned;
    use crate::index::Pick;
    use crate::logical::LogicalPlan;
    use pgarbor_sql::ir::BoundExpr;

    fn test_root(env: &pgarbor_catalog::env::CatalogEnv, opts: PlanOptions) -> (PlannerInfo, Rc<LogicalPlan>) {
        let lp = Rc::new(LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: Vec::new(),
            level: 0,
        });
        let p = Problem {
            level: 0,
            entries: Vec::new(),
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
        let mut root = PlannerInfo::new(p, Rc::clone(&lp), &Goal::default());
        root.parallel_mode_ok = true;
        let _ = (env, opts);
        (root, lp)
    }

    #[test]
    fn mixed_partial_and_nonpartial_append_builds_parallel_append() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut opts = PlanOptions::default();
        opts.parallel.workers_per_gather = 4;
        opts.parallel.setup_cost = 0.0;
        opts.parallel.tuple_cost = 0.0;
        opts.parallel.min_table_scan_pages = 0.0;
        opts.parallel.append = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts.clone(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let (mut root, lp) = test_root(&env, opts);
        let mut parent = RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 50.0, 20.0);
        parent.consider_parallel = true;
        let parent_id = root.add_rel(parent);
        let mut children = Vec::new();
        // Mirror a_star..f_star where c_star and d_star have parallel_workers = 0.
        for (idx, (rows, workers)) in [(3.0, Some(1)), (4.0, Some(1)), (4.0, None), (16.0, None), (7.0, Some(1)), (16.0, Some(1))].into_iter().enumerate() {
            let mut child = RelOptInfo::new(RelOptKind::OtherMemberRel, Relids::one(1), rows, 20.0);
            child.consider_parallel = true;
            child.rel_parallel_workers = Some(workers.unwrap_or(0));
            let cid = root.add_rel(child);
            let seq_cost = Cost { startup: 0.0, total: 1.0 + rows * 0.01 };
            let seq = Path {
                rows,
                cost: seq_cost,
                rescan: seq_cost,
                parallel_safe: true,
                parallel_workers: 0,
                parallel_aware: false,
                ..root.blank_path(cid, PathNode::Scan(ScanPath { of: Scanned::Table(Rc::clone(&lp)), names: Rc::new(Vec::new()), loops: None, pick: Pick::Seq, searches: false }))
            };
            add_path(&mut root.rels[cid], seq);
            if let Some(w) = workers {
                let p_cost = Cost { startup: 0.0, total: 1.0 + rows * 0.01 / 1.7 };
                let pseq = Path {
                    rows: rows / 1.7,
                    cost: p_cost,
                    rescan: p_cost,
                    parallel_safe: true,
                    parallel_workers: w,
                    parallel_aware: true,
                    ..root.blank_path(cid, PathNode::Scan(ScanPath { of: Scanned::Table(Rc::clone(&lp)), names: Rc::new(Vec::new()), loops: None, pick: Pick::Seq, searches: false }))
                };
                add_partial_path(&mut root.rels[cid], pseq);
            }
            set_cheapest(&mut root.rels[cid]);
            children.push(cid);
            let _ = (idx, BoundExpr::bool_const(true));
        }
        root.add_paths_to_append_rel(&st, parent_id, &children)?;
        assert_eq!(root.rels[parent_id].partial_pathlist.len(), 1);
        let pa = &root.rels[parent_id].partial_pathlist[0];
        assert!(pa.parallel_aware);
        assert_eq!(pa.parallel_workers, 3);
        let PathNode::Append(ap) = &pa.node else { panic!("expected Append") };
        assert_eq!(ap.first_partial_path, 2);
        assert_eq!(ap.subpaths.len(), 6);
        let serial = root.rels[parent_id].pathlist.first().unwrap();
        assert!(pa.cost.total < serial.cost.total, "pa={} serial={}", pa.cost.total, serial.cost.total);
        Ok(())
    }

    #[test]
    fn set_planned_pathlist_disables_parallel_safe_when_lateral() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let opts = PlanOptions::default();
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts.clone(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let (mut root, lp) = test_root(&env, opts);
        let node = crate::plan::PlanNode::new(
            crate::plan::NodeKind::Result(crate::plan::ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            Vec::new(),
        );
        root.p.entries.push(None);
        root.p.entries.push(Some(super::super::initsplan::Entry {
            plan: (*lp).clone(),
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1.0,
            node: Some(node),
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        }));
        // Non-lateral planned node remains parallel-safe.
        let mut non_lat = RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 1.0, 4.0);
        non_lat.consider_parallel = true;
        let non_lat_id = root.add_rel(non_lat);
        root.set_planned_pathlist(&mut st, non_lat_id, 1)?;
        assert_eq!(root.rels[non_lat_id].pathlist.len(), 1);
        assert!(root.rels[non_lat_id].pathlist[0].parallel_safe);

        // Lateral planned node depends on outer PARAM_EXEC values and must not be marked parallel-safe.
        let mut lat = RelOptInfo::new(RelOptKind::BaseRel, Relids::one(1), 1.0, 4.0);
        lat.consider_parallel = true;
        lat.lateral_relids = Relids::one(2);
        let lat_id = root.add_rel(lat);
        root.set_planned_pathlist(&mut st, lat_id, 1)?;
        assert_eq!(root.rels[lat_id].pathlist.len(), 1);
        assert!(!root.rels[lat_id].pathlist[0].parallel_safe);
        Ok(())
    }

    #[test]
    fn warm_pre_pathlist_ec_clauses_orders_self_join_and_partial_index() -> Result<()> {
        use crate::logical::LogicalScan;
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, IndexKeySpec, IndexSpec};
        use pgarbor_catalog::model::index::IndexMethod;
        use pgarbor_catalog::model::relation::{Persistence, RelKind};
        use pgarbor_catalog::model::StoredExpr;
        use pgarbor_catalog::testing;
        use pgarbor_common::Oid;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        let mk_tbl = |name: &str, cols: &[&str]| CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: cols.iter().map(|c| ColumnSpec::new(*c, TypeId::INT4)).collect(),
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (mut sj_oid, mut pj_oid, mut pj_other_oid) = (0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            sj_oid = t.create_table(&mk_tbl("sj_warm", &["a", "b"]))?.expect("sj").table;
            pj_oid = t.create_table(&mk_tbl("pj_warm", &["id"]))?.expect("pj").table;
            pj_other_oid = t.create_table(&mk_tbl("pj_other", &["id"]))?.expect("pj_other").table;
            t.create_index(&IndexSpec {
                table: pj_oid,
                name: Some("pj_warm_id_idx".to_string()),
                method: IndexMethod::Btree,
                user_am: 0,
                unique: true,
                keys: vec![IndexKeySpec {
                    column: Some("id".to_string()),
                    expr: None,
                    expr_func_name: None,
                    expr_type: None,
                    opclass: None,
                    opclass_options: Vec::new(),
                    collation: None,
                    expr_collation: 0,
                    descending: false,
                    sort_written: false,
                    nulls_first: None,
                }],
                include: Vec::new(),
                predicate: Some(StoredExpr::new("(id IS NOT NULL)")),
                options: Vec::new(),
                nulls_not_distinct: false,
                if_not_exists: false,
                concurrently: false,
                only: false,
                tablespace: None,
            })?;
            Ok(())
        })?;
        let mk_entry = |rt: u32, oid: Oid, name: &str, ncols: u32| {
            let table = crate::plan::TableRef {
                oid,
                schema: "public".to_string(),
                name: name.to_string(),
                alias: name.to_string(),
                ncols,
                col_types: vec![TypeId::INT4; ncols as usize],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            };
            let plan = LogicalPlan {
                node: LogicalNode::Scan(Box::new(LogicalScan {
                    rt_index: rt,
                    source: ScanSource::Table { table, is_virtual: false },
                    quals: Vec::new(),
                    policies: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    reads: None,
                })),
                vars: Vec::new(),
                out: Vec::new(),
                rels: vec![rt],
                level: 0,
            };
            Some(super::super::initsplan::Entry {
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
        let mut opts = PlanOptions::default();
        opts.enable_self_join_elimination = true;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts.clone(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let (mut root, _) = test_root(&env, opts);
        let base = Relids::one(1).with(2).with(3).with(4);
        root.p.base = base;
        root.p.domains = vec![base];
        root.p.entries = vec![
            None,
            mk_entry(1, sj_oid, "sj_warm", 2),
            mk_entry(2, sj_oid, "sj_warm", 2),
            mk_entry(3, pj_oid, "pj_warm", 1),
            mk_entry(4, pj_other_oid, "pj_other", 1),
        ];
        let col = |rt: u32, att: i16| BoundExpr::column(0, rt, att, TypeId::INT4);
        let eq = |l: BoundExpr, r: BoundExpr| -> Result<BoundExpr> {
            super::super::equivclass::operation(&env, 96, 0, l, r)
                .ok_or_else(|| pgarbor_common::PgError::internal("missing int4 ="))
        };
        // Seed reversed source equalities: (a2.a = b1.b) and (pj.id = pj_other.id).
        let c_sj = root.p.condition(&st, eq(col(2, 1), col(1, 2))?, Relids::one(1).with(2));
        let c_pj = root.p.condition(&st, eq(col(3, 1), col(4, 1))?, Relids::one(3).with(4));
        assert!(root.p.equate(&st, c_sj, 0)?.is_none());
        assert!(root.p.equate(&st, c_pj, 0)?.is_none());
        let initial_len = root.p.clauses.len();

        root.warm_pre_pathlist_ec_clauses(&st);
        let derived: Vec<_> = root.p.clauses[initial_len..].iter().filter_map(|c| c.operands()).collect();
        assert_eq!(derived.len(), 2, "derived={derived:?}");
        assert!(derived.contains(&(&col(1, 2), &col(2, 1))), "expected (b1.b = a2.a), got {derived:?}");
        assert!(derived.contains(&(&col(4, 1), &col(3, 1))), "expected (pj_other.id = pj.id), got {derived:?}");

        // When the same-table pair sits on opposite sides of an outer join, it is skipped.
        let (mut oj_root, _) = test_root(&env, PlanOptions { enable_self_join_elimination: true, ..PlanOptions::default() });
        oj_root.p.base = Relids::one(1).with(2);
        oj_root.p.domains = vec![Relids::one(1).with(2)];
        oj_root.p.entries = vec![None, mk_entry(1, sj_oid, "sj_warm", 2), mk_entry(2, sj_oid, "sj_warm", 2)];
        oj_root.p.specials.push(super::super::initsplan::Special {
            kind: super::super::initsplan::Kind::Left,
            id: 5,
            min_left: Relids::one(1),
            read_left: Relids::one(1),
            min_right: Relids::one(2),
            left: Relids::one(1),
            right: Relids::one(2),
            above_left: Relids::EMPTY,
            above_right: Relids::EMPTY,
            below_left: Relids::EMPTY,
            below_right: Relids::EMPTY,
            strict: true,
            unique: None,
        });
        let c_oj = oj_root.p.condition(&st, eq(col(2, 1), col(1, 2))?, Relids::one(1).with(2));
        assert!(oj_root.p.equate(&st, c_oj, 0)?.is_none());
        let oj_initial = oj_root.p.clauses.len();
        oj_root.warm_pre_pathlist_ec_clauses(&st);
        assert_eq!(oj_root.p.clauses.len(), oj_initial);
        Ok(())
    }
}
