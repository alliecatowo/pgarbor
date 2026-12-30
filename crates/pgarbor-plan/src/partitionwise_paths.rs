use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::partition::{keeps_byte_order, key_items};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::append::{Input, Shape};
use crate::context::PlannerState;
use crate::inherit::{self, Member, Translation};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan};
use crate::partition_agg::PartNode;
use crate::paths::{Goal, Path, Rel};
use crate::placeholder::Computed;
use crate::plan::{NodeKind, OutCol, ProjectNode, SortKeySpec, TableRef};
use crate::wanted::Equal as Equivalence;

use super::{
    groups, implied_single_table_quals, named_in_part, parent_member_rows, parent_outer_rows,
    restate, same_eq_operands, tables, tied, translate, Equal, ParentRowsGuard, Table,
    PARENT_OUTER_ROWS,
};

/// The ways to get the rows of `lp` partition by partition, if that can be done.
pub(crate) fn paths(st: &mut PlannerState, lp: &LogicalPlan, goal: &Goal) -> Result<Option<Rel>> {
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
    if !tables(lp, lp.level, false, &[], &mut scans) || scans.len() < 2 {
        return Ok(None);
    }
    let snap = st.ctx.env.snapshot().clone();
    let Some((found, filter_quals)) = collect_tables(st, lp, &snap, scans)? else { return Ok(None) };
    let Some(width) = found.first().map(|t| t.keys.len()) else { return Ok(None) };
    let mut equal = Equal(vec![(0..found.len()).collect(); width]);
    if !tied(st, lp, &found, &mut equal).is_some_and(|all| equal.all(&all)) {
        return Ok(None);
    }
    let Some(members) = collect_members(st, lp, &found, &filter_quals)? else { return Ok(None) };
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
    let parent_rows = build_parent_rows(st, lp, &found, &members, &filter_quals)?;
    let mut inputs = Vec::with_capacity(joins.len());
    // Set when a nested join was split again: its parts became children of this one, so the rows of a top-level
    // partition no longer share a child and no grouping by its key is done part by part.
    let mut flattened = false;
    let equal = Rc::new(Equivalence::in_rows_of(lp));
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
        // The order that is wanted of all rows, in the terms of this part.
        let mut order = Vec::with_capacity(goal.order.len());
        for key in &goal.order {
            match translate(&key.expr, &to)? {
                Some(expr) => order.push(SortKeySpec { expr, ..key.clone() }),
                None => break,
            }
        }
        let keys = goal.order[..order.len()].to_vec();
        let wanted = Goal { order: order.clone(), any_sequence: goal.any_sequence, fraction: goal.fraction, ..Goal::default() };
        let mut frame: HashMap<(u32, u32), f64> = PARENT_OUTER_ROWS
            .with(|stack| stack.borrow().last().cloned().unwrap_or_default());
        for ((_, m), &rows) in parts.iter().zip(&parent_rows) {
            frame.insert((lp.level, m.rt), rows);
        }
        let rel = {
            let _guard = ParentRowsGuard::push(frame);
            crate::upper::paths(st, &one, wanted)?
        };
        let columns = Rc::new((one.vars.clone(), vars.clone(), out.clone()));
        // Each way to get the rows of this part, with the columns in the order of the whole.
        let mut of_part = Rel::new(goal.first_rows(), Rc::clone(&equal));
        for path in &rel.paths {
            let length = if goal.any_sequence {
                0
            } else {
                rel.equal.leading(&path.order, &order)
            };
            let in_whole = if goal.any_sequence {
                rel.equal.leading_in_any_sequence(&path.order, &order).into_iter().filter_map(|i| keys.get(i).cloned()).collect()
            } else {
                keys.iter().take(length).cloned().collect()
            };
            // A join of partitions that are partitioned in turn was split again: its parts are parts of this one.
            let made = if path.parts.is_empty() {
                of_columns(st, path, &columns)
            } else {
                flattened = true;
                let parts = path.parts.iter().map(|p| Rc::new(of_columns(st, p, &columns))).collect();
                Path { parts, prune: path.prune.clone(), ..of_columns(st, path, &columns) }
            };
            of_part.add(Path { order: in_whole, ..made });
        }
        inputs.push(Input { rel: of_part, keys });
    }
    // Whose key all rows of a part have in its partition: a grouping by it can be done part by part when the
    // grouping collation agrees with the partition key collation (checked by `partition_agg::covers`).
    // PG 18.7 `relnode.c::set_joinrel_partition_key_exprs`: for FULL JOIN both sides are nullable, so all
    // partition key exprs (including COALESCE) go into `nullable_partexprs`, leaving `partexprs` empty.
    // `group_by_has_partkey` only inspects `partexprs`, so FULL JOIN grouping uses partial partitionwise
    // aggregation (`Group -> Merge Append -> [Group -> Sort -> Merge Full Join]`) instead of full.
    for t in &found {
        let relation = snap.relation(t.table.oid);
        let Some(key) = relation.and_then(|r| r.partition_key.as_ref()) else { continue };
        let by_key = !t.nullable
            && !flattened
            && key.columns.iter().all(|a| *a > 0)
            && relation.is_some_and(|rel| !keeps_byte_order(st.ctx.env, rel));
        let keys = by_key.then(|| {
            t.keys.iter().zip(&t.collations).map(|(k, &coll)| k.clone().collated(coll)).collect()
        });
        st.partitioned_scans.insert((lp.level, t.scan.rt_index), PartNode::join(keys));
    }
    let rels: Vec<u32> = found.iter().map(|t| t.scan.rt_index).collect();
    let shape = Shape { vars: vars.clone(), out: out.clone(), rels: rels.clone(), ..Shape::default() };
    let mut rel = crate::append::paths(st, &inputs, goal, shape)?.with_equal(Rc::clone(&equal));
    if goal.first_rows() {
        let frac_shape = Rc::new(Shape { vars, out, rels, ..Shape::default() });
        add_first_rows_paths(st, &inputs, goal, &frac_shape, &mut rel)?;
    }
    Ok(Some(rel))
}

