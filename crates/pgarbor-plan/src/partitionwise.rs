//! `enable_partitionwise_join`: a join of tables that are partitioned alike, on their partition keys, is done for each
//! set of matching partitions by itself and the results are appended (PG `try_partitionwise_join`).
//!
//! Every table of the FROM clause takes part: joins of some partitioned tables with other ones are planned as usual, and
//! so are joins of tables where a partition of one can have the keys of two partitions of another.
use std::rc::Rc;

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::partition::{keeps_byte_order, key_items, key_orders};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ColumnRef, ExprKind};
use pgarbor_types::TypeId;

use crate::context::PlannerState;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::partition_agg::PartNode;
use crate::partprune::{PartitionBounds, Side};
use crate::paths::Goal;
use crate::placeholder::Computed;
use crate::plan::{OutCol, JoinType, NodeKind, PlanNode, ProjectNode, TableRef};

/// The access methods (btree, hash) whose operators say two keys are equal, with the strategy that does.
const EQUALITIES: [(u32, i16); 2] = [(403, 3), (405, 1)];

/// A partitioned table of the FROM clause.
struct Table<'p> {
    scan: &'p LogicalScan,
    table: &'p TableRef,
    /// The partition key, in terms of the table's range entry.
    keys: Vec<BoundExpr>,
    bounds: Rc<PartitionBounds>,
    /// `partcollation` of each key.
    collations: Vec<Oid>,
    /// An outer join or antijoin can lack a row of this table.
    nullable: bool,
}

