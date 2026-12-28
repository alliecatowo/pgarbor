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
use pgarbor_types::TypeId;

use crate::context::PlannerState;
use crate::explain::drops_junk;
use crate::index::unread_attnum;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::plan::{AggSplit, CteBodyPlan, JoinType, NodeKind, PlanNode, ProjectNode, TableRef};
use crate::pushdown::is_volatile;
use crate::relstats::RelEstimate;
use crate::setrefs::{ensure_out, for_each_expr_mut, Scope};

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

impl Cutter<'_, '_> {
    /// Everything the node returns is read.
    fn root(&mut self, node: &mut PlanNode) -> Result<()> {
        name_slots(node)?;
        let all: Vec<usize> = (0..node.width()).collect();
        self.cut(node, &all, Mode::Exact).map(|_| ())
    }

    fn typical(&self, ty: TypeId) -> f64 {
        typical_width(self.st.ctx.env, ty) as f64
    }

    /// Bytes of the columns of a table (PG `set_rel_width`).
    fn table_widths(&mut self, table: &TableRef) -> Result<Vec<f64>> {
        if let Some(known) = self.columns.get(&table.oid) {
            return Ok(known.clone());
        }
        let rel = RelEstimate::of(self.st, table.oid)?;
        let widths: Vec<f64> = (1i16..)
            .zip(&table.col_types)
            .map(|(attnum, ty)| match &rel {
                _ if ty.oid == 0 => 0.0,
                Some(rel) => rel.width(Some(&[attnum])),
                None => self.typical(*ty),
            })
            .collect();
        self.columns.insert(table.oid, widths.clone());
        Ok(widths)
    }

    /// Bytes of the value of `e`, evaluated over an input with the slots `vars`.
    fn width_of(&self, e: &BoundExpr, vars: &[BoundExpr], widths: &[f64]) -> f64 {
        let slot = match &e.kind {
            ExprKind::InputRef(i) => Some(*i as usize),
            _ => vars.iter().position(|v| v == e),
        };
        slot.and_then(|i| widths.get(i).copied()).unwrap_or_else(|| self.typical(e.ty))
    }

