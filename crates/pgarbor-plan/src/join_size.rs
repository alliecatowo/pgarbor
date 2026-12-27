//! How many rows joins and groups have, by the statistics of the columns (PG `eqjoinsel`, `calc_joinrel_size_estimate`,
//! `estimate_num_groups`, `estimate_hash_bucket_stats`, `mergejoinscansel`).
use std::cmp::Ordering;

use pgarbor_catalog::model::stats::{KIND_HISTOGRAM, KIND_MCV};
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::text::collate::TextCollation;
use pgarbor_types::{Datum, TypeEnv, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::join_cost::Span;
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::narrow::scan_of;
use crate::plan::{CteBodyPlan, JoinType, NodeKind, PlanNode, TableRef};
use crate::pushdown::is_volatile;
use crate::relstats::{clamp_rows, order, RelEstimate};

const DEFAULT_DISTINCT: f64 = 200.0;

/// What is known of the values an expression has in the rows of one side of a join.
pub(crate) struct Values<'a> {
    pub column: Option<(RelEstimate<'a>, i16)>,
    /// Rows of its relation, before and after the conditions on it.
    pub tuples: f64,
    pub rows: f64,
    /// Every value comes once.
    pub unique: bool,
}

impl Values<'_> {
    /// The number of distinct values, and whether that is a guess (`get_variable_numdistinct`).
    fn distinct(&self) -> (f64, bool) {
        if self.unique {
            return (self.tuples.max(1.0), false);
        }
        match &self.column {
            Some((rel, attnum)) => (rel.distinct(*attnum), rel.known_distinct(*attnum).is_none() && rel.tuples >= DEFAULT_DISTINCT),
            None if self.tuples < DEFAULT_DISTINCT => (self.tuples.max(1.0), false),
            None => (DEFAULT_DISTINCT, true),
        }
    }

    fn common(&self) -> Option<(&[Datum], &[f32])> {
        let (rel, attnum) = self.column.as_ref()?;
        let slot = rel.column(*attnum)?.slot(KIND_MCV)?;
        (slot.values.len() == slot.numbers.len()).then_some((slot.values.as_slice(), slot.numbers.as_slice()))
    }

    pub fn nulls(&self) -> f64 {
        let stats = self.column.as_ref().and_then(|(rel, attnum)| rel.column(*attnum));
        stats.map_or(0.0, |s| f64::from(s.null_frac))
    }

    /// The least and the greatest value (`get_variable_range`).
    fn range(&self) -> Option<(&Datum, &Datum)> {
        let (rel, attnum) = self.column.as_ref()?;
        let stats = rel.column(*attnum)?;
        let bounds = stats.slot(KIND_HISTOGRAM).and_then(|h| Some((h.values.first()?, h.values.last()?)));
        let common = stats.slot(KIND_MCV).map(|m| m.values.as_slice()).unwrap_or_default();
        if bounds.is_none() && common.is_empty() {
            return None;
        }
        let mut all = common.iter().chain(bounds.map(|b| b.0)).chain(bounds.map(|b| b.1));
        let first = all.next()?;
        all.try_fold((first, first), |(low, high), v| {
            let low = if order(v, low)? == Ordering::Less { v } else { low };
            Some((low, if order(v, high)? == Ordering::Greater { v } else { high }))
        })
    }

    /// Share of the rows with a value `op` `value`.
    fn share(&self, op: &str, value: &Datum, ty: TypeId) -> Option<f64> {
        let (rel, attnum) = self.column.as_ref()?;
        rel.compared(*attnum, op, &BoundExpr::constant(value.clone(), ty))
    }
}

fn local_column(e: &BoundExpr) -> Option<ColumnRef> {
    match &strip_relabel(e).kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(*c),
        _ => None,
    }
}

enum SubqueryOutput<'a> {
    /// Output slot is proven unique by a single-column `DISTINCT` / `DISTINCT ON` or `GROUP BY` (PG `selfuncs.c:5907-5925`).
    Unique,
    /// Output slot passes through an expression of `input`; caller may look up underlying base-column stats.
    Expr(&'a BoundExpr, &'a LogicalPlan),
}

/// The expression behind output `slot` of a sub-query, and the FROM part it reads (`examine_simple_variable`).
/// Matches PG 18.7 `selfuncs.c:5880-5925`: stop at `DISTINCT`, `GROUP BY`, and set operations instead of
/// falling through to base-table unique indexes.
fn output_of(plan: &LogicalPlan, slot: usize) -> Option<SubqueryOutput<'_>> {
    match &plan.node {
        LogicalNode::Project(p) => {
            let e = p.exprs.get(slot)?;
            match &p.input.node {
                LogicalNode::Project(_) | LogicalNode::Sort(_) | LogicalNode::Limit(_) | LogicalNode::Distinct(_) => {
                    let below = p.input.vars.iter().position(|v| v == e)?;
                    output_of(&p.input, below)
                }
                LogicalNode::Aggregate(a) => {
                    let unique = a.grouping_sets.is_none() && matches!(a.group_exprs.as_slice(), [only] if only == e);
                    unique.then_some(SubqueryOutput::Unique)
                }
                LogicalNode::SetOp(_) => None,
                _ => Some(SubqueryOutput::Expr(e, &p.input)),
            }
        }
        LogicalNode::Sort(s) => output_of(&s.input, slot),
        LogicalNode::Limit(l) => output_of(&l.input, slot),
        LogicalNode::Distinct(d) => {
            matches!(d.key_slots.as_slice(), [only] if *only as usize == slot).then_some(SubqueryOutput::Unique)
        }
        LogicalNode::Aggregate(a) => {
            let e = plan.vars.get(slot)?;
            let unique = a.grouping_sets.is_none() && matches!(a.group_exprs.as_slice(), [only] if only == e);
            unique.then_some(SubqueryOutput::Unique)
        }
        LogicalNode::SetOp(_) => None,
        _ => None,
    }
}

