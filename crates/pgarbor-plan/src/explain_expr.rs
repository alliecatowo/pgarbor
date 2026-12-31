//! Expression rendering, scoping, collation stripping, and key/window formatting for EXPLAIN.

use pgarbor_common::{PgError, Result};
use pgarbor_sql::deparse::expr::deparse_expr;
use pgarbor_sql::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use pgarbor_sql::ir::{
    BoundExpr, ColumnRef, ExprKind, FrameBound, FrameExclusion, FrameUnits, OpExpr, OuterRef, SubLinkKind,
};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{TypeEnv, TypeId};

use super::labels::PlanColumnNamer;
use super::props::{is_values_name, DUMMY_SINGLE_REL};
use crate::agg::key_expr;
use crate::context::{PlannerState, OUTER_AGG_RT};
use crate::explain_scan::Term;
use crate::plan::{FrameSpec, HashJoinNode, MergeJoinNode, NodeKind, PlanNode, SortKeySpec, WindowAggNode};

/// Where an expression is rendered: the query level whose range table names its columns, whether
/// column names are qualified, and the stack of correlated parameters (`OuterRef`).
#[derive(Clone, Copy)]
pub(super) struct Scope<'x> {
    pub(super) level: u32,
    pub(super) qualify: bool,
    pub(super) outer: &'x [Vec<String>],
    /// What the nodes below have computed.
    pub(super) below: &'x [Known],
    /// The node computes nothing itself ([`only_reads`]).
    pub(super) reads: bool,
}

/// A value computed by a lower node. PG has a `Var` for it that points at a non-`Var`, and prints that in parentheses.
#[derive(Clone, Debug)]
pub(super) struct Known {
    pub(super) level: u32,
    pub(super) expr: BoundExpr,
    pub(super) bare: String,
    pub(super) qualified: String,
}

impl Known {
    pub(super) fn text(&self, sc: Scope<'_>) -> String {
        if sc.qualify { self.qualified.clone() } else { self.bare.clone() }
    }
}

/// What [`ann`] returns to the node above.
#[derive(Default)]
pub(super) struct Given {
    /// What the inputs of the shown node have computed, for the expressions of hidden nodes above it.
    pub(super) under: Vec<Known>,
    /// What the node returns that it or a lower one computed.
    pub(super) out: Vec<Known>,
    /// The calls of the shown node, if it is a `WindowAgg`.
    pub(super) windows: Vec<(BoundExpr, WindowText)>,
    /// The shown node computes nothing itself.
    pub(super) reads: bool,
}

/// Names what an expression at a place of the plan refers to: `PlanColumnNamer`, whole rows (`t.*`), system columns
/// (`t.ctid`), columns of sub-selects without a node of their own, and values computed by lower nodes.
struct PropNamer<'x, 'p> {
    st: &'x PlannerState<'p>,
    base: PlanColumnNamer,
    sc: Scope<'x>,
    windows: Vec<(BoundExpr, WindowText)>,
    grouping_keys: Vec<String>,
    /// The columns shown as the expression that computes them, by `(rt_index, attnum)`.
    computed: Vec<((u32, i16), String)>,
}

impl PropNamer<'_, '_> {
    fn known(&self, e: &BoundExpr) -> Option<String> {
        let known = self.sc.below.iter().find(|k| k.level == self.sc.level && k.expr == *e).map(|k| k.text(self.sc));
        // A grouping key without columns is read from the rows of the group.
        known.or_else(|| {
            let (_, key) = self.st.fixed_values.iter().find(|(value, _)| value == e)?;
            render_one(self.st, key, self.sc).ok().map(|text| format!("({text})"))
        })
    }

    /// The value of a merged sub-query: as a node below calls it, or the expression where this one computes it.
    fn value(&self, col: &ColumnRef) -> Option<String> {
        let computed = self.st.computed.get(&(self.sc.level, col.rt_index))?;
        let (_, expr) = computed.exprs.iter().find(|(attnum, _)| *attnum == col.attnum)?;
        let known = |k: &&Known| k.level == self.sc.level && matches!(&k.expr.kind, ExprKind::Column(c) if c == col);
        match self.sc.below.iter().find(known) {
            Some(known) => Some(known.text(self.sc)),
            None => render_one(self.st, expr, self.sc).ok(),
        }
    }