type RawScan<'p> = (&'p LogicalScan, &'p TableRef, bool, Vec<&'p BoundExpr>);
type CollectedTables<'p> = (Vec<Table<'p>>, Vec<Vec<&'p BoundExpr>>);

fn collect_tables<'p>(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    snap: &CatalogSnapshot,
    scans: Vec<RawScan<'p>>,
) -> Result<Option<CollectedTables<'p>>> {
    let mut found: Vec<Table> = Vec::with_capacity(scans.len());
    let mut filter_quals: Vec<Vec<&BoundExpr>> = Vec::with_capacity(scans.len());
    for (scan, table, nullable, fquals) in scans {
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
        filter_quals.push(fquals);
    }
    Ok(Some((found, filter_quals)))
}

fn collect_members(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    found: &[Table],
    filter_quals: &[Vec<&BoundExpr>],
) -> Result<Option<Vec<Vec<Member>>>> {
    // The members become range entries of the level of `lp`.
    let level = std::mem::replace(&mut st.cur_level, lp.level);
    let mut members: Vec<Vec<Member>> = Vec::with_capacity(found.len());
    for (t, fquals) in found.iter().zip(filter_quals) {
        if !fquals.is_empty() {
            let mut probe = t.scan.clone();
            probe.quals.extend(fquals.iter().map(|q| (*q).clone()));
            let pruned = inherit::members(st, &probe, t.table)?;
            if pruned.is_empty() {
                st.cur_level = level;
                return Ok(None);
            }
            if !t.nullable {
                members.push(pruned);
                continue;
            }
        }
        members.push(inherit::members(st, t.scan, t.table)?);
    }
    st.cur_level = level;
    Ok(Some(members))
}

fn build_parent_rows(
    st: &PlannerState,
    lp: &LogicalPlan,
    found: &[Table],
    members: &[Vec<Member>],
    filter_quals: &[Vec<&BoundExpr>],
) -> Result<Vec<f64>> {
    let implied = implied_single_table_quals(st, lp, found);
    let mut parent_rows: Vec<f64> = Vec::with_capacity(found.len());
    for (((t, of), fquals), imp) in found.iter().zip(members).zip(filter_quals).zip(&implied) {
        let rows = match parent_outer_rows(lp.level, t.scan.rt_index) {
            Some(existing) => existing,
            None => {
                let mut combined: Vec<&BoundExpr> = fquals.clone();
                for q in imp {
                    let dup = match &q.kind {
                        ExprKind::Op(o) => matches!(o.args.as_slice(), [lhs, rhs] if combined.iter().any(|e| same_eq_operands(lhs, rhs, e))),
                        _ => false,
                    };
                    if !dup {
                        combined.push(q);
                    }
                }
                parent_member_rows(st, t.scan, t.table, of, &combined)?.max(1.0)
            }
        };
        parent_rows.push(rows);
    }
    Ok(parent_rows)
}