fn from_part(plan: &LogicalPlan) -> &LogicalPlan {
    match &plan.node {
        LogicalNode::Sort(s) => from_part(&s.input),
        LogicalNode::LockRows(l) => from_part(&l.input),
        // The steps of a query level name the columns of its scans.
        LogicalNode::Project(p) => from_part(&p.input),
        LogicalNode::Window(w) => from_part(&w.input),
        LogicalNode::Aggregate(a) => from_part(&a.input),
        LogicalNode::Distinct(d) => from_part(&d.input),
        LogicalNode::Limit(l) => from_part(&l.input),
        LogicalNode::BindCtes(b) => from_part(&b.input),
        _ => plan,
    }
}

fn cte_source_values<'a>(st: &PlannerState<'a>, node: &PlanNode, slot: usize, rows: f64) -> Result<Option<Values<'a>>> {
    pgarbor_common::stack::check()?;
    match &node.kind {
        NodeKind::Project(p) => {
            let Some(e) = p.exprs.get(slot) else { return Ok(None) };
            if let ExprKind::InputRef(i) = e.kind {
                return cte_source_values(st, &p.input, i as usize, rows);
            }
            if let Some(below) = p.input.vars.iter().position(|v| v == e) {
                return cte_source_values(st, &p.input, below, rows);
            }
            if let Some(c) = local_column(e) {
                if let Some(below) = p.input.vars.iter().position(|v| local_column(v) == Some(c)) {
                    return cte_source_values(st, &p.input, below, rows);
                }
            }
            Ok(None)
        }
        NodeKind::Sort(s) => cte_source_values(st, &s.input, slot, rows),
        NodeKind::Limit(l) => cte_source_values(st, &l.input, slot, rows),
        NodeKind::Materialize(m) => cte_source_values(st, &m.input, slot, rows),
        NodeKind::BindCtes(b) => cte_source_values(st, &b.input, slot, rows),
        NodeKind::Filter(f) => cte_source_values(st, &f.input, slot, rows),
        NodeKind::Distinct(d) => {
            let found = cte_source_values(st, &d.input, slot, rows)?;
            if matches!(d.key_slots.as_slice(), [only] if *only as usize == slot) {
                return Ok(Some(match found {
                    Some(v) => Values { unique: true, ..v },
                    None => Values { column: None, tuples: node.est.rows, rows, unique: true },
                }));
            }
            Ok(found)
        }
        NodeKind::CteScan(c) => {
            let Some(cte) = st.ctes.get(c.cte_id as usize) else { return Ok(None) };
            let CteBodyPlan::Query(body) = &cte.body else { return Ok(None) };
            cte_source_values(st, body, slot, rows)
        }
        NodeKind::SeqScan(s) => scan_node_values(st, node, s.table.oid, slot, rows),
        NodeKind::IndexScan(s) => scan_node_values(st, node, s.table.oid, slot, rows),
        NodeKind::BitmapHeapScan(s) => scan_node_values(st, node, s.table.oid, slot, rows),
        _ => Ok(None),
    }
}

fn scan_node_values<'a>(st: &PlannerState<'a>, node: &PlanNode, table_oid: pgarbor_common::Oid, slot: usize, rows: f64) -> Result<Option<Values<'a>>> {
    let Some(e) = node.vars.get(slot) else { return Ok(None) };
    let Some(c) = local_column(e) else { return Ok(None) };
    let Some(rel) = RelEstimate::of(st, table_oid)? else { return Ok(None) };
    Ok(Some(Values { tuples: rel.tuples, rows, unique: false, column: Some((rel, c.attnum)) }))
}

pub(crate) fn values_of_scan<'a>(st: &PlannerState<'a>, level: u32, scan: &LogicalScan, attnum: i16) -> Result<Values<'a>> {
    let rows = cost::estimate_scan_rows(st, scan)?;
    if let Some(rel) = tree_of(st, level, scan)? {
        return Ok(Values { tuples: rel.tuples, rows, unique: false, column: Some((rel, attnum)) });
    }
    if let Some(table) = estimated_table(scan) {
        if let Some(rel) = RelEstimate::of(st, table.oid)? {
            return Ok(Values { tuples: rel.tuples, rows, unique: false, column: Some((rel, attnum)) });
        }
    }
    let tuples = cost::table_rows(st, scan)?;
    if let ScanSource::Table { table, is_virtual: false } = &scan.source {
        if let Some(rel) = RelEstimate::of_partitioned(st, table.oid, tuples) {
            return Ok(Values { tuples, rows, unique: false, column: Some((rel, attnum)) });
        }
    }
    if let ScanSource::Cte { cte_id } = &scan.source {
        if let Some(cte) = st.ctes.get(*cte_id as usize) {
            if let CteBodyPlan::Query(body) = &cte.body {
                let slot = usize::try_from(i32::from(attnum) - 1).unwrap_or(usize::MAX);
                if let Some(v) = cte_source_values(st, body, slot, rows)? {
                    return Ok(v);
                }
            }
        }
    }
    if let ScanSource::Subquery(child) = &scan.source {
        let slot = usize::try_from(i32::from(attnum) - 1).unwrap_or(usize::MAX);
        match output_of(child, slot) {
            Some(SubqueryOutput::Unique) => {
                return Ok(Values { column: None, tuples, rows, unique: true });
            }
            Some(SubqueryOutput::Expr(e, input)) => {
                let input = from_part(input);
                if let Some(c) = local_column(e) {
                    if let Some(below) = scan_of(input, c.rt_index) {
                        pgarbor_common::stack::check()?;
                        return Ok(Values { rows, ..values_of_scan(st, input.level, below, c.attnum)? });
                    }
                }
            }
            None => {}
        }
    }
    Ok(Values { column: None, tuples, rows, unique: false })
}