    /// The column of a sub-select whose scan is not shown.
    fn term(&self, col: &ColumnRef) -> Option<String> {
        let term = scan_term(self.st, self.sc.level, col)?;
        if term.simple {
            return Some(if self.sc.qualify { term.qualified.clone() } else { term.bare.clone() });
        }
        let below = |k: &&Known| k.level == self.sc.level && matches!(&k.expr.kind, ExprKind::Column(c) if c == col);
        if let Some(known) = self.sc.below.iter().find(below) {
            return Some(known.text(self.sc));
        }
        let text = if self.sc.qualify { &term.qualified } else { &term.bare };
        Some(if term.merged && !self.sc.reads { text.clone() } else { format!("({text})") })
    }

    /// A column of a query around the one whose terms are printed.
    fn around(&self, col: &ColumnRef) -> Option<String> {
        let level = self.st.level_above(self.sc.level, col.levels_up)?;
        let at = BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, ..*col }), TypeId::of(0));
        render_one(self.st, &at, Scope { level, qualify: true, below: &[], ..self.sc }).ok()
    }
}

/// How the sub-select in FROM that has the column `col` of query level `level` writes its value, if it is not shown.
pub(super) fn scan_term<'s>(st: &'s PlannerState<'_>, level: u32, col: &ColumnRef) -> Option<&'s Term> {
    let slot = usize::try_from(col.attnum).ok()?.checked_sub(1)?;
    st.scan_terms.get(&(level, col.rt_index)).filter(|_| col.levels_up == 0)?.get(slot)?.as_ref()
}

impl ColumnNamer for PropNamer<'_, '_> {
    fn grouping_key(&self, index: usize) -> Option<String> {
        self.grouping_keys.get(index).cloned()
    }
    fn window_call(&self, call: &BoundExpr) -> Option<String> {
        self.windows.iter().find(|(e, _)| e == call).map(|(_, text)| if self.sc.qualify { text.qualified.clone() } else { text.bare.clone() })
    }
    fn merged_column(&self, e: &BoundExpr) -> Option<String> {
        self.known(e)
    }
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 {
            return self.around(col);
        }
        if let Some(i) = col.rt_index.checked_sub(OUTER_AGG_RT) {
            // An aggregate of this query that is written in one of its sub-selects.
            return render_one(self.st, self.st.outer_aggs.get(i as usize)?, self.sc).ok();
        }
        if col.levels_up == 0
            && let Some((_, text)) = self.computed.iter().find(|(at, _)| *at == (col.rt_index, col.attnum)) {
                return Some(text.clone());
            }
        if let Some(text) = self.value(col) {
            return Some(text);
        }
        if col.attnum > 0 {
            if col.rt_index == 0 {
                let name = format!("column{}", col.attnum);
                return Some(if self.base.qualify { format!("\"*VALUES*\".{name}") } else { name });
            }
            return self.term(col).or_else(|| self.base.column(col));
        }
        let (alias, _) = self.base.ranges.get((col.rt_index as usize).checked_sub(1)?)?;
        let alias = quote_identifier(alias).ok()?;
        if col.attnum == 0 {
            // PG `ruleutils.c` `get_special_variable`: a whole-row Var resolved to a lower non-Var targetlist entry
            // keeps the parentheses recorded in `Known`.
            if let Some(known) = self.sc.below.iter().find(|k| k.level == self.sc.level && matches!(&k.expr.kind, ExprKind::Column(c) if c == col)) {
                return Some(known.text(self.sc));
            }
            // PG pulls a FROM (VALUES ...) up into the query, which turns its whole row into a row of its columns.
            let (name, columns) = self.base.ranges.get((col.rt_index as usize) - 1)?;
            if is_values_name(name) {
                let fields: Vec<String> = (1i16..).zip(columns).map(|(attnum, _)| self.base.column(&ColumnRef { attnum, ..*col })).collect::<Option<_>>()?;
                return Some(format!("ROW({})", fields.join(", ")));
            }
            // PG `EXPLAIN` wraps a whole-row Var of a partitioned table with live child partitions as
            // `((t1.*)::pagg_tab1)` (`ConvertRowtypeExpr`, `partition_aggregate:490`).
            if let Some(&rel_oid) = self.st.range_tables.get(&(self.sc.level, col.rt_index))
                && self.st.ctx.env.snapshot().is_partitioned(rel_oid)
                && self.st.append_rels.iter().any(|((lvl, _), ar)| *lvl == self.sc.level && ar.parent == col.rt_index)
                && let Some(rel) = self.st.ctx.env.snapshot().relation(rel_oid)
                && rel.rowtype != 0
                && let Ok(ty_name) = pgarbor_types::names::format_type(self.st.ctx.env, rel.rowtype, -1)
            {
                return Some(format!("(({alias}.*)::{ty_name})"));
            }
            return Some(format!("{alias}.*"));
        }
        let system = match col.attnum {
            -1 => "ctid",
            -2 => "xmin",
            -3 => "cmin",
            -4 => "xmax",
            -5 => "cmax",
            -6 => "tableoid",
            crate::planner::ROWID_ATTNUM => "ctid",
            _ => return None,
        };
        let named = self.base.qualify && alias != "\"\"";
        Some(if named { format!("{alias}.{system}") } else { system.to_string() })
    }
    fn input_ref(&self, index: u32) -> Option<String> {
        self.base.input_ref(index)
    }
    fn outer_ref(&self, outer: &OuterRef) -> Option<String> {
        self.base.outer_ref(outer)
    }
    fn subplan(&self, plan_id: u32) -> Option<String> {
        self.base.subplan(plan_id)
    }
    fn subplan_number(&self, plan_id: u32) -> u32 {
        self.st.subplans.get(plan_id as usize).map_or(plan_id + 1, |s| s.plan_num + 1)
    }
    fn subplan_is_initplan(&self, plan_id: u32) -> Option<bool> {
        let def = self.st.subplans.get(plan_id as usize)?;
        Some(def.is_initplan && !matches!(def.kind, SubLinkKind::Any | SubLinkKind::All))
    }
    fn subplan_test(&self, plan_id: u32) -> Option<&BoundExpr> {
        self.st.subplan_tests.get(&plan_id)
    }
    fn dummy_record_fields(&self) -> bool {
        self.sc.level == 0 && self.st.scratch.contains_key(DUMMY_SINGLE_REL)
    }
}

