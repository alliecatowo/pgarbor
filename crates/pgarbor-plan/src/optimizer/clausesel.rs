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
        {
            if let Some(scan) = self.scan_of(entry) {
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
        if let ExprKind::Op(o) = &e.kind {
            if o.op.strict && o.args.iter().any(|arg| self.is_always_null(arg)) {
                return Ok(0.0);
            }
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
                            if let Some(fams) = &pf_families {
                                if !ec.families.iter().any(|f| fams.contains(f)) {
                                    return false;
                                }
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
                            if let Some(op) = pf_op {
                                if o.op.op != op
                                    && !pf_families.as_ref().is_some_and(|fams| {
                                        c.families.iter().any(|f| fams.contains(f))
                                    })
                                {
                                    return false;
                                }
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
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalNode, LogicalPlan, LogicalScan};
    use crate::optimizer::initsplan::Entry;
    use crate::plan::TableRef;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats, StatSlot, KIND_HISTOGRAM};
    use pgarbor_catalog::model::CatalogObject;
    use pgarbor_catalog::persist;
    use pgarbor_catalog::snapshot::CatalogSnapshot;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::{Datum, TypeId};

    #[test]
    fn share_of_entry_falls_back_to_partitioned_tree_stats() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut parent_oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "pt_sel".to_string(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: Some(PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("x".to_string())] }),
                ..Default::default()
            },
        };
        let (_, _) = testing::run(&mut kv, &env, |t| {
            if let Some(created) = t.create_table(&spec)? {
                parent_oid = created.table;
            }
            Ok(())
        })?;
        // Store inherited column histogram spanning [0, 100] so `x > 20` is ~0.8 (not default 1/3).
        let stats = RelationStats {
            relation: parent_oid,
            pages: 0,
            tuples: 1000.0,
            columns: vec![ColumnStats {
                attnum: 1,
                inherited: true,
                null_frac: 0.0,
                width: 4,
                distinct: 100.0,
                slots: vec![StatSlot {
                    kind: KIND_HISTOGRAM,
                    op: 97, // int4lt
                    collation: 0,
                    numbers: Vec::new(),
                    value_type: 0,
                    values: vec![Datum::Int4(0), Datum::Int4(50), Datum::Int4(100)],
                }],
            }],
            ..RelationStats::default()
        };
        persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
        let scan = LogicalScan {
            rt_index: 1,
            source: ScanSource::Table {
                table: TableRef {
                    oid: parent_oid,
                    schema: "public".into(),
                    name: "pt_sel".into(),
                    alias: "pt_sel".into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                is_virtual: false,
            },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        };
        let plan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(scan)),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let entry = Entry {
            plan,
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1000.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: true,
        };
        let problem = Problem {
            level: 0,
            entries: vec![None, Some(entry)],
            nulls: NullSets::new(),
            base: Relids::EMPTY.with(1),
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
        let qual = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op: 521, proc: 147, name: ">".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
                args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)],
            })),
            TypeId::BOOL,
        );
        let sel = problem.share_of_entry(&st, 1, &[qual])?;
        assert!(sel > 0.7 && sel < 0.9, "expected histogram selectivity ~0.8, got {sel}");
        Ok(())
    }

    #[test]
    fn fk_join_selectivity_accounts_for_composite_fk_and_const_ec() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ConstraintSpec, ConstraintSpecKind};
        use pgarbor_catalog::model::{FkAction, FkMatch};
        use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};

        let (mut kv, env) = testing::bootstrapped()?;
        let mut tbl_oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "fkest".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![
                ColumnSpec::new("x", TypeId::INT4),
                ColumnSpec::new("x10", TypeId::INT4),
                ColumnSpec::new("x10b", TypeId::INT4),
                ColumnSpec::new("x100", TypeId::INT4),
            ],
            constraints: vec![ConstraintSpec {
                name: Some("fkest_pk".to_string()),
                kind: ConstraintSpecKind::Unique {
                    columns: vec!["x".into(), "x10".into(), "x100".into()],
                    include: Vec::new(),
                    nulls_not_distinct: false,
                },
                deferrable: false,
                initially_deferred: false,
                period: false,
                not_valid: false,
                enforced: true,
                index_options: Vec::new(),
                index_tablespace: None,
                child_checks: Vec::new(),
                position: None,
                check_system_vars: false,
            }],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            if let Some(created) = t.create_table(&spec)? {
                tbl_oid = created.table;
            }
            Ok(())
        })?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.add_constraint(
                tbl_oid,
                &ConstraintSpec {
                    name: Some("fk".to_string()),
                    kind: ConstraintSpecKind::ForeignKey {
                        columns: vec!["x".into(), "x10b".into(), "x100".into()],
                        ref_table: tbl_oid,
                        ref_columns: vec!["x".into(), "x10".into(), "x100".into()],
                        on_update: FkAction::NoAction,
                        on_delete: FkAction::NoAction,
                        match_type: FkMatch::Simple,
                        delete_set_columns: Vec::new(),
                    },
                    deferrable: false,
                    initially_deferred: false,
                    period: false,
                    not_valid: false,
                    enforced: true,
                    index_options: Vec::new(),
                    index_tablespace: None,
                    child_checks: Vec::new(),
                    position: None,
                    check_system_vars: false,
                },
            )?;
            Ok(())
        })?;
        let stats = RelationStats {
            relation: tbl_oid,
            pages: 10,
            tuples: 1000.0,
            columns: vec![
                ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: 1000.0, slots: Vec::new() },
                ColumnStats { attnum: 2, inherited: false, null_frac: 0.0, width: 4, distinct: 100.0, slots: Vec::new() },
                ColumnStats { attnum: 3, inherited: false, null_frac: 0.0, width: 4, distinct: 100.0, slots: Vec::new() },
                ColumnStats { attnum: 4, inherited: false, null_frac: 0.0, width: 4, distinct: 10.0, slots: Vec::new() },
            ],
            ..RelationStats::default()
        };
        persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
        let mk_scan = |rt: u32, alias: &str, quals: Vec<BoundExpr>| LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table {
                    table: TableRef {
                        oid: tbl_oid,
                        schema: "public".into(),
                        name: "fkest".into(),
                        alias: alias.into(),
                        ncols: 4,
                        col_types: vec![TypeId::INT4; 4],
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                    },
                    is_virtual: false,
                },
                quals,
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: (1..=4).map(|a| BoundExpr::column(0, rt, a, TypeId::INT4)).collect(),
            out: Vec::new(),
            rels: vec![rt],
            level: 0,
        };
        let eq = |l: BoundExpr, r: BoundExpr| -> BoundExpr {
            let op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
            BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
        };
        let f1 = mk_scan(1, "f1", vec![eq(BoundExpr::column(0, 1, 4, TypeId::INT4), BoundExpr::constant(Datum::Int4(2), TypeId::INT4))]);
        let f2 = mk_scan(2, "f2", Vec::new());
        let lp = LogicalPlan {
            node: LogicalNode::Join(Box::new(crate::logical::LogicalJoin {
                join_type: crate::plan::JoinType::Inner,
                left: f1,
                right: f2,
                quals: vec![
                    eq(BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 2, 1, TypeId::INT4)),
                    eq(BoundExpr::column(0, 1, 2, TypeId::INT4), BoundExpr::column(0, 2, 3, TypeId::INT4)),
                    eq(BoundExpr::column(0, 1, 4, TypeId::INT4), BoundExpr::column(0, 2, 4, TypeId::INT4)),
                ],
                lateral: false,
                above: None,
                from_list: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        };
        let (mut p, tree, _) = crate::optimizer::prepjointree::problem(&mut st, &lp)?
            .ok_or_else(|| pgarbor_common::PgError::internal("expected problem"))?;
        p.deconstruct(&st, tree)?;
        p.base_equalities(&st)?;
        let sj = crate::optimizer::joinrels::init_dummy_sjinfo(Relids::one(1), Relids::one(2));
        let join = Relids::one(1).with(2);
        let clauses = p.join_equalities(&st, join, Relids::one(1), Relids::one(2), false);
        let rows = p.join_rows(&st, &sj, join, &clauses, (100.0, 100.0))?;
        assert!((rows - 100.0).abs() < 1.0, "expected FK join estimate 100 rows (100*100*(1/1000)/(1/10)), got {rows}");
        Ok(())
    }

    #[test]
    fn strict_op_with_null_const_or_null_computed_has_zero_selectivity() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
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
        let null_int = BoundExpr::constant(Datum::Null, TypeId::INT4);
        let op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
        let eq_null = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op,
                args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), null_int.clone()],
            })),
            TypeId::BOOL,
        );
        let problem = Problem {
            level: 0,
            entries: vec![None, None, None],
            nulls: NullSets::new(),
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
        assert!(problem.is_always_null(&null_int));
        assert_eq!(problem.share_of(&st, &eq_null, None)?, 0.0);
        Ok(())
    }

    #[test]
    fn values_uses_expression_index_stats() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{IndexKeySpec, IndexSpec};
        use pgarbor_catalog::model::stats::{ColumnStats, IndexStats, RelationStats};
        use pgarbor_catalog::model::{IndexMethod, StoredExpr};

        let (mut kv, env) = testing::bootstrapped()?;
        let mut tbl_oid = 0;
        let mut idx_oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: "expr_t".to_string(),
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
        let (_, env) = testing::run(&mut kv, &env, |t| {
            if let Some(created) = t.create_table(&spec)? {
                tbl_oid = created.table;
            }
            Ok(())
        })?;
        let idx_spec = IndexSpec {
            table: tbl_oid,
            name: Some("expr_t_ab2".to_string()),
            unique: false,
            nulls_not_distinct: false,
            method: IndexMethod::Btree,
            user_am: 0,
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
            if_not_exists: false,
            concurrently: false,
            only: false,
            tablespace: None,
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            if let Some(created) = t.create_index(&idx_spec)? {
                idx_oid = created;
            }
            Ok(())
        })?;
        let stats = RelationStats {
            relation: tbl_oid,
            pages: 1,
            tuples: 50.0,
            indexes: vec![IndexStats {
                index: idx_oid,
                pages: 2,
                tuples: 50.0,
                columns: vec![ColumnStats {
                    attnum: 1,
                    inherited: false,
                    null_frac: 0.0,
                    width: 4,
                    distinct: -1.0,
                    slots: Vec::new(),
                }],
            }],
            ..RelationStats::default()
        };
        persist::put_object_version(&mut kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
        let env = env.with_snapshot(CatalogSnapshot::load(&kv)?);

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
        let scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 1,
                source: ScanSource::Table {
                    table: TableRef {
                        oid: tbl_oid,
                        schema: "public".into(),
                        name: "expr_t".into(),
                        alias: "t".into(),
                        ncols: 2,
                        col_types: vec![TypeId::INT4; 2],
                        check_as: None,
                        select_cols: Vec::new(),
                        select_acl: None,
                    },
                    is_virtual: false,
                },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::INT4)],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let problem = Problem {
            level: 0,
            entries: vec![
                None,
                Some(super::super::initsplan::Entry {
                    plan: scan,
                    quals: Vec::new(),
                    joins: Vec::new(),
                    nulled_by: Relids::EMPTY,
                    reads: Vec::new(),
                    reads_directly: Relids::EMPTY,
                    reads_all: Relids::EMPTY,
                    read_by: Relids::EMPTY,
                    rows: 50.0,
                    node: None,
                    others: Vec::new(),
                    partial: Vec::new(),
                    inherits: false,
                }),
            ],
            nulls: NullSets::new(),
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
        let add_op = crate::index::op_ref(&env, 551, 0).expect("int4pl");
        let div_op = crate::index::op_ref(&env, 528, 0).expect("int4div");
        let sum = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: add_op,
                args: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::INT4)],
            })),
            TypeId::INT4,
        );
        let expr = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: div_op, args: vec![sum, BoundExpr::constant(Datum::Int4(2), TypeId::INT4)] })),
            TypeId::INT4,
        );
        let vals = problem.values(&st, &expr, 2.0)?;
        let Some((rel, attnum)) = vals.column else {
            panic!("expected expression-index stats column, got None");
        };
        assert_eq!(rel.known_distinct(attnum), Some(50.0));
        assert!((vals.tuples - 50.0).abs() < 1e-6);
        Ok(())
    }
}
