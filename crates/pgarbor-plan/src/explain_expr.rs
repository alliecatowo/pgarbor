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

/// Whether `node` is an `Aggregate` with `GROUPING SETS` / `ROLLUP` / `CUBE`, walking through
/// transparent wrapper nodes (`Project` without `shown`, `BindCtes`, `Filter`).
pub(super) fn under_grouping_sets(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Aggregate(a) => return a.grouping_sets.is_some(),
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Filter(f) => cur = &f.input,
            _ => return false,
        }
    }
}

/// Whether `node`'s rows come up through a set-operation `Append` (`rels.is_empty()`), walking through
/// transparent wrapper nodes (`Project` without `shown`, `Distinct`, `Sort`, `Filter`, `BindCtes`).
pub(super) fn under_setop_append(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Append(a) => return a.rels.is_empty(),
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Distinct(d) => cur = &d.input,
            NodeKind::Sort(s) => cur = &s.input,
            NodeKind::Filter(f) => cur = &f.input,
            _ => return false,
        }
    }
}

/// A sort key (PG `show_sort_group_keys`): a plain column stays bare; any other expression is parenthesized, because PG
/// reaches it through a child output that is not a `Var`.
pub(super) fn key_text(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>) -> Result<String> {
    let text = render_one(st, e, sc)?;
    let known = sc.below.iter().any(|k| k.level == sc.level && k.expr == *e);
    Ok(match &pgarbor_sql::predicate::strip_relabel(key_expr(st, e)).kind {
        ExprKind::Column(_) | ExprKind::InputRef(_) => text,
        // PG prints bare constant sort keys (e.g., `Sort Key: 42, 42` in Merge Append over UNION ALL).
        ExprKind::Const(_) if !text.contains(' ') && !text.contains("::") => text,
        _ if known => text,
        _ => format!("({text})"),
    })
}

/// `text` is one parenthesized group: its first `(` closes at its last character. Quoted text is skipped.
pub(super) fn encloses_whole(text: &str) -> bool {
    if !text.starts_with('(') || !text.ends_with(')') {
        return false;
    }
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return i + c.len_utf8() == text.len();
                }
            }
            _ => {}
        }
    }
    false
}

pub(super) fn column_collation(st: &PlannerState<'_>, level: u32, rt_index: u32, attnum: i16) -> u32 {
    let relation = st.range_tables.get(&(level, rt_index)).and_then(|oid| st.ctx.env.snapshot().relation(*oid));
    let column = usize::try_from(attnum).ok().and_then(|n| relation?.columns.get(n.checked_sub(1)?));
    column.map_or(0, |c| c.collation)
}

/// PG `nodeFuncs.c` `applyRelabelType`: drop stacked or redundant `Collate` nodes whose type matches and whose
/// collation already equals the operand's own collation (leaving constants untouched so `COLLATE` stays visible on
/// them), avoiding spurious `::text` relabels in EXPLAIN output.
pub(super) fn strip_redundant_collate(st: &PlannerState<'_>, level: u32, e: &BoundExpr) -> Option<BoundExpr> {
    let ExprKind::Collate(c) = &e.kind else { return None };
    let mut inner = &c.arg;
    while let ExprKind::Collate(next) = &inner.kind {
        inner = &next.arg;
    }
    if inner.is_const() || inner.ty != e.ty {
        return None;
    }
    let arg_coll = match &inner.kind {
        ExprKind::Column(col) if inner.collation == 0 && col.levels_up == 0 => {
            column_collation(st, level, col.rt_index, col.attnum)
        }
        _ => inner.collation,
    };
    (arg_coll != 0 && arg_coll == c.collation).then(|| inner.clone())
}