/// The text of a window call, with bare and with qualified column names: each node above writes the one its own
/// columns are written as.
#[derive(Clone)]
pub(super) struct WindowText {
    pub(super) bare: String,
    pub(super) qualified: String,
}

/// The texts of every window call computed by `node` itself.
pub(super) fn window_texts(st: &PlannerState<'_>, node: &PlanNode, sc: Scope<'_>) -> Result<Vec<(BoundExpr, WindowText)>> {
    let bare = window_calls(st, node, Scope { qualify: false, ..sc })?;
    let qualified = window_calls(st, node, Scope { qualify: true, ..sc })?;
    Ok(bare.into_iter().zip(qualified).map(|((e, bare), (_, qualified))| (e, WindowText { bare, qualified })).collect())
}

/// `f(args) [FILTER (WHERE ..)] OVER w` for every window call computed by `node` itself.
fn window_calls(st: &PlannerState<'_>, node: &PlanNode, sc: Scope<'_>) -> Result<Vec<(BoundExpr, String)>> {
    let NodeKind::WindowAgg(w) = &node.kind else { return Ok(Vec::new()) };
    let first = node.vars.len().saturating_sub(w.funcs.len());
    let mut out = Vec::with_capacity(w.funcs.len());
    for (expr, call) in node.vars.iter().skip(first).zip(&w.funcs) {
        let args = if call.star { "*".to_string() } else { render_all(st, &call.args, sc)?.join(", ") };
        let mut text = format!("{}({args})", quote_identifier(&call.name)?);
        if let Some(filter) = &call.filter {
            text.push_str(&format!(" FILTER (WHERE {})", render_one(st, filter, sc)?));
        }
        text.push_str(&format!(" OVER {}", quote_identifier(&w.window_name)?));
        out.push((expr.clone(), text));
    }
    Ok(out)
}

/// Deparse one bind-time expression for a property.
pub(super) fn render_one(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>) -> Result<String> {
    render_with_windows(st, e, sc, Vec::new())
}

