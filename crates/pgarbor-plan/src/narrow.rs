//! Rows cut down to what the nodes above them read (PG `make_tlist_from_pathtarget`, `use_physical_tlist`,
//! `CP_SMALL_TLIST`, `CP_EXACT_TLIST` of `createplan.c`).
//!
//! The planner builds every node with all the slots its input has. This pass goes over the finished tree from the top,
//! with the slots the parent reads. A scan learns which columns it has to decode (`needed`). A node that keeps rows (a
//! sort, the table of a hash join, `Materialize`, a window's rows) gets a `Project` below it, which EXPLAIN does not show,
//! that leaves only the slots read above. So does a join below another node than a projection, as joins project in
//! PostgreSQL.
//!
//! It runs before `explain::annotate_plan` and `setrefs::finalize`: expressions find their slots by `PlanNode::vars`, so
//! only positional references (`InputRef`, `key_slots`, the slots of row locks) are renumbered here.
use std::collections::HashMap;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, SubLinkKind};
use pgarbor_types::physical::typical_width;

use crate::context::PlannerState;
use crate::index::unread_attnum;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::{CteBodyPlan, NodeKind, PlanNode};
use crate::pushdown::is_volatile;
use crate::relstats::RelEstimate;
use crate::setrefs::{ensure_out, for_each_expr_mut, Scope};

#[path = "narrow_cut.rs"]
mod narrow_cut;

#[cfg(test)]
#[path = "narrow_tests.rs"]
mod tests;

/// Note at every join and table scan of the FROM and WHERE part `plan` of a query which columns are read above it, for the
/// width of its rows (PG `attr_needed`). `above` are those read outside of WHERE and ON.
pub(crate) fn note_above(st: &PlannerState, plan: &mut LogicalPlan, mut above: Vec<(u32, i16)>) {
    above.sort_unstable();
    above.dedup();
    let columns = |quals: &[BoundExpr]| {
        let mut found = Vec::new();
        quals.iter().for_each(|q| q.collect_columns(0, &mut found));
        found.into_iter().map(|c| (c.rt_index, c.attnum)).collect::<Vec<(u32, i16)>>()
    };
    match &mut plan.node {
        LogicalNode::Join(j) => {
            let mut below = above.clone();
            j.above = Some(above);
            below.extend(columns(&j.quals));
            below.extend(crate::placeholder::sources(st, plan.level, &below));
            note_above(st, &mut j.left, below.clone());
            note_above(st, &mut j.right, below);
        }
        LogicalNode::Filter(f) => {
            f.above = Some(above.clone());
            above.extend(columns(&f.quals));
            note_above(st, &mut f.input, above);
        }
        LogicalNode::Scan(scan) => {
            let rt = scan.rt_index;
            above.extend(crate::placeholder::sources(st, plan.level, &above));
            if let Some(reads) = &mut scan.reads {
                reads.above = above.into_iter().filter(|c| c.0 == rt).map(|c| c.1).collect();
            }
        }
        _ => {}
    }
}

const ROW_IDENTITY_WIDTH: f64 = 6.0;

/// Bytes of the columns `attnums` of a table; `None` for all of them.
fn columns_width(st: &PlannerState<'_>, table: Oid, attnums: Option<&[i16]>) -> Result<f64> {
    let system = attnums.map_or(0, |a| a.iter().filter(|a| **a == crate::planner::CTID_ATTNUM).count());
    Ok(RelEstimate::of(st, table)?.map_or(0.0, |rel| rel.width(attnums)) + ROW_IDENTITY_WIDTH * system as f64)
}

fn whole(width: f64) -> u32 {
    width.round().clamp(0.0, f64::from(u32::MAX)) as u32
}

/// Give the scan `node` of `table` the width of the columns read above it.
pub(crate) fn set_scan_width(st: &PlannerState<'_>, node: &mut PlanNode, table: Oid, scan: &LogicalScan) -> Result<()> {
    if let Some(reads) = &scan.reads {
        node.est.width = whole(columns_width(st, table, Some(&reads.above))?);
    }
    Ok(())
}

