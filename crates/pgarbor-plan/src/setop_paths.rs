//! Physical path builders and helpers for set operations (`UNION ALL`, `INTERSECT`, `EXCEPT`),
//! split from `setop.rs`.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind};
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::TypeId;

use crate::append::{Input, Shape};
use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::{LogicalPlan, LogicalSetOp};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{NodeKind, OutCol, PlanNode, ProjectNode, SetOpCmd, SetOpNode, SortKeySpec, SubqueryScan};
use crate::scan_cost::Cost;
use crate::sort_limit::sortable;
use crate::wanted::Equal;

use super::{children, flatten_projected_union, is_distinct_arm, is_window_arm, Child};

/// The columns of a node.
type Layout = Rc<(Vec<BoundExpr>, Vec<OutCol>)>;

/// `UNION ALL`, whose inputs PostgreSQL treats like the members of an inheritance tree (`flatten_simple_union_all`).
pub(super) fn union_all_paths(st: &mut PlannerState, s: &LogicalSetOp, leaves: &[&LogicalPlan], goal: &Goal) -> Result<Rel> {
    let orig_first = *leaves.first().ok_or_else(|| PgError::internal("UNION ALL without children (planner)"))?;
    let orig_vars = distinguishable(collated(orig_first.vars.clone(), &s.collations));
    let mut flat: Vec<std::borrow::Cow<'_, LogicalPlan>> = Vec::with_capacity(leaves.len());
    for lp in leaves {
        flatten_projected_union(st, lp, &mut flat);
    }
    let flat_refs: Vec<&LogicalPlan> = flat.iter().map(|c| c.as_ref()).collect();
    let leaves = flat_refs.as_slice();
    let first = *leaves.first().ok_or_else(|| PgError::internal("UNION ALL without children (planner)"))?;
    let vars = distinguishable(collated(first.vars.clone(), &s.collations));
    let shape = Shape { vars, out: first.out.clone(), ..Shape::default() };
    // The keys that are columns of the result (matched against the pre-flattening first branch
    // so callers asking for the outer projection's sort key still drive Merge Append below).
    let slots: Vec<usize> = goal.order.iter().map_while(|k| orig_vars.iter().position(|v| k.orders(v))).collect();
    let flattened = orig_vars != shape.vars;
    let remapped_order: Vec<SortKeySpec> = slots
        .iter()
        .zip(&goal.order)
        .filter_map(|(slot, k)| shape.vars.get(*slot).map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() }))
        .collect();
    let append_goal = if flattened && !remapped_order.is_empty() {
        let mut g = goal.clone();
        g.order = remapped_order;
        g
    } else {
        goal.clone()
    };
    let mut read: Vec<&LogicalPlan> = leaves.iter().copied().filter(|lp| !crate::append::is_empty(lp)).collect();
    if read.is_empty() {
        read.push(first);
    }
    // PG `prepunion.c` (`build_setop_child_paths`): keep a `Subquery Scan on "*SELECT* N"` boundary above
    // non-flattened `UNION ALL` arms (such as `SELECT DISTINCT`); `explain_scan` / `trivial_subqueryscan`
    // elides it again whenever the outer query reads all columns unchanged.
    let single_rt_vars = shape.vars.iter().all(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1));
    let wrap_distinct = single_rt_vars && read.len() >= 2 && read.iter().any(|lp| is_distinct_arm(lp));
    let wrap_window = read.len() >= 2 && read.iter().any(|lp| is_window_arm(lp));
    let mut inputs = Vec::with_capacity(read.len());
    for (idx, lp) in read.into_iter().enumerate() {
        let own = collated(lp.vars.clone(), &s.collations);
        let key = |(slot, k): (&usize, &SortKeySpec)| own.get(*slot).map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() });
        let keys: Vec<SortKeySpec> = slots.iter().zip(&goal.order).filter_map(key).collect();
        let below = Goal { order: keys.clone(), order_by: Vec::new(), every_order: false, ..goal.clone() };
        let mut rel = crate::upper::paths(st, lp, below)?;
        if st.setop_inputs.get(&lp.level) == Some(&false) {
            for path in &mut rel.paths {
                *path = Rc::new(Path { parts: Vec::new(), prune: None, ..Path::clone(path) });
            }
        }
        let wrap_window_arm = wrap_window && is_window_arm(lp);
        let wrap_arm = lp.width() > 0 && ((wrap_distinct && is_distinct_arm(lp)) || wrap_window_arm);
        if wrap_arm {
            let col_names: Vec<String> = lp.out.iter().map(|c| c.name.clone()).collect();
            let sub_level = st.enter_level(vec![(format!("*SELECT* {}", idx + 1), col_names)]);
            st.leave_level();
            let sub_vars: Vec<BoundExpr> = lp
                .out
                .iter()
                .enumerate()
                .map(|(i, c)| BoundExpr::column(0, 1, (i + 1) as i16, c.ty).collated(s.collations.get(i).copied().unwrap_or(0)))
                .collect();
            let wrapped = rel
                .paths
                .iter()
                .map(|path| {
                    let sub_vars = sub_vars.clone();
                    let out_cols = lp.out.clone();
                    let made = path.above(st, path.cost, move |st, child| {
                        let width = child.width();
                        let passed: Vec<BoundExpr> = child
                            .vars
                            .iter()
                            .enumerate()
                            .map(|(i, e)| BoundExpr::input_ref(i as u32, e.ty))
                            .collect();
                        let child_level = child.level;
                        let est = child.est;
                        let boundary = SubqueryScan { level: sub_level, rt_index: 1, width, merged: false, whole: false, copied: wrap_window_arm };
                        let mut projection = ProjectNode::new(child, passed);
                        projection.scan = Some(Box::new(boundary));
                        let mut node = st.new_node(NodeKind::Project(Box::new(projection)), out_cols.clone());
                        node.level = child_level;
                        node.vars = sub_vars.clone();
                        node.est = est;
                        Ok(node)
                    });
                    Rc::new(made)
                })
                .collect();
            rel.paths = wrapped;
        }
        inputs.push(Input { rel, keys });
    }
    let shape_vars = shape.vars.clone();
    let mut rel = crate::append::paths(st, &inputs, &append_goal, shape)?;
    if flattened {
        let remap = |order: &[SortKeySpec]| -> Vec<SortKeySpec> {
            order
                .iter()
                .map_while(|k| {
                    shape_vars
                        .iter()
                        .position(|v| k.orders(v))
                        .and_then(|i| orig_vars.get(i))
                        .map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() })
                })
                .collect()
        };
        for path in &mut rel.paths {
            if !path.order.is_empty() {
                *path = Rc::new(Path { order: remap(&path.order), ..Path::clone(path) });
            }
        }
        for path in &mut rel.partial {
            if !path.order.is_empty() {
                *path = Rc::new(Path { order: remap(&path.order), ..Path::clone(path) });
            }
        }
    }
    // PG `generate_union_paths` for UNION ALL: also offer Gather over the partial/parallel Append path.
    // Only safe when every child carries a driving scan, because `Gather`'s `serial` list indexes
    // `driving_scans()` and would otherwise execute scanless children (e.g. `Result`) in every worker.
    let all_have_driving = inputs.iter().all(|i| !i.rel.partial.is_empty());
    if st.parallel_mode_ok && rel.consider_parallel && all_have_driving
        && let Some(papath) = rel.partial.first().cloned()
            && let Some(mut gpath) = crate::append::gather_path(st, &papath) {
                // PG `generate_union_paths` passes the union rel's own row estimate to
                // `create_gather_path` rather than recomputing `partial_rows * divisor`, which
                // can exceed `Append(Gather, ...)` by rounding and lose the fuzzy tie-break.
                if let Some(best) = rel.paths.first() {
                    let old_rows = gpath.rows;
                    gpath.rows = best.rows;
                    gpath.cost.total += st.ctx.options.parallel.tuple_cost * (best.rows - old_rows);
                }
                rel.add(gpath);
            }
    Ok(rel)
}

