//! Ported from PostgreSQL's `src/backend/optimizer/path/allpaths.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! The ways to read each range entry, those to read the members of an append relation as one, and the search for the best
//! order of joins.
use std::collections::BTreeMap;
use std::rc::Rc;

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use super::initsplan::Kind;
use super::pathkeys::{get_cheapest_fractional_path_for_pathkeys, get_cheapest_parallel_safe_total_inner, get_cheapest_path_for_pathkeys, pathkeys_contained_in};
use super::pathnode::{add_partial_path, add_path, compare_path_costs, compare_pathkeys, set_cheapest, Comparison, CostSelector};
use super::pathnodes::{AppendInfo, ChildRel, MemberRel, Path, PathKey, PlannerInfo, RelId, RelOptInfo, RelOptKind};
use super::relids::Relids;
use crate::context::PlannerState;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, ScanSource};
use crate::plan::SortKeySpec;
use crate::relstats::{clamp_rows, RelEstimate};

#[path = "allpaths_join.rs"]
mod allpaths_join;

use self::allpaths_join::{accumulate_append_subpath, get_singleton_append_subpath, needs_limit, splits};
pub(super) use self::allpaths_join::simplify_never_null_gates;
pub(crate) use self::allpaths_join::{conjuncts, get_cheapest_fractional_path};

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
            let mut rel = RelOptInfo::new(RelOptKind::Base, relids, entry.rows, self.p.width(st, relids));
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
            let mut child = RelOptInfo::new(RelOptKind::OtherMember, relids, 0.0, 0.0);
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
                if let Some(c) = &mut self.rels[child].child
                    && let Some(entry) = Rc::make_mut(c).members.get_mut(&id) {
                        entry.1 = rows;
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
            let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths, ..Default::default() });
            add_path(&mut self.rels[rel], path);
        }
        if startup_subpaths_valid {
            let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths: startup_subpaths, ..Default::default() });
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
            let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { partial_subpaths, parallel_workers, parallel_aware: enable_parallel_append, ..Default::default() });
            partial_rows = Some(path.rows);
            add_partial_path(&mut self.rels[rel], path);
        }
        if pa_subpaths_valid && !pa_nonpartial_subpaths.is_empty() {
            let parallel_workers = pa_partial_subpaths.iter().map(|p| p.parallel_workers).max().unwrap_or(0).max(for_children).min(most);
            let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths: pa_nonpartial_subpaths, partial_subpaths: pa_partial_subpaths, parallel_workers, parallel_aware: true, rows: partial_rows, ..Default::default() });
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
                let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths, required_outer, ..Default::default() });
                add_path(&mut self.rels[rel], path);
            }
        }
        if let [childrel] = live_childrels {
            for path in self.rels[*childrel].partial_pathlist.iter().skip(1).filter(|p| !p.pathkeys.is_empty()).cloned().collect::<Vec<_>>() {
                let parallel_workers = path.parallel_workers;
                let path = self.create_append_path(st, rel, super::pathnode::AppendPathSpec { partial_subpaths: vec![path], parallel_workers, parallel_aware: true, rows: partial_rows, ..Default::default() });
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
                    self.create_append_path(st, rel, super::pathnode::AppendPathSpec { subpaths, pathkeys: pathkeys.clone(), ..Default::default() })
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
}

#[cfg(test)]
#[path = "allpaths_tests.rs"]
mod tests;