/// The scans of a join tree, or `false` if it has other parts.
fn tables<'p>(lp: &'p LogicalPlan, level: u32, nullable: bool, out: &mut Vec<(&'p LogicalScan, &'p TableRef, bool)>) -> bool {
    if lp.level != level {
        return false;
    }
    match &lp.node {
        LogicalNode::Join(j) => {
            let (left, right) = match j.join_type {
                JoinType::Inner | JoinType::Semi => (false, false),
                JoinType::Left | JoinType::Anti => (false, true),
                JoinType::Right => (true, false),
                JoinType::Full => (true, true),
            };
            !j.quals.iter().any(has_subquery)
                && tables(&j.left, level, nullable || left, out)
                && tables(&j.right, level, nullable || right, out)
        }
        LogicalNode::Filter(f) => !f.quals.iter().any(has_subquery) && tables(&f.input, level, nullable, out),
        LogicalNode::Scan(scan) => match &scan.source {
            ScanSource::Table { table, is_virtual: false }
                if !scan.with_rowid && scan.system.is_empty() && scan.policies.is_empty() && !scan.quals.iter().any(has_subquery) =>
            {
                out.push((scan, table, nullable));
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn has_subquery(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
}

/// `e` without casts that leave the value as it is.
fn bare(mut e: &BoundExpr) -> &BoundExpr {
    while let ExprKind::Cast(cast) = &e.kind {
        if !cast.plan.is_noop() {
            break;
        }
        e = &cast.arg;
    }
    e
}

/// Which keys of which tables are known to be equal: for each key position, a set number by table.
#[derive(Clone)]
struct Equal(Vec<Vec<usize>>);

impl Equal {
    fn join(&mut self, key: usize, a: usize, b: usize) {
        if let Some(sets) = self.0.get_mut(key) {
            let (from, to) = (sets[a], sets[b]);
            sets.iter_mut().filter(|s| **s == from).for_each(|s| *s = to);
        }
    }

    fn all(&self, of: &[usize]) -> bool {
        self.0.iter().all(|sets| of.windows(2).all(|w| sets[w[0]] == sets[w[1]]))
    }
}

/// The pairs of (key position, table, table) that the conjuncts of `quals` say are equal.
fn equalities(st: &PlannerState, tables: &[Table], quals: &[BoundExpr], out: &mut Vec<(usize, usize, usize)>) {
    for q in quals {
        if let ExprKind::Bool(b) = &q.kind {
            if b.op == pgarbor_sql::ir::BoolOp::And {
                equalities(st, tables, &b.args, out);
            }
            continue;
        }
        let ExprKind::Op(o) = &q.kind else { continue };
        let [a, b] = o.args.as_slice() else { continue };
        if !EQUALITIES.iter().any(|(am, strategy)| !st.ctx.env.families_of(o.op.op, *am, *strategy).is_empty()) {
            continue;
        }
        let column = |e: &BoundExpr| {
            let e = bare(e);
            tables.iter().enumerate().find_map(|(t, table)| Some((table.keys.iter().position(|k| same(bare(k), e))?, t)))
        };
        // The column that `FULL JOIN ... USING` makes of the keys of both sides is a key as well.
        let of = |e: &BoundExpr| match &bare(e).kind {
            ExprKind::Coalesce(args) => {
                let mut found = args.iter().map(column);
                let first = found.next().flatten()?;
                found.all(|other| other.is_some_and(|(i, _)| i == first.0)).then_some(first)
            }
            _ => column(e),
        };
        if let (Some((i, a)), Some((j, b))) = (of(a), of(b)) {
            // PG `have_partkey_equi_join`: the clause's collation is the key's `partcollation`, and its operator
            // belongs to the key's operator family. Rows the clause calls equal then share a partition.
            let families: Vec<Oid> = EQUALITIES.iter().flat_map(|(am, s)| st.ctx.env.families_of(o.op.op, *am, *s)).collect();
            let agrees = |t: usize| {
                let Some(rel) = tables.get(t).and_then(|table| st.ctx.env.snapshot().relation(table.table.oid)) else {
                    return false;
                };
                // A table of an older build, placed in byte order under an ICU collation (`placed_by_collation`),
                // does not keep a row where the bounds of another table with its key would.
                let placed = key_orders(st.ctx.env, rel);
                key_items(st.ctx.env, rel).get(i).zip(placed.get(i)).is_some_and(|(item, &(_, placed))| {
                    item.collation == placed
                        && item.collation == o.op.collation
                        && index_am::opclass_family(st.ctx.env, item.opclass).is_some_and(|f| families.contains(&f))
                })
            };
            if i == j && a != b && agrees(a) && agrees(b) {
                out.push((i, a, b));
            }
        }
    }
}

/// A nondeterministic collation, which calls different strings equal.
pub(crate) fn merging(env: &CatalogEnv, collation: Oid) -> bool {
    env.collation_info(collation).is_some_and(|c| !c.builtin && !c.deterministic)
}

/// Whether the rows that group together by the partition key columns of `rel` are in one partition: not so
/// where the key partitions by another collation than the one a column merges values with.
pub(crate) fn groups_stay_together(env: &CatalogEnv, rel: &Relation) -> bool {
    !keeps_byte_order(env, rel)
        && key_items(env, rel).iter().all(|item| item.collation == item.type_collation || !merging(env, item.type_collation))
}

pub(crate) fn same(a: &BoundExpr, b: &BoundExpr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Column(a), ExprKind::Column(b)) => a.levels_up == b.levels_up && a.rt_index == b.rt_index && a.attnum == b.attnum,
        _ => a == b,
    }
}

/// Whether the conditions of the tree keep every row with the rows of its own partition. Gives the tables of the
/// subtree; `equal` collects what is known about their keys. The sides of an outer join must each be tied together by
/// their own conditions, and its condition ties one side to the other.
fn tied(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], equal: &mut Equal) -> Option<Vec<usize>> {
    let mut pairs = Vec::new();
    match &lp.node {
        LogicalNode::Join(j) => {
            let left = tied(st, &j.left, tables, equal)?;
            let right = tied(st, &j.right, tables, equal)?;
            equalities(st, tables, &j.quals, &mut pairs);
            let inner = j.join_type == JoinType::Inner;
            if !inner {
                if !equal.all(&left) || !equal.all(&right) {
                    return None;
                }
                pairs.retain(|(_, a, b)| (left.contains(a) && right.contains(b)) || (left.contains(b) && right.contains(a)));
            }
            pairs.into_iter().for_each(|(k, a, b)| equal.join(k, a, b));
            let all: Vec<usize> = left.into_iter().chain(right).collect();
            (inner || equal.all(&all)).then_some(all)
        }
        LogicalNode::Filter(f) => {
            let all = tied(st, &f.input, tables, equal)?;
            equalities(st, tables, &f.quals, &mut pairs);
            pairs.into_iter().for_each(|(k, a, b)| equal.join(k, a, b));
            Some(all)
        }
        LogicalNode::Scan(scan) => Some(vec![tables.iter().position(|t| t.scan.rt_index == scan.rt_index)?]),
        _ => None,
    }
}

/// The partitions that are joined, or `None` if the tables do not divide the keys in a way that lets their partitions be
/// joined by pairs: the place of each table's partition in each pair.
fn groups(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], members: &[Vec<Member>]) -> Result<Option<Vec<Vec<Option<usize>>>>> {
    let Some(first) = tables.first().map(|t| &*t.bounds) else { return Ok(None) };
    if tables.iter().all(|t| first.same_as(&t.bounds)) {
        return Ok(Some((0..first.parts.len()).map(|place| vec![Some(place); tables.len()]).collect()));
    }
    if !tables.iter().all(|t| first.mergeable(&t.bounds)) {
        return Ok(None);
    }
    match side(st, lp, tables, members)? {
        Some(side) => Ok(Some(side.groups(st.ctx.env, first)?)),
        None => Ok(None),
    }
}