fn values<'a>(st: &PlannerState<'a>, side: &LogicalPlan, e: &BoundExpr, side_rows: f64) -> Result<Values<'a>> {
    if let Some(c) = local_column(e) {
        if let Some(scan) = scan_of(side, c.rt_index) {
            return values_of_scan(st, side.level, scan, c.attnum);
        }
    }
    // PG `examine_variable`: consult expression-index `pg_statistic` when all columns belong to one scan.
    let mut found = Vec::new();
    e.collect_columns(0, &mut found);
    if let Some(rt) = found.first().map(|c| c.rt_index).filter(|rt| found.iter().all(|c| c.rt_index == *rt)) {
        if let Some(scan) = scan_of(side, rt) {
            if let Some(id) = stored_of(st, side.level, Some(scan))?.and_then(|rel| rel.expression_id(e)) {
                return values_of_scan(st, side.level, scan, id);
            }
        }
    }
    Ok(Values { column: None, tuples: side_rows, rows: side_rows, unique: false })
}

/// Selectivity of `a = b` for a join of the sides they belong to. `semi` asks for the share of `a`'s rows with a partner
/// among the `inner_rows` rows of `b`'s side instead.
pub(crate) fn equal(a: &Values<'_>, b: &Values<'_>, semi: Option<f64>, collation: Option<&TextCollation>) -> f64 {
    let raw = equal_inner(a, b, semi, collation);
    // PG 18.7 `eqjoinsel` (`selfuncs.c:2421`): semi/anti output cannot exceed the corresponding inner join estimate
    // (`N1 * Ssemi <= N1 * N2 * Sinner`, so `Ssemi <= N2 * Sinner`).
    match semi {
        Some(inner_rows) => raw.min(inner_rows * equal_inner(a, b, None, collation)),
        None => raw,
    }
}

fn equal_inner(a: &Values<'_>, b: &Values<'_>, semi: Option<f64>, collation: Option<&TextCollation>) -> f64 {
    let ((n1, guess1), (mut n2, mut guess2)) = (a.distinct(), b.distinct());
    let (nulls1, nulls2) = (a.nulls(), b.nulls());
    if let Some(inner_rows) = semi {
        for most in [b.rows, inner_rows] {
            if n2 >= most {
                (n2, guess2) = (most, false);
            }
        }
    }
    let common = a.common().zip(b.common());
    let Some(((v1, f1), (v2, f2))) = common else {
        let present = (1.0 - nulls1) * (1.0 - nulls2);
        return match semi {
            None => present / n1.max(n2),
            Some(_) if guess1 || guess2 => 0.5 * (1.0 - nulls1),
            Some(_) if n1 <= n2 => 1.0 - nulls1,
            Some(_) => n2 / n1 * (1.0 - nulls1),
        };
    };
    let sum = |f: &[f32]| f.iter().map(|f| f64::from(*f)).sum::<f64>();
    let v2 = if semi.is_some() { &v2[..v2.len().min(n2 as usize)] } else { v2 };
    let mut taken = vec![false; v2.len()];
    let (mut product, mut match1, mut match2, mut matches) = (0.0, 0.0, 0.0, 0.0);
    let same_datum = |x: &Datum, y: &Datum| match (collation, x.as_str(), y.as_str()) {
        (Some(c), Some(a), Some(b)) => c.compare(a, b) == Ordering::Equal,
        _ => order(x, y) == Some(Ordering::Equal),
    };
    for (x, fx) in v1.iter().zip(f1) {
        if let Some(j) = (0..v2.len()).find(|&j| !taken[j] && same_datum(x, &v2[j])) {
            taken[j] = true;
            product += f64::from(*fx) * f64::from(f2[j]);
            match1 += f64::from(*fx);
            match2 += f64::from(f2[j]);
            matches += 1.0;
        }
    }
    if semi.is_some() {
        let uncertain = if guess1 || guess2 {
            0.5
        } else if n1 - matches <= n2 - matches {
            1.0
        } else {
            (n2 - matches) / (n1 - matches)
        };
        return match1 + uncertain * (1.0 - match1 - nulls1).clamp(0.0, 1.0);
    }
    let unmatched = |f: &[f32], matched: f64| (sum(f) - matched).clamp(0.0, 1.0);
    let other = |f: &[f32], nulls: f64| (1.0 - nulls - sum(f)).clamp(0.0, 1.0);
    let (un1, un2) = (unmatched(f1, match1), unmatched(f2, match2));
    let (other1, other2) = (other(f1, nulls1), other(f2, nulls2));
    let of = |un1: f64, other1: f64, un2: f64, other2: f64, n2: f64, known2: f64| {
        let mut total = product;
        if n2 > known2 {
            total += un1 * other2 / (n2 - known2);
        }
        if n2 > matches {
            total += other1 * (other2 + un2) / (n2 - matches);
        }
        total
    };
    of(un1, other1, un2, other2, n2, f2.len() as f64).min(of(un2, other2, un1, other1, n1, f1.len() as f64))
}