/// Derive an expression's implicit/explicit collation for EXPLAIN `COLLATE` display, preserving
/// non-ICU code-point collations such as `"C"` (e.g. from `name` columns like `tenk1.stringu1`)
/// that binder `collation.rs` normalizes to 0 in IR.
fn explain_expr_collation(st: &PlannerState<'_>, level: u32, e: &BoundExpr) -> u32 {
    use pgarbor_types::oids;
    let type_coll = |oid| st.ctx.env.type_info(oid).map_or(0, |t| t.collation);
    let merge = |a: (u32, bool), b: (u32, bool)| -> (u32, bool) {
        match (a, b) {
            ((0, _), x) | (x, (0, _)) => x,
            ((x, true), _) => (x, true),
            (_, (y, true)) => (y, true),
            ((x, false), (y, false)) if x == y || y == oids::DEFAULT_COLLATION => (x, false),
            ((oids::DEFAULT_COLLATION, false), (y, false)) => (y, false),
            ((x, false), _) => (x, false),
        }
    };
    fn walk(st: &PlannerState<'_>, level: u32, e: &BoundExpr, type_coll: &dyn Fn(u32) -> u32, merge: &dyn Fn((u32, bool), (u32, bool)) -> (u32, bool)) -> (u32, bool) {
        let tc = type_coll(e.ty.oid);
        if tc == 0 {
            return (0, false);
        }
        match &e.kind {
            ExprKind::Collate(c) => (c.collation, true),
            ExprKind::Column(c) if c.levels_up == 0 => {
                let col = column_collation(st, level, c.rt_index, c.attnum);
                (if col != 0 { col } else { tc }, false)
            }
            ExprKind::Cast(c) => {
                if e.collation != 0 {
                    (e.collation, false)
                } else {
                    let inner = walk(st, level, &c.arg, type_coll, merge);
                    if inner.0 != 0 { inner } else { (tc, false) }
                }
            }
            ExprKind::FuncCall(f) => {
                let acc = f.args.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (if e.collation != 0 { e.collation } else { tc }, false) }
            }
            ExprKind::Op(o) => {
                let acc = o.args.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (if e.collation != 0 { e.collation } else { tc }, false) }
            }
            ExprKind::Case(c) => {
                let mut acc = c.arms.iter().fold((0, false), |a, w| merge(a, walk(st, level, &w.result, type_coll, merge)));
                if let Some(el) = &c.default {
                    acc = merge(acc, walk(st, level, el, type_coll, merge));
                }
                if acc.0 != 0 { acc } else { (tc, false) }
            }
            ExprKind::Coalesce(c) => {
                let acc = c.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (tc, false) }
            }
            ExprKind::NullIf(n) => {
                let inner = walk(st, level, &n.left, type_coll, merge);
                if inner.0 != 0 { inner } else { (tc, false) }
            }
            _ => (if e.collation != 0 { e.collation } else { tc }, false),
        }
    }
    walk(st, level, e, &type_coll, &merge).0
}