pub(super) fn render_with_windows(
    st: &PlannerState<'_>,
    e: &BoundExpr,
    sc: Scope<'_>,
    windows: Vec<(BoundExpr, WindowText)>,
) -> Result<String> {
    pgarbor_common::stack::check()?;
    if e.any(&mut |part| !std::ptr::eq(key_expr(st, part), part)) {
        let shown = e.clone().transform(&mut |part| Ok(key_expr(st, &part).clone()))?;
        return render_with_windows(st, &shown, sc, windows);
    }
    let stripped;
    let e = if e.any(&mut |part| strip_redundant_collate(st, sc.level, part).is_some()) {
        stripped = e.clone().transform(&mut |part| Ok(strip_redundant_collate(st, sc.level, &part).unwrap_or(part)))?;
        &stripped
    } else {
        e
    };
    let ranges = ranges_of(st, e, sc.level);
    let grouping = e.any(&mut |part| matches!(part.kind, ExprKind::Grouping(_)));
    let keys = st.group_keys.get(&sc.level).filter(|_| grouping).map(Vec::as_slice).unwrap_or_default();
    let grouping_keys = keys.iter().map(|key| render_one(st, key, Scope { below: &[], ..sc })).collect::<Result<_>>()?;
    let base = PlanColumnNamer { ranges, qualify: sc.qualify, outer_params: sc.outer.to_vec() };
    let mut computed = Vec::new();
    for ((_, rt_index), outputs) in st.result_outputs.iter().filter(|((level, _), _)| *level == sc.level) {
        for (attnum, output) in (1i16..).zip(outputs) {
            let column = |p: &BoundExpr| {
                matches!(&p.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == *rt_index && c.attnum == attnum)
            };
            if let Some(output) = output.as_ref().filter(|_| e.any(&mut |p| column(p))) {
                computed.push(((*rt_index, attnum), format!("({})", render_one(st, output, sc)?)));
            }
        }
    }
    let namer = PropNamer { st, base, sc, windows, grouping_keys, computed };
    let ctx = DeparseCtx {
        env: st.ctx.env,
        catalog: st.ctx.env,
        namer: &namer,
        opts: DeparseOptions { explain: true, ..DeparseOptions::default() },
        io: &st.ctx.options.io_config,
    };
    deparse_expr(&ctx, e)
}

/// The range entries of query level `level` that `e` names, by their place. The others are left empty.
fn ranges_of(st: &PlannerState<'_>, e: &BoundExpr, level: u32) -> Vec<(String, Vec<String>)> {
    let names = st.range_names.get(level as usize).map(Vec::as_slice).unwrap_or_default();
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    collect_ranges(st, e, names, level, &mut out);
    out
}

fn collect_ranges(
    st: &PlannerState<'_>,
    e: &BoundExpr,
    names: &[(String, Vec<String>)],
    level: u32,
    out: &mut Vec<(String, Vec<String>)>,
) {
    e.walk(&mut |part| {
        let (rt_index, levels_up) = match &part.kind {
            ExprKind::Column(c) => (c.rt_index, c.levels_up),
            ExprKind::SqlValue(pgarbor_sql::ir::SqlValueOp::LostColumn { rt_index, levels_up, .. }) => (*rt_index, *levels_up),
            ExprKind::Grouping(g) => {
                for arg in &g.exprs {
                    collect_ranges(st, arg, names, level, out);
                }
                return true;
            }
            ExprKind::SubPlan(sp) => {
                if let Some(inlined) = st.subplan_tests.get(&sp.plan_id) {
                    collect_ranges(st, inlined, names, level, out);
                }
                return true;
            }
            _ => return true,
        };
        let place = |rt: u32| (rt as usize).checked_sub(1).filter(|at| *at < names.len());
        let Some(at) = place(rt_index).filter(|_| levels_up == 0) else { return true };
        if out.len() <= at {
            out.resize(at + 1, Default::default());
        }
        if out[at].0.is_empty() {
            out[at] = names[at].clone();
            // A member of an inheritance tree stands for all of it.
            if let Some(member) = st.stand_ins.get(&(level, rt_index)).and_then(|rt| place(*rt)) {
                out[at].0.clone_from(&names[member].0);
            }
            if st.unshown.contains(&(level, rt_index)) {
                out[at].0.clear();
            }
        }
        true
    });
}

pub(super) fn render_all(st: &PlannerState<'_>, exprs: &[BoundExpr], sc: Scope<'_>) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(exprs.len());
    for e in exprs {
        out.push(render_one(st, e, sc)?);
    }
    Ok(out)
}

#[path = "explain_expr_fmt.rs"]
mod fmt;
pub(super) use fmt::{
    column_collation, encloses_whole, hash_cond_text, key_text, merge_cond_text, sort_key_text,
    strip_redundant_collate, under_grouping_sets, under_setop_append, window_text,
};