    /// Cut `node` down to the slots `need`, which may leave others, too: `mode` says what those cost.
    fn cut(&mut self, node: &mut PlanNode, need: &[usize], mode: Mode) -> Result<Cut> {
        pgarbor_common::stack::check()?;
        for child in node.children_mut() {
            name_slots(child)?;
        }
        let marks = read_slots(node)?;
        let (cut, mode) = match &mut node.kind {
            NodeKind::Gather(n) => {
                let mut read = Slots::of(need);
                read.add_all(marks.own.0);
                read.add_all(marks.input.0);
                let cut = self.cut(&mut n.input, &read.0, Mode::Small)?;
                renumber(&mut node.kind, &cut)?;
                (pass(node, cut), if mode == Mode::Exact { mode } else { Mode::Projects })
            }
            NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => {
                let table = match &node.kind {
                    NodeKind::SeqScan(n) => &n.table,
                    NodeKind::IndexScan(n) => &n.table,
                    NodeKind::BitmapHeapScan(n) => &n.table,
                    _ => return Err(PgError::internal("not a table scan")),
                };
                let ncols = table.ncols as usize;
                let physical = need.iter().all(|&s| s < ncols) && table.col_types.iter().all(|t| t.oid != 0);
                let table = table.clone();
                if let NodeKind::IndexScan(crate::plan::IndexScan { index_only: Some(only), .. }) = &mut node.kind
                    && !only.all_returnable
                {
                    only.listed = Some((0..ncols).map(|slot| need.contains(&slot)).collect());
                }
                let needed = match &mut node.kind {
                    NodeKind::SeqScan(n) => &mut n.needed,
                    NodeKind::IndexScan(n) => &mut n.needed,
                    NodeKind::BitmapHeapScan(n) => &mut n.needed,
                    _ => return Err(PgError::internal("not a table scan")),
                };
                for (slot, flag) in needed.iter_mut().enumerate() {
                    *flag = need.contains(&slot) || marks.own.0.contains(&slot);
                }
                let mut widths = self.table_widths(&table)?;
                widths.extend(node.out.iter().skip(widths.len()).map(|c| self.typical(c.ty)));
                widths.truncate(node.width());
                (Cut::same(widths), if mode == Mode::Loose && !physical { Mode::Small } else { mode })
            }
            NodeKind::Result(n) if n.exprs.len() == node.vars.len() => {
                let kept = kept_targets(&n.exprs, need);
                let widths = kept.iter().map(|&i| self.typical(n.exprs[i].ty)).collect();
                n.exprs = pick(&n.exprs, &kept);
                (retarget(node, &kept, widths), mode)
            }
            NodeKind::ValuesScan(n) => {
                // PG `create_valuesscan_plan`: drop unused non-volatile, non-SRF columns while
                // keeping any column referenced by the filter or carrying side effects / SRFs.
                let mut kept = Slots::of(need);
                kept.add_all(marks.own.0);
                if !n.all_const {
                    for row in &n.rows {
                        for (i, cell) in row.iter().enumerate() {
                            if cell.contains_srf() || is_volatile(cell) {
                                kept.add(i);
                            }
                        }
                    }
                }
                let mut kept = kept.0;
                kept.sort_unstable();
                kept.retain(|&i| i < node.vars.len());
                if kept.len() < node.vars.len() {
                    for row in &mut n.rows {
                        *row = pick(row, &kept);
                    }
                }
                let widths = kept.iter().map(|&i| node.out.get(i).map_or(8.0, |c| self.typical(c.ty))).collect();
                (retarget(node, &kept, widths), mode)
            }
            NodeKind::Result(_)
            | NodeKind::VirtualScan(_)
            | NodeKind::ForeignScan(_)
            | NodeKind::FunctionScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::TransitionScan(_) => (Cut::same(node.out.iter().map(|c| self.typical(c.ty)).collect()), mode),
            NodeKind::BitmapIndexScan(_) | NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => (self.keep(node), mode),
            NodeKind::Filter(n) => {
                let mut read = Slots::of(need);
                read.add_all(marks.input.0);
                let below = if mode == Mode::Exact { Mode::Small } else { mode };
                let cut = self.cut(&mut n.input, &read.0, below)?;
                renumber(&mut node.kind, &cut)?;
                (pass(node, cut), mode)
            }
            NodeKind::Project(_) | NodeKind::ProjectSet(_) => {
                let shows_junk = drops_junk(node) || drops_junk_of_project_set(node);
                let exprs = match &node.kind {
                    NodeKind::Project(n) => &n.exprs,
                    NodeKind::ProjectSet(n) => &n.exprs,
                    _ => return Err(PgError::internal("not a projection")),
                };
                let boundary = match &node.kind {
                    NodeKind::Project(n) => n.scan.as_ref().map(|scan| (scan.level, scan.rt_index)),
                    _ => None,
                };
                let apart = matches!(&node.kind, NodeKind::Project(n) if n.scan.as_ref().is_some_and(|scan| !scan.merged));
                let keep_input = matches!(&node.kind, NodeKind::Project(n) if n.keep_input);
                let mut kept = if keep_input {
                    let input_w = match &node.kind {
                        NodeKind::Project(n) => n.input.width(),
                        _ => 0,
                    };
                    let mut all: Vec<usize> = (0..exprs.len().min(node.vars.len()))
                        .filter(|&i| need.contains(&i) || i < input_w)
                        .collect();
                    all.sort_unstable();
                    kept_targets(exprs, &all)
                } else {
                    match boundary.filter(|_| mode == Mode::Small) {
                        Some(entry) => kept_targets(exprs, &self.in_named_order(entry, &node.vars, need)),
                        None => kept_targets(exprs, need),
                    }
                };
                if matches!(node.kind, NodeKind::ProjectSet(_)) && mode == Mode::Projects && !shows_junk {
                    reorder_split_srfs(exprs, &mut kept);
                }
                let exprs = pick(exprs, &kept);
                let (input, slot) = match &mut node.kind {
                    NodeKind::Project(n) => (&mut n.input, &mut n.exprs),
                    NodeKind::ProjectSet(n) => (&mut n.input, &mut n.exprs),
                    _ => return Err(PgError::internal("not a projection")),
                };
                *slot = exprs;
                let whole = mode == Mode::Loose;
                let mut read = Slots::default();
                for e in slot.iter() {
                    mark(e, &[(&input.vars, 0)], &mut read);
                }
                // The node below has the columns for sorting among its targets, as in PostgreSQL. A sub-select planned on its
                // own returns all its columns; those nobody reads are NULL already.
                if shows_junk || (apart && self.st.ctx.options.for_explain) {
                    read = Slots((0..input.width()).collect());
                }
                let cut = self.cut(input, &read.0, Mode::Projects)?;
                let vars = input.vars.clone();
                renumber(&mut node.kind, &cut)?;
                let exprs = match &node.kind {
                    NodeKind::Project(n) => &n.exprs,
                    NodeKind::ProjectSet(n) => &n.exprs,
                    _ => return Err(PgError::internal("not a projection")),
                };
                let widths = exprs.iter().map(|e| self.width_of(e, &vars, &cut.widths)).collect();
                if let NodeKind::Project(n) = &mut node.kind
                    && let Some(scan) = &mut n.scan
                {
                    scan.whole = whole;
                }
                (retarget(node, &kept, widths), mode)
            }
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
                let cut = self.cut_join(node, need, &marks.input)?;
                (cut, if mode == Mode::Loose { Mode::Small } else { mode })
            }
            // The final step of a partitionwise aggregation reads all the states of its parts, not columns of rows.
            NodeKind::Aggregate(n) if n.split == AggSplit::Final => {
                let all: Vec<usize> = (0..n.input.width()).collect();
                self.cut(&mut n.input, &all, Mode::Exact)?;
                (self.keep(node), mode)
            }
            NodeKind::Aggregate(n) => {
                let cut = self.cut(&mut n.input, &marks.input.0, Mode::Loose)?;
                let vars = n.input.vars.clone();
                let mut widths: Vec<f64> = n.group_keys.iter().map(|k| self.width_of(k, &vars, &cut.widths)).collect();
                widths.extend(n.aggs.iter().map(|a| self.typical(a.result_type)));
                widths.resize(node.vars.len(), 8.0);
                renumber(&mut node.kind, &cut)?;
                (Cut::same(widths), mode)
            }
            NodeKind::WindowAgg(n) => {
                let inputs = n.input.width();
                // The columns of the window first (PG `make_window_input_target`).
                let (mut read, rest): (Vec<usize>, Vec<usize>) = need.iter().filter(|&&s| s < inputs).partition(|s| marks.input.0.contains(s));
                read.extend(rest);
                let mut read = Slots(read);
                read.add_all(marks.input.0);
                let mut cut = self.cut(&mut n.input, &read.0, Mode::Small)?;
                let left = cut.widths.len();
                cut.widths.extend(n.funcs.iter().map(|f| self.typical(f.result_type)));
                cut.map.extend((0..n.funcs.len()).map(|i| Some(left + i)));
                if cut.map.len() != node.vars.len() {
                    return Err(PgError::internal("the output of a window aggregation does not match its input"));
                }
                renumber(&mut node.kind, &cut)?;
                relabel(node, &cut);
                // Its input columns are part of its output, for the windows above it too.
                (cut, if mode == Mode::Exact { mode } else { Mode::Projects })
            }
            NodeKind::Sort(_) | NodeKind::Materialize(_) | NodeKind::Memoize(_) | NodeKind::Limit(_) | NodeKind::Distinct(_) | NodeKind::BindCtes(_) => {
                let mut read = Slots::of(need);
                read.add_all(marks.input.0);
                let below = match &mut node.kind {
                    NodeKind::Distinct(n) => {
                        read.add_all(n.key_slots.iter().map(|&s| s as usize));
                        Mode::Loose
                    }
                    NodeKind::Limit(_) if mode != Mode::Exact => mode,
                    // A Materialize over a SubqueryScan (even with a Filter above the scan) preserves
                    // the scan's full row shape so `trivial_subqueryscan` can elide unfiltered
                    // boundaries and PG's Materialize keeps the Subquery Scan's targetlist (`subselect:1565`).
                    NodeKind::Materialize(m) if under_filter_is_subquery_scan(&m.input) => Mode::Loose,
                    _ => Mode::Small,
                };
                let input = match &mut node.kind {
                    NodeKind::Sort(n) => &mut n.input,
                    NodeKind::Materialize(n) => &mut n.input,
                    NodeKind::Memoize(n) => &mut n.input,
                    NodeKind::BindCtes(n) => &mut n.input,
                    NodeKind::Limit(n) => &mut n.input,
                    NodeKind::Distinct(n) => &mut n.input,
                    _ => return Err(PgError::internal("not a node that passes rows on")),
                };
                let cut = self.cut(input, &read.0, below)?;
                if let NodeKind::Distinct(n) = &mut node.kind {
                    for slot in &mut n.key_slots {
                        *slot = cut.slot(*slot as usize)? as u32;
                    }
                }
                renumber(&mut node.kind, &cut)?;
                // These do not project, whatever the parent would like.
                (pass(node, cut), if mode == Mode::Exact { mode } else { Mode::Projects })
            }
            NodeKind::Append(n) => {
                // The keys it merges by come from the children, too, behind the columns that are wanted.
                let mut read = need.to_vec();
                read.extend(marks.own.0.iter().filter(|s| !need.contains(s)));
                let mut widths = vec![0f64; read.len()];
                for child in &mut n.children {
                    let cut = self.cut(child, &read, Mode::Exact)?;
                    widths.iter_mut().zip(&cut.widths).for_each(|(w, c)| *w = w.max(*c));
                }
                (retarget(node, &read, widths), mode)
            }
            NodeKind::SetOp(n) => {
                for child in [&mut n.left, &mut n.right] {
                    self.root(child)?;
                }
                (self.keep(node), mode)
            }
            // The slots of a locked table have to stay together, and those of a written row in their places.
            NodeKind::LockRows(_) | NodeKind::ModifyTable(_) => {
                for child in node.children_mut() {
                    self.root(child)?;
                }
                if let NodeKind::ModifyTable(m) = &mut node.kind
                    && m.op == crate::plan::ModifyOp::Update
                    && let Some(upd) = &m.update
                    && m.returning.is_empty()
                    && m.input.width() > 0
                {
                    // Unwrap hidden `Project` nodes placed above a dummy `Result` (`inherit:698`).
                    let mut is_dummy = false;
                    {
                        let mut cur = &m.input;
                        while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
                            cur = &p.input;
                        }
                        if let NodeKind::Result(r) = &cur.kind
                            && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
                        {
                            is_dummy = true;
                        }
                    }
                    if is_dummy {
                        // PG computes a dummy UPDATE input's width from its assigned expressions
                        // plus ctid (`inherit:698`: `Output: 2, ctid` => width 10).
                        let assign_width: f64 = upd
                            .assignments
                            .iter()
                            .map(|(_, value)| self.typical(value.ty))
                            .sum();
                        let width = whole(assign_width + ROW_IDENTITY_WIDTH);
                        let mut cur = &mut m.input;
                        loop {
                            cur.est.width = width;
                            match &mut cur.kind {
                                NodeKind::Project(p) if p.shown.is_none() => cur = &mut p.input,
                                _ => break,
                            }
                        }
                    }
                }
                (self.keep(node), mode)
            }
        };
        self.finish(node, cut, need, mode)
    }

    /// The node returns what it always did.
    fn keep(&self, node: &PlanNode) -> Cut {
        Cut::same(node.out.iter().map(|c| self.typical(c.ty)).collect())
    }

    /// The output of a join is that of its inputs side by side; a semijoin or antijoin returns one side only.
    fn cut_join(&mut self, node: &mut PlanNode, need: &[usize], read: &Slots) -> Result<Cut> {
        let split = node.children().first().map_or(0, |c| c.width());
        let join_type = match &node.kind {
            NodeKind::NestedLoop(n) => n.join_type,
            NodeKind::HashJoin(n) => n.join_type,
            NodeKind::MergeJoin(n) => n.join_type,
            _ => return Err(PgError::internal("a join without a join kind")),
        };
        let keeps_outer = matches!(join_type, JoinType::Semi | JoinType::Anti);
        let keeps_inner = matches!(join_type, JoinType::RightSemi | JoinType::RightAnti);
        let mut all = if keeps_inner {
            Slots::of(&need.iter().map(|&s| s + split).collect::<Vec<_>>())
        } else {
            Slots::of(need)
        };
        all.add_all(read.0.iter().copied());
        let outer_need: Vec<usize> = all.0.iter().copied().filter(|&s| s < split).collect();
        let inner_need: Vec<usize> = all.0.iter().filter(|&&s| s >= split).map(|&s| s - split).collect();
        let inner_mode = if matches!(node.kind, NodeKind::HashJoin(_)) { Mode::Small } else { Mode::Loose };
        let (outer_cut, inner_cut) = {
            let mut children = node.children_mut().into_iter();
            let (Some(outer), Some(inner)) = (children.next(), children.next()) else {
                return Err(PgError::internal("a join without two inputs"));
            };
            let outer_cut = self.cut(outer, &outer_need, Mode::Loose)?;
            (outer_cut, self.cut(inner, &inner_need, inner_mode)?)
        };
        let left = outer_cut.widths.len();
        let both = Cut {
            map: outer_cut.map.iter().copied().chain(inner_cut.map.iter().map(|s| s.map(|s| s + left))).collect(),
            widths: outer_cut.widths.iter().copied().chain(inner_cut.widths.iter().copied()).collect(),
        };
        renumber(&mut node.kind, &both)?;
        let out = if keeps_outer {
            outer_cut
        } else if keeps_inner {
            inner_cut
        } else {
            both
        };
        if out.map.len() != node.vars.len() {
            return Err(PgError::internal("the output of a join does not match its inputs"));
        }
        relabel(node, &out);
        Ok(out)
    }

    /// The order PostgreSQL has the columns of a scan or join in: that in which the query names them, and that of the two
    /// inputs.
    fn in_shown_order(&self, node: &PlanNode, need: &[usize], slots: Vec<usize>) -> (Vec<usize>, Vec<usize>) {
        let mut both: Vec<(usize, usize)> = need.iter().copied().zip(slots).collect();
        match &node.kind {
            NodeKind::HashJoin(h) if h.join_type == JoinType::Inner => {}
            NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
                // PG appends PlaceHolderVars (`RangeKind::Computed`) after plain Vars in join
                // targetlists (`subselect:2427, 2540, 2610, 2681`), while keeping `need` order
                // among plain Vars (`subselect:2276, 2478`, `join:11392`).
                let is_phv = |slot: usize| {
                    matches!(
                        node.vars.get(slot).map(|e| &e.kind),
                        Some(ExprKind::Column(c)) if c.levels_up == 0 && self.st.computed.contains_key(&(node.level, c.rt_index))
                    )
                };
                both.sort_by_key(|b| is_phv(b.1));
            }
            NodeKind::SeqScan(_)
            | NodeKind::IndexScan(_)
            | NodeKind::BitmapHeapScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::FunctionScan(_) => {
                let place = |slot: usize| {
                    let ExprKind::Column(c) = &node.vars.get(slot)?.kind else { return None };
                    self.st.named_columns.get(&(node.level, c.rt_index))?.iter().position(|a| *a == c.attnum)
                };
                both.sort_by_key(|b| place(b.1).unwrap_or(usize::MAX));
            }
            _ => {}
        }
        both.into_iter().unzip()
    }

    /// The slots `need` of the scan of a sub-select, in the order in which the query names its columns.
    fn in_named_order(&self, entry: (u32, u32), vars: &[BoundExpr], need: &[usize]) -> Vec<usize> {
        let place = |slot: usize| {
            let ExprKind::Column(c) = &vars.get(slot)?.kind else { return None };
            self.st.named_columns.get(&entry)?.iter().position(|a| *a == c.attnum)
        };
        let mut need = need.to_vec();
        need.sort_by_key(|&s| place(s).unwrap_or(usize::MAX));
        need
    }

    /// Put a projection to the slots `need` on `node` if `mode` asks for one, and note how wide the rows are.
    fn finish(&mut self, node: &mut PlanNode, cut: Cut, need: &[usize], mode: Mode) -> Result<Cut> {
        let slots = need.iter().map(|&s| cut.slot(s)).collect::<Result<Vec<usize>>>()?;
        let bytes = |slots: &mut dyn Iterator<Item = f64>| whole(slots.sum());
        // A sort and its like return all they read.
        let passes = matches!(
            node.kind,
            NodeKind::Sort(_)
                | NodeKind::Materialize(_)
                | NodeKind::Memoize(_)
                | NodeKind::Limit(_)
                | NodeKind::Distinct(_)
                | NodeKind::Gather(_)
        );
        node.est.width = if passes { bytes(&mut cut.widths.iter().copied()) } else { bytes(&mut slots.iter().map(|&s| cut.widths[s])) };
        let reordered_hj = mode == Mode::Small
            && slots.len() == node.width()
            && matches!(&node.kind, NodeKind::HashJoin(h) if h.join_type == JoinType::Right)
            && slots.iter().enumerate().any(|(i, &s)| i != s);
        let project = match mode {
            Mode::Projects | Mode::Loose => false,
            Mode::Small => slots.len() < node.width() || reordered_hj,
            Mode::Exact => slots.len() != node.width() || slots.iter().enumerate().any(|(i, &s)| i != s),
        };
        if !project {
            return Ok(cut);
        }
        let (need, slots) = if mode == Mode::Small && !reordered_hj {
            self.in_shown_order(node, need, slots)
        } else {
            (need.to_vec(), slots)
        };
        let exprs = pick(&node.vars, &slots);
        let out = pick(&node.out, &slots);
        let (est, level) = (node.est, node.vars_level());
        let placeholder = PlanNode::new(NodeKind::BitmapOr(Vec::new()), Vec::new());
        let input = std::mem::replace(node, placeholder);
        // A volatile target is read by its place: another one that is written the same way has another value.
        let read = exprs.iter().zip(&slots).map(|(e, &slot)| match is_volatile(e) {
            true => BoundExpr { kind: ExprKind::InputRef(slot as u32), ty: e.ty, collation: e.collation },
            false => e.clone(),
        });
        *node = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(input, read.collect()))), out);
        node.vars = exprs;
        node.est = est;
        node.est.width = bytes(&mut slots.iter().map(|&s| cut.widths[s]));
        node.level = level;
        let mut map = vec![None; cut.map.len()];
        for (new, &old) in need.iter().enumerate() {
            if let Some(slot) = map.get_mut(old) {
                *slot = Some(new);
            }
        }
        Ok(Cut { map, widths: pick(&cut.widths, &slots) })
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{CteScan, OutCol, ProjectSetNode, ValuesScan, WorkTableScan};
    use pgarbor_catalog::testing;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::Datum;

    fn with_state<T>(f: impl FnOnce(&mut PlannerState<'_>) -> Result<T>) -> Result<T> {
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
        let mut st = PlannerState::new(&ctx);
        f(&mut st)
    }

    fn volatile_expr() -> BoundExpr {
        BoundExpr::new(
            ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                func: 1598,
                name: "random".into(),
                args: Vec::new(),
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: false,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false,
                written_args: None,
            })),
            TypeId::FLOAT8,
        )
    }

    #[test]
    fn values_scan_drops_unused_non_volatile_columns() -> Result<()> {
        with_state(|st| {
            let v1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let v2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
            let rows = vec![
                vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), BoundExpr::constant(Datum::Int4(10), TypeId::INT4)],
                vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4), BoundExpr::constant(Datum::Int4(20), TypeId::INT4)],
            ];
            let mut input = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(rows, None)),
                vec![OutCol { name: "column1".into(), ty: TypeId::INT4 }, OutCol { name: "column2".into(), ty: TypeId::INT4 }],
            );
            input.vars = vec![v1.clone(), v2];
            let mut root = PlanNode::new(
                NodeKind::ProjectSet(Box::new(ProjectSetNode { input, exprs: vec![v1.clone()] })),
                vec![OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            root.vars = vec![v1];
            cut_plan(st, &mut root)?;
            let NodeKind::ProjectSet(ps) = &root.kind else {
                return Err(PgError::internal("expected ProjectSet"));
            };
            let NodeKind::ValuesScan(vs) = &ps.input.kind else {
                return Err(PgError::internal("expected ValuesScan"));
            };
            assert_eq!(ps.input.out.len(), 1);
            assert_eq!(ps.input.out[0].name, "column1");
            assert_eq!(vs.rows.len(), 2);
            assert!(vs.rows.iter().all(|r| r.len() == 1));
            Ok(())
        })
    }

    #[test]
    fn values_scan_keeps_filter_and_volatile_columns() -> Result<()> {
        with_state(|st| {
            let v1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let v2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
            let v3 = BoundExpr::column(0, 1, 3, TypeId::FLOAT8);
            let rows = vec![vec![
                BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
                volatile_expr(),
            ]];
            let mut node = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(rows, Some(v1.clone()))),
                vec![
                    OutCol { name: "column1".into(), ty: TypeId::INT4 },
                    OutCol { name: "column2".into(), ty: TypeId::INT4 },
                    OutCol { name: "column3".into(), ty: TypeId::FLOAT8 },
                ],
            );
            node.vars = vec![v1, v2.clone(), v3];
            let mut cutter = Cutter { st, columns: HashMap::new() };
            let _ = cutter.cut(&mut node, &[1], Mode::Projects)?;
            let NodeKind::ValuesScan(vs) = &node.kind else {
                return Err(PgError::internal("expected ValuesScan"));
            };
            assert_eq!(node.out.len(), 3);
            assert_eq!(vs.rows[0].len(), 3);
            Ok(())
        })
    }

    #[test]
    fn in_shown_order_orders_worktable_and_cte_scans_by_named_columns() -> Result<()> {
        with_state(|st| {
            // Query mentions column 4 (seq) before column 2 (t).
            st.named_columns.insert((0, 1), vec![4, 2]);
            let cutter = Cutter { st, columns: HashMap::new() };
            let col_t = BoundExpr::column(0, 1, 2, TypeId::INT4);
            let col_seq = BoundExpr::column(0, 1, 4, TypeId::INT4);

            let mut wt = PlanNode::new(
                NodeKind::WorkTableScan(WorkTableScan { cte_id: 0, alias: "sg".into(), filter: None }),
                vec![OutCol { name: "t".into(), ty: TypeId::INT4 }, OutCol { name: "seq".into(), ty: TypeId::INT4 }],
            );
            wt.vars = vec![col_t.clone(), col_seq.clone()];
            let (need, slots) = cutter.in_shown_order(&wt, &[0, 1], vec![0, 1]);
            assert_eq!((need, slots), (vec![1, 0], vec![1, 0]));

            let mut cte = PlanNode::new(
                NodeKind::CteScan(CteScan { cte_id: 0, alias: "sg".into(), filter: None }),
                vec![OutCol { name: "t".into(), ty: TypeId::INT4 }, OutCol { name: "seq".into(), ty: TypeId::INT4 }],
            );
            cte.vars = vec![col_t, col_seq];
            let (need, slots) = cutter.in_shown_order(&cte, &[0, 1], vec![0, 1]);
            assert_eq!((need, slots), (vec![1, 0], vec![1, 0]));
            Ok(())
        })
    }

    #[test]
    fn project_over_project_set_preserves_resjunk_sort_column_in_gather() -> Result<()> {
        with_state(|st| {
            use crate::plan::GatherNode;
            let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
            let mut scan = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(vec![vec![
                    BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                    BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
                ]], None)),
                vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
            );
            scan.vars = vec![two.clone(), tenthous.clone()];
            let mut gather = PlanNode::new(
                NodeKind::Gather(Box::new(GatherNode {
                    input: scan,
                    workers: 4,
                    single_copy: false,
                    merge: vec![crate::plan::SortKeySpec { expr: tenthous.clone(), descending: false, nulls_first: false, collation: 0, using_op: None }],
                    hidden: false,
                    serial: Vec::new(),
                    append_aware: false,
                })),
                vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
            );
            gather.vars = vec![two.clone(), tenthous.clone()];
            let mut ps = PlanNode::new(
                NodeKind::ProjectSet(Box::new(ProjectSetNode {
                    input: gather,
                    exprs: vec![two.clone(), tenthous.clone()],
                })),
                vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
            );
            ps.vars = vec![two.clone(), tenthous.clone()];
            let mut root = PlanNode::new(
                NodeKind::Project(Box::new(ProjectNode::new(ps, vec![BoundExpr::input_ref(0, TypeId::INT4)]))),
                vec![OutCol { name: "two".into(), ty: TypeId::INT4 }],
            );
            root.vars = vec![two];
            cut_plan(st, &mut root)?;
            let NodeKind::Project(top) = &root.kind else { return Err(PgError::internal("expected Project")) };
            let NodeKind::ProjectSet(ps) = &top.input.kind else { return Err(PgError::internal("expected ProjectSet")) };
            let NodeKind::Gather(g) = &ps.input.kind else { return Err(PgError::internal("expected Gather")) };
            assert_eq!(ps.exprs.len(), 2, "ProjectSet should keep resjunk tenthous");
            assert_eq!(top.input.out.len(), 2);
            assert_eq!(g.input.out.len(), 2);
            assert_eq!(ps.input.out.len(), 2, "Gather Merge should keep resjunk tenthous");
            Ok(())
        })
    }

    #[test]
    fn dummy_update_result_width_uses_assignments_plus_ctid() -> Result<()> {
        use crate::plan::{ModifyOp, ModifyTableNode, ModifyTarget, ResultNode, UpdateSpec};
        use pgarbor_catalog::model::RelKind;

        with_state(|st| {
            let dummy = PlanNode::new(
                NodeKind::Result(ResultNode {
                    exprs: vec![
                        BoundExpr::null(TypeId::INT4),
                        BoundExpr::null(TypeId::BPCHAR),
                        BoundExpr::null(TypeId::TID),
                    ],
                    one_time_filter: Some(BoundExpr::bool_const(false)),
                    unscanned: Vec::new(),
                }),
                vec![
                    OutCol { name: "a".into(), ty: TypeId::INT4 },
                    OutCol { name: "b".into(), ty: TypeId::BPCHAR },
                    OutCol { name: "ctid".into(), ty: TypeId::TID },
                ],
            );
            let meta = pgarbor_sql::ir::TargetTable {
                oid: 500,
                namespace: 2200,
                schema: "public".into(),
                name: "parted_tab".into(),
                kind: RelKind::PartitionedTable,
                columns: Vec::new(),
                checks: Vec::new(),
                wco: Vec::new(),
                check_as: None,
                requires: Vec::new(),
            };
            let mut root = PlanNode::new(
                NodeKind::ModifyTable(Box::new(ModifyTableNode {
                    op: ModifyOp::Update,
                    target: ModifyTarget {
                        table: TableRef {
                            oid: 500,
                            schema: "public".into(),
                            name: "parted_tab".into(),
                            alias: "parted_tab".into(),
                            ncols: 2,
                            col_types: vec![TypeId::INT4, TypeId::BPCHAR],
                            select_cols: Vec::new(),
                            select_acl: None,
                            check_as: None,
                        },
                        rt: 1,
                        members: Vec::new(),
                        meta,
                        checks: Vec::new(),
                        wco: Vec::new(),
                    },
                    input: dummy,
                    rowid_slot: Some(2),
                    insert: None,
                    update: Some(UpdateSpec {
                        assignments: vec![(1, BoundExpr::constant(Datum::Int4(2), TypeId::INT4))],
                        generated: Vec::new(),
                        carried: Vec::new(),
                    }),
                    returning: Vec::new(),
                    returning_extra_from: None,
                    target_system: Vec::new(),
                    returning_system: Vec::new(),
                    returning_versions: false,
                    returning_routed_system: false,
                    returning_routed_old_system: false,
                    merge: None,
                })),
                Vec::new(),
            );
            cut_plan(st, &mut root)?;
            let NodeKind::ModifyTable(mt) = &root.kind else { return Err(PgError::internal("expected ModifyTable")) };
            assert_eq!(mt.input.est.width, 10, "dummy UPDATE Result width should be 4 (int4) + 6 (ctid) = 10");
            Ok(())
        })
    }

    #[test]
    fn materialize_over_filtered_subquery_scan_keeps_filter_column() -> Result<()> {
        use crate::plan::{FilterNode, MaterializeNode, SubqueryScan};
        with_state(|st| {
            let f1 = BoundExpr::column(0, 2, 1, TypeId::INT4);
            let g = BoundExpr::column(0, 2, 2, TypeId::INT4);
            let mut inner = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(
                    vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]],
                    None,
                )),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            inner.vars = vec![f1.clone(), g.clone()];
            let mut scan = PlanNode::new(
                NodeKind::Project(Box::new(ProjectNode {
                    input: inner,
                    exprs: vec![f1.clone(), g.clone()],
                    scan: Some(Box::new(SubqueryScan { level: 0, rt_index: 2, width: 2, merged: false, whole: false, copied: false })),
                    shown: None,
                    keep_input: false,
                })),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            scan.vars = vec![f1.clone(), g.clone()];
            let eq = OpRef_eq();
            let pred = BoundExpr::new(
                ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr { op: eq, args: vec![f1.clone(), g.clone()] })),
                TypeId::BOOL,
            );
            let mut filt = PlanNode::new(
                NodeKind::Filter(Box::new(FilterNode { input: scan, predicate: pred, gate: false })),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            filt.vars = vec![f1.clone(), g];
            let mut mat = PlanNode::new(
                NodeKind::Materialize(Box::new(MaterializeNode { input: filt })),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            mat.vars = vec![f1, BoundExpr::column(0, 2, 2, TypeId::INT4)];
            let mut cutter = Cutter { st, columns: HashMap::new() };
            let cut = cutter.cut(&mut mat, &[0], Mode::Loose)?;
            assert_eq!(cut.widths.len(), 2, "Materialize over Filter -> SubqueryScan should keep f1 and g");
            assert_eq!(mat.out.len(), 2);
            Ok(())
        })
    }

    #[allow(non_snake_case)]
    fn OpRef_eq() -> pgarbor_sql::ir::OpRef {
        pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }
    }

    #[test]
    fn cut_join_preserves_need_order_before_join_cond_columns() -> Result<()> {
        use crate::plan::HashJoinNode;
        with_state(|st| {
            let t2_q1 = BoundExpr::column(0, 2, 1, TypeId::INT8);
            let t2_q2 = BoundExpr::column(0, 2, 2, TypeId::INT8);
            let t3_q1 = BoundExpr::column(0, 3, 1, TypeId::INT8);
            let t1_q1 = BoundExpr::column(0, 1, 1, TypeId::INT8);
            let make_scan = |cols: Vec<(BoundExpr, &str)>| {
                let vars: Vec<BoundExpr> = cols.iter().map(|(e, _)| e.clone()).collect();
                let out: Vec<OutCol> = cols.into_iter().map(|(_, n)| OutCol { name: n.into(), ty: TypeId::INT8 }).collect();
                let mut n = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), out);
                n.vars = vars;
                n
            };
            let eq = OpRef_eq();
            let hj_inner = PlanNode::new(
                NodeKind::HashJoin(Box::new(HashJoinNode {
                    inner_unique: false,
                    join_type: JoinType::Inner,
                    outer: make_scan(vec![(t2_q1.clone(), "q1"), (t2_q2.clone(), "q2")]),
                    inner: make_scan(vec![(t3_q1.clone(), "q1")]),
                    outer_keys: vec![t2_q2.clone()],
                    inner_keys: vec![t3_q1.clone()],
                    eq_ops: vec![eq.clone()],
                    qual: None,
                    parallel: false,
                })),
                vec![
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                    OutCol { name: "q2".into(), ty: TypeId::INT8 },
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                ],
            );
            let mut hj_inner = hj_inner;
            hj_inner.vars = vec![t2_q1.clone(), t2_q2.clone(), t3_q1];
            let mut hj_outer = PlanNode::new(
                NodeKind::HashJoin(Box::new(HashJoinNode {
                    inner_unique: false,
                    join_type: JoinType::Right,
                    outer: hj_inner,
                    inner: make_scan(vec![(t1_q1.clone(), "q1")]),
                    outer_keys: vec![t2_q1.clone()],
                    inner_keys: vec![t1_q1.clone()],
                    eq_ops: vec![eq],
                    qual: None,
                    parallel: false,
                })),
                vec![
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                    OutCol { name: "q2".into(), ty: TypeId::INT8 },
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                ],
            );
            hj_outer.vars = vec![t2_q1.clone(), t2_q2.clone(), BoundExpr::column(0, 3, 1, TypeId::INT8), t1_q1.clone()];
            let mut cutter = Cutter { st, columns: HashMap::new() };
            // Ask for `[t1.q1, t2.q2]`, matching `subselect:2478`: outer HashJoin must emit `[t2.q2, t2.q1]`.
            let _ = cutter.cut(&mut hj_outer, &[3, 1], Mode::Small)?;
            let outer_node = match &hj_outer.kind {
                NodeKind::Project(p) => &p.input,
                _ => &hj_outer,
            };
            let NodeKind::HashJoin(outer_hj) = &outer_node.kind else {
                return Err(PgError::internal("expected outer HashJoin"));
            };
            let NodeKind::Project(proj) = &outer_hj.outer.kind else {
                return Err(PgError::internal("expected Project over inner HashJoin"));
            };
            assert_eq!(proj.input.vars.len(), 3);
            assert_eq!(outer_hj.outer.vars, vec![t2_q2, t2_q1]);
            Ok(())
        })
    }

    #[test]
    fn project_set_reorders_split_inner_srfs_first() -> Result<()> {
        with_state(|st| {
            let f1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
            let srf = BoundExpr::new(
                ExprKind::FuncCall(Box::new(pgarbor_sql::ir::FuncCallExpr {
                    func: 1067,
                    name: "generate_series".into(),
                    args: vec![
                        BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                        BoundExpr::constant(Datum::Int4(50), TypeId::INT4),
                    ],
                    variadic: false,
                    retset: true,
                    volatility: Volatility::Immutable,
                    strict: true,
                    is_cast_call: false,
                    sql_extract: false,
                    sql_normalize: false,
                    sql_at_time_zone: false,
                    sql_at_local: false,
                    identity_next: false,
                    input_collation: 0,
                    packed_arg: false,
                    written_args: None,
                })),
                TypeId::INT4,
            );
            let mut input = PlanNode::new(
                NodeKind::ValuesScan(ValuesScan::new(vec![vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]], None)),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }],
            );
            input.vars = vec![f1.clone()];
            let mut ps = PlanNode::new(
                NodeKind::ProjectSet(Box::new(ProjectSetNode {
                    input,
                    exprs: vec![BoundExpr::input_ref(0, TypeId::INT4), srf.clone()],
                })),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "?column?".into(), ty: TypeId::INT4 }],
            );
            ps.vars = vec![f1.clone(), srf.clone()];
            let mut top = PlanNode::new(
                NodeKind::Project(Box::new(ProjectNode::new(
                    ps,
                    vec![BoundExpr::input_ref(0, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
                ))),
                vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "g".into(), ty: TypeId::INT4 }],
            );
            top.vars = vec![f1.clone(), srf.clone()];
            cut_plan(st, &mut top)?;
            let NodeKind::Project(p) = &top.kind else { return Err(PgError::internal("expected Project")) };
            let NodeKind::ProjectSet(ps) = &p.input.kind else { return Err(PgError::internal("expected ProjectSet")) };
            assert_eq!(p.input.vars, vec![srf, f1]);
            assert_eq!(p.exprs, vec![BoundExpr::input_ref(1, TypeId::INT4), BoundExpr::input_ref(0, TypeId::INT4)]);
            assert_eq!(ps.exprs.len(), 2);
            Ok(())
        })
    }

    #[test]
    fn cut_join_places_computed_phvs_after_plain_vars() -> Result<()> {
        use crate::plan::HashJoinNode;
        use std::rc::Rc;

        with_state(|st| {
            let t2_q1 = BoundExpr::column(0, 2, 1, TypeId::INT8);
            let t2_q2 = BoundExpr::column(0, 2, 2, TypeId::INT8);
            let phv = BoundExpr::column(0, 4, 1, TypeId::INT8);
            let t1_q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
            st.computed.insert(
                (0, 4),
                Rc::new(crate::placeholder::Computed { exprs: vec![(1, t2_q1.clone())], members: vec![3] }),
            );
            let make_scan = |cols: Vec<(BoundExpr, &str)>| {
                let vars: Vec<BoundExpr> = cols.iter().map(|(e, _)| e.clone()).collect();
                let out: Vec<OutCol> = cols.into_iter().map(|(_, n)| OutCol { name: n.into(), ty: TypeId::INT8 }).collect();
                let mut n = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), out);
                n.vars = vars;
                n
            };
            let eq = OpRef_eq();
            let mut inner_j = PlanNode::new(
                NodeKind::HashJoin(Box::new(HashJoinNode {
                    inner_unique: false,
                    join_type: JoinType::Left,
                    outer: make_scan(vec![(t2_q1.clone(), "q1"), (t2_q2.clone(), "q2")]),
                    inner: make_scan(vec![(phv.clone(), "x")]),
                    outer_keys: vec![t2_q1],
                    inner_keys: vec![BoundExpr::column(0, 3, 2, TypeId::INT8)],
                    eq_ops: vec![eq.clone()],
                    qual: None,
                    parallel: false,
                })),
                vec![
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                    OutCol { name: "q2".into(), ty: TypeId::INT8 },
                    OutCol { name: "x".into(), ty: TypeId::INT8 },
                ],
            );
            inner_j.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT8), t2_q2.clone(), phv.clone()];
            let mut outer_j = PlanNode::new(
                NodeKind::HashJoin(Box::new(HashJoinNode {
                    inner_unique: false,
                    join_type: JoinType::Right,
                    outer: inner_j,
                    inner: make_scan(vec![(t1_q2.clone(), "q2")]),
                    outer_keys: vec![t2_q2.clone()],
                    inner_keys: vec![t1_q2.clone()],
                    eq_ops: vec![eq],
                    qual: None,
                    parallel: false,
                })),
                vec![
                    OutCol { name: "q1".into(), ty: TypeId::INT8 },
                    OutCol { name: "q2".into(), ty: TypeId::INT8 },
                    OutCol { name: "x".into(), ty: TypeId::INT8 },
                    OutCol { name: "q2".into(), ty: TypeId::INT8 },
                ],
            );
            outer_j.vars = vec![BoundExpr::column(0, 2, 1, TypeId::INT8), t2_q2.clone(), phv.clone(), t1_q2];
            let mut cutter = Cutter { st, columns: HashMap::new() };
            let _ = cutter.cut(&mut outer_j, &[3, 2], Mode::Small)?;
            let outer_node = match &outer_j.kind {
                NodeKind::Project(p) => &p.input,
                _ => &outer_j,
            };
            let NodeKind::HashJoin(ohj) = &outer_node.kind else {
                return Err(PgError::internal("expected outer HashJoin"));
            };
            assert_eq!(ohj.outer.vars, vec![t2_q2, phv], "plain Var must precede Computed PHV");
            Ok(())
        })
    }
}