/// `expr [DESC] [USING op] [NULLS FIRST|LAST]`, non-default parts only (PG `show_sortorder_options`).
pub(super) fn sort_key_text(st: &PlannerState<'_>, k: &SortKeySpec, sc: Scope<'_>, wrap_const: bool) -> Result<String> {
    // A `COLLATE` written on the key is its sort collation: PG keeps the collation beside the expression.
    // A collation that orders as the default is named by the clause alone: the expression does not carry it.
    let (base, written) = match &k.expr.kind {
        ExprKind::Collate(c) => (&c.arg, c.collation),
        _ => (&k.expr, k.expr.collation),
    };
    // A column expression does not carry the collation of its column.
    let written = match &base.kind {
        ExprKind::Column(c) if written == 0 && c.levels_up == 0 => column_collation(st, sc.level, c.rt_index, c.attnum),
        _ if written == 0 => explain_expr_collation(st, sc.level, base),
        _ => written,
    };
    let collation = if k.collation != 0 { k.collation } else { written };
    // If a lower aggregate/group node computed a collated expression (e.g. `Group Key: (c)::text`),
    // keep its exact text; bare columns sorted directly with COLLATE (e.g. `Sort Key: x COLLATE "C"`) stay uncast.
    // A `Unique -> Sort` (no `group_keys` on this level) also computes `(col)::text` when sorting under a
    // different collation, whereas `GROUP BY 1 ORDER BY t1.c COLLATE "C"` keeps `t1.c COLLATE "C"`.
    let group_keys = st.group_keys.get(&sc.level).filter(|ks| !ks.is_empty());
    let in_group_keys = group_keys.is_some_and(|ks| ks.contains(&k.expr));
    let relabeled_col = group_keys.is_none()
        && matches!(&k.expr.kind, ExprKind::Collate(c) if match &c.arg.kind {
            ExprKind::Column(col) if col.levels_up == 0 => {
                let cc = column_collation(st, sc.level, col.rt_index, col.attnum);
                cc != 0 && cc != c.collation && c.arg.collation == cc
            }
            _ => false,
        });
    let has_computed = matches!(&k.expr.kind, ExprKind::Collate(_))
        && (in_group_keys || relabeled_col || !matches!(key_expr(st, base).kind, ExprKind::Column(_) | ExprKind::InputRef(_)))
        && sc.below.iter().any(|known| known.level == sc.level && known.expr == k.expr);
    let mut text = key_text(st, if has_computed { &k.expr } else { base }, sc)?;
    if wrap_const && matches!(key_expr(st, base).kind, ExprKind::Const(_)) && !encloses_whole(&text) {
        text = format!("({text})");
    }
    // PG `show_sortorder_options`: COLLATE unless the collation is the default of the key's type.
    let type_collation = st.ctx.env.type_info(k.expr.ty.oid).map_or(0, |t| t.collation);
    if collation != 0 && collation != type_collation {
        if !matches!(key_expr(st, base).kind, ExprKind::Column(_) | ExprKind::InputRef(_)) && !encloses_whole(&text) {
            text = format!("({text})");
        }
        let name = st.ctx.env.format_collation(collation).ok_or_else(|| PgError::internal("collation not found"))?;
        text.push_str(" COLLATE ");
        text.push_str(&name);
    }
    let op_name: &str = match &k.using_op {
        Some(op) => op.name.as_str(),
        None => {
            if k.descending {
                ">"
            } else {
                "<"
            }
        }
    };
    let reverse = op_name == ">";
    let show_using_lt = op_name == "<"
        && k.using_op.is_some()
        && k.expr.ty.oid >= pgarbor_common::FIRST_NORMAL_OID
        && pgarbor_catalog::index_am::default_opclass(st.ctx.env, k.expr.ty.oid, pgarbor_catalog::model::IndexMethod::Btree).is_none();
    if reverse {
        text.push_str(" DESC");
    } else if op_name != "<" || show_using_lt {
        text.push_str(" USING ");
        text.push_str(op_name);
    }
    if k.nulls_first && !reverse {
        text.push_str(" NULLS FIRST");
    } else if !k.nulls_first && reverse {
        text.push_str(" NULLS LAST");
    }
    Ok(text)
}

fn frame_bound_text(st: &PlannerState<'_>, b: &FrameBound, sc: Scope<'_>) -> Result<String> {
    Ok(match b {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
        FrameBound::CurrentRow => "CURRENT ROW".to_string(),
        FrameBound::Preceding(e) => format!("{} PRECEDING", render_one(st, e, sc)?),
        FrameBound::Following(e) => format!("{} FOLLOWING", render_one(st, e, sc)?),
    })
}

/// Frame clause as it was written (PG `get_window_frame_options`).
fn frame_text(st: &PlannerState<'_>, f: &FrameSpec, sc: Scope<'_>) -> Result<String> {
    let units = match f.units {
        FrameUnits::Rows => "ROWS",
        FrameUnits::Range => "RANGE",
        FrameUnits::Groups => "GROUPS",
    };
    let start = frame_bound_text(st, &f.start, sc)?;
    let mut text = if f.between {
        format!("{units} BETWEEN {start} AND {}", frame_bound_text(st, &f.end, sc)?)
    } else {
        format!("{units} {start}")
    };
    match f.exclusion {
        FrameExclusion::NoOthers => {}
        FrameExclusion::CurrentRow => text.push_str(" EXCLUDE CURRENT ROW"),
        FrameExclusion::Group => text.push_str(" EXCLUDE GROUP"),
        FrameExclusion::Ties => text.push_str(" EXCLUDE TIES"),
    }
    Ok(text)
}