/// Selectivity of a single-relation qual using base-table or partitioned statistics when available.
fn side_selectivity(st: &PlannerState<'_>, q: &BoundExpr, side: &LogicalPlan, rt: u32) -> Result<Option<f64>> {
    let Some(scan) = scan_of(side, rt) else { return Ok(None) };
    if let Some(rel) = stored_of(st, side.level, Some(scan))? {
        return Ok(Some(rel.conjunction(std::slice::from_ref(q))));
    }
    if let ScanSource::Table { table, is_virtual: false } = &scan.source {
        let tuples = cost::table_rows(st, scan)?;
        if let Some(rel) = RelEstimate::of_partitioned(st, table.oid, tuples) {
            return Ok(Some(rel.conjunction(std::slice::from_ref(q))));
        }
    }
    Ok(None)
}

/// Selectivity of the join condition `q` (`clause_selectivity`).
fn condition(st: &PlannerState<'_>, q: &BoundExpr, sides: (&LogicalPlan, &LogicalPlan), rows: (f64, f64), semi: bool) -> Result<f64> {
    pgarbor_common::stack::check()?;
    let rewritten = crate::planner_support::as_operator(st.ctx.env, q);
    let q = rewritten.as_ref().unwrap_or(q);
    match &q.kind {
        ExprKind::Const(Datum::Bool(true)) => return Ok(1.0),
        ExprKind::Const(_) => return Ok(0.0),
        ExprKind::Bool(b) => {
            let mut shares = Vec::with_capacity(b.args.len());
            for a in &b.args {
                shares.push(condition(st, a, sides, rows, semi)?);
            }
            return Ok(match b.op {
                BoolOp::And => shares.iter().product::<f64>(),
                BoolOp::Or => shares.iter().fold(0.0, |all, s| all + s - all * s),
                BoolOp::Not => 1.0 - shares.first().copied().unwrap_or(0.5),
            }
            .clamp(0.0, 1.0));
        }
        _ => {}
    }
    let within = |e: &BoundExpr, side: &LogicalPlan| {
        let rels = crate::pushdown::expr_relids(e);
        !rels.is_empty() && rels.iter().all(|r| side.rels.contains(r))
    };
    let rels = crate::pushdown::expr_relids(q);
    if let [only] = rels.as_slice() {
        if sides.0.rels.contains(only) {
            if let Some(sel) = side_selectivity(st, q, sides.0, *only)? {
                return Ok(sel.clamp(0.0, 1.0));
            }
        } else if sides.1.rels.contains(only) {
            if let Some(sel) = side_selectivity(st, q, sides.1, *only)? {
                return Ok(sel.clamp(0.0, 1.0));
            }
        }
    }
    let ExprKind::Op(o) = &q.kind else { return cost::selectivity(q) };
    let ([a, b], true) = (o.args.as_slice(), matches!(o.op.name.as_str(), "=" | "<>")) else { return cost::selectivity(q) };
    let (a, b) = if within(a, sides.0) && within(b, sides.1) {
        (a, b)
    } else if within(b, sides.0) && within(a, sides.1) {
        (b, a)
    } else {
        return cost::selectivity(q);
    };
    let (a, b) = (values(st, sides.0, a, rows.0)?, values(st, sides.1, b, rows.1)?);
    let collation = if o.op.collation != 0 && o.op.collation != pgarbor_types::oids::INDETERMINATE_COLLATION {
        st.ctx.env.open_collation(o.op.collation)?
    } else {
        None
    };
    let same = equal(&a, &b, semi.then_some(rows.1), collation.as_deref()).clamp(0.0, 1.0);
    if o.op.name == "=" {
        return Ok(same);
    }
    // `neqjoinsel`: nearly every row has a partner with another value. Outside semi-joins it is one minus
    // `eqjoinsel`, which already leaves out the NULLs of both inputs, so the estimate does not depend on the
    // order of the inputs.
    Ok(if semi { 1.0 - a.nulls() } else { (1.0 - same).clamp(0.0, 1.0) })
}

/// Share of the pairs of rows that pass `quals`, or with `semi` of the outer rows that find a partner.
pub(crate) fn selectivity(st: &PlannerState<'_>, quals: &[BoundExpr], sides: (&LogicalPlan, &LogicalPlan), rows: (f64, f64), semi: bool) -> Result<f64> {
    let mut all = 1.0;
    for q in quals {
        all *= condition(st, q, sides, rows, semi)?;
    }
    Ok(all.clamp(0.0, 1.0))
}