/// The width of the rows of a join, if the columns read above it are known.
pub(crate) fn join_width(st: &PlannerState<'_>, j: &LogicalJoin) -> Result<Option<u32>> {
    let Some(above) = &j.above else { return Ok(None) };
    let mut width = 0.0;
    for side in [&j.left, &j.right] {
        for &rt in &side.rels {
            let attnums: Vec<i16> = above.iter().filter(|c| c.0 == rt).map(|c| c.1).collect();
            width += match scan_of(side, rt).map(|s| &s.source) {
                Some(ScanSource::Table { table, is_virtual: false } | ScanSource::Sample { table, .. }) => {
                    columns_width(st, table.oid, Some(&attnums))?
                }
                _ => {
                    let read = |v: &&BoundExpr| {
                        matches!(&v.kind, ExprKind::Column(c) if c.rt_index == rt && (attnums.contains(&c.attnum) || attnums.contains(&0)))
                    };
                    side.vars.iter().filter(read).map(|v| typical_width(st.ctx.env, v.ty) as f64).sum()
                }
            };
        }
    }
    Ok(Some(whole(width)))
}

/// The scan of range entry `rt` in a tree of joins.
pub(crate) fn scan_of(plan: &LogicalPlan, rt: u32) -> Option<&LogicalScan> {
    match &plan.node {
        LogicalNode::Scan(scan) => (scan.rt_index == rt).then_some(scan.as_ref()),
        LogicalNode::Join(j) => scan_of(&j.left, rt).or_else(|| scan_of(&j.right, rt)),
        LogicalNode::Filter(f) => scan_of(&f.input, rt),
        _ => None,
    }
}

/// What the parent makes of slots it does not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// It projects: they cost nothing.
    Projects,
    /// It passes over the rows, so a scan may return them as they are.
    Loose,
    /// It keeps the rows.
    Small,
    /// It refers to the slots by position: exactly those asked for, in that order.
    Exact,
}

/// The slots of a node after the pass.
struct Cut {
    /// By old slot: the new one, if it is still there.
    map: Vec<Option<usize>>,
    /// Bytes of each new slot.
    widths: Vec<f64>,
}

impl Cut {
    fn same(widths: Vec<f64>) -> Cut {
        Cut { map: (0..widths.len()).map(Some).collect(), widths }
    }

    fn slot(&self, old: usize) -> Result<usize> {
        let slot = self.map.get(old).copied().flatten();
        slot.ok_or_else(|| PgError::internal("a plan node reads a slot its input does not have"))
    }
}

/// Slots an expression list reads, each once, in the order it names them.
#[derive(Default)]
struct Slots(Vec<usize>);

impl Slots {
    fn of(slots: &[usize]) -> Slots {
        Slots(slots.to_vec())
    }

    fn add(&mut self, slot: usize) {
        if !self.0.contains(&slot) {
            self.0.push(slot);
        }
    }

    fn add_all(&mut self, slots: impl IntoIterator<Item = usize>) {
        slots.into_iter().for_each(|s| self.add(s));
    }
}

/// Cut the rows of the whole statement: `root`, its sub-plans and its CTEs.
pub(crate) fn cut_plan(st: &mut PlannerState<'_>, root: &mut PlanNode) -> Result<()> {
    let mut subplans = std::mem::take(&mut st.subplans);
    let mut ctes = std::mem::take(&mut st.ctes);
    let mut cutter = Cutter { st, columns: HashMap::new() };
    let mut run = || -> Result<()> {
        cutter.root(root)?;
        for sp in &mut subplans {
            // Nobody looks at the rows of an EXISTS.
            if sp.kind == SubLinkKind::Exists {
                name_slots(&mut sp.plan)?;
                cutter.cut(&mut sp.plan, &[], Mode::Projects)?;
            } else {
                cutter.root(&mut sp.plan)?;
            }
        }
        for cte in &mut ctes {
            match &mut cte.body {
                CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => cutter.root(n)?,
                CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                    cutter.root(non_recursive)?;
                    cutter.root(recursive)?;
                }
            }
        }
        Ok(())
    };
    let done = run();
    st.subplans = subplans;
    st.ctes = ctes;
    done
}

struct Cutter<'s, 'a> {
    st: &'s PlannerState<'a>,
    /// Bytes of each column of the tables met so far.
    columns: HashMap<Oid, Vec<f64>>,
}