/// `w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)` (PG `show_window_def`). Window keys carry
/// no direction or NULLS information.
pub(super) fn window_text(st: &PlannerState<'_>, w: &WindowAggNode, sc: Scope<'_>) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    if !w.partition_by.is_empty() {
        let items = render_all(st, &w.partition_by, sc)?;
        parts.push(format!("PARTITION BY {}", items.join(", ")));
    }
    if !w.order_by.is_empty() {
        let mut items = Vec::with_capacity(w.order_by.len());
        for k in &w.order_by {
            items.push(render_one(st, &k.expr, sc)?);
        }
        parts.push(format!("ORDER BY {}", items.join(", ")));
    }
    if !w.frame.is_default {
        parts.push(frame_text(st, &w.frame, sc)?);
    }
    Ok(format!("{} AS ({})", quote_identifier(&w.window_name)?, parts.join(" ")))
}

/// `(l op r)` for each key pair; one pair stays bare, several are AND-ed (PG `Hash Cond`).
fn strip_binary_alias_cast<'a>(st: &PlannerState<'_>, e: &'a BoundExpr) -> &'a BoundExpr {
    if let ExprKind::Cast(c) = &e.kind
        && c.form == pgarbor_sql::ir::CoercionForm::Implicit
        && c.arg.ty.oid >= pgarbor_common::FIRST_NORMAL_OID
        && pgarbor_types::TypeEnv::user_cast(st.ctx.env, c.arg.ty.oid, e.ty.oid)
            .is_some_and(|r| r.method == pgarbor_types::catalog_data::CastMethod::Binary)
    {
        return &c.arg;
    }
    e
}

pub(super) fn hash_cond_text(st: &PlannerState<'_>, h: &HashJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
    let mut conds: Vec<BoundExpr> = Vec::new();
    for ((l, r), op) in h.outer_keys.iter().zip(h.inner_keys.iter()).zip(h.eq_ops.iter()) {
        // Strip implicit binary-coercible user-alias casts inserted for executor key matching
        // (`createplan.rs::get_switched_clauses`) so EXPLAIN prints `t2.a = t1.b` without `OPERATOR(...)`.
        let args = vec![strip_binary_alias_cast(st, l).clone(), strip_binary_alias_cast(st, r).clone()];
        conds.push(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: op.clone(), args })), TypeId::BOOL));
    }
    if conds.is_empty() {
        return Ok(None);
    }
    Ok(Some(render_one(st, &BoundExpr::and_all(conds), sc)?))
}

/// `(l = r)` for each merge key pair (MergeKey has no operator reference, so the text is built here).
pub(super) fn merge_cond_text(st: &PlannerState<'_>, m: &MergeJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
    let mut parts: Vec<String> = Vec::new();
    for (l, r) in m.left_keys.iter().zip(m.right_keys.iter()) {
        let side = |e: &BoundExpr| -> Result<String> {
            let text = render_one(st, e, sc)?;
            let known = sc.below.iter().any(|k| k.level == sc.level && k.expr == *e);
            Ok(match &pgarbor_sql::predicate::strip_relabel(key_expr(st, e)).kind {
                ExprKind::Column(_) | ExprKind::InputRef(_) => text,
                _ if known => text,
                _ => format!("({text})"),
            })
        };
        let left = side(&l.expr)?;
        let right = side(&r.expr)?;
        parts.push(format!("({left} = {right})"));
    }
    Ok(match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(format!("({})", parts.join(" AND "))),
    })
}