/// Rows of a join (`calc_joinrel_size_estimate`).
pub(crate) fn join_rows(st: &PlannerState<'_>, join: JoinType, quals: &[BoundExpr], sides: (&LogicalPlan, &LogicalPlan), rows: (f64, f64)) -> Result<f64> {
    let (l, r) = rows;
    let pairs = |semi: bool| selectivity(st, quals, sides, rows, semi);
    Ok(clamp_rows(match join {
        JoinType::Inner => l * r * pairs(false)?,
        JoinType::Left => (l * r * pairs(false)?).max(l),
        JoinType::Right => (l * r * pairs(false)?).max(r),
        JoinType::Full => (l * r * pairs(false)?).max(l).max(r),
        JoinType::Semi => l * pairs(true)?,
        JoinType::Anti => l * (1.0 - pairs(true)?),
        JoinType::RightSemi => r * selectivity(st, quals, (sides.1, sides.0), (r, l), true)?,
        JoinType::RightAnti => r * (1.0 - selectivity(st, quals, (sides.1, sides.0), (r, l), true)?),
    }))
}

/// `estimate_multivariate_bucketsize`: the share of a bucket that statistics over several hash keys of one
/// table tell, and which keys they account for. `scan_of` finds the scan of a range entry of level `level`.
pub(crate) fn joint_bucket<'p>(
    st: &PlannerState<'_>,
    level: u32,
    keys: &[Option<&BoundExpr>],
    scan_of: impl Fn(u32) -> Option<&'p LogicalScan>,
) -> Result<(f64, Vec<bool>)> {
    let mut used = vec![false; keys.len()];
    let mut share = 1.0f64;
    let columns: Vec<Option<ColumnRef>> = keys.iter().map(|k| k.and_then(local_column)).collect();
    let mut tables: Vec<u32> = columns.iter().flatten().map(|c| c.rt_index).collect();
    tables.sort_unstable();
    tables.dedup();
    for rt in tables {
        let mut vars: Vec<i16> = columns.iter().flatten().filter(|c| c.rt_index == rt).map(|c| c.attnum).collect();
        vars.sort_unstable();
        vars.dedup();
        let Some(scan) = scan_of(rt).filter(|_| vars.len() > 1) else { continue };
        let rel = match (tree_of(st, level, scan)?, &scan.source) {
            (Some(rel), _) => rel,
            (None, _) => match estimated_table(scan).map(|table| RelEstimate::of(st, table.oid)).transpose()?.flatten() {
                Some(rel) => rel,
                None => continue,
            },
        };
        while let Some((counted, n)) = rel.counted_together(&vars) {
            if n > 0.0 {
                share = share.min(1.0 / n);
            }
            for (used, c) in used.iter_mut().zip(&columns) {
                *used |= c.as_ref().is_some_and(|c| c.rt_index == rt && counted.contains(&c.attnum));
            }
            vars.retain(|a| !counted.contains(a));
        }
    }
    Ok((share, used))
}

/// Share of the inner rows in the hash bucket of a value of `key`, with `buckets` buckets.
pub(crate) fn bucket_share(st: &PlannerState<'_>, side: &LogicalPlan, key: &BoundExpr, side_rows: f64, buckets: f64) -> Result<f64> {
    Ok(share_of_bucket(&values(st, side, key, side_rows)?, buckets))
}

/// The same for the values `key`.
pub(crate) fn share_of_bucket(key: &Values<'_>, buckets: f64) -> f64 {
    let (mut distinct, guess) = key.distinct();
    let most = key.common().and_then(|(_, f)| f.first()).map_or(0.0, |f| f64::from(*f));
    if guess {
        return most.max(0.1);
    }
    let average = (1.0 - key.nulls()) / distinct;
    if key.tuples > 0.0 {
        distinct = clamp_rows(distinct * key.rows / key.tuples);
    }
    let mut share = 1.0 / distinct.min(buckets);
    if average > 0.0 && most > average {
        share *= most / average;
    }
    share.clamp(1e-6, 1.0)
}

/// The parts of the two sorted inputs that a merge join on `keys` reads.
pub(crate) fn merge_spans(st: &PlannerState<'_>, join: JoinType, keys: (&BoundExpr, &BoundExpr), sides: (&LogicalPlan, &LogicalPlan), rows: (f64, f64)) -> Result<[Span; 2]> {
    let of = (values(st, sides.0, keys.0, rows.0)?, values(st, sides.1, keys.1, rows.1)?);
    spans_of(join, (&of.0, &of.1), (keys.0.ty, keys.1.ty))
}

/// The same for the values of the first keys.
pub(crate) fn spans_of(join: JoinType, (left, right): (&Values<'_>, &Values<'_>), types: (TypeId, TypeId)) -> Result<[Span; 2]> {
    let whole = Span { start: 0.0, end: 1.0 };
    let found = left.range().zip(right.range()).and_then(|((low1, high1), (low2, high2))| {
        let mut l = Span { start: left.share("<", low2, types.1)?, end: left.share("<=", high2, types.1)? };
        let mut r = Span { start: right.share("<", low1, types.0)?, end: right.share("<=", high1, types.0)? };
        // Only one of the inputs has rows the other one is through with, at either end.
        let (starts, ends) = ((l.start, r.start), (l.end, r.end));
        if starts.0 <= starts.1 {
            l.start = 0.0;
        }
        if starts.1 <= starts.0 {
            r.start = 0.0;
        }
        if ends.0 >= ends.1 {
            l.end = 1.0;
        }
        if ends.1 >= ends.0 {
            r.end = 1.0;
        }
        (l.start < l.end && r.start < r.end).then_some([l, r])
    });
    let [mut l, mut r] = found.unwrap_or([whole, whole]);
    if matches!(join, JoinType::Left | JoinType::Anti | JoinType::Full) {
        l = whole;
    }
    if matches!(join, JoinType::Right | JoinType::Full) {
        r = whole;
    }
    Ok([l, r])
}