fn pick<T: Clone>(all: &[T], slots: &[usize]) -> Vec<T> {
    slots.iter().filter_map(|&s| all.get(s).cloned()).collect()
}

/// Whether `node` (peeling any `Filter` nodes above it) is a `SubqueryScan` projection.
fn under_filter_is_subquery_scan(mut node: &PlanNode) -> bool {
    while let NodeKind::Filter(f) = &node.kind {
        node = &f.input;
    }
    matches!(&node.kind, NodeKind::Project(p) if p.scan.is_some())
}

/// Whether `node` only strips resjunk columns off a `ProjectSet` at the same query level
/// (mirroring `explain::drops_junk` so resjunk sort keys stay in `ProjectSet` and `Gather Merge`).
fn drops_junk_of_project_set(node: &PlanNode) -> bool {
    let NodeKind::Project(p) = &node.kind else { return false };
    matches!(p.input.kind, NodeKind::ProjectSet(_))
        && p.scan.is_none()
        && node.level == p.input.level
        && p.exprs.len() < p.input.width()
        && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == i))
}

/// Match PG `split_pathtarget_at_srfs` (`subselect:1572`): when `planner::project_inner_srfs`
/// appended set-returning calls after pass-through `InputRef`s, place the SRFs first.
fn reorder_split_srfs(exprs: &[BoundExpr], kept: &mut [usize]) {
    let is_srf = |i: usize| matches!(exprs.get(i).map(|e| &e.kind), Some(ExprKind::FuncCall(f)) if f.retset);
    let is_ref = |i: usize| matches!(exprs.get(i).map(|e| &e.kind), Some(ExprKind::InputRef(_)));
    if !kept.iter().all(|&i| is_ref(i) || is_srf(i)) {
        return;
    }
    let Some(first_srf) = kept.iter().position(|&i| is_srf(i)) else { return };
    if first_srf == 0 || !kept[first_srf..].iter().all(|&i| is_srf(i)) {
        return;
    }
    kept.rotate_left(first_srf);
}

/// The targets that stay: those read, then those evaluated for their effects or for the rows they make.
fn kept_targets(exprs: &[BoundExpr], need: &[usize]) -> Vec<usize> {
    let mut kept = Slots::of(need);
    kept.add_all(exprs.iter().enumerate().filter(|(_, e)| e.contains_srf() || is_volatile(e)).map(|(i, _)| i));
    // The kept targets stay in their list order: a volatile one runs in that order, as PostgreSQL runs it.
    let mut kept = kept.0;
    kept.sort_unstable();
    kept
}

/// `node` returns the targets `kept` now.
fn retarget(node: &mut PlanNode, kept: &[usize], widths: Vec<f64>) -> Cut {
    let mut map = vec![None; node.vars.len()];
    for (new, &old) in kept.iter().enumerate() {
        if let Some(slot) = map.get_mut(old) {
            *slot = Some(new);
        }
    }
    node.vars = pick(&node.vars, kept);
    node.out = pick(&node.out, kept);
    Cut { map, widths }
}

/// Bring `vars` and `out` of `node` in line with `cut`.
fn relabel(node: &mut PlanNode, cut: &Cut) {
    let old_of = |new: usize| cut.map.iter().position(|s| *s == Some(new));
    let slots: Vec<usize> = (0..cut.widths.len()).filter_map(old_of).collect();
    if slots.len() == cut.widths.len() {
        node.vars = pick(&node.vars, &slots);
        node.out = pick(&node.out, &slots);
    }
}

/// `node` returns the rows of its input, which is cut already.
fn pass(node: &mut PlanNode, cut: Cut) -> Cut {
    relabel(node, &cut);
    cut
}

/// Give every slot of `node` a term. A slot that nothing finds by one gets a column nobody reads.
fn name_slots(node: &mut PlanNode) -> Result<()> {
    // The terms of a bitmap are the columns of its table.
    if matches!(node.kind, NodeKind::BitmapIndexScan(_) | NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_)) {
        return Ok(());
    }
    ensure_out(node)?;
    let width = node.width();
    let named = node.vars.len();
    if named > width {
        return Err(PgError::internal(format!("a plan node with {named} terms for {width} slots")));
    }
    let unnamed = node.out.iter().zip(1i16..).skip(named).map(|(c, attnum)| BoundExpr::column(0, 0, unread_attnum(attnum), c.ty));
    let unnamed: Vec<BoundExpr> = unnamed.collect();
    node.vars.extend(unnamed);
    Ok(())
}

