//! Join-index path generation, parameterized path info, and loop count estimation for [`PlannerInfo`].
//! Split from `indxpath.rs`.
use super::*;

impl PlannerInfo {
    /// The conditions with the outer rows of `required_outer` that entry `id` can check (PG `get_baserel_parampathinfo`).
    pub(crate) fn get_baserel_parampathinfo(&mut self, st: &PlannerState, id: u32, required_outer: Relids) -> Vec<usize> {
        self.get_baserel_parampathinfo_for(st, None, id, required_outer)
    }

    pub(super) fn get_baserel_parampathinfo_for(&mut self, st: &PlannerState, child: Option<RelId>, id: u32, required_outer: Relids) -> Vec<usize> {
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
    pub(super) fn redundant_with_ec_const(&self, c: usize, id: u32, own: Relids) -> bool {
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
            if let ExprKind::Column(c) = &mut e.kind
                && c.levels_up == 0 && c.rt_index != id {
                    c.levels_up = MARK_LEVEL;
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
    pub(super) fn generate_implied_equalities_for_columns(&mut self, st: &mut PlannerState, rel: RelId, id: u32, table: &TableRef, banned: Relids) -> Result<Vec<usize>> {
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
                        (_, None, Some(idx_expr)) => strip_relabel(e) == strip_relabel(index::strip_collate(idx_expr)),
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
    pub(super) fn get_join_index_paths(&mut self, st: &mut PlannerState, rel: RelId, id: u32, names: &Rc<Vec<SortKeySpec>>, required_outer: Relids) -> Result<()> {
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
            if matches!(choice.pick, Pick::Index(..)) && !checks.is_empty() && used.iter().any(|u| *u)
                && let Some(idx_of) = self.scanned_for_index(rel, id, &checks, &choice.by)? {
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
            self.create_scan_paths(st, rel, &reading, choice, searches)?;
        }
        Ok(())
    }

    /// Whether `clause` reads a column of a unique-ified semijoin RHS that `create_unique_plan`'s
    /// `HashAggregate` omits from its targetlist (`by.exprs`, `by.same`, and same-EC RHS expressions
    /// that `make_unique_path` adds to `by.same`).
    pub(super) fn reads_dropped_semijoin_col(&self, id: u32, clause: usize, required_outer: Relids) -> bool {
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
                    let rt = super::super::relids::NullSets::entry(c.rt_index);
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
}