/// The estimate of the stored table that entry `rt` of `input` scans, if it scans one.
fn stored_of<'a>(st: &PlannerState<'a>, level: u32, scan: Option<&LogicalScan>) -> Result<Option<RelEstimate<'a>>> {
    let Some(scan) = scan else { return Ok(None) };
    if let Some(rel) = tree_of(st, level, scan)? {
        return Ok(Some(rel));
    }
    estimated_table(scan).map_or(Ok(None), |table| RelEstimate::of(st, table.oid))
}

/// The table `scan` reads, if something may be known of its size and values: a stored table or a system
/// catalog with indexes.
fn estimated_table(scan: &LogicalScan) -> Option<&TableRef> {
    match &scan.source {
        ScanSource::Table { table, is_virtual } if !is_virtual || crate::system_index::is_indexed_catalog(table.oid) => Some(table),
        ScanSource::Sample { table, .. } => Some(table),
        _ => None,
    }
}

/// The estimate of a whole inheritance tree, if `scan` reads one and it has statistics.
fn tree_of<'a>(st: &PlannerState<'a>, level: u32, scan: &LogicalScan) -> Result<Option<RelEstimate<'a>>> {
    match &scan.source {
        ScanSource::Table { table, is_virtual: false } if st.is_inherit_scan(level, scan.rt_index) => RelEstimate::of_tree(st, table.oid),
        _ => Ok(None),
    }
}

/// Groups that `rows` rows of `input` form on `exprs` (`estimate_num_groups`), and whether that is a guess.
pub(crate) fn groups(st: &PlannerState<'_>, input: &LogicalPlan, exprs: &[BoundExpr], rows: f64) -> Result<(f64, bool)> {
    let input = from_part(input);
    let single_rel_rows = (input.rels.len() == 1).then_some(rows);
    groups_among_with_rows(st, input.level, &|rt| scan_of(input, rt), exprs, rows, single_rel_rows)
}

/// The scan of range entry `rt` in the FROM clause of `input`.
pub(crate) fn scan_in(input: &LogicalPlan, rt: u32) -> Option<&LogicalScan> {
    scan_of(from_part(input), rt)
}

/// The share of the most common value.
pub(crate) fn most_common(key: &Values<'_>) -> f64 {
    key.common().and_then(|(_, f)| f.first()).map_or(0.0, |f| f64::from(*f))
}

/// [`groups`] of the rows of the scans at query level `level` that `find` gives by their range entries.
pub(crate) fn groups_among<'p>(st: &PlannerState<'_>, level: u32, find: &dyn Fn(u32) -> Option<&'p LogicalScan>, exprs: &[BoundExpr], rows: f64) -> Result<(f64, bool)> {
    groups_among_with_rows(st, level, find, exprs, rows, None)
}