/// The join tree `lp` as a side of a join, divided into partitions.
fn side(st: &PlannerState, lp: &LogicalPlan, tables: &[Table], members: &[Vec<Member>]) -> Result<Option<Side>> {
    pgarbor_common::stack::check()?;
    Ok(match &lp.node {
        LogicalNode::Join(j) => {
            let (keep_left, keep_right) = match j.join_type {
                JoinType::Inner | JoinType::Semi => (false, false),
                JoinType::Left | JoinType::Anti => (true, false),
                JoinType::Right => (false, true),
                JoinType::Full => (true, true),
            };
            let (Some(left), Some(right)) = (side(st, &j.left, tables, members)?, side(st, &j.right, tables, members)?) else {
                return Ok(None);
            };
            match tables.first() {
                Some(t) => t.bounds.merge_sides(st.ctx.env, left, right, keep_left, keep_right)?,
                None => None,
            }
        }
        LogicalNode::Filter(f) => side(st, &f.input, tables, members)?,
        LogicalNode::Scan(scan) => {
            let Some(at) = tables.iter().position(|t| t.scan.rt_index == scan.rt_index) else { return Ok(None) };
            let (Some(t), Some(of)) = (tables.get(at), members.get(at)) else { return Ok(None) };
            let live: Vec<usize> = of.iter().map(|m| m.place).collect();
            Some(t.bounds.side(at, tables.len(), &live))
        }
        _ => None,
    })
}

/// `e` in terms of the members. `None` if it needs more of a table than its columns.
fn translate(e: &BoundExpr, to: &[(u32, &Translation)]) -> Result<Option<BoundExpr>> {
    let whole = e.any(&mut |x| {
        matches!(&x.kind, ExprKind::Column(ColumnRef { levels_up: 0, rt_index, attnum, .. }) if *attnum <= 0 && to.iter().any(|(rt, _)| rt == rt_index))
    });
    if whole {
        return Ok(None);
    }
    let mut e = e.clone();
    for (_, columns) in to {
        e = columns.apply(e)?;
    }
    Ok(Some(e))
}

