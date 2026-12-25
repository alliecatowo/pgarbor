//! Ported from PostgreSQL's `src/backend/optimizer/path/clausesel.c` and the size estimates of joins in `costsize.c` under
//! the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! How many rows conditions leave.
use crate::pushdown::is_volatile;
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
        if let ExprKind::Column(c) = &strip_relabel(e).kind {
            let entry = NullSets::entry(c.rt_index);
            if let Some(scan) = self.scan_of(entry).filter(|_| c.levels_up == 0) {
                if self.view.is_none() || scan.rt_index == entry {
                    return values_of_scan(st, self.level, scan, c.attnum);
                }
                // The column of the member.
                if let ExprKind::Column(own) = &strip_relabel(&self.in_view(strip_relabel(e))?).kind {
                    return values_of_scan(st, self.level, scan, own.attnum);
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
        if let Some(scan) = self.scan_of(entry) {
            if let ScanSource::Table { table, is_virtual: false } = &scan.source {
                if let Some(rel) = RelEstimate::of(st, table.oid)? {
                    if scan.rt_index == entry {
                        return Ok(rel.conjunction(quals));
                    }
                    let own: Vec<BoundExpr> = quals.iter().map(|q| self.in_view(q)).collect::<Result<_>>()?;
                    return Ok(rel.conjunction(&own));
                }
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

    /// Rows of a join (PG `calc_joinrel_size_estimate`).
    pub fn join_rows(&self, st: &PlannerState, special: &Special, join: Relids, clauses: &[usize], rows: (f64, f64)) -> Result<f64> {
        let (outer, inner) = rows;
        let half = matches!(special.kind, Kind::Semi | Kind::Anti);
        let partners = half.then_some(Partners { right: special.right, right_rows: inner });
        let (mut own, mut above) = (clauses.to_vec(), Vec::new());
        if special.kind.is_outer() {
            (above, own) = clauses.iter().partition(|c| self.clauses[**c].filters_in(join));
        }
        let found = self.share(st, &own, partners)?;
        let left = self.share(st, &above, partners)?;
        Ok(clamp_rows(match special.kind {
            Kind::Inner => outer * inner * found,
            Kind::Left => (outer * inner * found).max(outer) * left,
            Kind::Full => (outer * inner * found).max(outer).max(inner) * left,
            Kind::Semi => outer * found,
            Kind::Anti => outer * (1.0 - found) * left,
        }))
    }
}