fn add_first_rows_paths(
    st: &PlannerState,
    inputs: &[Input],
    goal: &Goal,
    frac_shape: &Rc<Shape>,
    rel: &mut Rel,
) -> Result<()> {
    let frac_inputs: Vec<Rc<Path>> = inputs
        .iter()
        .map(|i| i.rel.cheapest_part(goal.fraction).cloned())
        .collect::<Result<_>>()?;
    rel.add(crate::append::append(st, frac_inputs, Vec::new(), frac_shape));
    // Fractional Merge Append for each order found in inputs (PG `get_cheapest_fractional_path`).
    let common = inputs.iter().map(|i| i.keys.len()).min().unwrap_or(0).min(goal.order.len());
    let mut orders: Vec<Vec<SortKeySpec>> = Vec::new();
    for input in inputs {
        for path in &input.rel.paths {
            let keys = &input.keys[..common];
            let mut order = goal.order[..common].to_vec();
            order.truncate(input.rel.equal.leading(&path.order, keys));
            if goal.any_sequence {
                order = input
                    .rel
                    .equal
                    .leading_in_any_sequence(&path.order, keys)
                    .into_iter()
                    .filter_map(|i| goal.order.get(i).cloned())
                    .collect();
            }
            if !order.is_empty() && !orders.contains(&order) {
                orders.push(order);
            }
        }
    }
    for order in orders {
        let kept = goal.kept.filter(|_| !goal.any_sequence && order == goal.order);
        let mut sorted = Vec::with_capacity(inputs.len());
        for Input { rel: in_rel, keys } in inputs {
            let own: Vec<SortKeySpec> = order
                .iter()
                .filter_map(|o| goal.order.iter().position(|k| k == o).and_then(|i| keys.get(i)).cloned())
                .filter(|k| !in_rel.equal.redundant(&k.expr, &[]))
                .collect();
            let cheapest = in_rel.cheapest()?;
            let eff_frac = if goal.fraction >= 1.0 && cheapest.rows > 0.0 {
                goal.fraction / cheapest.rows
            } else {
                goal.fraction
            };
            let mut best: Option<Rc<Path>> = None;
            for path in in_rel.paths.iter().filter(|p| in_rel.equal.presorted(&p.order, &own) == own.len()) {
                let is_better = best.as_ref().is_none_or(|b| match path.disabled.cmp(&b.disabled) {
                    std::cmp::Ordering::Equal if eff_frac > 0.0 && eff_frac < 1.0 => {
                        path.cost.part(eff_frac).total_cmp(&b.cost.part(eff_frac)).is_lt()
                    }
                    std::cmp::Ordering::Equal => path
                        .cost
                        .total
                        .total_cmp(&b.cost.total)
                        .then_with(|| path.cost.startup.total_cmp(&b.cost.startup))
                        .is_lt(),
                    ord => ord.is_lt(),
                });
                if is_better {
                    best = Some(Rc::clone(path));
                }
            }
            sorted.push(match best {
                Some(path) => path,
                None => Rc::new(crate::paths::sort(st, cheapest, own, 0, 1.0, kept)),
            });
        }
        rel.add(crate::append::append(st, sorted, order, frac_shape));
    }
    Ok(())
}

/// The columns of a part and of the whole, which are the same rows.
type Columns = (Vec<BoundExpr>, Vec<BoundExpr>, Vec<OutCol>);

/// `path` with its columns in the order of the whole: a join has them in the order it pleases.
fn of_columns(st: &PlannerState, path: &Path, columns: &Rc<Columns>) -> Path {
    let columns = Rc::clone(columns);
    path.above(st, path.cost, move |st, node| {
        let (of_part, of_whole, out) = &*columns;
        let est = node.est;
        let mut part = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, of_part.clone()))), out.clone());
        part.vars.clone_from(of_whole);
        part.est = est;
        Ok(part)
    })
}