/// The output columns of a set operation: those of its left input under the common collations.
pub(super) fn collated(vars: Vec<BoundExpr>, collations: &[Oid]) -> Vec<BoundExpr> {
    let collations = collations.iter().copied().chain(std::iter::repeat(0));
    vars.into_iter().zip(collations).map(|(v, c)| v.collated(c)).collect()
}

/// The left input may give one value twice (`SELECT x, x ... UNION ALL SELECT 1, 2`), but in the result they are two
/// columns. The nodes above find a column by its expression, so a repeated one gets a relabeling that changes neither
/// its value nor how EXPLAIN shows it.
pub(super) fn distinguishable(vars: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(vars.len());
    for mut var in vars {
        while out.contains(&var) {
            let (ty, collation) = (var.ty, var.collation);
            let plan = CastPlan { from: ty, to: ty, context: CastContext::Implicit, steps: vec![CastStep::Relabel] };
            var = BoundExpr::new(ExprKind::Cast(Box::new(CastExpr { arg: var, plan, form: CoercionForm::Implicit })), ty).collated(collation);
        }
        out.push(var);
    }
    out
}

/// INTERSECT / EXCEPT [ALL] (PG `generate_nonunion_paths`): a `SetOpNode` that hashes, or merges sorted inputs. The output
/// row has the layout of the left input.
pub(super) fn matched_paths(st: &mut PlannerState, s: &LogicalSetOp, cmd: SetOpCmd, goal: Goal) -> Result<Rel> {
    let exprs = collated(s.left.vars.clone(), &s.collations);
    let sorts = sortable(st, &exprs)?;
    let mut hashes = true;
    for e in &exprs {
        hashes &= pgarbor_types::compare::is_hashable(st.ctx.env, e.ty)?;
    }
    // Sorting takes the columns of a record as they come; the hash table takes all types that can be compared.
    let hashes = hashes || !sorts;
    let sides = children(st, &[&s.left, &s.right], &s.collations, sorts)?;
    let [left_orig, right_orig] = sides.as_slice() else { return Err(PgError::internal("a set operation without two inputs")) };
    let except = matches!(cmd, SetOpCmd::Except | SetOpCmd::ExceptAll);
    // Delegate capability validation, INTERSECT smaller-input swap, and strategy selection to PG `prepunion`.
    let (l_cheapest, r_cheapest) = (left_orig.rel.cheapest()?, right_orig.rel.cheapest()?);
    let col_types: Vec<TypeId> = s.left.out.iter().map(|c| c.ty).collect();
    let col_collations: Vec<Oid> = s.collations.iter().copied().chain(std::iter::repeat(0)).take(col_types.len()).collect();
    let group_clauses: Vec<crate::optimizer::prepunion::SortGroupClause> = col_types
        .iter()
        .map(|_| crate::optimizer::prepunion::SortGroupClause {
            tle_sort_group_ref: 0,
            eqop: 0,
            sortop: u32::from(sorts),
            nulls_first: false,
            hashable: hashes,
        })
        .collect();
    let mk_subquery = |rtindex: u32, side: &Child, cheapest: &Path| {
        let tlist: Vec<crate::optimizer::prepunion::SetOpTargetEntry> = s
            .left
            .out
            .iter()
            .zip(&col_collations)
            .enumerate()
            .map(|(i, (col, &coll))| crate::optimizer::prepunion::SetOpTargetEntry {
                expr: BoundExpr::column(0, rtindex, (i + 1) as i16, col.ty).collated(coll),
                resno: (i + 1) as i16,
                resname: col.name.clone(),
                ressortgroupref: 0,
                resjunk: false,
            })
            .collect();
        let path = crate::optimizer::prepunion::SetOpPath {
            kind: crate::optimizer::prepunion::SetOpPathKind::LeafPlaceholder { rtindex },
            cost: cheapest.cost,
            rows: cheapest.rows,
            width: cheapest.width,
            disabled_nodes: cheapest.disabled,
            pathkeys: Vec::new(),
            parallel_safe: cheapest.safe,
            parallel_workers: 0,
        };
        crate::optimizer::prepunion::SetOpSubquery {
            processed_tlist: tlist.clone(),
            parse_target_list: tlist,
            has_grouping_or_distinct: false,
            consider_parallel: false,
            has_lateral_refs: false,
            limit_tuples: -1.0,
            setop_pathkeys: (1..=col_types.len() as u32).collect(),
            paths: vec![path.clone()],
            partial_paths: Vec::new(),
            cheapest_total_path: Some(path),
            estimated_groups: Some(side.groups),
        }
    };
    let subqueries = vec![
        None,
        Some(mk_subquery(1, left_orig, l_cheapest)),
        Some(mk_subquery(2, right_orig, r_cheapest)),
    ];
    let op = crate::optimizer::prepunion::SetOperationStmt {
        op: if except {
            crate::optimizer::prepunion::SetOpKind::Except
        } else {
            crate::optimizer::prepunion::SetOpKind::Intersect
        },
        all: matches!(cmd, SetOpCmd::IntersectAll | SetOpCmd::ExceptAll),
        larg: crate::optimizer::prepunion::SetOpTree::Leaf(1),
        rarg: crate::optimizer::prepunion::SetOpTree::Leaf(2),
        col_types,
        col_collations,
        group_clauses,
    };
    let mut prep_root = crate::optimizer::prepunion::SetOpRoot {
        st,
        topop: &op,
        has_recursion: false,
        wt_param_id: -1,
        tuple_fraction: goal.fraction,
        has_outer_plan_params: false,
        query_pathkeys: Vec::new(),
        non_recursive_path: None,
        processed_tlist: Vec::new(),
        subqueries,
        plan_leaf: None,
        coerce_expr: None,
        estimate_groups: None,
    };
    let prep_rel = crate::optimizer::prepunion::plan_set_operations(&mut prep_root)?;
    let mut probe = match prep_rel.cheapest_total_path.as_ref().map(|p| &p.kind) {
        Some(crate::optimizer::prepunion::SetOpPathKind::SetOp { lpath, .. }) => Some(lpath.as_ref()),
        _ => None,
    };
    let swapped = loop {
        match probe.map(|p| &p.kind) {
            Some(crate::optimizer::prepunion::SetOpPathKind::SubqueryScan { rtindex, .. }) => break *rtindex == 2,
            Some(
                crate::optimizer::prepunion::SetOpPathKind::Sort { subpath, .. }
                | crate::optimizer::prepunion::SetOpPathKind::IncrementalSort { subpath, .. }
                | crate::optimizer::prepunion::SetOpPathKind::Projection { subpath, .. },
            ) => probe = Some(subpath.as_ref()),
            _ => break false,
        }
    };
    let (left, right) = if swapped { (right_orig, left_orig) } else { (left_orig, right_orig) };
    let (l, r) = (left.rel.cheapest()?, right.rel.cheapest()?);
    let groups = left.groups;
    let rows = match cmd {
        SetOpCmd::Except | SetOpCmd::Intersect => groups,
        SetOpCmd::ExceptAll => l.rows,
        SetOpCmd::IntersectAll => l.rows.min(r.rows),
    };
    let columns = exprs.len() as f64;
    let layout: Layout = Rc::new((distinguishable(exprs.clone()), s.left.out.clone()));
    let mut out = Rel::new(goal.first_rows(), Rc::default());
    let make = |st: &PlannerState, l: &Rc<Path>, r: &Rc<Path>, sorted: bool, cost: Cost| {
        let (l, r, layout, collations) = (Rc::clone(l), Rc::clone(r), Rc::clone(&layout), s.collations.clone());
        let (disabled, width) = (l.disabled + r.disabled, l.width);
        let path = Path::new(st, cost, rows, width, move |st| {
            // In the order of the query: the names of tables and sub-plans count from there.
            let (left, right) = if swapped {
                let right = r.build(st)?;
                (l.build(st)?, right)
            } else {
                (l.build(st)?, r.build(st)?)
            };
            check_same_row_shape(&left, &right)?;
            let kind = SetOpNode { cmd, sorted, left, right, collations: collations.clone() };
            let mut node = st.new_node(NodeKind::SetOp(Box::new(kind)), layout.1.clone());
            node.vars.clone_from(&layout.0);
            Ok(node)
        });
        Path { disabled, ..path }
    };
    let compared = |l: &Path, r: &Path| cpu_operator_cost() * (l.rows + r.rows) * columns;
    if hashes {
        let startup = l.cost.total + r.cost.total + compared(l, r);
        let mut path = make(st, l, r, false, Cost { startup, total: startup + cpu_operator_cost() * rows });
        let entry = (l.width / 8.0).ceil() * 8.0 + 16.0;
        path.disabled += u32::from(!st.ctx.options.enable_hashagg) + u32::from(entry * groups > st.ctx.options.hash_mem);
        out.add(path);
    }
    if sorts {
        // PostgreSQL takes no order for the right one if a column is the same in all rows.
        let sorted = |st: &PlannerState, side: &Child, cheapest: &Path| match side.rel.sorted(&side.keys, false) {
            Some(path) if side.keys.len() == side.columns.len() => Rc::clone(path),
            _ => Rc::new(crate::paths::sort(st, cheapest, side.columns.clone(), 0, 1.0, None)),
        };
        let (l, r) = (sorted(st, left, l), sorted(st, right, r));
        let total = l.cost.total + r.cost.total + compared(&l, &r) + cpu_operator_cost() * rows;
        let path = make(st, &l, &r, true, Cost { startup: l.cost.startup + r.cost.startup, total });
        let spec = |expr: BoundExpr| SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None };
        let order = Equal::default().needed(&distinguishable(exprs).into_iter().map(spec).collect::<Vec<_>>());
        out.add(Path { order, ..path });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Both inputs of a set operation must produce the same number of columns and the same types (the
/// binder inserted the casts; a mismatch here is a planner bug, reported as XX000).
pub(crate) fn check_same_row_shape(a: &PlanNode, b: &PlanNode) -> Result<()> {
    if a.width() != b.width() {
        return Err(PgError::internal(format!(
            "set operation inputs have {} and {} columns (planner)",
            a.width(),
            b.width()
        )));
    }
    if a.out_types() != b.out_types() {
        return Err(PgError::internal("set operation inputs have different column types (planner)"));
    }
    Ok(())
}