/// Slots the expressions of a node read.
struct Marks {
    /// Of its own rows.
    own: Slots,
    /// Of its input, or of the two inputs side by side.
    input: Slots,
}

fn read_slots(node: &mut PlanNode) -> Result<Marks> {
    let own_vars = std::mem::take(&mut node.vars);
    let child_vars: Vec<Vec<BoundExpr>> = node.children_mut().into_iter().map(|c| std::mem::take(&mut c.vars)).collect();
    let mut marks = Marks { own: Slots::default(), input: Slots::default() };
    // Expressions over the row being written are laid out already.
    let seen = if matches!(node.kind, NodeKind::ModifyTable(_)) {
        Ok(())
    } else {
        let mut sides: Vec<(&[BoundExpr], usize)> = Vec::new();
        let mut offset = 0;
        for vars in &child_vars {
            sides.push((vars, offset));
            offset += vars.len();
        }
        for_each_expr_mut(&mut node.kind, &mut |e, scope| {
            match scope {
                Scope::Own => mark(e, &[(&own_vars, 0)], &mut marks.own),
                Scope::Input => mark(e, &sides, &mut marks.input),
                Scope::Outer => mark(e, sides.get(..1).unwrap_or_default(), &mut marks.input),
                Scope::Inner => mark(e, sides.get(1..2).unwrap_or_default(), &mut marks.input),
                Scope::NoRow => {}
            }
            Ok(())
        })
    };
    node.vars = own_vars;
    for (child, vars) in node.children_mut().into_iter().zip(child_vars) {
        child.vars = vars;
    }
    seen.map(|()| marks)
}

/// Note the slots of `sides` that `e` reads, found as `setrefs` finds them.
fn mark(e: &BoundExpr, sides: &[(&[BoundExpr], usize)], read: &mut Slots) {
    if let Some(slot) = sides.iter().find_map(|(vars, offset)| Some(offset + vars.iter().position(|v| v == e)?)) {
        return read.add(slot);
    }
    match &e.kind {
        ExprKind::InputRef(i) => read.add(*i as usize),
        // A constant, and a slot no other node than a scan of a written table has.
        ExprKind::Column(c) if matches!(c.attnum, crate::planner::ROWID_ATTNUM | -6) => {}
        // The whole row of a range entry.
        ExprKind::Column(c) if c.levels_up == 0 => {
            let same = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(o) if o.levels_up == 0 && o.rt_index == c.rt_index);
            for (vars, offset) in sides {
                read.add_all(vars.iter().enumerate().filter(|(_, v)| same(v)).map(|(i, _)| offset + i));
            }
        }
        // The mask of the grouping set is a slot that is found by its position.
        ExprKind::Grouping(_) => {
            for (vars, offset) in sides {
                read.add_all((0..vars.len()).map(|i| offset + i));
            }
        }
        _ => e.for_each_child(&mut |c| mark(c, sides, read)),
    }
}

/// Renumber the `InputRef`s of a node over its input.
fn renumber(kind: &mut NodeKind, cut: &Cut) -> Result<()> {
    if cut.map.iter().enumerate().all(|(i, s)| *s == Some(i)) {
        return Ok(());
    }
    let window = matches!(kind, NodeKind::WindowAgg(_));
    for_each_expr_mut(kind, &mut |e, scope| {
        // A window's conditions read its own row, which is the input's and then the results.
        let read = scope == Scope::Input || (window && scope == Scope::Own);
        if !read || !e.any(&mut |x| matches!(x.kind, ExprKind::InputRef(_))) {
            return Ok(());
        }
        let old = std::mem::replace(e, BoundExpr::bool_const(false));
        *e = old.transform(&mut |mut x| {
            if let ExprKind::InputRef(i) = &mut x.kind {
                *i = cut.slot(*i as usize)? as u32;
            }
            Ok(x)
        })?;
        Ok(())
    })
}
