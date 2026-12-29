//! Ported from PostgreSQL's `src/backend/optimizer/path/clausesel.c` and the size estimates of joins in `costsize.c` under
//! the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! How many rows conditions leave.
use crate::pushdown::is_volatile;
use pgarbor_catalog::model::ConstraintKind;
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::{Datum, TypeEnv};

use super::initsplan::{Kind, Problem, Special};
use super::relids::{NullSets, Relids};
use crate::context::PlannerState;
use crate::cost;
use crate::join_size::{equal, values_of_scan, Values};
use crate::logical::ScanSource;
use crate::relstats::{clamp_rows, RelEstimate};

/// The two sides that a condition compares, for the share of the left rows that find a partner.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Partners {
    pub right: Relids,
    pub right_rows: f64,
}

impl Problem {
    /// What is known of the values of `e`, which the rows of `rows` joined rows have.
    pub fn values<'a>(&self, st: &PlannerState<'a>, e: &BoundExpr, rows: f64) -> Result<Values<'a>> {
        let bare = strip_relabel(e);
        if let ExprKind::Column(c) = &bare.kind {
            let entry = NullSets::entry(c.rt_index);
            if let Some(scan) = self.scan_of(entry).filter(|_| c.levels_up == 0) {
                if self.view.is_none() || scan.rt_index == entry {
                    return values_of_scan(st, self.level, scan, c.attnum);
                }
                // The column of the member.
                if let ExprKind::Column(own) = &strip_relabel(&self.in_view(bare)?).kind {
                    return values_of_scan(st, self.level, scan, own.attnum);
                }
            }
            return Ok(Values { column: None, tuples: rows, rows, unique: false });
        }
        // PG `examine_variable`: consult expression-index `pg_statistic` when all columns belong to one scan.
        let mut found = Vec::new();
        e.collect_columns(0, &mut found);
        if let Some(entry) = found
            .first()
            .map(|c| NullSets::entry(c.rt_index))
            .filter(|entry| found.iter().all(|c| NullSets::entry(c.rt_index) == *entry))
            && let Some(scan) = self.scan_of(entry) {
                let table = match &scan.source {
                    ScanSource::Table { table, is_virtual }
                        if !is_virtual || crate::system_index::is_indexed_catalog(table.oid) =>
                    {
                        Some(table)
                    }
                    ScanSource::Sample { table, .. } => Some(table),
                    _ => None,
                };
                if let Some(table) = table {
                    let rel = if st.is_inherit_scan(self.level, scan.rt_index) {
                        match RelEstimate::of_tree(st, table.oid)? {
                            Some(rel) => Some(rel),
                            None => RelEstimate::of(st, table.oid)?,
                        }
                    } else {
                        RelEstimate::of(st, table.oid)?
                    };
                    if let Some(rel) = rel {
                        let expr = if self.view.is_none() || scan.rt_index == entry {
                            self.plain(e)?
                        } else {
                            self.in_view(e)?
                        };
                        if let Some(id) = rel.expression_id(&expr) {
                            return values_of_scan(st, self.level, scan, id);
                        }
                    }
                }
            }
        Ok(Values { column: None, tuples: rows, rows, unique: false })
    }

    /// Share of the rows, or pairs of rows, for which all of `clauses` hold.
    pub fn share(&self, st: &PlannerState, clauses: &[usize], partners: Option<Partners>) -> Result<f64> {
        let mut all = 1.0;
        let mut single: Vec<(u32, Vec<BoundExpr>)> = Vec::new();
        for id in clauses {
            let clause = &self.clauses[*id];
            if let Some(known) = clause.selectivity {
                all *= known;
                continue;
            }
            // PG `clause_selectivity`: a condition that reads no relation of this level and is not a constant passes
            // all rows or none, and counts as passing all.
            if clause.relids.and(self.base).is_empty() && !matches!(clause.expr.kind, ExprKind::Const(_)) && !is_volatile(&clause.expr) {
                continue;
            }
            match clause.relids.and(self.base).single().filter(|_| !clause.constant) {
                Some(entry) => match single.iter_mut().find(|(e, _)| *e == entry) {
                    Some((_, quals)) => quals.push(self.plain(&clause.expr)?),
                    None => single.push((entry, vec![self.plain(&clause.expr)?])),
                },
                None => {
                    let key = (*id, partners.map(|p| (p.right, p.right_rows.to_bits())), self.view.as_ref().map(|(id, _)| *id));
                    let known = self.shares.as_ref().and_then(|s| s.borrow().get(&key).copied());
                    all *= match known {
                        Some(known) => known,
                        None => {
                            let found = self.share_of(st, &clause.expr, partners)?;
                            if let Some(s) = &self.shares {
                                s.borrow_mut().insert(key, found);
                            }
                            found
                        }
                    };
                }
            }
        }
        for (entry, quals) in single {
            all *= self.share_of_entry(st, entry, &quals)?;
        }
        Ok(all.clamp(0.0, 1.0))
    }

    pub(super) fn share_of_entry(&self, st: &PlannerState, entry: u32, quals: &[BoundExpr]) -> Result<f64> {
        if let Some(scan) = self.scan_of(entry)
            && let ScanSource::Table { table, is_virtual: false } = &scan.source {
                let rel = match RelEstimate::of(st, table.oid)? {
                    Some(rel) => Some(rel),
                    None if st.ctx.env.snapshot().is_partitioned(table.oid) => match RelEstimate::of_tree(st, table.oid)? {
                        Some(rel) => Some(rel),
                        None => RelEstimate::of_partitioned(st, table.oid, self.rows_of(entry).unwrap_or(1.0)),
                    },
                    None => None,
                };
                if let Some(rel) = rel {
                    if scan.rt_index == entry {
                        return Ok(rel.conjunction(quals));
                    }
                    let own: Vec<BoundExpr> = quals.iter().map(|q| self.in_view(q)).collect::<Result<_>>()?;
                    return Ok(rel.conjunction(&own));
                }
            }
        quals.iter().try_fold(1.0, |all, q| Ok(all * cost::selectivity(q)?))
    }

    fn share_of(&self, st: &PlannerState, e: &BoundExpr, partners: Option<Partners>) -> Result<f64> {
        pgarbor_common::stack::check()?;
        match &e.kind {
            ExprKind::Const(Datum::Bool(true)) => return Ok(1.0),
            ExprKind::Const(_) => return Ok(0.0),
            ExprKind::Bool(b) => {
                let mut shares = Vec::with_capacity(b.args.len());
                for a in &b.args {
                    shares.push(self.share_of(st, a, partners)?);
                }
                return Ok(match b.op {
                    BoolOp::And => shares.iter().product(),
                    BoolOp::Or => shares.iter().fold(0.0, |all, s| all + s - all * s),
                    BoolOp::Not => 1.0 - shares.first().copied().unwrap_or(0.5),
                });
            }
            _ => {}
        }
        let named = self.relids(e);
        if let ExprKind::Op(o) = &e.kind
            && o.op.strict && o.args.iter().any(|arg| self.is_always_null(arg)) {
                return Ok(0.0);
            }
        if let Some(entry) = named.and(self.base).single() {
            return self.share_of_entry(st, entry, &[self.plain(e)?]);
        }
        let operation = match &e.kind {
            ExprKind::Op(o) => Some((o.op.name.as_str(), o.op.collation, o.args.as_slice())),
            _ => None,
        };
        let Some((name @ ("=" | "<>"), coll, [a, b])) = operation else { return cost::selectivity(e) };
        if named.is_empty() {
            return cost::selectivity(e);
        }
        // The left operand is that of the rows that look for partners.
        let reversed = partners.is_some_and(|p| self.relids(a).meets(p.right));
        let (a, b) = if reversed { (b, a) } else { (a, b) };
        let rows = |e: &BoundExpr| self.relids(e).iter().filter_map(|id| self.rows_of(id)).fold(1.0, f64::max);
        let (left, right) = (self.values(st, a, rows(a))?, self.values(st, b, rows(b))?);
        let collation = if coll != 0 && coll != pgarbor_types::oids::INDETERMINATE_COLLATION {
            st.ctx.env.open_collation(coll)?
        } else {
            None
        };
        let same = equal(&left, &right, partners.map(|p| p.right_rows), collation.as_deref()).clamp(0.0, 1.0);
        if name == "=" {
            return Ok(same);
        }
        // `neqjoinsel`: nearly every row has a partner with another value.
        Ok(if partners.is_some() { 1.0 - left.nulls() } else { (1.0 - same - left.nulls()).clamp(0.0, 1.0) })
    }

    fn is_always_null(&self, e: &BoundExpr) -> bool {
        let e = strip_relabel(e);
        match &e.kind {
            ExprKind::Const(Datum::Null) => true,
            ExprKind::Cast(c) if crate::pushdown::strict_cast(&c.plan, |_| false) => {
                self.is_always_null(&c.arg)
            }
            ExprKind::Column(c) if c.levels_up == 0 => {
                let entry = NullSets::entry(c.rt_index);
                self.computed(entry, c.attnum)
                    .is_some_and(|comp| self.is_always_null(&comp.expr))
            }
            _ => false,
        }
    }

    /// Rows of a join (PG `calc_joinrel_size_estimate`).
    pub fn join_rows(&self, st: &PlannerState, special: &Special, join: Relids, clauses: &[usize], rows: (f64, f64)) -> Result<f64> {
        let (outer, inner) = rows;
        let half = matches!(special.kind, Kind::Semi | Kind::Anti);
        let partners = half.then_some(Partners { right: special.right, right_rows: inner });
        let (fkselec, remaining) = self.foreign_key_join_selectivity(st, special, join, clauses, inner)?;
        let (mut own, mut above) = (remaining, Vec::new());
        if special.kind.is_outer() {
            (above, own) = own.into_iter().partition(|c| self.clauses[*c].filters_in(join));
        }
        let found = self.share(st, &own, partners)?;
        let left = self.share(st, &above, partners)?;
        Ok(clamp_rows(match special.kind {
            Kind::Inner => outer * inner * fkselec * found,
            Kind::Left => (outer * inner * fkselec * found).max(outer) * left,
            Kind::Full => (outer * inner * fkselec * found).max(outer).max(inner) * left,
            Kind::Semi => outer * fkselec * found,
            Kind::Anti => outer * (1.0 - fkselec * found) * left,
        }))
    }

    /// PG 18.7 `get_foreign_key_join_selectivity` (`src/backend/optimizer/path/costsize.c`).
    ///
    /// Removes clauses matched to known foreign-key constraints connecting a base table on one
    /// side of this join to its referenced table on the other, returning `(fkselec, remaining)`.
    fn foreign_key_join_selectivity(
        &self,
        st: &PlannerState,
        special: &Special,
        join: Relids,
        clauses: &[usize],
        inner_rows: f64,
    ) -> Result<(f64, Vec<usize>)> {
        if clauses.is_empty() {
            return Ok((1.0, Vec::new()));
        }
        let (outer_relids, inner_relids) = if special.id == 0 && special.kind == Kind::Inner {
            (special.left, special.right)
        } else {
            (join.and(special.left), join.and(special.right))
        };
        if outer_relids.is_empty() || inner_relids.is_empty() {
            return Ok((1.0, clauses.to_vec()));
        }
        let snap = st.ctx.env.snapshot();
        let half = matches!(special.kind, Kind::Semi | Kind::Anti);
        let base_in_join: Vec<u32> = join.and(self.base).iter().collect();
        let plain_col = |e: &BoundExpr| -> Option<(u32, i16)> {
            let ExprKind::Column(c) = &strip_relabel(e).kind else { return None };
            (c.levels_up == 0 && self.nulls.joins(c.rt_index).is_empty())
                .then_some((NullSets::entry(c.rt_index), c.attnum))
        };
        let mut worklist = clauses.to_vec();
        let mut fkselec = 1.0_f64;

        for &con_rt in &base_in_join {
            let Some(ScanSource::Table { table: con_table, is_virtual: false }) =
                self.scan_of(con_rt).map(|s| &s.source)
            else {
                continue;
            };
            for constraint in snap.constraints_of(con_table.oid) {
                if constraint.kind != ConstraintKind::ForeignKey
                    || !constraint.enforced
                    || !constraint.validated
                {
                    continue;
                }
                let Some(fk) = constraint.fk.as_ref() else { continue };
                let nkeys = constraint.columns.len();
                if nkeys == 0 || fk.ref_columns.len() != nkeys {
                    continue;
                }
                for &ref_rt in &base_in_join {
                    if ref_rt == con_rt {
                        continue;
                    }
                    let ref_is_outer = if outer_relids.has(con_rt) && inner_relids.has(ref_rt) {
                        false
                    } else if outer_relids.has(ref_rt) && inner_relids.has(con_rt) {
                        true
                    } else {
                        continue;
                    };
                    if half && (ref_is_outer || inner_relids.single() != Some(ref_rt)) {
                        continue;
                    }
                    let Some(ScanSource::Table { table: ref_table, is_virtual: false }) =
                        self.scan_of(ref_rt).map(|s| &s.source)
                    else {
                        continue;
                    };
                    if ref_table.oid != fk.ref_table {
                        continue;
                    }

                    let mut nmatched_ec = 0usize;
                    let mut nconst_ec = 0usize;
                    let mut nmatched_ri = 0usize;
                    let mut matched_ecs: Vec<usize> = Vec::new();
                    let mut const_ecs: Vec<(usize, i16)> = Vec::new();
                    let mut matched_ris: Vec<usize> = Vec::new();
                    let mut matched_all = true;

                    for i in 0..nkeys {
                        let con_att = constraint.columns[i];
                        let ref_att = fk.ref_columns[i];
                        let pf_op = fk.pf_eq_ops.get(i).copied().filter(|&op| op != 0);
                        let pf_families = pf_op
                            .map(|op| st.ctx.env.families_of(op, 403, 3))
                            .filter(|f| !f.is_empty());

                        let ec_match = self.classes.each().find(|(_, ec)| {
                            if ec.broken {
                                return false;
                            }
                            if let Some(fams) = &pf_families
                                && !ec.families.iter().any(|f| fams.contains(f)) {
                                    return false;
                                }
                            let has_con = ec.members.iter().any(|m| {
                                m.relids == Relids::one(con_rt)
                                    && plain_col(&m.expr) == Some((con_rt, con_att))
                            });
                            let has_ref = ec.members.iter().any(|m| {
                                m.relids == Relids::one(ref_rt)
                                    && plain_col(&m.expr) == Some((ref_rt, ref_att))
                            });
                            has_con && has_ref
                        });

                        if let Some((ec_id, ec)) = ec_match {
                            nmatched_ec += 1;
                            if ec.has_const {
                                nconst_ec += 1;
                                const_ecs.push((ec_id, con_att));
                            } else {
                                matched_ecs.push(ec_id);
                            }
                            continue;
                        }

                        let ri_match = worklist.iter().copied().find(|&cid| {
                            let c = &self.clauses[cid];
                            if c.made_for.is_some()
                                || (c.left_class.is_some() && c.left_class == c.right_class)
                            {
                                return false;
                            }
                            let ExprKind::Op(o) = &c.expr.kind else { return false };
                            if o.op.name != "=" || !o.op.strict {
                                return false;
                            }
                            if let Some(op) = pf_op
                                && o.op.op != op
                                    && !pf_families.as_ref().is_some_and(|fams| {
                                        c.families.iter().any(|f| fams.contains(f))
                                    })
                                {
                                    return false;
                                }
                            let [a, b] = o.args.as_slice() else { return false };
                            let (pa, pb) = (plain_col(a), plain_col(b));
                            (pa == Some((con_rt, con_att)) && pb == Some((ref_rt, ref_att)))
                                || (pa == Some((ref_rt, ref_att)) && pb == Some((con_rt, con_att)))
                        });

                        if let Some(cid) = ri_match {
                            nmatched_ri += 1;
                            matched_ris.push(cid);
                        } else {
                            matched_all = false;
                            break;
                        }
                    }

                    if !matched_all {
                        continue;
                    }

                    let expected_removed = nmatched_ec - nconst_ec + nmatched_ri;
                    let mut kept = Vec::with_capacity(worklist.len());
                    let mut removed = Vec::new();
                    for &cid in &worklist {
                        let c = &self.clauses[cid];
                        let match_ec = match (c.left_class, c.right_class) {
                            (Some(l), Some(r)) if self.classes.known(l) == self.classes.known(r) => {
                                matched_ecs.contains(&self.classes.known(l))
                            }
                            _ => false,
                        };
                        if match_ec || matched_ris.contains(&cid) {
                            removed.push(cid);
                        } else {
                            kept.push(cid);
                        }
                    }
                    if removed.is_empty() || removed.len() != expected_removed {
                        continue;
                    }
                    worklist = kept;

                    let ref_tuples = match RelEstimate::of(st, ref_table.oid)? {
                        Some(rel) => rel.tuples.max(1.0),
                        None => self.rows_of(ref_rt).unwrap_or(1.0).max(1.0),
                    };
                    if half {
                        let ref_rows = self.rows_of(ref_rt).unwrap_or(inner_rows);
                        fkselec *= ref_rows / ref_tuples;
                    } else {
                        fkselec *= 1.0 / ref_tuples;
                    }

                    if nconst_ec > 0 {
                        let con_quals = self
                            .entry(con_rt)
                            .map(|e| e.quals.as_slice())
                            .unwrap_or(&[]);
                        for (ec_id, con_att) in const_ecs {
                            let found = con_quals
                                .iter()
                                .copied()
                                .find(|&qid| {
                                    let q = &self.clauses[qid];
                                    let same_ec = q
                                        .left_class
                                        .is_some_and(|l| self.classes.known(l) == ec_id)
                                        && q.right_class
                                            .is_some_and(|r| self.classes.known(r) == ec_id);
                                    same_ec
                                        && q.operands().is_some_and(|(a, b)| {
                                            plain_col(a) == Some((con_rt, con_att))
                                                || plain_col(b) == Some((con_rt, con_att))
                                        })
                                })
                                .or_else(|| {
                                    con_quals.iter().copied().find(|&qid| {
                                        let q = &self.clauses[qid];
                                        q.left_class
                                            .is_some_and(|l| self.classes.known(l) == ec_id)
                                    })
                                });
                            if let Some(qid) = found {
                                let s0 = self.share(st, &[qid], None)?;
                                if s0 > 0.0 {
                                    fkselec /= s0;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok((fkselec.clamp(0.0, 1.0), worklist))
    }
}

#[cfg(test)]
#[path = "clausesel_tests.rs"]
mod tests;