fn translate_all(exprs: &mut [BoundExpr], to: &[(u32, &Translation)]) -> Result<bool> {
    for e in exprs {
        match translate(e, to)? {
            Some(new) => *e = new,
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// Make `lp` a join of the members, one for each table. `false` if it cannot be done.
fn restate(st: &PlannerState, lp: &mut LogicalPlan, parts: &[(&Table, &Member)], to: &[(u32, &Translation)]) -> Result<bool> {
    if !translate_all(&mut lp.vars, to)? {
        return Ok(false);
    }
    for rt in &mut lp.rels {
        if let Some((_, m)) = parts.iter().find(|(t, _)| t.scan.rt_index == *rt) {
            *rt = m.rt;
        } else if let Some((_, columns)) = to.iter().find(|(from, _)| from == rt) {
            *rt = columns.entry();
        }
    }
    lp.rels.sort_unstable();
    Ok(match &mut lp.node {
        LogicalNode::Join(j) => {
            for column in j.above.iter_mut().flatten() {
                let moved = translate(&BoundExpr::column(0, column.0, column.1, TypeId::of(0)), to)?;
                if let Some(BoundExpr { kind: ExprKind::Column(c), .. }) = moved {
                    *column = (c.rt_index, c.attnum);
                }
            }
            translate_all(&mut j.quals, to)? && restate(st, &mut j.left, parts, to)? && restate(st, &mut j.right, parts, to)?
        }
        LogicalNode::Filter(f) => translate_all(&mut f.quals, to)? && restate(st, &mut f.input, parts, to)?,
        LogicalNode::Scan(scan) => {
            let Some((t, m)) = parts.iter().find(|(t, _)| t.scan.rt_index == scan.rt_index) else {
                return Err(PgError::internal("a partitioned table without a partition"));
            };
            **scan = inherit::member_scan(st, scan, t.table, m)?;
            // A condition can read a value of a merged sub-query that is computed there.
            translate_all(&mut scan.quals, to)?
        }
        _ => false,
    })
}

/// A range entry of its own for each of the values `named` in one part of the join.
fn named_in_part(st: &mut PlannerState, level: u32, named: &[(u32, Rc<Computed>)]) -> Result<Vec<(u32, u32, Translation)>> {
    let Some(names) = st.range_names.get_mut(level as usize) else { return Err(PgError::internal("a query level without names")) };
    let mut out = Vec::with_capacity(named.len());
    for (rt, computed) in named {
        let name = (*rt as usize).checked_sub(1).and_then(|i| names.get(i)).cloned().unwrap_or_default();
        names.push(name);
        let last = computed.exprs.iter().map(|(attnum, _)| *attnum).max().unwrap_or(0);
        let own = names.len() as u32;
        out.push((*rt, own, Translation::renamed(*rt, own, last)));
    }
    Ok(out)
}

/// The plan of `lp` partition by partition, if that can be done.
pub(crate) fn plan(st: &mut PlannerState, lp: &LogicalPlan, goal: &Goal) -> Result<Option<PlanNode>> {
    if !st.ctx.options.enable_partitionwise_join || !matches!(lp.node, LogicalNode::Join(_) | LogicalNode::Filter(_)) {
        return Ok(None);
    }
    pgarbor_common::stack::check()?;
    // The values of merged sub-queries that these rows have. A whole row is not told apart by partition.
    let named: Vec<(u32, Rc<Computed>)> = lp.rels.iter().filter_map(|rt| Some((*rt, st.computed.get(&(lp.level, *rt))?.clone()))).collect();
    if named.iter().any(|(_, c)| c.exprs.iter().any(|(attnum, _)| *attnum <= 0)) {
        return Ok(None);
    }
    let (mut vars, mut out) = (lp.vars.clone(), lp.out.clone());
    for (rt, c) in &named {
        for (attnum, e) in &c.exprs {
            vars.push(BoundExpr::column(0, *rt, *attnum, e.ty).collated(e.collation));
            out.push(OutCol { name: "?column?".into(), ty: e.ty });
        }
    }
    let mut scans = Vec::new();
    if !tables(lp, lp.level, false, &mut scans) || scans.len() < 2 {
        return Ok(None);
    }
    let snap = st.ctx.env.snapshot().clone();
    let mut found: Vec<Table> = Vec::with_capacity(scans.len());
    for (scan, table, nullable) in scans {
        if !st.is_inherit_scan(lp.level, scan.rt_index) || !snap.is_partitioned(table.oid) {
            return Ok(None);
        }
        let Some(rel) = snap.relation(table.oid) else { return Ok(None) };
        let Some(key) = &rel.partition_key else { return Ok(None) };
        if keeps_byte_order(st.ctx.env, rel) {
            return Ok(None);
        }
        let bounds = st.partition_bounds(rel)?;
        let mut exprs = key.exprs.iter();
        let mut keys = Vec::with_capacity(key.columns.len());
        for attnum in &key.columns {
            let expr = match *attnum {
                0 => match exprs.next() {
                    Some(stored) => crate::bitmap::key_expr(st, stored, table.oid, scan.rt_index)?,
                    None => None,
                },
                a => {
                    let ty = rel.columns.iter().find(|c| c.attnum == a).map(|c| c.type_id);
                    ty.map(|ty| BoundExpr::column(0, scan.rt_index, a, ty))
                }
            };
            let Some(expr) = expr else { return Ok(None) };
            keys.push(expr);
        }
        let collations = key_items(st.ctx.env, rel).iter().map(|item| item.collation).collect();
        found.push(Table { scan, table, keys, bounds, collations, nullable });
    }
    let Some(width) = found.first().map(|t| t.keys.len()) else { return Ok(None) };
    let mut equal = Equal(vec![(0..found.len()).collect(); width]);
    if !tied(st, lp, &found, &mut equal).is_some_and(|all| equal.all(&all)) {
        return Ok(None);
    }
    // The members become range entries of the level of `lp`.
    let level = std::mem::replace(&mut st.cur_level, lp.level);
    let members: Result<Vec<Vec<Member>>> = found.iter().map(|t| inherit::members(st, t.scan, t.table)).collect();
    st.cur_level = level;
    let members = members?;
    let Some(groups) = groups(st, lp, &found, &members)? else { return Ok(None) };
    let mut joins = Vec::with_capacity(groups.len());
    'groups: for group in groups {
        let mut parts = Vec::with_capacity(found.len());
        let mut lacking = false;
        for ((t, of), place) in found.iter().zip(&members).zip(group) {
            match of.iter().find(|m| Some(m.place) == place) {
                Some(m) => parts.push((t, m)),
                // A table without which there is no row.
                None if !t.nullable => continue 'groups,
                None => lacking = true,
            }
        }
        // An outer join with a side that has no partition here is not split.
        if lacking {
            return Ok(None);
        }
        joins.push(parts);
    }
    if joins.is_empty() {
        return Ok(None);
    }
    let mut children = Vec::with_capacity(joins.len());
    // Set when a nested join was split again: its parts became children of this one, so the rows of a top-level
    // partition no longer share a child and no grouping by its key is done part by part.
    let mut flattened = false;
    for parts in joins {
        let mut to: Vec<(u32, &Translation)> = parts.iter().map(|(t, m)| (t.scan.rt_index, &m.columns)).collect();
        let own = named_in_part(st, lp.level, &named)?;
        to.extend(own.iter().map(|(rt, _, columns)| (*rt, columns)));
        for ((_, computed), (_, rt, _)) in named.iter().zip(&own) {
            let mut exprs = computed.exprs.clone();
            for (_, e) in &mut exprs {
                match translate(e, &to)? {
                    Some(new) => *e = new,
                    None => return Ok(None),
                }
            }
            let member = |m: &u32| parts.iter().find(|(t, _)| t.scan.rt_index == *m).map_or(*m, |(_, of)| of.rt);
            let members = computed.members.iter().map(member).collect();
            st.computed.insert((lp.level, *rt), Rc::new(Computed { exprs, members }));
        }
        let mut one = lp.clone();
        one.vars.clone_from(&vars);
        if !restate(st, &mut one, &parts, &to)? {
            return Ok(None);
        }
        for (_, m) in &parts {
            if snap.is_partitioned(m.table) {
                st.note_inherit_scan(lp.level, m.rt);
            }
        }
        // Where only the first rows are asked for, each part is joined the way that gives them soonest.
        let part = Goal::part(if goal.order.is_empty() { goal.fraction } else { 0.0 });
        let mut node = crate::planner::plan_goal(st, &one, part)?;
        // A join of partitions that are partitioned in turn was split again: its parts are parts of this one.
        if let NodeKind::Append(inner) = &mut node.kind {
            if inner.prune.is_none() && !inner.rels.is_empty() && inner.rels.iter().all(|rt| one.rels.contains(rt)) {
                for mut part in inner.children.drain(..) {
                    part.vars.clone_from(&vars);
                    children.push(part);
                }
                flattened = true;
                continue;
            }
        }
        // A join has its columns in the order it pleases; the parts of an Append have the same order.
        let est = node.est;
        let mut part = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, one.vars))), out.clone());
        part.vars.clone_from(&vars);
        part.est = est;
        children.push(part);
    }
    // Whose key all rows of a part have in its partition: a grouping by it can be done part by part. For the other
    // tables the parts are aggregated only as far as their states.
    for t in &found {
        let relation = snap.relation(t.table.oid);
        let Some(key) = relation.and_then(|r| r.partition_key.as_ref()) else { continue };
        let by_key = !t.nullable
            && !flattened
            && key.columns.iter().all(|a| *a > 0)
            && relation.is_some_and(|rel| groups_stay_together(st.ctx.env, rel));
        st.partitioned_scans.insert((lp.level, t.scan.rt_index), PartNode::join(by_key.then(|| t.keys.clone())));
    }
    let rels = found.iter().map(|t| t.scan.rt_index).collect();
    Ok(Some(inherit::append(st, children, rels, vars, out)?))
}