fn groups_among_with_rows<'p>(
    st: &PlannerState<'_>,
    level: u32,
    find: &dyn Fn(u32) -> Option<&'p LogicalScan>,
    exprs: &[BoundExpr],
    rows: f64,
    single_rel_rows: Option<f64>,
) -> Result<(f64, bool)> {
    let rows = clamp_rows(rows);
    if exprs.is_empty() {
        return Ok((1.0, false));
    }
    let mut total = 1.0;
    let mut guess = false;
    let mut columns: Vec<ColumnRef> = Vec::new();
    let add = |columns: &mut Vec<ColumnRef>, c: ColumnRef| {
        if !columns.iter().any(|o| (o.rt_index, o.attnum) == (c.rt_index, c.attnum)) {
            columns.push(c);
        }
    };
    for e in exprs {
        if e.ty == TypeId::BOOL {
            total *= 2.0;
            continue;
        }
        let mut found = Vec::new();
        e.collect_columns(0, &mut found);
        if found.is_empty() && is_volatile(e) {
            return Ok((rows, guess));
        }
        // An expression that statistics were made over is one value of its own.
        if let Some(rt) = found.first().map(|c| c.rt_index).filter(|rt| found.iter().all(|c| c.rt_index == *rt)) {
            if let Some(id) = stored_of(st, level, find(rt))?.and_then(|rel| rel.expression_id(e)) {
                add(&mut columns, ColumnRef { levels_up: 0, rt_index: rt, attnum: id, pos: 0 });
                continue;
            }
        }
        found.into_iter().for_each(|c| add(&mut columns, c));
    }
    let mut rels: Vec<u32> = columns.iter().map(|c| c.rt_index).collect();
    rels.sort_unstable();
    rels.dedup();
    for rt in rels {
        let of_rel: Vec<i16> = columns.iter().filter(|c| c.rt_index == rt).map(|c| c.attnum).collect();
        let (mut tuples, mut left) = (rows, rows);
        let factors = match (find(rt), stored_of(st, level, find(rt))?) {
            (Some(scan), Some(rel)) => {
                for attnum in &of_rel {
                    let v = values_of_scan(st, level, scan, *attnum)?;
                    (tuples, left) = (v.tuples, single_rel_rows.map_or(v.rows, |r| r.min(v.tuples)));
                    guess |= v.distinct().1;
                }
                rel.distinct_factors(&of_rel)
            }
            (Some(scan), None) => {
                let mut factors = Vec::new();
                for attnum in &of_rel {
                    let v = values_of_scan(st, level, scan, *attnum)?;
                    (tuples, left) = (v.tuples, single_rel_rows.map_or(v.rows, |r| r.min(v.tuples)));
                    let (n, guessed) = v.distinct();
                    guess |= guessed;
                    factors.push(n);
                }
                factors
            }
            (None, _) => {
                guess = true;
                vec![DEFAULT_DISTINCT.min(rows); of_rel.len()]
            }
        };
        let mut distinct: f64 = factors.iter().product();
        let largest = factors.iter().copied().fold(1.0, f64::max);
        if tuples > 0.0 {
            let most = if factors.len() > 1 { (tuples * 0.1).max(largest).min(tuples) } else { tuples };
            distinct = distinct.min(most);
            if distinct > 0.0 && left < tuples {
                distinct *= 1.0 - ((tuples - left) / tuples).powf(tuples / distinct);
            }
            total *= clamp_rows(distinct);
        }
    }
    Ok((total.ceil().min(rows).max(1.0), guess))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats, StatSlot};
    use pgarbor_catalog::model::CatalogObject;
    use pgarbor_catalog::persist;
    use pgarbor_catalog::snapshot::CatalogSnapshot;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{BoolExpr, OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;

    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{CteDef, Estimate, ProjectNode, SeqScan};

    fn table_with_stats(
        kv: &mut pgarbor_common::MemKv,
        env: &pgarbor_catalog::CatalogEnv,
        name: &str,
        cols: &[(&str, TypeId)],
        make_stats: impl FnOnce(pgarbor_common::Oid) -> RelationStats,
    ) -> Result<(pgarbor_common::Oid, pgarbor_catalog::CatalogEnv)> {
        let mut oid = 0;
        let spec = CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: cols.iter().map(|(c, ty)| ColumnSpec::new(*c, *ty)).collect(),
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, _) = testing::run(kv, env, |t| {
            if let Some(created) = t.create_table(&spec)? {
                oid = created.table;
            }
            Ok(())
        })?;
        let stats = make_stats(oid);
        persist::put_object_version(kv, &CatalogObject::Stats(Arc::new(stats)), None)?;
        let next = env.with_snapshot(CatalogSnapshot::load(kv)?);
        Ok((oid, next))
    }

    fn scan_plan(rt: u32, oid: u32, name: &str, ncols: usize, quals: Vec<BoundExpr>) -> LogicalPlan {
        let table = TableRef {
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            alias: name.to_string(),
            ncols: ncols as u32,
            col_types: vec![TypeId::INT4; ncols],
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table { table, is_virtual: false },
                quals,
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: (1..=ncols as i16).map(|a| BoundExpr::column(0, rt, a, TypeId::INT4)).collect(),
            out: Vec::new(),
            rels: vec![rt],
            level: 0,
        }
    }

    fn op_expr(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef { op: 0, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
    }

    #[test]
    fn or_join_qual_uses_side_histograms() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (oid1, env) = table_with_stats(&mut kv, &env, "a", &[("x", TypeId::INT4)], |relation| RelationStats {
            relation,
            pages: 1,
            tuples: 150.0,
            columns: vec![ColumnStats {
                attnum: 1,
                inherited: false,
                null_frac: 0.0,
                width: 4,
                distinct: 15.0,
                slots: vec![StatSlot {
                    kind: KIND_HISTOGRAM,
                    op: 0,
                    collation: 0,
                    numbers: Vec::new(),
                    value_type: 0,
                    values: (0..=15).map(|i| Datum::Int4(i * 2)).collect(),
                }],
            }],
            ..RelationStats::default()
        })?;
        let (oid2, env) = table_with_stats(&mut kv, &env, "b", &[("y", TypeId::INT4)], |relation| RelationStats {
            relation,
            pages: 1,
            tuples: 100.0,
            columns: vec![ColumnStats {
                attnum: 1,
                inherited: false,
                null_frac: 0.0,
                width: 4,
                distinct: 10.0,
                slots: vec![StatSlot {
                    kind: KIND_HISTOGRAM,
                    op: 0,
                    collation: 0,
                    numbers: Vec::new(),
                    value_type: 0,
                    values: (0..=10).map(|i| Datum::Int4(i * 3)).collect(),
                }],
            }],
            ..RelationStats::default()
        })?;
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
        let left = scan_plan(1, oid1, "a", 1, Vec::new());
        let right = scan_plan(2, oid2, "b", 1, Vec::new());
        let qual = BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr {
                op: BoolOp::Or,
                args: vec![
                    op_expr(">", BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(5), TypeId::INT4)),
                    op_expr("<", BoundExpr::column(0, 2, 1, TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)),
                ],
            })),
            TypeId::BOOL,
        );
        let sel = selectivity(&st, &[qual], (&left, &right), (100.0, 60.0), false)?;
        assert!(sel > 0.90 && sel < 0.97, "expected ~0.94 from histograms, got {sel}");
        Ok(())
    }

    #[test]
    fn unanalyzed_small_table_keeps_five_groups_with_self_equality() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (oid, env) = table_with_stats(
            &mut kv,
            &env,
            "int8_tbl",
            &[("q1", TypeId::INT8), ("q2", TypeId::INT8)],
            |relation| RelationStats { relation, pages: 1, tuples: 5.0, ..RelationStats::default() },
        )?;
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
        let q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
        let scan = scan_plan(1, oid, "int8_tbl", 2, vec![op_expr("=", q2.clone(), q2.clone())]);
        let (n, _) = groups(&st, &scan, &[BoundExpr::column(0, 1, 1, TypeId::INT8), q2], 5.0)?;
        assert_eq!(n, 5.0);
        Ok(())
    }

    #[test]
    fn materialized_cte_scan_inherits_column_distinct_estimate() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (oid, env) = table_with_stats(&mut kv, &env, "tenk1", &[("unique1", TypeId::INT4)], |relation| RelationStats {
            relation,
            pages: 50,
            tuples: 10000.0,
            columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
            ..RelationStats::default()
        })?;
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
        let mut scan_node = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    oid,
                    schema: "public".to_string(),
                    name: "tenk1".to_string(),
                    alias: "b".to_string(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
        );
        scan_node.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
        scan_node.est = Estimate { rows: 10000.0, width: 4, ..Estimate::default() };
        let mut proj = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(scan_node, vec![BoundExpr::column(0, 1, 1, TypeId::INT4)]))),
            vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
        );
        proj.vars = vec![BoundExpr::column(0, 1, 1, TypeId::INT4)];
        proj.est = Estimate { rows: 10000.0, width: 4, ..Estimate::default() };
        st.ctes.push(CteDef {
            id: 0,
            name: "x".to_string(),
            body: CteBodyPlan::Query(proj),
            columns: vec![crate::plan::OutCol { name: "unique1".to_string(), ty: TypeId::INT4 }],
            materialize: true,
        });
        let cte_scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::Cte { cte_id: 0 },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let (n, guess) = groups(&st, &cte_scan, &[BoundExpr::column(0, 1, 1, TypeId::INT4)], 10000.0)?;
        assert_eq!(n, 10000.0);
        assert!(!guess);
        Ok(())
    }

    #[test]
    fn semi_join_equal_clamps_by_inner_join_bound() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (oid_l, env) = table_with_stats(&mut kv, &env, "p2_p3", &[("b", TypeId::INT4)], |relation| RelationStats {
            relation,
            pages: 1,
            tuples: 33.0,
            columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
            ..RelationStats::default()
        })?;
        let (oid_r, env) = table_with_stats(&mut kv, &env, "p1e_p3", &[("x", TypeId::INT4)], |relation| RelationStats {
            relation,
            pages: 1,
            tuples: 50.0,
            columns: vec![ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() }],
            ..RelationStats::default()
        })?;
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
        let left = scan_plan(1, oid_l, "p2_p3", 1, Vec::new());
        let right = scan_plan(2, oid_r, "p1e_p3", 1, Vec::new());
        let lv = values(&st, &left, &BoundExpr::column(0, 1, 1, TypeId::INT4), 33.0)?;
        let rv = values(&st, &right, &BoundExpr::column(0, 2, 1, TypeId::INT4), 2.0)?;
        // PG 18.7 `selfuncs.c:2421`: `min(2/33, 2 * 1/50) = 0.04`, giving `33 * 0.04 = 1.32` -> `rows=1`.
        let sel = equal(&lv, &rv, Some(2.0), None);
        assert!((sel - 0.04).abs() < 1e-9, "expected 0.04, got {sel}");
        assert_eq!(clamp_rows(33.0 * sel), 1.0);
        Ok(())
    }

    #[test]
    fn output_of_stops_at_multi_col_group_or_distinct_and_marks_single_distinct_unique() -> Result<()> {
        use crate::logical::{LogicalAggregate, LogicalDistinct, LogicalProject};

        let id = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let c_id = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let scan = scan_plan(1, 16384, "b", 2, Vec::new());

        // `GROUP BY b.id, b.c_id` (join:7355): stops at Aggregate instead of exposing base PK stats.
        let agg = LogicalPlan {
            node: LogicalNode::Aggregate(Box::new(LogicalAggregate {
                input: scan.clone(),
                group_exprs: vec![id.clone(), c_id.clone()],
                grouping_sets: None,
                aggrefs: Vec::new(),
                having: Vec::new(),
            })),
            vars: vec![id.clone(), c_id.clone()],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        let proj_agg = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject {
                input: agg,
                exprs: vec![id.clone(), c_id.clone()],
                n_visible: 2,
                has_srf: false,
            })),
            vars: vec![id.clone(), c_id.clone()],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        assert!(output_of(&proj_agg, 0).is_none());

        // `DISTINCT b.id, b.c_id` (join:7370): stops at Distinct instead of exposing base PK stats.
        let distinct_multi = LogicalPlan {
            node: LogicalNode::Distinct(Box::new(LogicalDistinct {
                input: scan.clone(),
                key_slots: vec![0, 1],
                on: false,
            })),
            vars: vec![id.clone(), c_id.clone()],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        assert!(output_of(&distinct_multi, 0).is_none());

        // `DISTINCT ON (id)` directly over a Scan (join:7391): unique even without a Project below Distinct.
        let distinct_one = LogicalPlan {
            node: LogicalNode::Distinct(Box::new(LogicalDistinct {
                input: scan,
                key_slots: vec![0],
                on: true,
            })),
            vars: vec![id.clone(), c_id],
            out: Vec::new(),
            rels: vec![1],
            level: 0,
        };
        assert!(matches!(output_of(&distinct_one, 0), Some(SubqueryOutput::Unique)));
        assert!(output_of(&distinct_one, 1).is_none());
        Ok(())
    }
}
