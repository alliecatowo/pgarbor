//! EXPLAIN support, part 1: node labels, properties, annotation pass (PLN-15). PG references:
//! `commands/explain.c` (`ExplainNode`, `show_plan_tlist`, `show_scan_qual`, `show_upper_qual`,
//! `show_sort_keys`, `show_agg_keys`, `show_expression`, `ExplainSubPlans`, `ExplainPreScanNode`,
//! `explain_get_index_name`), `utils/adt/ruleutils.c` (`deparse_expression`, `set_deparse_context_plan`).
//!
//! `COSTS OFF` output is what the differential tests compare. Fixtures below are PG 18.6 output for the
//! shapes PGArbor produces (PGArbor has no table statistics, so plan SHAPES may legitimately differ from
//! PG's choice; the FORMAT of every line must match).
//!
//! ## Node labels ([`node_label`], first line of a node, text format)
//! | NodeKind | label |
//! |---|---|
//! | `SeqScan` | `Seq Scan on t` / `Seq Scan on t x` when alias != name; schema-qualified as `s.t` only in VERBOSE (`Seq Scan on scr_tmp.u`) |
//! | `IndexScan` | `Index Scan using t_pkey on t`; `Index Scan Backward using t_pkey on t` |
//! | `VirtualScan` | `Seq Scan on pg_class` (PG shows catalogs as seq scans) |
//! | `ValuesScan` | `Values Scan on "*VALUES*"` (alias as given: `v`) |
//! | `FunctionScan` | `Function Scan on generate_series g` (function name then alias; alias omitted when equal) |
//! | `CteScan` | `CTE Scan on r` / `CTE Scan on x y` ; `WorkTableScan` `WorkTable Scan on r` |
//! | `Result` | `Result` |
//! | `Filter` | (no node: filters are shown as the child's `Filter:` property; a standalone Filter node prints as `Result` with `One-Time Filter` only if constant, else `Filter` is merged into its child's props by `annotate`) |
//! | `Project` | no node in PG output unless it computes: PGArbor `Project` nodes are NOT shown (their expressions are shown as `Output:` in VERBOSE); skip the node, show its child |
//! | `ProjectSet` | `ProjectSet` |
//! | `NestedLoop` | `Nested Loop`, `Nested Loop Left Join`, `Nested Loop Semi Join`, `Nested Loop Anti Join` |
//! | `HashJoin` | `Hash Join`, `Hash Left Join`, `Hash Right Join`, `Hash Full Join`, `Hash Semi Join`, `Hash Anti Join`; the INNER child is rendered under an extra `->  Hash` node (no props; verbose: `Output:`) |
//! | `MergeJoin` | `Merge Join` / `Merge Left Join` ...; props `Merge Cond: (a = b)` |
//! | `Aggregate` | `Aggregate` (Plain), `HashAggregate` (+`Group Key: b, c`), `GroupAggregate` (Sorted, +`Group Key`), grouping sets: `MixedAggregate`/`HashAggregate` with `Hash Key`/`Group Key: (a, b)` lines per set (`Group Key: ()` for the empty set) |
//! | `WindowAgg` | `WindowAgg` + `Window: w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)` (frame text only when non-default) |
//! | `Sort` | `Sort` + `Sort Key: b, a DESC NULLS FIRST` (direction/nulls only when non-default); top-N: `Sort Method` only with ANALYZE |
//! | `Limit` | `Limit` |
//! | `Distinct` | Hashed: `HashAggregate` + `Group Key: b`; Sorted: `Unique` (no props; keys shown only VERBOSE) |
//! | `SetOp` | `HashSetOp Intersect`, `HashSetOp Intersect All`, `HashSetOp Except`, `HashSetOp Except All` |
//! | `Append` | `Append` |
//! | `Materialize` | `Materialize` |
//! | `LockRows` | `LockRows` |
//! | `ModifyTable` | `Insert on t` / `Update on t` / `Delete on t` (alias after the name when it differs: `Update on t x`); INSERT ... VALUES root shows `->  Result` / `->  Values Scan on "*VALUES*"`; `ON CONFLICT`: props `Conflict Resolution: NOTHING` / `UPDATE`, `Conflict Arbiter Indexes: t_pkey`, `Conflict Filter: ...` |
//!
//! ## Properties ([`annotate_plan`] fills `PlanNode::props`, in this order, only when non-empty)
//! scans: `Index Cond: (a = 5)` (IndexScan: from `index_cond`, AND-ed conjuncts joined `AND`, each
//! parenthesized as `deparse_expr` gives; single condition printed bare `(a = 5)`), `Filter: (...)`;
//! joins: `Join Filter:` (NestedLoop qual), `Hash Cond: (u.a = t.a)` (outer key = inner key per key
//! pair), `Merge Cond:`, plus `Filter:` for HashJoin/MergeJoin residual `qual` printed as `Join Filter`;
//! `Sort Key`, `Group Key`, `Filter` (HAVING on Aggregate), `One-Time Filter: false`, `Recheck`
//! none. VERBOSE adds `Output: a, b` (the node's `vars` deparsed) and schema-qualified names. Expressions
//! are rendered by `deparse::expr::deparse_expr` with a [`PlanColumnNamer`] built from
//! `PlannerState::range_names[node.level]` (each node remembers its query level). **Qualification** (PG
//! `show_scan_qual` / `show_upper_qual` / `get_parameter`, oracle-verified): scan nodes (`Filter`, `Index
//! Cond`, `Recheck`) print bare column names unless VERBOSE; "upper" nodes (join conditions, `Join
//! Filter`, `Sort Key`, `Group Key`, `Merge Cond`, `Hash Cond`, one-time filters, projections) print
//! `alias.col` when the plan's flattened range table has more than one entry (count the relation entries of
//! ALL levels in `range_names`) or VERBOSE; a column of ANOTHER plan node reached through a parameter
//! (`OuterRef`, e.g. `Index Cond: (a = u.a)` under a nested loop) is always qualified. Constants print like
//! `get_const_expr` (`(c > '2'::numeric)`).
//! Sub-plan references print `(SubPlan 1)` / `(InitPlan 2).col1`; `Param` `$1`.
//!
//! ## Sub-plans and CTEs in the text tree
//! A node that owns sub-plans prints, AFTER its own properties and BEFORE its `->` children, one block per
//! initplan, and AFTER its children one block per correlated sub-plan:
//! ```text
//! Seq Scan on t
//!   Filter: (a = (InitPlan 2).col1)
//!   InitPlan 2
//!     ->  Result
//!           InitPlan 1
//!             ->  Limit
//!                   ->  Index Only Scan Backward using u_a_idx on u
//!                         Index Cond: (a IS NOT NULL)
//! ```
//! ```text
//! Seq Scan on t
//!   SubPlan 1
//!     ->  Aggregate
//!           ->  Bitmap Heap Scan on u
//! ```
//! CTE blocks `CTE x` + `->` plan are printed on the node where the CTE belongs (the root node of the
//! query level that defines it), after props, before children (see fixtures in `explain_fmt`).
//! Numbering: `plan_id + 1` for SubPlan/InitPlan; CTEs by name.
//!
//! Fixtures (PG 18.6, `COSTS OFF`, shape depends on statistics; format is what matters):
//! ```text
//! Limit
//!   ->  Index Scan Backward using t_pkey on t
//! Hash Join
//!   Hash Cond: (u.a = t.a)
//!   ->  Seq Scan on u
//!   ->  Hash
//!         ->  Seq Scan on t
//! Nested Loop
//!   Join Filter: ((t.a + 1) < u.d)
//!   ->  Seq Scan on u
//!   ->  Materialize
//!         ->  Seq Scan on t
//! Sort
//!   Sort Key: (count(*)) DESC
//!   ->  HashAggregate
//!         Group Key: b
//!         ->  Seq Scan on t
//! Update on t
//!   ->  Nested Loop
//!         ->  Seq Scan on u
//!               Filter: (d = 1)
//!         ->  Index Scan using t_pkey on t
//!               Index Cond: (a = u.a)
//! WindowAgg
//!   Window: w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)
//!   ->  Sort
//!         Sort Key: b, a
//!         ->  Seq Scan on t
//! ```
//! (Aggregate output references inside Sort Key print as `(count(*))` with parentheses: a non-Var
//! expression referring to a child output prints parenthesized.)
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeEnv;
use pgarbor_sql::deparse::expr::deparse_expr;
use pgarbor_sql::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, ColumnRef, ExplainOptions, ExprKind, FrameBound, FrameExclusion, FrameUnits, OpExpr, OuterRef,
    SubLinkKind, SubPlanRef, XmlOp,
};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeId;

use crate::context::{PlannerState, OUTER_AGG_RT};
use crate::agg::key_expr;
use crate::explain_scan::{mark_shown, only_reads, over_input, terms_level, Term, over_row};
use crate::plan::{AggSplit, MergePlanActionKind,
    AggCall, AggStrategy, AggregateNode, AppendNode, CteBodyPlan, ConflictPlanAction, DistinctStrategy, FrameSpec,
    HashJoinNode, IndexScan, InsertSpec, JoinType, MergeJoinNode, ModifyOp, NodeKind, Plan, PlanNode, ProjectNode, Prop, PropValue, ScanDirection, SeqScan,
    FunctionItem, FunctionScan, SetOpCmd, ShownProject, SortKeySpec, TableRef, WindowAggNode,
};

/// Namer used while annotating: bind-time `Column` refs through the range names of the node's query
/// level (`PlannerState::range_names[node.level]`); `qualify` is decided PER PROPERTY by `annotate_all`
/// (scan quals: VERBOSE only; upper-node expressions: multi-relation plan or VERBOSE, see module docs).
/// `outer_params` is the stack of rendered parameter vectors for `OuterRef`: annotate pushes the rendered
/// (always qualified) `NestedLoop::inner_params` before descending into the inner subtree and the rendered
/// `SubPlanRef::args` before annotating a sub-plan body; `OuterRef{levels_up: n, index}` reads
/// `outer_params[len-1-n][index]`.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct PlanColumnNamer {
    /// Range table names of the query level being annotated: (alias, column names by attnum-1).
    pub ranges: Vec<(String, Vec<String>)>,
    pub qualify: bool,
    pub outer_params: Vec<Vec<String>>,
}

impl ColumnNamer for PlanColumnNamer {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 || col.attnum < 1 {
            return None;
        }
        let (alias, cols) = self.ranges.get((col.rt_index as usize).checked_sub(1)?)?;
        if alias == "*MERGE ACTION*" {
            return Some("MERGE_ACTION()".to_string());
        }
        let name = pgarbor_types::text::format::quote_identifier(cols.get(col.attnum as usize - 1)?).ok()?;
        if self.qualify && !alias.is_empty() {
            Some(format!("{}.{}", pgarbor_types::text::format::quote_identifier(alias).ok()?, name))
        } else {
            Some(name)
        }
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, outer: &OuterRef) -> Option<String> {
        let level = self.outer_params.len().checked_sub(1 + outer.levels_up as usize)?;
        self.outer_params.get(level)?.get(outer.index as usize).cloned()
    }
    fn subplan(&self, plan_id: u32) -> Option<String> {
        Some(format!("(SubPlan {})", plan_id + 1))
    }
}

/// First line of a node in text format (table above), without indentation or `->`.
pub fn node_label(node: &PlanNode, verbose: bool) -> Result<String> {
    label_of(node, verbose)
}

/// PG `get_namespace_name_or_temp`: a plan names the session's temporary schema `pg_temp`. No other session's can be
/// read.
pub(crate) fn schema_shown(schema: &str) -> &str {
    if schema.starts_with("pg_temp_") { "pg_temp" } else { schema }
}

/// `schema.name alias` for a relation (PG `ExplainTargetRel`): schema only in VERBOSE, alias only when it
/// differs from the relation name. Every identifier is quoted with `quote_identifier`.
pub(crate) fn rel_display(table: &TableRef, verbose: bool) -> Result<String> {
    let mut text = String::new();
    if verbose && !table.schema.is_empty() {
        text.push_str(&quote_identifier(schema_shown(&table.schema))?);
        text.push('.');
    }
    text.push_str(&quote_identifier(&table.name)?);
    if table.alias != table.name {
        text.push(' ');
        text.push_str(&quote_identifier(&table.alias)?);
    }
    Ok(text)
}

/// `Nested Loop` / `Hash Left Join` / ...: the join word is absent for an inner join.
fn join_word(join_type: JoinType) -> Option<&'static str> {
    match join_type {
        JoinType::Inner => None,
        JoinType::Left => Some("Left"),
        JoinType::Right => Some("Right"),
        JoinType::Full => Some("Full"),
        JoinType::Semi => Some("Semi"),
        JoinType::Anti => Some("Anti"),
        JoinType::RightSemi => Some("Right Semi"),
        JoinType::RightAnti => Some("Right Anti"),
    }
}

/// The variables of an index-only scan in the order of the index, the target list PostgreSQL gives it.
fn entry_columns(vars: &[BoundExpr], columns: &[i16]) -> Vec<BoundExpr> {
    columns.iter().filter_map(|a| vars.get(usize::try_from(a - 1).ok()?).cloned()).collect()
}

/// The name of a scan that reads the table itself.
pub(crate) fn seq_scan_name(s: &SeqScan) -> &'static str {
    match &s.tid {
        Some(tid) if tid.is_range() => "Tid Range Scan",
        Some(_) => "Tid Scan",
        None if s.sample.is_some() => "Sample Scan",
        None => "Seq Scan",
    }
}

fn label_of(node: &PlanNode, verbose: bool) -> Result<String> {
    let text = match &node.kind {
        NodeKind::Gather(g) => if g.merge.is_empty() { "Gather" } else { "Gather Merge" }.to_string(),
        NodeKind::Result(_) => "Result".to_string(),
        NodeKind::SeqScan(s) => {
            let kind = seq_scan_name(s);
            format!("{kind} on {}", rel_display(&s.table, verbose)?)
        }
        NodeKind::IndexScan(s) => {
            let head = if s.index_only.is_some() { "Index Only Scan" } else { "Index Scan" };
            let way = match s.direction {
                ScanDirection::Forward => "",
                ScanDirection::Backward => " Backward",
            };
            format!("{head}{way} using {} on {}", s.index.name, rel_display(&s.table, verbose)?)
        }
        NodeKind::BitmapHeapScan(s) => format!("Bitmap Heap Scan on {}", rel_display(&s.table, verbose)?),
        NodeKind::BitmapIndexScan(s) => format!("Bitmap Index Scan on {}", s.index.name),
        NodeKind::BitmapOr(_) => "BitmapOr".to_string(),
        NodeKind::BitmapAnd(_) => "BitmapAnd".to_string(),
        NodeKind::ForeignScan(s) => format!("Foreign Scan on {}", rel_display(&s.table, verbose)?),
        NodeKind::VirtualScan(v) => {
            let kind = if v.sample.is_some() { "Sample Scan" } else { "Seq Scan" };
            format!("{kind} on {}", rel_display(&v.table, verbose)?)
        }
        NodeKind::ValuesScan(v) => format!("Values Scan on {}", quote_identifier(&v.alias)?),
        NodeKind::FunctionScan(f) => {
            if let Some(name) = table_function_name(f) {
                // PostgreSQL's TableFuncScan: XMLTABLE and JSON_TABLE name the table function, then the alias.
                let mut text = format!("Table Function Scan on {}", quote_identifier(name)?);
                if f.alias != name {
                    text.push_str(&format!(" {}", quote_identifier(&f.alias)?));
                }
                return Ok(text);
            }
            let mut text = "Function Scan on".to_string();
            if let Some(name) = f.function_name() {
                let schema = if verbose { format!("{}.", quote_identifier(schema_shown(&f.schema))?) } else { String::new() };
                text.push_str(&format!(" {schema}{}", quote_identifier(name)?));
            }
            if f.function_name() != Some(f.alias.as_str()) {
                text.push_str(&format!(" {}", quote_identifier(&f.alias)?));
            }
            text
        }
        NodeKind::TransitionScan(_) => "Named Tuplestore Scan".to_string(),
        NodeKind::CteScan(s) => {
            if s.alias.is_empty() {
                "CTE Scan".to_string()
            } else {
                format!("CTE Scan on {}", quote_identifier(&s.alias)?)
            }
        }
        NodeKind::WorkTableScan(s) => {
            if s.alias.is_empty() {
                "WorkTable Scan".to_string()
            } else {
                format!("WorkTable Scan on {}", quote_identifier(&s.alias)?)
            }
        }
        NodeKind::Filter(f) if f.gate => "Result".to_string(),
        NodeKind::Filter(f) => label_of(&f.input, verbose)?,
        NodeKind::Project(p) => match &p.shown {
            Some(ShownProject::Subquery { alias }) => format!("Subquery Scan on {}", quote_identifier(alias)?),
            Some(ShownProject::Result) => "Result".to_string(),
            None => label_of(&p.input, verbose)?,
        },
        NodeKind::BindCtes(b) => label_of(&b.input, verbose)?,
        NodeKind::ProjectSet(_) => "ProjectSet".to_string(),
        NodeKind::NestedLoop(n) => match join_word(n.join_type) {
            None => "Nested Loop".to_string(),
            Some(word) => format!("Nested Loop {word} Join"),
        },
        NodeKind::HashJoin(h) => match join_word(h.join_type) {
            None => "Hash Join".to_string(),
            Some(word) => format!("Hash {word} Join"),
        },
        NodeKind::MergeJoin(m) => match join_word(m.join_type) {
            None => "Merge Join".to_string(),
            Some(word) => format!("Merge {word} Join"),
        },
        NodeKind::Aggregate(a) if a.split != AggSplit::Simple => {
            let part = if a.split == AggSplit::Partial { "Partial" } else { "Finalize" };
            let kind = match a.strategy {
                AggStrategy::Plain => "Aggregate",
                AggStrategy::Hashed => "HashAggregate",
                AggStrategy::Sorted if a.aggs.is_empty() => "Group",
                AggStrategy::Sorted => "GroupAggregate",
            };
            format!("{part} {kind}")
        }
        NodeKind::Aggregate(a) => match a.strategy {
            AggStrategy::Plain => "Aggregate".to_string(),
            // The empty set takes no hash table.
            AggStrategy::Hashed if a.rollups.iter().any(|r| !r.hashed) => "MixedAggregate".to_string(),
            AggStrategy::Hashed => "HashAggregate".to_string(),
            // Grouping without aggregates is a node of its own (PG `Group`), except when `GROUPING(...)`
            // is present (PG `parse_agg.c:265` sets `p_hasAggs = true`, producing `GroupAggregate`).
            AggStrategy::Sorted
                if a.aggs.is_empty()
                    && !a.group_keys.is_empty()
                    && a.grouping_sets.is_none()
                    && !node.props.iter().any(|p| p.key == HAS_GROUPING_PROP) =>
            {
                "Group".to_string()
            }
            AggStrategy::Sorted => "GroupAggregate".to_string(),
        },
        NodeKind::WindowAgg(_) => "WindowAgg".to_string(),
        NodeKind::Sort(s) if s.presorted > 0 => "Incremental Sort".to_string(),
        NodeKind::Sort(_) => "Sort".to_string(),
        NodeKind::Limit(_) => "Limit".to_string(),
        NodeKind::Distinct(d) => match d.strategy {
            DistinctStrategy::Hashed => "HashAggregate".to_string(),
            DistinctStrategy::Sorted => "Unique".to_string(),
        },
        NodeKind::SetOp(s) => {
            let command = match s.cmd {
                SetOpCmd::Intersect => "Intersect",
                SetOpCmd::IntersectAll => "Intersect All",
                SetOpCmd::Except => "Except",
                SetOpCmd::ExceptAll => "Except All",
            };
            format!("{} {command}", if s.sorted { "SetOp" } else { "HashSetOp" })
        },
        NodeKind::Append(a) if !a.merge.is_empty() => "Merge Append".to_string(),
        NodeKind::Append(_) => "Append".to_string(),
        NodeKind::Materialize(_) => "Materialize".to_string(),
        NodeKind::Memoize(_) => "Memoize".to_string(),
        NodeKind::LockRows(_) => "LockRows".to_string(),
        NodeKind::ModifyTable(m) => {
            let head = match m.op {
                ModifyOp::Insert => "Insert on",
                ModifyOp::Update => "Update on",
                ModifyOp::Delete => "Delete on",
                ModifyOp::Merge => "Merge on",
            };
            format!("{head} {}", rel_display(&m.target.table, verbose)?)
        }
    };
    Ok(text)
}

fn note_unshown(st: &mut PlannerState<'_>, node: &PlanNode) -> Result<()> {
    pgarbor_common::stack::check()?;
    if let NodeKind::Result(r) = &node.kind
        && r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
    {
        let columns = node.vars.iter().filter_map(|v| match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 => Some((node.level, c.rt_index)),
            _ => None,
        });
        st.unshown.extend(columns);
    }
    node.children().into_iter().try_for_each(|child| note_unshown(st, child))?;
    // The relation written to has its name whether or not a scan reads it (`nominalRelation`).
    if let NodeKind::ModifyTable(m) = &node.kind {
        st.unshown.remove(&(node.level, m.target.rt));
    }
    Ok(())
}

/// Whether a node of the plan counts into PG `ExplainPreScanNode`'s `rels_used`: a scan or a `ModifyTable`.
fn reads_a_relation(node: &PlanNode) -> bool {
    let children = node.children();
    matches!(node.kind, NodeKind::ModifyTable(_))
        || children.is_empty() && !matches!(node.kind, NodeKind::Result(_))
        || children.into_iter().any(reads_a_relation)
}

// ---------------------------------------------------------------------------------------------
// Rendering of expressions for properties
// ---------------------------------------------------------------------------------------------

/// Where an expression is rendered: the query level whose range table names its columns, whether
/// column names are qualified, and the stack of correlated parameters (`OuterRef`).
#[derive(Clone, Copy)]
struct Scope<'x> {
    level: u32,
    qualify: bool,
    outer: &'x [Vec<String>],
    /// What the nodes below have computed.
    below: &'x [Known],
    /// The node computes nothing itself ([`only_reads`]).
    reads: bool,
}

/// A value computed by a lower node. PG has a `Var` for it that points at a non-`Var`, and prints that in parentheses.
#[derive(Clone, Debug)]
struct Known {
    level: u32,
    expr: BoundExpr,
    bare: String,
    qualified: String,
}

impl Known {
    fn text(&self, sc: Scope<'_>) -> String {
        if sc.qualify { self.qualified.clone() } else { self.bare.clone() }
    }
}

/// What [`ann`] returns to the node above.
#[derive(Default)]
struct Given {
    /// What the inputs of the shown node have computed, for the expressions of hidden nodes above it.
    under: Vec<Known>,
    /// What the node returns that it or a lower one computed.
    out: Vec<Known>,
    /// The calls of the shown node, if it is a `WindowAgg`.
    windows: Vec<(BoundExpr, WindowText)>,
    /// The shown node computes nothing itself.
    reads: bool,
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
fn scan_term<'s>(st: &'s PlannerState<'_>, level: u32, col: &ColumnRef) -> Option<&'s Term> {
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
struct WindowText {
    bare: String,
    qualified: String,
}

/// The texts of every window call computed by `node` itself.
fn window_texts(st: &PlannerState<'_>, node: &PlanNode, sc: Scope<'_>) -> Result<Vec<(BoundExpr, WindowText)>> {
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
fn render_one(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>) -> Result<String> {
    render_with_windows(st, e, sc, Vec::new())
}

fn render_with_windows(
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

fn render_all(st: &PlannerState<'_>, exprs: &[BoundExpr], sc: Scope<'_>) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(exprs.len());
    for e in exprs {
        out.push(render_one(st, e, sc)?);
    }
    Ok(out)
}

/// Whether `node` is an `Aggregate` with `GROUPING SETS` / `ROLLUP` / `CUBE`, walking through
/// transparent wrapper nodes (`Project` without `shown`, `BindCtes`, `Filter`).
fn under_grouping_sets(node: &PlanNode) -> bool {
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
fn under_setop_append(node: &PlanNode) -> bool {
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
fn key_text(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>) -> Result<String> {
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
fn encloses_whole(text: &str) -> bool {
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

fn column_collation(st: &PlannerState<'_>, level: u32, rt_index: u32, attnum: i16) -> u32 {
    let relation = st.range_tables.get(&(level, rt_index)).and_then(|oid| st.ctx.env.snapshot().relation(*oid));
    let column = usize::try_from(attnum).ok().and_then(|n| relation?.columns.get(n.checked_sub(1)?));
    column.map_or(0, |c| c.collation)
}

/// PG `nodeFuncs.c` `applyRelabelType`: drop stacked or redundant `Collate` nodes whose type matches and whose
/// collation already equals the operand's own collation (leaving constants untouched so `COLLATE` stays visible on
/// them), avoiding spurious `::text` relabels in EXPLAIN output.
fn strip_redundant_collate(st: &PlannerState<'_>, level: u32, e: &BoundExpr) -> Option<BoundExpr> {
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
fn sort_key_text(st: &PlannerState<'_>, k: &SortKeySpec, sc: Scope<'_>, wrap_const: bool) -> Result<String> {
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
fn window_text(st: &PlannerState<'_>, w: &WindowAggNode, sc: Scope<'_>) -> Result<String> {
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

fn hash_cond_text(st: &PlannerState<'_>, h: &HashJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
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
fn merge_cond_text(st: &PlannerState<'_>, m: &MergeJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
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

/// Group keys of an Aggregate (PG `show_agg_keys`). Grouping sets print one property per set:
/// `Hash Key` when hashed, `Group Key` otherwise; the empty set prints `()`.
fn agg_key_props(st: &PlannerState<'_>, props: &mut Vec<Prop>, a: &AggregateNode, sc: Scope<'_>) -> Result<()> {
    let mut source: &PlanNode = &a.input;
    while let NodeKind::Project(p) = &source.kind {
        if p.shown.is_some() {
            break;
        }
        source = &p.input;
    }
    let sorted = matches!(source.kind, NodeKind::Sort(_));
    let wrap_const_group = sorted && a.grouping_sets.is_some();
    // PG deparses a key as the input has it: a `Sort` passes up what was computed below it.
    let key_text = |st: &PlannerState<'_>, e: &BoundExpr| -> Result<String> {
        let text = render_one(st, e, sc)?;
        let kind = &key_expr(st, e).kind;
        let is_const = matches!(kind, ExprKind::Const(_));
        let computed = !matches!(kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_));
        let wrap = (sorted && computed && !sc.below.iter().any(|k| k.level == sc.level && k.expr == *e))
            || (wrap_const_group && is_const && !encloses_whole(&text));
        Ok(if wrap { format!("({text})") } else { text })
    };
    if let Some(sets) = &a.grouping_sets {
        let render = |st: &PlannerState<'_>, set: &[usize]| -> Result<Vec<String>> {
            let mut items = Vec::with_capacity(set.len());
            for idx in set.iter().filter(|i| !a.dependent.contains(i)) {
                let e = a.group_keys.get(*idx).ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
                items.push(key_text(st, e)?);
            }
            Ok(items)
        };
        let mut rest = sets.as_slice();
        let mut first_sorted = true;
        for rollup in &a.rollups {
            let (here, after) = rest.split_at(rollup.sets.min(rest.len()));
            rest = after;
            let mut indent = "";
            if !rollup.hashed && !std::mem::replace(&mut first_sorted, false) && !rollup.keys.is_empty() {
                let mut items = Vec::with_capacity(rollup.keys.len());
                // The node's keys are the ones that can be printed: they read its input.
                for (k, m) in rollup.keys.iter().zip(here.first().into_iter().flatten()) {
                    let expr = a.group_keys.get(*m).ok_or_else(|| PgError::internal("grouping set refers to a missing key"))?;
                    let text = sort_key_text(st, &SortKeySpec { expr: expr.clone(), ..k.clone() }, sc, false)?;
                    items.push(text.replacen(&render_one(st, expr, sc)?, &key_text(st, expr)?, 1));
                }
                props.push(prop_list("Sort Key", items));
                indent = "  ";
            }
            let name = format!("{indent}{}", if rollup.hashed { "Hash Key" } else { "Group Key" });
            for set in here {
                if set.is_empty() {
                    props.push(prop_text(&name, "()".to_string()));
                } else {
                    props.push(prop_list(&name, render(st, set)?));
                }
            }
        }
        // Without keys all sets are empty.
        if a.rollups.is_empty() {
            for _ in sets {
                props.push(prop_text("Group Key", "()".to_string()));
            }
        }
    } else if !a.group_keys.is_empty() {
        let skip_single_initplan = a.strategy == AggStrategy::Sorted
            && a.aggs.is_empty()
            && a.group_keys.len() == 1
            && matches!(&a.group_keys[0].kind, ExprKind::SubPlan(sp)
                if st.subplans.get(sp.plan_id as usize).is_some_and(|d| d.is_initplan && !matches!(d.kind, SubLinkKind::Any | SubLinkKind::All)));
        if skip_single_initplan {
            return Ok(());
        }
        let mut items: Vec<String> = Vec::with_capacity(a.group_keys.len());
        let stored: Vec<usize> = (0..a.group_keys.len()).collect();
        let sequence = if a.key_order.is_empty() { &stored } else { &a.key_order };
        for i in sequence.iter().filter(|i| !a.dependent.contains(i)) {
            let e = a.group_keys.get(*i).ok_or_else(|| PgError::internal("group key order names a missing key"))?;
            items.push(key_text(st, e)?);
        }
        if !items.is_empty() {
            props.push(prop_list("Group Key", items));
        }
    }
    Ok(())
}

/// Text shows it only if it is true, and with VERBOSE.
pub(crate) const INNER_UNIQUE: &str = "Inner Unique";

fn prop_text(key: &str, text: String) -> Prop {
    Prop { key: key.to_string(), value: PropValue::Text(text) }
}

/// What [`hash_output`] leaves with the join for the node that only the printed plan has.
pub(crate) const HASH_OUTPUT: &str = "Hash Output";

/// Internal marker set on a sorted `Aggregate` node without aggrefs when `GROUPING(...)` appears
/// in its output or a subplan referencing it, so `node_label` prints `GroupAggregate` instead of `Group`.
pub(crate) const HAS_GROUPING_PROP: &str = "Has Grouping";

/// Internal marker listing CTE IDs (as decimal strings) to attach to a shown node in `explain_fmt`,
/// so CTEs defined inside an unmerged subquery (e.g. `with:2950`) render on that subquery's root node.
pub(crate) const ATTACH_CTES_PROP: &str = "Attach CTEs";

fn exprs_contain_grouping(st: &PlannerState<'_>, exprs: &[BoundExpr], visited: &mut Vec<u32>) -> bool {
    let mut found = false;
    let mut sub_ids = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            match &x.kind {
                ExprKind::Grouping(_) => found = true,
                ExprKind::SubPlan(sp) => sub_ids.push(sp.plan_id),
                _ => {}
            }
            !found
        });
        if found {
            return true;
        }
    }
    for id in sub_ids {
        if visited.contains(&id) {
            continue;
        }
        visited.push(id);
        if let Some(def) = st.subplans.iter().find(|d| d.id == id)
            && node_contains_grouping(st, &def.plan, visited) {
                return true;
            }
    }
    false
}

fn node_contains_grouping(st: &PlannerState<'_>, node: &PlanNode, visited: &mut Vec<u32>) -> bool {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    let owned: Vec<BoundExpr> = exprs.into_iter().cloned().chain(node.vars.iter().cloned()).collect();
    if exprs_contain_grouping(st, &owned, visited) {
        return true;
    }
    node.children().into_iter().any(|c| node_contains_grouping(st, c, visited))
}

fn prop_list(key: &str, items: Vec<String>) -> Prop {
    Prop { key: key.to_string(), value: PropValue::List(items) }
}

/// A predicate is constant when it references no column, aggregate, window, sub-plan or parameter of a
/// row (PG puts such quals on a Result as `One-Time Filter`).
fn is_constant(e: &BoundExpr) -> bool {
    !e.any(&mut |x: &BoundExpr| matches!(x.kind, ExprKind::OuterRef(_)) || is_of_this_level(x))
}

/// Whether `x` itself reads a row of its own query level, or runs a sub-select.
fn is_of_this_level(x: &BoundExpr) -> bool {
        match &x.kind {
            ExprKind::Column(c) => c.levels_up == 0,
            _ => matches!(
            x.kind,
            ExprKind::InputRef(_)
                | ExprKind::Aggref(_)
                | ExprKind::WindowFunc(_)
                | ExprKind::SubPlan(_)
                | ExprKind::SubLink(_)
                | ExprKind::Grouping(_)
            ),
        }
}

/// Appends one `key: value` property whose value is `own AND pending...` (nothing when both are empty). Each pending
/// condition is written in the terms of its query level.
fn push_filter(
    st: &PlannerState<'_>,
    props: &mut Vec<Prop>,
    key: &str,
    own: Option<&BoundExpr>,
    pending: &[(BoundExpr, u32)],
    sc: Scope<'_>,
) -> Result<()> {
    let all: Vec<(BoundExpr, u32)> = own.map(|e| (e.clone(), sc.level)).into_iter().chain(pending.iter().cloned()).collect();
    if let Some(text) = all_of(st, &all, sc)? {
        props.push(prop_text(key, text));
    }
    Ok(())
}

/// Appends the `Sampling` property of a `TABLESAMPLE` scan.
fn push_sampling_prop(
    st: &PlannerState<'_>,
    props: &mut Vec<Prop>,
    sample: Option<&pgarbor_sql::ir::TableSample>,
    sc_scan: Scope<'_>,
) -> Result<()> {
    if let Some(sample) = sample {
        let mut text = format!("{} ({})", sample.method.name(), render_one(st, &sample.percent, sc_scan)?);
        if let Some(seed) = &sample.repeatable {
            text.push_str(&format!(" REPEATABLE ({})", render_one(st, seed, sc_scan)?));
        }
        props.push(prop_text("Sampling", text));
    }
    Ok(())
}

/// The conjunction of `conds`, each with the query level of its terms.
fn all_of(st: &PlannerState<'_>, conds: &[(BoundExpr, u32)], sc: Scope<'_>) -> Result<Option<String>> {
    let Some((_, level)) = conds.first() else { return Ok(None) };
    if conds.iter().all(|(_, l)| l == level) {
        let all = BoundExpr::and_all(conds.iter().map(|(e, _)| e.clone()).collect());
        return render_one(st, &all, Scope { level: *level, ..sc }).map(Some);
    }
    let mut texts = Vec::new();
    for (e, level) in conds {
        let parts = match &e.kind {
            ExprKind::Bool(b) if b.op == BoolOp::And => b.args.as_slice(),
            _ => std::slice::from_ref(e),
        };
        texts.extend(render_all(st, parts, Scope { level: *level, ..sc })?);
    }
    Ok(Some(format!("({})", texts.join(" AND "))))
}

/// True when `alias` is PG's generated name for a `VALUES` RTE, possibly suffixed by `set_rtable_names` (`*VALUES*_1`).
fn is_values_name(name: &str) -> bool {
    name == "*VALUES*"
        || name
            .strip_prefix("*VALUES*_")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

/// True when PostgreSQL's flat range table holds more than one entry: the members of an inheritance tree have one each.
fn multi_relation(st: &PlannerState<'_>) -> bool {
    // PostgreSQL reads a VALUES list in FROM as a sub-query, so its range table has an entry for each of the two,
    // and every SELECT with no FROM or bare VALUES has an RTE_RESULT / RTE_VALUES entry (`explain.c`).
    let entries = st
        .range_names
        .iter()
        .map(|level| {
            if level.is_empty() {
                1
            } else {
                level.iter().map(|(alias, _)| 1 + usize::from(is_values_name(alias))).sum::<usize>()
            }
        })
        .sum::<usize>();
    // A table read through the sub-select that computes its virtual columns for grouping sets is one entry to PostgreSQL,
    // which puts no sub-select there (`expand_virtual_generated_columns`): the two entries have one name.
    let wrappers = st.computed.iter().filter(|((level, rt), computed)| {
        let names = st.range_names.get(*level as usize);
        let name = |rt: u32| names.and_then(|n| n.get((rt as usize).checked_sub(1)?)).map(|(alias, _)| alias);
        matches!(computed.members.as_slice(), [only] if name(*only).is_some() && name(*only) == name(*rt))
    });
    entries.saturating_sub(wrappers.count()) > 1
        || !st.inherit_scans.is_empty()
        || st.scratch.contains_key(INSERTS_ROWS)
        || st.scratch.contains_key(SET_OPERATION)
        || st.scratch.contains_key(WRITES_THROUGH_VIEW)
}

/// Set in `PlannerState::scratch` for a set operation: PostgreSQL's range table has an entry for each of its members,
/// also for one that reads no table.
pub(crate) const SET_OPERATION: &str = "explain.set_operation";

/// Set in `PlannerState::scratch` for a DML statement writing through a view: PostgreSQL keeps the view's RTE
/// beside the base table's RTE, so `rtable_size > 1` in EXPLAIN (VERBOSE).
const WRITES_THROUGH_VIEW: &str = "explain.writes_through_view";

/// Set in `PlannerState::scratch` for an INSERT of a list of rows: PostgreSQL's range table has the list beside the
/// table written, and `range_names` has neither.
const INSERTS_ROWS: &str = "explain.inserts_rows";

/// Set in `PlannerState::scratch` when the whole plan is a dummy `Result` replacing a single
/// eliminated subquery with no `FROM` clause (PG `ruleutils.c` uses unqualified name and `fN` fields).
const DUMMY_SINGLE_REL: &str = "explain.dummy_single_rel";

/// Every expression a node owns (not its children's), used to find the sub-plans it references.
fn owned_subplan_refs(node: &PlanNode) -> Vec<SubPlanRef> {
    let mut exprs: Vec<&BoundExpr> = Vec::new();
    match &node.kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(r) => {
            exprs.extend(r.exprs.iter());
            exprs.extend(r.one_time_filter.iter());
        }
        NodeKind::SeqScan(s) => {
            if let Some(sample) = &s.sample {
                exprs.push(&sample.percent);
                exprs.extend(sample.repeatable.iter());
            }
            exprs.extend(s.tid.iter().flat_map(|t| &t.conds));
            exprs.extend(s.filter.iter());
        }
        NodeKind::IndexScan(s) => {
            exprs.extend(s.index_cond.iter());
            exprs.extend(s.method.iter().flat_map(|m| &m.order_by));
            exprs.extend(s.filter.iter());
        }
        NodeKind::BitmapHeapScan(s) => {
            exprs.extend(s.recheck.iter());
            exprs.extend(s.filter.iter());
        }
        NodeKind::BitmapIndexScan(s) => exprs.extend(s.index_cond.iter()),
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(s) => exprs.extend(s.filter.iter()),
        NodeKind::VirtualScan(v) => {
            if let Some(sample) = &v.sample {
                exprs.push(&sample.percent);
                exprs.extend(sample.repeatable.iter());
            }
            exprs.extend(v.eq_filters.iter().map(|(_, e)| e));
            exprs.extend(v.filter.iter());
        }
        NodeKind::ValuesScan(v) => {
            if !v.all_const {
                for row in &v.rows {
                    exprs.extend(row.iter());
                }
            }
            exprs.extend(v.filter.iter());
        }
        NodeKind::FunctionScan(f) => {
            exprs.extend(f.funcs.iter().map(|item| &item.expr));
            exprs.extend(f.filter.iter());
        }
        NodeKind::CteScan(c) => exprs.extend(c.filter.iter()),
        NodeKind::WorkTableScan(w) => exprs.extend(w.filter.iter()),
        NodeKind::TransitionScan(t) => exprs.extend(t.filter.iter()),
        NodeKind::Filter(f) => exprs.push(&f.predicate),
        NodeKind::BindCtes(b) => exprs.extend(b.binds.iter().flat_map(|b| &b.params)),
        NodeKind::Project(p) => exprs.extend(p.exprs.iter()),
        NodeKind::ProjectSet(p) => exprs.extend(p.exprs.iter()),
        NodeKind::NestedLoop(n) => {
            exprs.extend(n.qual.iter());
            exprs.extend(n.inner_params.iter());
        }
        NodeKind::HashJoin(h) => {
            exprs.extend(h.outer_keys.iter());
            exprs.extend(h.inner_keys.iter());
            exprs.extend(h.qual.iter());
        }
        NodeKind::MergeJoin(m) => {
            exprs.extend(m.left_keys.iter().map(|k| &k.expr));
            exprs.extend(m.right_keys.iter().map(|k| &k.expr));
            exprs.extend(m.qual.iter());
        }
        NodeKind::Aggregate(a) => {
            exprs.extend(a.group_keys.iter());
            exprs.extend(a.having.iter());
            for call in &a.aggs {
                exprs.extend(call.args.iter());
                exprs.extend(call.direct_args.iter());
                exprs.extend(call.filter.iter());
                exprs.extend(call.order_by.iter().map(|k| &k.expr));
            }
        }
        NodeKind::WindowAgg(w) => {
            exprs.extend(w.partition_by.iter());
            exprs.extend(w.order_by.iter().map(|k| &k.expr));
            for call in &w.funcs {
                exprs.extend(call.args.iter());
                exprs.extend(call.filter.iter());
            }
            exprs.extend(w.run_condition.iter());
            exprs.extend(w.filter.iter());
        }
        NodeKind::Sort(s) => exprs.extend(s.keys.iter().map(|k| &k.expr)),
        NodeKind::Limit(l) => {
            exprs.extend(l.count.iter());
            exprs.extend(l.offset.iter());
            exprs.extend(l.ties_keys.iter().map(|k| &k.expr));
        }
        NodeKind::ModifyTable(m) => {
            for (_, _, e) in &m.target.checks {
                exprs.push(e);
            }
            exprs.extend(m.target.wco.iter().map(|w| &w.expr));
            if let Some(ins) = &m.insert {
                for (_, e) in &ins.defaults {
                    exprs.push(e);
                }
                for (_, e) in &ins.generated {
                    exprs.push(e);
                }
                if let Some(cs) = &ins.on_conflict
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &cs.action {
                        for (_, e) in assignments {
                            exprs.push(e);
                        }
                        exprs.extend(where_.iter());
                    }
            }
            if let Some(upd) = &m.update {
                for (_, e) in &upd.assignments {
                    exprs.push(e);
                }
                for (_, e) in &upd.generated {
                    exprs.push(e);
                }
            }
            if let Some(mg) = &m.merge {
                exprs.extend(mg.on_condition.iter());
            }
            for action in m.merge.iter().flat_map(|mg| &mg.actions) {
                exprs.extend(action.condition.iter());
                match &action.kind {
                    MergePlanActionKind::Update(u) => exprs.extend(u.assignments.iter().chain(&u.generated).map(|(_, e)| e)),
                    MergePlanActionKind::Insert { values, spec } => {
                        exprs.extend(values);
                        exprs.extend(spec.defaults.iter().chain(&spec.generated).map(|(_, e)| e));
                    }
                    _ => {}
                }
            }
            exprs.extend(m.returning.iter());
        }
        NodeKind::Memoize(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(a) => exprs.extend(a.merge.iter().map(|k| &k.expr)),
    }
    let mut refs: Vec<SubPlanRef> = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                refs.push((**sp).clone());
            }
            true
        });
    }
    refs
}

// ---------------------------------------------------------------------------------------------
// Annotation walk
// ---------------------------------------------------------------------------------------------

/// What a shown node inherits from the non-shown nodes above it: predicates of `Filter` nodes and the output expressions
/// of the nearest `Project`, both with the query level of their terms, and the scans of sub-selects, uppermost first.
#[derive(Default)]
struct Pending {
    filters: Vec<(BoundExpr, u32)>,
    output: Option<(Vec<BoundExpr>, u32)>,
    scans: Vec<HiddenScan>,
    /// The node is the target list of a sub-select that is part of the query around it. The nodes there compute it.
    merged: bool,
    /// `output` is the target list of the input of an UPDATE or DELETE.
    row_change: bool,
    /// For `ModifyOp::Merge`: `(join_output, join_cond_columns, partitioned)` propagated down to base scans.
    merge_cols: Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)>,
    /// For `ModifyOp::Update`/`Delete` over joins: columns needed above this node, propagated down to base scans.
    /// Non-empty when under a DML join (`dml_join_output`): propagated needed columns and target rowid `rt_index`.
    dml_cols: Option<(Vec<BoundExpr>, Option<u32>)>,
    /// Directly beneath a `GroupAggregate` with `GROUPING SETS`: PG wraps constant `Sort Key`s in parens.
    wrap_const_sort: bool,
    /// Computed resjunk sort expressions pushed down from a `Merge Append` to its children for `Output:`.
    merge_sort_exprs: Vec<BoundExpr>,
    /// Computed `ORDER BY` expressions pushed from `Sort` onto an inheritance `Result` (`inherit.out:1667`).
    sort_result_exprs: Vec<BoundExpr>,
    /// Columns to emit in `Output:` order under a `ProjectSet -> Gather Merge -> Result -> Sort` (`select_parallel:1254`).
    gather_sort_order: Vec<BoundExpr>,
    /// Outer child of a `NestedLoop`: PG uses `use_physical_tlist` for an unfiltered `SeqScan`.
    is_nl_outer: bool,
    /// Columns referenced as `SubPlan::args` by a different `SubPlan` at an ancestor `Aggregate`
    /// (e.g. `groupingsets:599,632`), so a `SeqScan` owning its own `SubPlan` does not emit
    /// unused argument columns (`join:7106..7218`).
    ancestor_subplan_cols: Vec<BoundExpr>,
    /// Whole-row `NestLoopParam` columns passed from a `NestedLoop`'s outer `SeqScan` to its inner
    /// side (e.g. `join:10153`: `Output: i.f1, i.*`).
    nl_outer_whole_rows: Vec<BoundExpr>,
    /// Inside the inner subtree of a `NestedLoop`: distinguishes `NestLoopParam` `OuterRef`s from
    /// correlated subquery `OuterRef`s (`join:2389` vs `partition_join:777`).
    in_nestloop_inner: bool,
    /// True when this node sits below a shown parent node at the same query level.
    has_parent: bool,
}

/// A sub-select's scan that is not shown: its columns `vars` have the values `exprs`, terms of the level `within`.
struct HiddenScan {
    level: u32,
    rt_index: u32,
    merged: bool,
    vars: Vec<BoundExpr>,
    exprs: Vec<BoundExpr>,
    within: u32,
}

/// Annotate the whole plan: the root, the sub-plans it references, every CTE body, and any sub-plan no
/// node references. Each sub-plan is annotated once, with the parameter values of its first reference.
fn annotate_all(st: &mut PlannerState<'_>, root: &mut PlanNode) -> Result<()> {
    note_unshown(st, root)?;
    // PG `set_rtable_names` takes an empty `rels_used` for no restriction: a plan that reads nothing names all.
    if !reads_a_relation(root) && !st.subplans.iter().any(|s| reads_a_relation(&s.plan)) {
        st.unshown.clear();
        let mut cur = &*root;
        while let NodeKind::Project(p) = &cur.kind {
            cur = &p.input;
        }
        if matches!(&cur.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
            && st.range_names.len() == 2
            && st.range_names[0].len() == 1
            && st.range_names[1].is_empty()
        {
            st.scratch.insert(DUMMY_SINGLE_REL, 1);
        }
    }
    if matches!(&root.kind, NodeKind::ModifyTable(m) if m.op == ModifyOp::Insert && matches!(m.input.kind, NodeKind::ValuesScan(_))) {
        st.scratch.insert(INSERTS_ROWS, 1);
    }
    if let NodeKind::ModifyTable(m) = &root.kind
        && m.target.meta.requires.iter().any(|r| r.table != m.target.meta.oid)
    {
        st.scratch.insert(WRITES_THROUGH_VIEW, 1);
    }
    let n = st.subplans.len();
    let mut visited = vec![false; n];
    let mut outer: Vec<Vec<String>> = Vec::new();
    // The bodies that read outer columns are annotated where they are given them.
    let mut bound: Vec<usize> = Vec::new();
    each_node(st, root, &mut |node| {
        if let NodeKind::BindCtes(b) = &node.kind {
            bound.extend(b.binds.iter().map(|b| b.cte_id as usize));
        }
    });
    ann(st, root, Pending::default(), &mut outer, &mut visited)?;
    for i in (0..st.ctes.len()).filter(|i| !bound.contains(i)) {
        ann_cte_body(st, i, &mut outer, &mut visited)?;
    }
    for i in 0..n {
        // Dead correlated subplans pushed by discarded candidate paths (e.g. a rejected minmax
        // InitPlan or replanned subquery) are unreachable from the final plan and have no outer
        // parameter frame to render their OuterRefs against.
        if !visited.get(i).copied().unwrap_or(true)
            && st.subplans.get(i).is_some_and(|sp| sp.n_params == 0)
        {
            ann_subplan_body(st, i, None, &mut outer, &mut visited)?;
        }
    }
    attach_unowned_ctes(st, root, &bound);
    Ok(())
}

/// Attach CTEs that are not owned by a `BindCtes` node to the topmost shown node of their defining
/// query scope (using `PlannerState::level_cte_scopes`), matching PG `SS_process_ctes` placement.
fn attach_unowned_ctes(st: &mut PlannerState<'_>, root: &mut PlanNode, bound: &[usize]) {
    if st.ctes.is_empty() {
        return;
    }
    let mut scope_bases: Vec<u32> = st
        .level_cte_scopes
        .iter()
        .flat_map(|scopes| scopes.iter().map(|s| s.base))
        .collect();
    scope_bases.sort_unstable();
    scope_bases.dedup();
    if scope_bases.is_empty() {
        return;
    }
    let mut cte_owner_base: Vec<Option<u32>> = Vec::with_capacity(st.ctes.len());
    for id in 0..st.ctes.len() {
        cte_owner_base.push(scope_bases.iter().copied().rfind(|&b| b <= id as u32));
    }
    let mut attached = vec![false; st.ctes.len()];
    for &id in bound {
        if let Some(slot) = attached.get_mut(id) {
            *slot = true;
        }
    }
    fn walk(
        node: &mut PlanNode,
        level_cte_scopes: &[Vec<std::sync::Arc<crate::context::CteScope>>],
        cte_owner_base: &[Option<u32>],
        attached: &mut [bool],
        parent_bases: &[u32],
    ) {
        let is_shown = !matches!(&node.kind, NodeKind::Project(p) if p.shown.is_none())
            && !matches!(&node.kind, NodeKind::Filter(f) if !f.gate)
            && !matches!(&node.kind, NodeKind::BindCtes(_))
            && !matches!(&node.kind, NodeKind::Gather(g) if g.hidden);
        if !is_shown {
            for child in node.children_mut() {
                walk(child, level_cte_scopes, cte_owner_base, attached, parent_bases);
            }
            return;
        }
        let node_level = match &node.kind {
            NodeKind::Project(p) if p.shown.is_some() => p.scan.as_ref().map_or(node.level, |s| s.level),
            _ => node.level,
        };
        let node_bases: Vec<u32> = level_cte_scopes
            .get(node_level as usize)
            .map(|scopes| scopes.iter().map(|s| s.base).collect())
            .unwrap_or_default();
        let mut to_attach = Vec::new();
        for (id, done) in attached.iter_mut().enumerate() {
            if *done {
                continue;
            }
            if matches!(&node.kind, NodeKind::CteScan(c) if c.cte_id as usize == id) {
                continue;
            }
            if let Some(base) = cte_owner_base.get(id).copied().flatten()
                && node_bases.contains(&base)
                && !parent_bases.contains(&base)
            {
                *done = true;
                to_attach.push(id.to_string());
            }
        }
        if !to_attach.is_empty() {
            node.props.push(Prop {
                key: ATTACH_CTES_PROP.to_string(),
                value: PropValue::List(to_attach),
            });
        }
        let mut child_bases = parent_bases.to_vec();
        for base in node_bases {
            if !child_bases.contains(&base) {
                child_bases.push(base);
            }
        }
        for child in node.children_mut() {
            walk(child, level_cte_scopes, cte_owner_base, attached, &child_bases);
        }
    }
    walk(root, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
    if attached.iter().all(|&d| d) {
        return;
    }
    for i in 0..st.ctes.len() {
        let placeholder = CteBodyPlan::Query(PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
        let mut body = std::mem::replace(&mut st.ctes[i].body, placeholder);
        match &mut body {
            CteBodyPlan::Query(p) | CteBodyPlan::Modify(p) => {
                walk(p, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
            }
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                walk(non_recursive, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
                walk(recursive, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
            }
        }
        st.ctes[i].body = body;
    }
    if attached.iter().all(|&d| d) {
        return;
    }
    for sp in &mut st.subplans {
        walk(&mut sp.plan, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
    }
}

/// Annotate one sub-plan body. `args` are the rendered correlation values pushed for its `OuterRef`s.
fn ann_subplan_body(
    st: &mut PlannerState<'_>,
    idx: usize,
    args: Option<Vec<String>>,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    if let Some(v) = visited.get_mut(idx) {
        *v = true;
    }
    let placeholder = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    // The body is swapped out while it is annotated so that nested references can reach the vector.
    let mut plan = match st.subplans.get_mut(idx) {
        Some(def) => std::mem::replace(&mut def.plan, placeholder),
        None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "sub-plan reference out of range")),
    };
    let pushed = args.is_some();
    if let Some(a) = args {
        outer.push(a);
    }
    let res = ann(st, &mut plan, Pending::default(), outer, visited).map(|_| ());
    if pushed {
        outer.pop();
    }
    if let Some(def) = st.subplans.get_mut(idx) {
        def.plan = plan;
    }
    res
}

/// Annotate the sub-plans referenced by the expressions of `node`, over inputs that computed `below`.
fn ann_owned_subplans(
    st: &mut PlannerState<'_>,
    node: &PlanNode,
    below: &[Known],
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    let level = match &node.kind {
        NodeKind::Project(p) => terms_level(&p.input),
        _ => terms_level(node),
    };
    for mut sp in owned_subplan_refs(node) {
        let row = row_read_by(st, node, level, sp.plan_id);
        sp.args = sp.args.iter().map(|arg| over_row(arg, &row)).collect();
        // PG attaches correlated UPDATE assignment subplans to the first child scan of an
        // inherited `Append` (`inherit:2088`), so its args name `i_1.f1` rather than parent `i.f1`.
        if let NodeKind::ModifyTable(m) = &node.kind
            && m.op == ModifyOp::Update
            && m.update.as_ref().is_some_and(|u| {
                u.assignments.iter().any(|(_, e)| {
                    e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(s) if s.plan_id == sp.plan_id))
                })
            })
        {
            let mut cur = &m.input;
            while let NodeKind::Project(p) = &cur.kind
                && p.shown.is_none()
            {
                cur = &p.input;
            }
            if let NodeKind::Append(a) = &cur.kind
                && let Some(first) = a.children.first()
            {
                sp.args = sp
                    .args
                    .iter()
                    .map(|arg| map_expr_to_member(first, arg).unwrap_or_else(|| arg.clone()))
                    .collect();
            }
        }
        ann_owned_subplan(st, &sp, level, below, outer, visited)?;
    }
    Ok(())
}

/// The row that the arguments of the sub-plan `plan_id` of `node` read by position.
fn row_read_by(st: &PlannerState<'_>, node: &PlanNode, level: u32, plan_id: u32) -> Vec<BoundExpr> {
    let NodeKind::ModifyTable(m) = &node.kind else {
        return node.children().into_iter().flat_map(|child| child.vars.iter().cloned()).collect();
    };
    let calls = |e: &BoundExpr| e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if sp.plan_id == plan_id));
    let rows = st.dml_rows.get(&level).cloned().unwrap_or_default();
    if m.target.wco.iter().any(|w| calls(&w.expr)) {
        return rows.new_row(&m.target);
    }
    if m.returning.iter().any(calls) {
        return rows.returning_row(&m.target);
    }
    match m.insert.as_ref().and_then(|ins| ins.on_conflict.as_ref()).map(|c| &c.action) {
        Some(ConflictPlanAction::DoUpdate { assignments, where_ })
            if assignments.iter().map(|(_, e)| e).chain(where_).any(calls) =>
        {
            rows.conflict_row(&m.target)
        }
        _ => m.input.vars.clone(),
    }
}

/// Annotate a sub-plan referenced by a node's expression, rendering its correlation arguments first.
fn ann_owned_subplan(
    st: &mut PlannerState<'_>,
    sp: &SubPlanRef,
    level: u32,
    below: &[Known],
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    let idx = sp.plan_id as usize;
    let seen = match visited.get(idx) {
        Some(v) => *v,
        None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "sub-plan reference out of range")),
    };
    if seen {
        return Ok(());
    }
    let args = render_all(st, &sp.args, Scope { level, qualify: true, outer: outer.as_slice(), below, reads: false })?;
    ann_subplan_body(st, idx, Some(args), outer, visited)
}

/// Annotate CTE body `i` (its nodes only; the CTE is swapped out while it is walked).
fn ann_cte_body(st: &mut PlannerState<'_>, i: usize, outer: &mut Vec<Vec<String>>, visited: &mut [bool]) -> Result<()> {
    let placeholder = CteBodyPlan::Query(PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut body = match st.ctes.get_mut(i) {
        Some(cte) => std::mem::replace(&mut cte.body, placeholder),
        None => return Ok(()),
    };
    let res = match &mut body {
        CteBodyPlan::Query(p) | CteBodyPlan::Modify(p) => ann(st, p, Pending::default(), outer, visited).map(|_| ()),
        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
            match ann(st, non_recursive, Pending::default(), outer, visited) {
                Ok(_) => ann(st, recursive, Pending::default(), outer, visited).map(|_| ()),
                Err(e) => Err(e),
            }
        }
    };
    if let Some(cte) = st.ctes.get_mut(i) {
        cte.body = body;
    }
    res
}

/// Annotate `node` and everything below it, which comes first: a node is written in terms of what is below it. `Filter`
/// and `Project` nodes are not shown unless marked so: their predicate and output are passed down to the shown node they
/// sit on.
fn ann(
    st: &mut PlannerState<'_>,
    node: &mut PlanNode,
    mut pend: Pending,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<Given> {
    pgarbor_common::stack::check()?;
    let drops_junk = drops_junk(node);
    let given = match &mut node.kind {
        NodeKind::Filter(f) if !f.gate => {
            pend.filters.push((f.predicate.clone(), terms_level(&f.input)));
            ann(st, &mut f.input, pend, outer, visited)?
        }
        NodeKind::BindCtes(b) => {
            let level = terms_level(&b.input);
            for bind in &b.binds {
                let scope = Scope { level, qualify: true, outer: outer.as_slice(), below: &[], reads: false };
                let args = render_all(st, &bind.params, scope)?;
                outer.push(args);
                let res = ann_cte_body(st, bind.cte_id as usize, outer, visited);
                outer.pop();
                res?;
            }
            ann(st, &mut b.input, pend, outer, visited)?
        }
        NodeKind::Project(p) if p.shown.is_none() => {
            let within = terms_level(&p.input);
            let ProjectNode { input, exprs, scan, .. } = p.as_mut();
            let exprs: Vec<BoundExpr> = exprs.iter().map(|e| over_input(e, input)).collect();
            if let Some(scan) = scan {
                match (scan.merged, &pend.output) {
                    (true, None) => pend.output = Some((exprs.clone(), within)),
                    (true, Some(_)) => {}
                    // It returns what the node below does.
                    (false, _) => pend.output = None,
                }
                let (level, rt_index, merged) = (scan.level, scan.rt_index, scan.merged);
                pend.merged = merged;
                let in_merge = pend.merge_cols.is_some();
                if !in_merge || merged {
                    pend.scans.push(HiddenScan { level, rt_index, merged, vars: node.vars.clone(), exprs: exprs.clone(), within });
                }
                let mut given = ann(st, input, pend, outer, visited)?;
                if in_merge && !merged {
                    given.out = Vec::new();
                } else {
                    let value = |(v, e): (&BoundExpr, &BoundExpr)| {
                        let known = given.out.iter().find(|k| k.level == within && k.expr == *e)?;
                        Some(Known { level, expr: v.clone(), ..known.clone() })
                    };
                    given.out = node.vars.iter().zip(&exprs).filter_map(value).collect();
                }
                given
            } else {
                let named = computed_columns(st, within, &node.vars, &exprs);
                let grouping_planned: Vec<(BoundExpr, BoundExpr)> = node
                    .vars
                    .iter()
                    .zip(&exprs)
                    .filter(|(v, e)| {
                        v != e
                            && v.any(&mut |x| matches!(&x.kind, ExprKind::Grouping(g) if g.exprs.iter().any(crate::subplan::has_sublink)))
                    })
                    .map(|(v, e)| (v.clone(), e.clone()))
                    .collect();
                if !drops_junk && pend.output.is_none() {
                    let output = if is_plain_scan(input) {
                        exprs
                            .iter()
                            .enumerate()
                            .map(|(i, e)| match (node.vars.get(i).map(|v| &v.kind), &e.kind) {
                                (Some(ExprKind::Column(c)), ExprKind::Const(pgarbor_types::Datum::Oid(_))) if c.levels_up == 0 && c.attnum == -6 => {
                                    node.vars[i].clone()
                                }
                                _ => e.clone(),
                            })
                            .collect()
                    } else {
                        exprs
                    };
                    pend.output = Some((output, within));
                } else if let Some((existing, _)) = &mut pend.output {
                    // Preserve planned SubPlan IDs inside `GroupingExpr::exprs` when an upper
                    // junk-dropping `Project` passed `Project #1`'s unresolved `vars` (`groupingsets:599`).
                    for o in existing.iter_mut() {
                        if let ExprKind::Grouping(og) = &o.kind
                            && og.exprs.iter().any(crate::subplan::has_sublink)
                            && let Some(planned) = exprs.iter().find(|e| {
                                matches!(&e.kind, ExprKind::Grouping(eg)
                                    if eg.args == og.args
                                        && !eg.exprs.is_empty()
                                        && eg.exprs.iter().any(|x| x.any(&mut |p| matches!(p.kind, ExprKind::SubPlan(_)))))
                            })
                        {
                            *o = planned.clone();
                        }
                    }
                }
                let merged = std::mem::take(&mut pend.merged);
                let mut given = ann(st, input, pend, outer, visited)?;
                let scope = Scope {
                    level: within,
                    qualify: true,
                    outer: outer.as_slice(),
                    below: &given.under,
                    reads: given.reads,
                };
                given.out = if merged {
                    let mut out = Vec::new();
                    for v in &node.vars {
                        if let Some(known) = given.out.iter().find(|k| k.level == within && k.expr == *v) {
                            out.push(known.clone());
                        } else if !matches!(v.kind, ExprKind::Column(_) | ExprKind::InputRef(_)) {
                            // A hidden `Project` under a merged `SubqueryScan` may compute a
                            // `Const`, `OuterRef`, or compound expression (`join:9631, 10620, 10671`).
                            let (bare, qualified) = both_texts(st, v, scope, &given.windows)?;
                            out.push(Known {
                                level: within,
                                expr: v.clone(),
                                bare: format!("({bare})"),
                                qualified: format!("({qualified})"),
                            });
                        }
                    }
                    out
                } else {
                    let mut out = Vec::new();
                    for (v, e) in named {
                        let (bare, qualified) = both_texts(st, &e, scope, &given.windows)?;
                        let texts = if matches!(e.kind, ExprKind::Column(_)) { (bare, qualified) } else { (format!("({bare})"), format!("({qualified})")) };
                        out.push(Known { level: within, expr: v, bare: texts.0, qualified: texts.1 });
                    }
                    for (v, e) in grouping_planned {
                        let (bare, qualified) = both_texts(st, &e, scope, &given.windows)?;
                        out.push(Known { level: within, expr: v, bare: format!("({bare})"), qualified: format!("({qualified})") });
                    }
                    out.extend(values_of(st, &node.vars, &given.out, scope, &given.windows, &|_| true)?);
                    out
                };
                given
            }
        }
        _ => {
            let level = node.level;
            // GROUPING names its arguments as the planned keys, whose sub-selects are sub-plans by now.
            if let NodeKind::Aggregate(a) = &node.kind
                && st.group_keys.get(&level).is_some_and(|keys| keys.iter().any(BoundExpr::contains_sublink))
            {
                st.group_keys.insert(level, a.group_keys.iter().map(|key| over_input(key, &a.input)).collect());
            }
            return ann_shown(st, node, pend, outer, visited);
        }
    };
    node.props.clear();
    ann_owned_subplans(st, node, &given.under, outer, visited)?;
    Ok(given)
}

/// The values of merged sub-queries that a projection computes ([`crate::placeholder`]).
fn computed_columns(st: &PlannerState<'_>, level: u32, vars: &[BoundExpr], exprs: &[BoundExpr]) -> Vec<(BoundExpr, BoundExpr)> {
    let is_name = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)));
    vars.iter().zip(exprs).filter(|(v, e)| v != e && is_name(v)).map(|(v, e)| (v.clone(), e.clone())).collect()
}

/// `e` with bare and with qualified column names.
fn both_texts(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>, windows: &[(BoundExpr, WindowText)]) -> Result<(String, String)> {
    let bare = render_with_windows(st, e, Scope { qualify: false, ..sc }, windows.to_vec())?;
    Ok((bare, render_with_windows(st, e, Scope { qualify: true, ..sc }, windows.to_vec())?))
}

fn is_values(st: &PlannerState<'_>, level: u32, rt_index: u32) -> bool {
    let names = st.range_names.get(level as usize);
    let entry = names.zip((rt_index as usize).checked_sub(1)).and_then(|(names, at)| names.get(at));
    entry.is_some_and(|(name, _)| is_values_name(name))
}

/// Those of the values `vars` that are more than a column, and how a node above calls them: as the inputs `below` do, or
/// as they are computed in `scope`. `computed` tells whether this node computes a column of a sub-select without a node.
fn values_of(
    st: &PlannerState<'_>,
    vars: &[BoundExpr],
    below: &[Known],
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
    computed: &dyn Fn(&BoundExpr) -> bool,
) -> Result<Vec<Known>> {
    let mask = crate::agg::grouping_mask();
    let level = scope.level;
    let mut out: Vec<Known> = Vec::new();
    for v in vars.iter().filter(|v| **v != mask) {
        if let Some(known) = below.iter().find(|k| k.level == level && k.expr == *v) {
            out.push(known.clone());
            continue;
        }
        // A redundant Collate wrapper over a plain column simplifies back to that column (`applyRelabelType`),
        // so it must not be wrapped in parentheses as a computed expression.
        if matches!(strip_redundant_collate(st, level, v).as_ref().map(|e| &e.kind), Some(ExprKind::Column(_))) {
            continue;
        }
        let (bare, qualified) = match &v.kind {
            ExprKind::Const(_) => continue,
            ExprKind::Column(c) if c.attnum == 0 && is_values(st, level, c.rt_index) => both_texts(st, v, scope, windows)?,
            // The value of a merged sub-query, computed in the target list of this node.
            ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)) => {
                let known = |c: ColumnRef| out.iter().chain(below).any(|k| k.level == level && matches!(&k.expr.kind, ExprKind::Column(x) if *x == c));
                both_texts(st, &crate::placeholder::spread(st, level, v.clone(), &known)?, scope, windows)?
            }
            ExprKind::Column(c) => match scan_term(st, level, c) {
                Some(term) if !term.simple && computed(v) => (term.bare.clone(), term.qualified.clone()),
                _ => continue,
            },
            _ => both_texts(st, v, scope, windows)?,
        };
        out.push(Known { level, expr: v.clone(), bare: format!("({bare})"), qualified: format!("({qualified})") });
    }
    Ok(out)
}

/// Whether `node` only takes the resjunk columns off its query level's result (`sort_limit`). PG leaves that to
/// the executor, so the nodes below show them.
pub(crate) fn drops_junk(node: &PlanNode) -> bool {
    let NodeKind::Project(p) = &node.kind else { return false };
    let result = match &p.input.kind {
        NodeKind::Sort(_) | NodeKind::Limit(_) | NodeKind::Distinct(_) | NodeKind::ProjectSet(_) => true,
        NodeKind::Project(targets) if targets.scan.is_none() => {
            matches!(targets.shown, Some(ShownProject::Result))
                || matches!(targets.input.kind, NodeKind::WindowAgg(_) | NodeKind::Sort(_))
        }
        _ => false,
    };
    result
        && p.scan.is_none()
        && node.level == p.input.level
        && p.exprs.len() < p.input.width()
        && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == i))
}

/// The output of the scan under a DELETE or UPDATE, as PostgreSQL's target list has it: a DELETE reads back the
/// row by its row identity alone; an UPDATE computes the new values of the columns it sets, then the row identity.
fn dml_scan_output(
    op: ModifyOp,
    slot: Option<u32>,
    assigns: &[(i16, BoundExpr)],
    insert: Option<&InsertSpec>,
    child: &PlanNode,
    inherited: bool,
) -> Option<(Vec<BoundExpr>, u32)> {
    if matches!(op, ModifyOp::Insert) {
        return insert.and_then(|spec| insert_output(spec, child));
    }
    // The dummy relation in place of the scan has PostgreSQL's target list too.
    let dummy = matches!(&child.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const));
    // The `Result` that `show_inherited_projection` puts above the scan or `Append` has the target list the scan would have.
    let child = match &child.kind {
        NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Result)) => &p.input,
        _ => child,
    };
    if !is_plain_scan(child) && !dummy && !matches!(&child.kind, NodeKind::Append(_)) {
        return None;
    }
    let rowid = child.vars.get(slot? as usize)?.clone();
    let mut exprs = match op {
        ModifyOp::Delete => Vec::new(),
        ModifyOp::Update => {
            let mut sorted: Vec<&(i16, BoundExpr)> = assigns.iter().collect();
            sorted.sort_by_key(|(attnum, _)| *attnum);
            let mut values: Vec<BoundExpr> = sorted.into_iter().map(|(_, value)| over_input(value, child)).collect();
            let sources = row_sources(&values);
            values.extend(sources);
            values
        }
        ModifyOp::Insert | ModifyOp::Merge => return None,
    };
    // An inheritance tree with no member left has no row identity to hand up.
    if dummy && inherited {
        exprs.push(BoundExpr::null(TypeId::OID));
        exprs.push(BoundExpr::null(rowid.ty));
    } else {
        // PG `add_row_identity_columns`: `tableoid` tells which table of an inheritance tree a row is in.
        if let ExprKind::Column(c) = &rowid.kind
            && inherited
        {
            exprs.push(BoundExpr::column(0, c.rt_index, -6, TypeId::OID));
        }
        exprs.push(rowid);
    }
    Some((exprs, terms_level(child)))
}

/// What PostgreSQL's target list of an UPDATE has after the new column values: one hidden entry per `SET (a, b) =
/// (SELECT ..)`, which runs the sub-select anew for each row (`MULTIEXPR_SUBLINK`). One that reads nothing of the row
/// is an init plan and leaves a null behind.
fn row_sources(values: &[BoundExpr]) -> Vec<BoundExpr> {
    // Only a column the new value takes from the sub-select counts: a row comparison inside a value reads the
    // columns of its sub-plan in the same way.
    fn find(value: &BoundExpr, found: &mut std::collections::BTreeMap<u32, BoundExpr>) {
        match &value.kind {
            ExprKind::FieldSelect(f) => match &f.arg.kind {
                ExprKind::SubPlan(p) if p.kind == SubLinkKind::Row && p.test.is_none() => {
                    let entry = if p.args.is_empty() { BoundExpr::null(f.arg.ty) } else { f.arg.clone() };
                    found.insert(p.plan_id, entry);
                }
                _ => find(&f.arg, found),
            },
            ExprKind::FieldAssign(f) => {
                find(&f.container, found);
                find(&f.value, found);
            }
            ExprKind::SubscriptAssign(s) => {
                find(&s.container, found);
                find(&s.value, found);
            }
            _ => {}
        }
    }
    let mut found = std::collections::BTreeMap::new();
    for value in values {
        find(value, &mut found);
    }
    found.into_values().collect()
}

/// The output of the input of an INSERT, as PostgreSQL's target list has it: every column of the table in order, the
/// values the statement supplies and the defaults of the others (`NULL` for a column with none).
fn insert_output(ins: &InsertSpec, child: &PlanNode) -> Option<(Vec<BoundExpr>, u32)> {
    if !ins.generated.is_empty() || !ins.supplied_checks.is_empty() {
        return None;
    }
    let last = ins.columns.iter().chain(ins.defaults.iter().map(|(attnum, _)| attnum)).copied().max()?;
    let mut node = child;
    loop {
        let identity = |p: &ProjectNode| {
            p.shown.is_none()
                && p.scan.is_none()
                && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == i))
        };
        match &node.kind {
            NodeKind::Project(p) if identity(p) => node = &p.input,
            NodeKind::BindCtes(b) => node = &b.input,
            NodeKind::Filter(f) if !f.gate => node = &f.input,
            _ => break,
        }
    }
    // The values the input gives: a single row is a `Result` with them as expressions, a list of rows is a VALUES scan
    // whose columns are `"*VALUES*".columnN`, and a subquery scan supplies its `vars`.
    let value = |pos: usize| -> Option<BoundExpr> {
        match &node.kind {
            NodeKind::Result(single) => single.exprs.get(pos).cloned(),
            NodeKind::ValuesScan(_) => Some(BoundExpr::column(0, 0, i16::try_from(pos + 1).ok()?, node.out.get(pos)?.ty)),
            NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })) => node.vars.get(pos).cloned(),
            _ => None,
        }
    };
    let mut exprs = Vec::new();
    for attnum in 1..=last {
        if let Some((_, value)) = ins.defaults.iter().find(|(a, _)| *a == attnum) {
            exprs.push(value.clone());
        } else if let Some(pos) = ins.columns.iter().position(|a| *a == attnum) {
            exprs.push(value(pos)?);
        }
    }
    Some((exprs, terms_level(node)))
}

/// The columns `exprs` read, system columns too, in the order they are first read (PG `pull_var_clause`).
fn columns_of(exprs: &[BoundExpr]) -> Vec<BoundExpr> {
    let mut out: Vec<BoundExpr> = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            if matches!(x.kind, ExprKind::Column(_)) && !out.contains(x) {
                out.push(x.clone());
            }
            true
        });
    }
    out
}

/// The columns of `scan` that `exprs` read, in the order of the table. The executor reads the whole row and decides
/// what it needs from it later, so this only shows in EXPLAIN.
fn read_by(exprs: &[BoundExpr], scan: &PlanNode) -> Vec<BoundExpr> {
    let read = |var: &&BoundExpr| exprs.iter().any(|e| e.any(&mut |x| x == *var));
    scan.vars.iter().filter(read).cloned().collect()
}

/// What a scan under `ProjectSet` lists. PG gives it the whole table row (`use_physical_tlist`), whatever is read of
/// it above, unless the table has a dropped column (`build_physical_tlist`) or a system column is read: then only
/// the columns read.
fn under_project_set(exprs: &[BoundExpr], child: &PlanNode) -> Option<(Vec<BoundExpr>, u32)> {
    let mut node = child;
    loop {
        match &node.kind {
            NodeKind::Filter(f) => node = &f.input,
            NodeKind::Project(p) if p.scan.is_none() => node = &p.input,
            _ => break,
        }
    }
    let table = match &node.kind {
        NodeKind::SeqScan(s) => &s.table,
        NodeKind::IndexScan(s) if s.index_only.is_none() => &s.table,
        NodeKind::BitmapHeapScan(s) => &s.table,
        _ => return None,
    };
    let narrow = table.col_types.contains(&TypeId::of(0)) || node.vars.len() > table.col_types.len();
    let vars = if narrow { read_by(exprs, node) } else { node.vars.clone() };
    Some((vars, terms_level(node)))
}

/// A table scan, possibly under filters: its output is the table row.
fn is_plain_scan(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => true,
        NodeKind::Filter(f) => is_plain_scan(&f.input),
        // A scan cut down to the columns the statement reads (narrow.rs) is the table row still: its projection only picks.
        NodeKind::Project(p) => p.scan.is_none() && p.exprs.iter().all(|e| p.input.vars.contains(e)) && is_plain_scan(&p.input),
        _ => false,
    }
}

/// Whether `outer` (a `Distinct` or `Aggregate` on the outer side of a `NestedLoop`) relabels
/// text column `param` to a different collation, so PG 18.7's `NestLoopParam` prints `(outer.col)::text`.
/// Plain scans (e.g. `collate.icu.utf8` `test_memoize_ci`) return `false`.
fn outer_relabels_param(st: &PlannerState<'_>, outer: &PlanNode, param: &BoundExpr) -> bool {
    let mut cur = outer;
    while let NodeKind::Project(p) = &cur.kind {
        if p.shown.is_some() {
            break;
        }
        cur = &p.input;
    }
    if param.ty != TypeId::TEXT {
        return false;
    }
    let param_base = match &param.kind {
        ExprKind::Collate(c) => &c.arg,
        _ => param,
    };
    let ExprKind::Column(col) = &param_base.kind else {
        return false;
    };
    let col_coll = column_collation(st, terms_level(cur), col.rt_index, col.attnum);
    if col_coll == 0 {
        return false;
    }
    match &cur.kind {
        NodeKind::Distinct(d) => d.key_slots.iter().zip(&d.collations).any(|(&slot, &coll)| {
            d.input.vars.get(slot as usize).is_some_and(|v| {
                let (v_base, v_coll) = match &v.kind {
                    ExprKind::Collate(c) => (&c.arg, c.collation),
                    _ => (v, v.collation),
                };
                let eff_coll = if coll != 0 { coll } else { v_coll };
                eff_coll != 0 && eff_coll != col_coll && v_base == param_base
            })
        }),
        NodeKind::Aggregate(a) => a.group_keys.iter().any(|k| {
            matches!(&k.kind, ExprKind::Collate(c) if c.collation != 0 && c.collation != col_coll && c.arg == *param_base)
        }),
        _ => false,
    }
}

/// If `child` is a plain scan whose single relation is only ever referenced as whole-row `attnum == 0`
/// across `used` and the scan's own quals, return `Output: rel.*` (PG `rangefuncs.out:2384`).
fn whole_row_scan_output(child: &PlanNode, used: &[&BoundExpr]) -> Option<(Vec<BoundExpr>, u32)> {
    if !is_plain_scan(child) {
        return None;
    }
    let mut scan = child;
    loop {
        match &scan.kind {
            NodeKind::Filter(f) => scan = &f.input,
            NodeKind::Project(p) if p.scan.is_none() => scan = &p.input,
            _ => break,
        }
    }
    let mut rt_opt = None;
    for v in &scan.vars {
        let ExprKind::Column(c) = &v.kind else { continue };
        if c.levels_up != 0 {
            continue;
        }
        match rt_opt {
            None => rt_opt = Some(c.rt_index),
            Some(rt) if rt != c.rt_index => return None,
            Some(_) => {}
        }
    }
    let rt = rt_opt?;
    let mut saw_whole = false;
    let mut saw_attr = false;
    let mut inspect = |e: &BoundExpr| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == 0
                && c.rt_index == rt
            {
                if c.attnum == 0 {
                    saw_whole = true;
                } else {
                    saw_attr = true;
                }
            }
            !saw_attr
        });
    };
    for e in used {
        inspect(e);
    }
    match &scan.kind {
        NodeKind::SeqScan(s) => {
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        NodeKind::IndexScan(s) => {
            for c in &s.index_cond {
                inspect(c);
            }
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        NodeKind::BitmapHeapScan(s) => {
            for c in &s.recheck {
                inspect(c);
            }
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        _ => {}
    }
    if !saw_whole || saw_attr {
        return None;
    }
    let ty = used
        .iter()
        .find_map(|e| {
            let mut found = None;
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::Column(c) = &x.kind
                    && c.levels_up == 0
                    && c.rt_index == rt
                    && c.attnum == 0
                {
                    found = Some(x.ty);
                }
                found.is_none()
            });
            found
        })
        .unwrap_or(TypeId::RECORD);
    Some((vec![BoundExpr::column(0, rt, 0, ty)], terms_level(scan)))
}

/// Map the parent-level columns requested of an inherited `Append` under `ModifyTable` (`wanted`)
/// into the member's own columns via its wrapper `Project` node. Any `ROW(member_oid, member_ctid)`
/// is displayed as `member.tableoid, member.ctid` without modifying the executable plan node.
fn member_dml_output(child: &PlanNode, wanted: &[BoundExpr]) -> Option<(Vec<BoundExpr>, u32)> {
    let mut cur = child;
    let mut proj_exprs: Option<&[BoundExpr]> = None;
    let mut proj_vars: Option<&[BoundExpr]> = None;
    while let NodeKind::Project(p) = &cur.kind
        && p.shown.is_none()
    {
        if proj_exprs.is_none() {
            proj_exprs = Some(&p.exprs);
            proj_vars = Some(&cur.vars);
        }
        cur = &p.input;
    }
    let vars = proj_vars.unwrap_or(&child.vars);
    let exprs = proj_exprs.unwrap_or(&child.vars);
    let find_rowid = |list: &[BoundExpr]| -> Option<BoundExpr> {
        for e in list {
            match &e.kind {
                ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM => return Some(e.clone()),
                ExprKind::Row(r) => {
                    if let Some(id) = r.args.iter().find(|a| matches!(&a.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM)) {
                        return Some(id.clone());
                    }
                }
                _ => {}
            }
        }
        None
    };
    let member_rowid = find_rowid(exprs).or_else(|| find_rowid(&cur.vars))?;
    let member_rt = match &member_rowid.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => return None,
    };
    let mut out = Vec::new();
    let push_unique = |dst: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !dst.contains(&e) {
            dst.push(e);
        }
    };
    let map_col = |w: &BoundExpr| -> Option<BoundExpr> {
        let ExprKind::Column(c) = &w.kind else { return None };
        if c.attnum == crate::build_dml::TABLEOID_ATTNUM {
            return Some(BoundExpr::column(0, member_rt, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID));
        }
        if c.attnum == crate::planner::ROWID_ATTNUM {
            return Some(member_rowid.clone());
        }
        let pos = vars.iter().position(|v| v == w)?;
        let mapped = exprs.get(pos)?;
        let resolved = match &mapped.kind {
            ExprKind::InputRef(i) => cur.vars.get(*i as usize).unwrap_or(mapped),
            _ => mapped,
        };
        if matches!(&resolved.kind, ExprKind::Const(pgarbor_types::Datum::Null)) {
            None
        } else {
            Some(resolved.clone())
        }
    };
    let remap_expr = |e: &BoundExpr| -> BoundExpr {
        e.clone()
            .transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
                if matches!(x.kind, ExprKind::Column(_))
                    && let Some(m) = map_col(&x)
                {
                    return Ok(m);
                }
                Ok(x)
            })
            .unwrap_or_else(|_| e.clone())
    };
    for w in wanted {
        match &w.kind {
            ExprKind::Column(_) => {
                if let Some(m) = map_col(w) {
                    push_unique(&mut out, m);
                }
            }
            // Keep parameters (`$2` in `partition_prune:4746,4765`) and multiexpr row SubPlan
            // entries (`(SubPlan 1).col1`, `(rescan SubPlan 1)` in `inherit:2088`) intact.
            ExprKind::Param(_) | ExprKind::SubPlan(_) => {
                push_unique(&mut out, remap_expr(w));
            }
            ExprKind::FieldSelect(f) if matches!(f.arg.kind, ExprKind::SubPlan(_)) => {
                push_unique(&mut out, remap_expr(w));
            }
            _ => {
                for c in columns_of(std::slice::from_ref(w)) {
                    if let Some(m) = map_col(&c) {
                        push_unique(&mut out, m);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        return None;
    }
    Some((out, terms_level(cur)))
}

/// Rewrite a parent-level expression `e` (e.g. a `Merge Append` sort key `(1 - matest0.id)`)
/// into a member child's column terms via its wrapper `Project` (peeling a `Sort` above it when
/// `Merge Append` sorts an unindexed member scan such as `inherit:1770`).
fn map_expr_to_member(child: &PlanNode, e: &BoundExpr) -> Option<BoundExpr> {
    let mut cur = child;
    let mut proj_exprs: Option<&[BoundExpr]> = None;
    let mut proj_vars: Option<&[BoundExpr]> = None;
    loop {
        match &cur.kind {
            NodeKind::Project(p) if p.shown.is_none() => {
                if proj_exprs.is_none() {
                    proj_exprs = Some(&p.exprs);
                    proj_vars = Some(&cur.vars);
                }
                cur = &p.input;
            }
            NodeKind::Sort(s) if proj_exprs.is_none() => {
                cur = &s.input;
            }
            _ => break,
        }
    }
    let vars = proj_vars?;
    let exprs = proj_exprs?;
    e.clone()
        .transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Column(_) = &x.kind
                && let Some(pos) = vars.iter().position(|v| v == &x)
                && let Some(mapped) = exprs.get(pos)
            {
                let resolved = match &mapped.kind {
                    ExprKind::InputRef(i) => cur.vars.get(*i as usize).unwrap_or(mapped),
                    _ => mapped,
                };
                return Ok(resolved.clone());
            }
            Ok(x)
        })
        .ok()
}

type DmlJoinOutput = (Vec<BoundExpr>, Vec<BoundExpr>, Option<u32>, u32);

/// Pruned `Output:` and propagated column set for an `UPDATE` or `DELETE` whose input is a join
/// (`Nested Loop`, `Hash Join`, `Merge Join`), returning `(top_output, needed_cols, target_rowid_rt, terms_level)`.
fn dml_join_output(
    st: &PlannerState<'_>,
    m: &crate::plan::ModifyTableNode,
    level: u32,
    inherited: bool,
) -> Option<DmlJoinOutput> {
    let mut child = &m.input;
    while let NodeKind::Project(p) = &child.kind
        && p.shown.is_none()
    {
        child = &p.input;
    }
    if let NodeKind::BindCtes(b) = &child.kind {
        child = &b.input;
    }
    if !matches!(&child.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_)) {
        return None;
    }
    let join_level = terms_level(child);
    if m.target.meta.kind == pgarbor_catalog::model::RelKind::View {
        if m.op != ModifyOp::Update {
            return None;
        }
        let upd = m.update.as_ref()?;
        let mut output: Vec<BoundExpr> = Vec::new();
        let push_unique = |list: &mut Vec<BoundExpr>, e: BoundExpr| {
            if !list.contains(&e) {
                list.push(e);
            }
        };
        let resolve_to_child = |e: BoundExpr| -> BoundExpr {
            let mut cur = e;
            let mut chain: Vec<&PlanNode> = Vec::new();
            let mut n = &m.input;
            while let NodeKind::Project(p) = &n.kind && p.shown.is_none() {
                chain.push(n);
                n = &p.input;
            }
            for proj_node in chain {
                let NodeKind::Project(p) = &proj_node.kind else { continue };
                let fallback = cur.clone();
                cur = cur
                    .transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
                        if matches!(x.kind, ExprKind::Column(_))
                            && let Some(pos) = proj_node.vars.iter().position(|v| v == &x)
                            && let Some(mapped) = p.exprs.get(pos)
                        {
                            let resolved = match &mapped.kind {
                                ExprKind::InputRef(i) => p.input.vars.get(*i as usize).unwrap_or(mapped),
                                _ => mapped,
                            };
                            return Ok(resolved.clone());
                        }
                        Ok(x)
                    })
                    .unwrap_or(fallback);
            }
            cur
        };
        let mut sorted: Vec<&(i16, BoundExpr)> = upd.assignments.iter().collect();
        sorted.sort_by_key(|(attnum, _)| *attnum);
        for (_, value) in sorted {
            push_unique(&mut output, resolve_to_child(over_input(value, &m.input)));
        }
        // PG's INSTEAD OF trigger join carries the view's whole-row tuple as `ROW(col1, col2, ...)`,
        // followed by base-table row identities (`foo.ctid, joinme.ctid, foo.tableoid` in `returning:787`).
        let ncols = m.target.meta.columns.len();
        let row_args: Vec<BoundExpr> = m
            .input
            .vars
            .iter()
            .take(ncols)
            .cloned()
            .map(resolve_to_child)
            .collect();
        if !row_args.is_empty() && row_args.len() == ncols {
            let row_names: Vec<String> = m.target.meta.columns.iter().map(|c| c.name.clone()).collect();
            push_unique(
                &mut output,
                BoundExpr::new(
                    ExprKind::Row(Box::new(pgarbor_sql::ir::RowExpr {
                        args: row_args,
                        names: row_names,
                        explicit_cast: false,
                        join_alias: None,
                        version: None,
                    })),
                    TypeId::of(pgarbor_types::oids::RECORD),
                ),
            );
        }
        let mut rowids: Vec<BoundExpr> = child
            .vars
            .iter()
            .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::planner::ROWID_ATTNUM))
            .cloned()
            .collect();
        rowids.sort_by_key(|v| match &v.kind {
            ExprKind::Column(c) => c.rt_index,
            _ => u32::MAX,
        });
        for v in rowids {
            push_unique(&mut output, v);
        }
        let mut tableoids: Vec<BoundExpr> = child
            .vars
            .iter()
            .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::build_dml::TABLEOID_ATTNUM))
            .cloned()
            .collect();
        tableoids.sort_by_key(|v| match &v.kind {
            ExprKind::Column(c) => c.rt_index,
            _ => u32::MAX,
        });
        for v in tableoids {
            push_unique(&mut output, v);
        }
        let mut needed = columns_of(&output);
        let mut add_expr = |e: &BoundExpr| {
            for c in columns_of(std::slice::from_ref(e)) {
                if !needed.contains(&c) {
                    needed.push(c);
                }
            }
        };
        match &child.kind {
            NodeKind::NestedLoop(n) => {
                if let Some(q) = &n.qual { add_expr(q); }
            }
            NodeKind::HashJoin(h) => {
                for k in h.outer_keys.iter().chain(&h.inner_keys) { add_expr(k); }
                if let Some(q) = &h.qual { add_expr(q); }
            }
            NodeKind::MergeJoin(mj) => {
                for k in mj.left_keys.iter().chain(&mj.right_keys) { add_expr(&k.expr); }
                if let Some(q) = &mj.qual { add_expr(q); }
            }
            _ => {}
        }
        return Some((output, needed, None, join_level));
    }
    let rowid = m.input.vars.get(m.rowid_slot? as usize)?.clone();
    let ExprKind::Column(rowid_col) = &rowid.kind else {
        return None;
    };
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !list.contains(&e) {
            list.push(e);
        }
    };
    if m.op == ModifyOp::Update
        && let Some(upd) = &m.update
    {
        let mut sorted: Vec<&(i16, BoundExpr)> = upd.assignments.iter().collect();
        sorted.sort_by_key(|(attnum, _)| *attnum);
        let values: Vec<BoundExpr> = sorted.into_iter().map(|(_, value)| over_input(value, &m.input)).collect();
        let sources = row_sources(&values);
        for v in values.into_iter().chain(sources) {
            push_unique(&mut output, v);
        }
    }
    // PG 18.7 order (`returning:682,710`): assignment values, non-target ROW_MARK_REFERENCE ctids
    // (in rtable order), RETURNING non-target columns, ROW_MARK_COPY whole rows, target tableoid/ctid,
    // non-target tableoids.
    let mut non_target_rowids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::planner::ROWID_ATTNUM && c.rt_index != rowid_col.rt_index))
        .cloned()
        .collect();
    non_target_rowids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => u32::MAX,
    });
    for v in non_target_rowids {
        push_unique(&mut output, v);
    }
    // Non-target `FROM` columns read by `RETURNING` (e.g. `joinme.other` in `returning.out:710`).
    if !m.returning.is_empty()
        && let Some(rows) = st.dml_rows.get(&level)
    {
        let ret_row = rows.returning_row(&m.target);
        let mut skip_rts: Vec<u32> = vec![m.target.rt, rowid_col.rt_index];
        for e in &ret_row {
            if let ExprKind::Column(c) = &e.kind
                && c.levels_up == 0
                && !child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index))
                && !skip_rts.contains(&c.rt_index)
            {
                skip_rts.push(c.rt_index);
            }
        }
        for e in &m.returning {
            over_row(e, &ret_row).walk(&mut |x: &BoundExpr| {
                if let ExprKind::Column(c) = &x.kind
                    && c.levels_up == 0
                    && !skip_rts.contains(&c.rt_index)
                    && child.vars.contains(x)
                {
                    push_unique(&mut output, x.clone());
                }
                true
            });
        }
    }
    // Non-table `FROM`/`USING` relations (e.g. `wcte` in `with:3622,3637`) carry `ROW_MARK_COPY` whole-row output.
    if m.op == ModifyOp::Delete && m.returning.is_empty() {
        let mut copy_rts = Vec::new();
        collect_copy_rowmark_rts(child, m.target.rt, &mut copy_rts);
        for rt in copy_rts {
            push_unique(&mut output, BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD)));
        }
    }
    // Carry `tableoid` columns in PG `rtable` order (`(top_parent(rt), rt)`), placing target
    // `ctid` immediately after target `tableoid` (`returning:682`: `foo_1.tableoid, foo_2.tableoid,
    // foo_2.ctid`; `returning:722`: `foo_1.tableoid, foo_1.ctid, foo_2.tableoid`).
    let target_rowid_rt = rowid_col.rt_index;
    let rt_rank = |rt: u32| (crate::explain_names::top_append_parent(&st.append_rels, join_level, rt), rt);
    let target_rank = rt_rank(target_rowid_rt);
    let mut tableoids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::build_dml::TABLEOID_ATTNUM))
        .cloned()
        .collect();
    if inherited {
        let tgt_oid = BoundExpr::column(0, target_rowid_rt, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
        if !tableoids.contains(&tgt_oid) {
            tableoids.push(tgt_oid);
        }
    }
    tableoids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => rt_rank(c.rt_index),
        _ => (u32::MAX, u32::MAX),
    });
    let mut target_emitted = false;
    for v in tableoids {
        let is_target = matches!(&v.kind, ExprKind::Column(c) if c.rt_index == target_rowid_rt);
        let rank = match &v.kind {
            ExprKind::Column(c) => rt_rank(c.rt_index),
            _ => (u32::MAX, u32::MAX),
        };
        if !target_emitted && rank > target_rank {
            push_unique(&mut output, rowid.clone());
            target_emitted = true;
        }
        push_unique(&mut output, v);
        if is_target {
            push_unique(&mut output, rowid.clone());
            target_emitted = true;
        }
    }
    if !target_emitted {
        push_unique(&mut output, rowid);
    }
    let mut needed = columns_of(&output);
    let mut add_expr = |e: &BoundExpr| {
        for c in columns_of(std::slice::from_ref(e)) {
            if !needed.contains(&c) {
                needed.push(c);
            }
        }
    };
    match &child.kind {
        NodeKind::NestedLoop(n) => {
            if let Some(q) = &n.qual {
                add_expr(q);
            }
        }
        NodeKind::HashJoin(h) => {
            for k in h.outer_keys.iter().chain(&h.inner_keys) {
                add_expr(k);
            }
            if let Some(q) = &h.qual {
                add_expr(q);
            }
        }
        NodeKind::MergeJoin(mj) => {
            for k in mj.left_keys.iter().chain(&mj.right_keys) {
                add_expr(&k.expr);
            }
            if let Some(q) = &mj.qual {
                add_expr(q);
            }
        }
        _ => {}
    }
    Some((output, needed, Some(target_rowid_rt), join_level))
}

/// Collect range entries of non-table `FROM`/`USING` scans (`CteScan`, `SubqueryScan`, `ValuesScan`,
/// `FunctionScan`) under `node` that require a `ROW_MARK_COPY` whole-row output (`wcte.*`).
fn collect_copy_rowmark_rts(node: &PlanNode, target_rt: u32, out: &mut Vec<u32>) {
    match &node.kind {
        NodeKind::CteScan(_) | NodeKind::ValuesScan(_) | NodeKind::FunctionScan(_) => {
            for v in &node.vars {
                if let ExprKind::Column(c) = &v.kind
                    && c.levels_up == 0
                    && c.rt_index != target_rt
                    && c.attnum > 0
                    && !out.contains(&c.rt_index)
                {
                    out.push(c.rt_index);
                }
            }
        }
        NodeKind::Project(p) if p.scan.is_some() => {
            for v in &node.vars {
                if let ExprKind::Column(c) = &v.kind
                    && c.levels_up == 0
                    && c.rt_index != target_rt
                    && c.attnum > 0
                    && !out.contains(&c.rt_index)
                {
                    out.push(c.rt_index);
                }
            }
        }
        _ => {
            for child in node.children() {
                collect_copy_rowmark_rts(child, target_rt, out);
            }
        }
    }
}

/// Filter `needed` to columns exposed by `child.vars`, plus any columns read by `child`'s own join/scan quals.
fn dml_child_cols(st: &PlannerState<'_>, child: &PlanNode, needed: &[BoundExpr], target_rt: Option<u32>) -> Vec<BoundExpr> {
    let level = terms_level(child);
    let mut out: Vec<BoundExpr> = Vec::new();
    let resolve_var = |e: &BoundExpr| -> Option<BoundExpr> {
        if child.vars.contains(e) {
            return Some(e.clone());
        }
        let ExprKind::Column(ec) = &e.kind else { return None };
        if ec.levels_up != 0 {
            return None;
        }
        if ec.attnum == 0
            || ec.attnum == crate::planner::ROWID_ATTNUM
            || ec.attnum == crate::build_dml::TABLEOID_ATTNUM
        {
            let has_rt = child.vars.iter().any(|v| {
                matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == ec.rt_index && vc.attnum > 0)
            });
            return has_rt.then(|| e.clone());
        }
        // Match inheritance/partition child scans back to the parent `rt_index` in `needed`.
        for v in &child.vars {
            let ExprKind::Column(vc) = &v.kind else { continue };
            if vc.levels_up != 0 || vc.attnum != ec.attnum {
                continue;
            }
            if st.append_rels.get(&(level, vc.rt_index)).is_some_and(|ar| ar.parent == ec.rt_index) {
                return Some(v.clone());
            }
        }
        None
    };
    let push_unique = |dst: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if let Some(resolved) = resolve_var(e)
            && !dst.contains(&resolved)
        {
            dst.push(resolved);
        }
    };
    let is_child_rel = target_rt.is_some()
        && child.vars.iter().any(|v| {
            matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0
                && (st.append_rels.contains_key(&(level, vc.rt_index))
                    || st.append_rels.values().any(|ar| ar.parent == vc.rt_index))
                && (Some(vc.rt_index) == target_rt
                    || st.append_rels.get(&(level, vc.rt_index)).is_some_and(|ar| Some(ar.parent) == target_rt)))
        });
    if is_child_rel {
        // PG puts non-system join/filter columns before `tableoid`/`ctid` on inheritance child scans (`with:3637`).
        for c in needed {
            if matches!(&c.kind, ExprKind::Column(ec) if ec.attnum > 0) {
                push_unique(&mut out, c);
            }
        }
    }
    for c in needed {
        push_unique(&mut out, c);
    }
    let ec_join_col = |e: &BoundExpr| -> bool {
        let ExprKind::Column(c) = &e.kind else { return false };
        if c.levels_up != 0 || c.attnum <= 0 || c.attnum >= 64 {
            return false;
        }
        let Some(&ec_level) = st.scratch.get(crate::build_dml::DML_EC_JOIN_LEVEL) else {
            return false;
        };
        if ec_level != i64::from(level) {
            return false;
        }
        let Some(tgt_rt) = target_rt else { return false };
        let top_c = crate::explain_names::top_append_parent(&st.append_rels, level, c.rt_index);
        let top_t = crate::explain_names::top_append_parent(&st.append_rels, level, tgt_rt);
        let key = if top_c == top_t {
            crate::build_dml::DML_EC_JOIN_TARGET_COLS
        } else {
            crate::build_dml::DML_EC_JOIN_FROM_COLS
        };
        st.scratch.get(key).is_some_and(|&mask| ((mask as u64) & (1u64 << c.attnum)) != 0)
    };
    let mut own_qual_cols: Vec<BoundExpr> = Vec::new();
    let mut ec_filter_cols: Vec<BoundExpr> = Vec::new();
    let mut push_own = |e: &BoundExpr| {
        if let Some(resolved) = resolve_var(e)
            && !out.contains(&resolved)
            && !own_qual_cols.contains(&resolved)
        {
            own_qual_cols.push(resolved);
        }
    };
    let mut cur = child;
    loop {
        match &cur.kind {
            NodeKind::Filter(f) => {
                for c in columns_of(std::slice::from_ref(&f.predicate)) {
                    push_own(&c);
                }
                cur = &f.input;
            }
            NodeKind::Project(p) if p.scan.is_none() => cur = &p.input,
            NodeKind::Materialize(m) => cur = &m.input,
            NodeKind::Memoize(m) => cur = &m.input,
            NodeKind::SeqScan(s) => {
                if let Some(f) = &s.filter {
                    for c in columns_of(std::slice::from_ref(f)) {
                        if let Some(resolved) = resolve_var(&c) {
                            if !out.contains(&resolved) && !own_qual_cols.contains(&resolved) {
                                own_qual_cols.push(resolved);
                            }
                        } else if ec_join_col(&c)
                            && !out.contains(&c)
                            && !own_qual_cols.contains(&c)
                            && !ec_filter_cols.contains(&c)
                        {
                            ec_filter_cols.push(c);
                        }
                    }
                }
                break;
            }
            NodeKind::IndexScan(s) => {
                for q in s.index_cond.iter().chain(s.filter.iter()) {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::HashJoin(h) => {
                for k in h.outer_keys.iter().chain(&h.inner_keys) {
                    for c in columns_of(std::slice::from_ref(k)) {
                        push_own(&c);
                    }
                }
                if let Some(q) = &h.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::NestedLoop(n) => {
                if let Some(q) = &n.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::MergeJoin(mj) => {
                for k in mj.left_keys.iter().chain(&mj.right_keys) {
                    for c in columns_of(std::slice::from_ref(&k.expr)) {
                        push_own(&c);
                    }
                }
                if let Some(q) = &mj.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::BitmapHeapScan(s) => {
                for q in s.recheck.iter().chain(s.filter.iter()) {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            _ => break,
        }
    }
    if !ec_filter_cols.is_empty() {
        // Place EC-derived join-equality filter columns before `tableoid` on both target and
        // non-target scans (`returning:682`: `foo_2.f2, foo_2.f1, foo_2.tableoid, foo_2.ctid`;
        // `foo_1.ctid, foo_1.f1, foo_1.tableoid`).
        let insert_at = out
            .iter()
            .position(|c| matches!(&c.kind, ExprKind::Column(ec) if ec.levels_up == 0 && ec.attnum == crate::build_dml::TABLEOID_ATTNUM))
            .unwrap_or(out.len());
        out.splice(insert_at..insert_at, ec_filter_cols);
    }
    if !own_qual_cols.is_empty() {
        // Insert child's own join/scan qual columns before trailing non-target `tableoid` columns
        // so `Hash Join` / `Hash` outputs match PG 18.7 (`returning:722`: `foo_2.ctid, foo_2.f2,
        // foo_2.tableoid`).
        let insert_at = out
            .iter()
            .position(|c| {
                matches!(&c.kind, ExprKind::Column(ec)
                    if ec.levels_up == 0
                        && ec.attnum == crate::build_dml::TABLEOID_ATTNUM
                        && Some(ec.rt_index) != target_rt)
            })
            .unwrap_or(out.len());
        out.splice(insert_at..insert_at, own_qual_cols);
    }
    out
}

/// Columns PostgreSQL outputs from a `MERGE` input join: for non-partitioned targets, target rowid,
/// source columns, and source rowid (`merge.out:1829`, `merge-join.out:46`); for partitioned
/// targets, source columns, source rowid, target `tableoid` (when partitions exist), and target rowid
/// (`merge.out:2390`, `merge.out:2420`). Target non-system columns are read from the fetched tuple
/// via `ctid` and are not carried through the join output.
fn dml_merge_output(m: &crate::plan::ModifyTableNode) -> Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)> {
    let spec = m.merge.as_ref()?;
    if !m.returning.is_empty() {
        return None;
    }
    let vars = &m.input.vars;
    let marker_expr = vars.get(spec.source_marker_slot as usize)?;
    let has_table_marker = matches!(&marker_expr.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM);
    let has_members = !m.target.members.is_empty();
    let partitioned = has_members || m.target.meta.kind == pgarbor_catalog::model::RelKind::PartitionedTable;
    let rowid_rt = m.rowid_slot.and_then(|slot| vars.get(slot as usize)).and_then(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    });
    let is_target_data_col = |v: &BoundExpr| {
        matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && (c.rt_index == m.target.rt || Some(c.rt_index) == rowid_rt))
    };
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if !list.contains(e) {
            list.push(e.clone());
        }
    };
    if !partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        push_unique(&mut output, rowid);
    }
    if !has_table_marker {
        // Non-table MERGE source (`SubqueryScan`, `CteScan`, ...): PG emits source columns followed
        // by whole-row `src.*` (`with:3241, 3290, 3334`).
        let mut src_rts: Vec<u32> = Vec::new();
        for v in vars {
            if let ExprKind::Column(c) = &v.kind
                && c.levels_up == 0
                && c.attnum > 0
                && c.rt_index != m.target.rt
                && Some(c.rt_index) != rowid_rt
            {
                push_unique(&mut output, v);
                if !src_rts.contains(&c.rt_index) {
                    src_rts.push(c.rt_index);
                }
            }
        }
        for rt in src_rts {
            push_unique(&mut output, &BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD)));
        }
        let mut join_cols: Vec<BoundExpr> = Vec::new();
        if let Some(on) = &spec.on_condition {
            on.walk(&mut |x: &BoundExpr| {
                if let ExprKind::InputRef(slot) = &x.kind
                    && let Some(v) = vars.get(*slot as usize)
                {
                    push_unique(&mut join_cols, v);
                }
                true
            });
        }
        return (!output.is_empty()).then_some((output, join_cols, partitioned));
    }
    let collect_expr = |e: &BoundExpr, dst: &mut Vec<BoundExpr>, skip_target_data: bool| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::InputRef(slot) = &x.kind
                && let Some(v) = vars.get(*slot as usize)
                && !(skip_target_data && is_target_data_col(v))
            {
                push_unique(dst, v);
            }
            true
        });
    };
    for action in &spec.actions {
        if let Some(cond) = &action.condition {
            collect_expr(cond, &mut output, true);
        }
        match &action.kind {
            crate::plan::MergePlanActionKind::Update(u) => {
                for (_, expr) in &u.assignments {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Insert { values, .. } => {
                for expr in values {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Delete | crate::plan::MergePlanActionKind::DoNothing => {}
        }
    }
    push_unique(&mut output, marker_expr);
    if partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        // PG `add_row_identity_columns`: partitioned MERGE targets with live partitions also carry `tableoid`.
        if has_members
            && let ExprKind::Column(c) = &rowid.kind
        {
            push_unique(&mut output, &BoundExpr::column(0, c.rt_index, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID));
        }
        push_unique(&mut output, rowid);
    }
    let mut join_cols: Vec<BoundExpr> = Vec::new();
    if let Some(on) = &spec.on_condition {
        collect_expr(on, &mut join_cols, false);
    }
    Some((output, join_cols, partitioned))
}

/// Filter `merge_out` / `join_cols` to columns exposed by `child.vars`. Partitioned targets place
/// join key columns before row-identity columns (`tableoid`, `ctid`); non-partitioned targets keep
/// `merge_out` order (target `ctid` first).
fn merge_child_output(child: &PlanNode, merge_out: &[BoundExpr], join_cols: &[BoundExpr], partitioned: bool) -> Vec<BoundExpr> {
    let mut out = Vec::new();
    let child_has = |e: &BoundExpr| {
        child.vars.contains(e)
            || matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum > 0)))
            || matches!(&e.kind, ExprKind::Column(c) if c.attnum == crate::build_dml::TABLEOID_ATTNUM
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == crate::planner::ROWID_ATTNUM)))
    };
    let ordered: Vec<&BoundExpr> = if partitioned {
        join_cols.iter().chain(merge_out).collect()
    } else {
        merge_out.iter().chain(join_cols).collect()
    };
    for e in ordered {
        if child_has(e) && !out.contains(e) {
            out.push(e.clone());
        }
    }
    out
}

/// Annotate a shown node: its children (the inner side of a nested loop runs with the rendered `inner_params` pushed),
/// then the names of the sub-selects folded into it, then its properties.
fn ann_shown(
    st: &mut PlannerState<'_>,
    node: &mut PlanNode,
    mut pend: Pending,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<Given> {
    let level = terms_level(node);
    let qualify = st.ctx.options.verbose || multi_relation(st);
    let (params, relabeled_params) = match &node.kind {
        NodeKind::NestedLoop(n) => {
            let relabeled: Vec<bool> = n.inner_params.iter().map(|p| outer_relabels_param(st, &n.outer, p)).collect();
            (Some(n.inner_params.clone()), relabeled)
        }
        _ => (None, Vec::new()),
    };
    let nl_used: Option<Vec<BoundExpr>> = match &node.kind {
        NodeKind::NestedLoop(n) => {
            let mut exprs: Vec<BoundExpr> = pend.output.as_ref().map(|(e, _)| e.clone()).unwrap_or_else(|| node.vars.clone());
            if let Some(q) = &n.qual {
                exprs.push(q.clone());
            }
            exprs.extend(n.inner_params.iter().cloned());
            Some(exprs)
        }
        _ => None,
    };
    let dml = match &node.kind {
        NodeKind::ModifyTable(m) => {
            let assigns = m.update.as_ref().map(|u| u.assignments.clone()).unwrap_or_default();
            let merge_out = (m.op == ModifyOp::Merge).then(|| dml_merge_output(m)).flatten();
            let has_children = !m.target.members.is_empty()
                || !st.ctx.env.snapshot().inheritance_children(m.target.table.oid).is_empty();
            let join_out = merge_out.is_none().then(|| dml_join_output(st, m, level, has_children)).flatten();
            Some((m.op, m.rowid_slot, assigns, m.insert.clone(), has_children, merge_out, join_out))
        }
        _ => None,
    };
    let is_lock_rows = matches!(&node.kind, NodeKind::LockRows(_));
    let push_gather_target = match &node.kind {
        NodeKind::Gather(g) => is_plain_scan(&g.input) && pend.output.as_ref().is_some_and(|(exprs, _)| {
            let check = |y: &BoundExpr| {
                matches!(y.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))
                    || crate::parallel::node_hazard(st, y) != crate::parallel::Hazard::Safe
            };
            exprs.iter().all(|e| !e.any(&mut |x| {
                let resolved = match &x.kind {
                    ExprKind::InputRef(i) => g.input.vars.get(*i as usize),
                    _ => None,
                };
                check(x) || resolved.is_some_and(|t| t.any(&mut |y| check(y)))
            }))
        }),
        _ => false,
    };
    // PG `LockRows` carries all row-identity (`ctid`) columns in its `Output:` and passes them down.
    if is_lock_rows
        && let Some((exprs, _)) = &mut pend.output
    {
        for v in &node.vars {
            if matches!(&v.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM) && !exprs.contains(v) {
                exprs.push(v.clone());
            }
        }
    }
    let gate = matches!(&node.kind, NodeKind::Filter(f) if f.gate);
    let computes_row = matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Result)));
    let set_exprs: Option<Vec<BoundExpr>> = match &node.kind {
        NodeKind::ProjectSet(p) => Some(p.exprs.iter().map(|e| over_input(e, &p.input)).collect()),
        _ => None,
    };
    let is_join = matches!(&node.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_));
    let propagates_merge = is_join || matches!(&node.kind, NodeKind::Sort(_));
    let propagates_dml = propagates_merge || matches!(&node.kind, NodeKind::Materialize(_) | NodeKind::Memoize(_) | NodeKind::Append(_));
    let own_grouping_sets = matches!(&node.kind, NodeKind::Aggregate(a) if a.grouping_sets.is_some());
    // Under a grouping-sets `GroupAggregate`, PG includes constant grouping sort keys in the
    // `Sort` node's `Output:` (parenthesized) and its scan child's `Output:` (bare).
    let mut gs_const_keys: Vec<BoundExpr> = Vec::new();
    if pend.wrap_const_sort
        && let NodeKind::Sort(s) = &node.kind
    {
        let existing = pend.output.as_ref().map(|(e, _)| e.as_slice()).unwrap_or(&node.vars);
        for k in &s.keys {
            if matches!(pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)).kind, ExprKind::Const(_))
                && !existing.contains(&k.expr)
                && !gs_const_keys.contains(&k.expr)
            {
                gs_const_keys.push(k.expr.clone());
            }
        }
        if !gs_const_keys.is_empty() {
            let mut extended = gs_const_keys.clone();
            extended.extend(existing.iter().cloned());
            pend.output = Some((extended, level));
        }
    }
    let join_extra_cols: Vec<BoundExpr> = match &node.kind {
        NodeKind::NestedLoop(n) => n.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))).collect(),
        NodeKind::HashJoin(h) => columns_of(&h.outer_keys)
            .into_iter()
            .chain(columns_of(&h.inner_keys))
            .chain(h.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))))
            .collect(),
        NodeKind::MergeJoin(mj) => mj
            .left_keys
            .iter()
            .chain(&mj.right_keys)
            .flat_map(|k| columns_of(std::slice::from_ref(&k.expr)))
            .chain(mj.qual.iter().flat_map(|q| columns_of(std::slice::from_ref(q))))
            .collect(),
        _ => Vec::new(),
    };
    let is_sort = matches!(&node.kind, NodeKind::Sort(_));
    let is_gather = matches!(&node.kind, NodeKind::Gather(_));
    let is_shown_result = matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result));
    let is_dml_append = matches!(&node.kind, NodeKind::Append(_)) && pend.row_change;
    let ps_gather_order: Option<(Vec<BoundExpr>, Vec<BoundExpr>)> = match &node.kind {
        NodeKind::ProjectSet(ps) if st.ctx.options.verbose => {
            let mut cur = &ps.input;
            while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
                cur = &p.input;
            }
            if let NodeKind::Gather(g) = &cur.kind
                && !g.merge.is_empty()
                && cur.vars.len() >= 2
            {
                let mut res_cur = &g.input;
                while let NodeKind::Project(p) = &res_cur.kind && p.shown.is_none() {
                    res_cur = &p.input;
                }
                let sort_cur = match &res_cur.kind {
                    NodeKind::Project(p) if p.shown == Some(ShownProject::Result) => {
                        let mut s = &p.input;
                        while let NodeKind::Project(hp) = &s.kind && hp.shown.is_none() {
                            s = &hp.input;
                        }
                        s
                    }
                    _ => res_cur,
                };
                if let NodeKind::Sort(s) = &sort_cur.kind && !s.keys.is_empty() {
                    // Query target order: columns in order of first appearance in ProjectSet exprs,
                    // followed by any remaining resjunk sort columns (`select_parallel:1254`).
                    let mut query_order: Vec<BoundExpr> = Vec::new();
                    for e in &ps.exprs {
                        for c in columns_of(std::slice::from_ref(&over_input(e, &ps.input))) {
                            if cur.vars.contains(&c) && !query_order.contains(&c) {
                                query_order.push(c);
                            }
                        }
                    }
                    for v in &cur.vars {
                        if !query_order.contains(v) {
                            query_order.push(v.clone());
                        }
                    }
                    // Sort order: sort keys first, then remaining columns.
                    let mut sort_order: Vec<BoundExpr> = Vec::new();
                    for k in &s.keys {
                        let ke = over_input(&k.expr, &s.input);
                        if cur.vars.contains(&ke) && !sort_order.contains(&ke) {
                            sort_order.push(ke);
                        }
                    }
                    for v in &query_order {
                        if !sort_order.contains(v) {
                            sort_order.push(v.clone());
                        }
                    }
                    (query_order != sort_order).then_some((query_order, sort_order))
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let sort_append_extra: Option<Vec<BoundExpr>> = match &node.kind {
        NodeKind::Sort(s) if st.ctx.options.verbose => {
            let mut cur = &s.input;
            let is_result = matches!(&cur.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result));
            if is_result {
                if let NodeKind::Project(p) = &cur.kind {
                    cur = &p.input;
                }
                while let NodeKind::Project(p) = &cur.kind
                    && p.shown.is_none()
                {
                    cur = &p.input;
                }
                if matches!(&cur.kind, NodeKind::Append(a) if a.merge.is_empty() && !a.rels.is_empty()) {
                    let extra: Vec<BoundExpr> = s
                        .keys
                        .iter()
                        .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
                        .map(|k| k.expr.clone())
                        .collect();
                    (!extra.is_empty()).then_some(extra)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let merge_append_exprs: Vec<BoundExpr> = match &node.kind {
        NodeKind::Append(a)
            if st.ctx.options.verbose
                && !a.merge.is_empty()
                && !a.rels.is_empty()
                && a.children
                    .first()
                    .is_some_and(|first| !st.setop_inputs.contains_key(&terms_level(first))) =>
        {
            a.merge
                .iter()
                .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
                .map(|k| k.expr.clone())
                .collect()
        }
        _ => Vec::new(),
    };
    let is_nl = matches!(&node.kind, NodeKind::NestedLoop(_));
    let nl_outer_whole_rows: Vec<BoundExpr> = match &node.kind {
        NodeKind::NestedLoop(n) => n
            .inner_params
            .iter()
            .filter(|p| matches!(&p.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let mut agg_subplan_cols = pend.ancestor_subplan_cols.clone();
    if let NodeKind::Aggregate(a) = &node.kind {
        let mut collect = |e: &BoundExpr| {
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::SubPlan(sp) = &x.kind {
                    for arg in &sp.args {
                        if matches!(&arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0)
                            && !agg_subplan_cols.contains(arg)
                        {
                            agg_subplan_cols.push(arg.clone());
                        }
                    }
                }
                true
            });
        };
        if let Some((exprs, _)) = &pend.output {
            for e in exprs {
                collect(e);
            }
        }
        for key in &a.group_keys {
            collect(key);
        }
        for agg in &a.aggs {
            for arg in &agg.args {
                collect(arg);
            }
            if let Some(f) = &agg.filter {
                collect(f);
            }
        }
        if let Some(f) = &a.having {
            collect(f);
        }
    }
    let mut under: Vec<Known> = Vec::new();
    let mut input = Given::default();
    for (i, child) in node.children_mut().into_iter().enumerate() {
        let params = params.as_ref().filter(|_| i == 1);
        if let Some(params) = params {
            let scope = Scope { level, qualify: true, outer: outer.as_slice(), below: &under, reads: false };
            let mut texts = render_all(st, params, scope)?;
            for ((slot, p), &relabeled) in texts.iter_mut().zip(params).zip(&relabeled_params) {
                // `values_of` wraps non-Var `outer.vars` entries in extra parens for Sort/Group keys;
                // NestLoopParam expressions referencing them keep single outer parens (PG `partition_join:1304`).
                if matches!(p.kind, ExprKind::Op(_))
                    && slot.starts_with("((")
                    && under.iter().any(|k| k.level == level && k.expr == *p)
                {
                    let plain = Scope { below: &[], ..scope };
                    if let Ok(unwrapped) = render_one(st, p, plain) {
                        *slot = unwrapped;
                    }
                }
                // A constant `PlaceHolderVar` (`Computed` column) passed as a NestLoopParam keeps
                // its PHV parentheses inside inner expressions (`join:4757, 4783`: `((1) > t1.f1)`).
                if !relabeled
                    && !encloses_whole(slot)
                    && let ExprKind::Column(c) = &p.kind
                    && c.levels_up == 0
                    && st
                        .computed
                        .get(&(level, c.rt_index))
                        .is_some_and(|comp| comp.exprs.iter().any(|(a, e)| *a == c.attnum && matches!(e.kind, ExprKind::Const(_))))
                {
                    *slot = format!("({slot})");
                }
                if relabeled && !slot.ends_with("::text") {
                    *slot = format!("({slot})::text");
                }
            }
            outer.push(texts);
        }
        let mut child_pend = Pending {
            is_nl_outer: i == 0 && is_nl,
            ancestor_subplan_cols: agg_subplan_cols.clone(),
            in_nestloop_inner: (is_nl && i == 1) || pend.in_nestloop_inner,
            has_parent: terms_level(child) == level,
            ..Pending::default()
        };
        if i == 0 && is_nl {
            child_pend.nl_outer_whole_rows = nl_outer_whole_rows.clone();
        }
        if i == 0 {
            if let Some((_, _, _, _, _, Some((merge_out, join_cols, partitioned)), _)) = &dml {
                child_pend.output = Some((merge_out.clone(), terms_level(child)));
                child_pend.merge_cols = Some((merge_out.clone(), join_cols.clone(), *partitioned));
            } else if let Some((_, _, _, _, _, None, Some((join_out, needed, target_rt, join_level)))) = &dml {
                child_pend.output = Some((join_out.clone(), *join_level));
                child_pend.dml_cols = Some((needed.clone(), *target_rt));
            } else {
                child_pend.output = dml.as_ref().and_then(|(op, slot, assigns, insert, inherited, _, _)| dml_scan_output(*op, *slot, assigns, insert.as_ref(), child, *inherited));
                child_pend.row_change = matches!(dml, Some((ModifyOp::Update | ModifyOp::Delete, ..))) && child_pend.output.is_some();
            }
            if is_lock_rows || push_gather_target {
                child_pend.output = pend.output.clone();
            }
            if let Some(exprs) = &set_exprs {
                if let Some((ref query_order, ref sort_order)) = ps_gather_order {
                    child_pend.output = Some((query_order.clone(), terms_level(child)));
                    child_pend.gather_sort_order = sort_order.clone();
                } else {
                    child_pend.output = under_project_set(exprs, child);
                }
            }
            if !pend.gather_sort_order.is_empty() {
                if is_gather {
                    child_pend.output = pend.output.clone();
                    child_pend.gather_sort_order = pend.gather_sort_order.clone();
                } else if is_shown_result || is_sort {
                    child_pend.output = Some((pend.gather_sort_order.clone(), terms_level(child)));
                    child_pend.gather_sort_order = pend.gather_sort_order.clone();
                }
            }
            if child_pend.output.is_none()
                && let Some(used) = &nl_used
            {
                let refs: Vec<&BoundExpr> = used.iter().collect();
                child_pend.output = whole_row_scan_output(child, &refs);
            }
            // PG's gating `Result` computes that target list, and the scan (or `Append`) below it returns the columns it reads.
            if (gate || computes_row) && pend.row_change && (is_plain_scan(child) || matches!(&child.kind, NodeKind::Append(_))) {
                child_pend.output = pend.output.as_ref().map(|(exprs, _)| {
                    let read = if gate { read_by(exprs, child) } else { columns_of(exprs) };
                    (read, terms_level(child))
                });
                if matches!(&child.kind, NodeKind::Append(_)) {
                    child_pend.row_change = true;
                }
            }
            if own_grouping_sets {
                child_pend.wrap_const_sort = true;
            }
            if !gs_const_keys.is_empty() && is_plain_scan(child) {
                let mut child_out = gs_const_keys.clone();
                child_out.extend(child.vars.iter().cloned());
                child_pend.output = Some((child_out, terms_level(child)));
            }
            if let Some(ref extra) = sort_append_extra
                && matches!(&child.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result))
            {
                let mut child_out = child.vars.clone();
                for e in extra {
                    if !child_out.contains(e) {
                        child_out.push(e.clone());
                    }
                }
                child_pend.output = Some((child_out, terms_level(child)));
                child_pend.sort_result_exprs = extra.clone();
            }
        }
        if is_dml_append
            && let Some((wanted, _)) = &pend.output
            && let Some(mapped) = member_dml_output(child, wanted)
        {
            child_pend.output = Some(mapped);
            child_pend.row_change = true;
        }
        if !merge_append_exprs.is_empty() {
            let mut extra = Vec::new();
            for expr in &merge_append_exprs {
                if let Some(mapped) = map_expr_to_member(child, expr)
                    && !child.vars.contains(&mapped)
                {
                    extra.push(mapped);
                }
            }
            if !extra.is_empty() {
                let mut child_out: Vec<BoundExpr> = child
                    .vars
                    .iter()
                    .map(|v| map_expr_to_member(child, v).unwrap_or_else(|| v.clone()))
                    .collect();
                for e in &extra {
                    if !child_out.contains(e) {
                        child_out.push(e.clone());
                    }
                }
                child_pend.output = Some((child_out, terms_level(child)));
                child_pend.merge_sort_exprs = extra;
            }
        }
        if !pend.merge_sort_exprs.is_empty() && is_sort {
            let mut child_out: Vec<BoundExpr> = child
                .vars
                .iter()
                .map(|v| map_expr_to_member(child, v).unwrap_or_else(|| v.clone()))
                .collect();
            for e in &pend.merge_sort_exprs {
                if !child_out.contains(e) {
                    child_out.push(e.clone());
                }
            }
            child_pend.output = Some((child_out, terms_level(child)));
            child_pend.merge_sort_exprs = pend.merge_sort_exprs.clone();
        }
        if propagates_merge
            && let Some((merge_out, join_cols, partitioned)) = &pend.merge_cols
        {
            let cols = merge_child_output(child, merge_out, join_cols, *partitioned);
            if !cols.is_empty() {
                child_pend.output = Some((cols, terms_level(child)));
            }
            child_pend.merge_cols = Some((merge_out.clone(), join_cols.clone(), *partitioned));
        }
        if propagates_dml
            && let Some((dml_needed, target_rt)) = &pend.dml_cols
        {
            // Insert join key columns before trailing non-target `tableoid` columns so child
            // scans match PG 18.7 (`returning:710,722`: `foo_2.f1, foo_2.f3, foo_2.ctid, foo_2.f2, foo_2.tableoid`).
            let insert_at = dml_needed
                .iter()
                .position(|c| {
                    matches!(&c.kind, ExprKind::Column(ec)
                        if ec.levels_up == 0
                            && ec.attnum == crate::build_dml::TABLEOID_ATTNUM
                            && Some(ec.rt_index) != *target_rt)
                })
                .unwrap_or(dml_needed.len());
            let mut merged_needed = dml_needed[..insert_at].to_vec();
            for c in &join_extra_cols {
                if !dml_needed.contains(c) && !merged_needed.contains(c) {
                    merged_needed.push(c.clone());
                }
            }
            for c in &dml_needed[insert_at..] {
                if !merged_needed.contains(c) {
                    merged_needed.push(c.clone());
                }
            }
            let mut cols = dml_child_cols(st, child, &merged_needed, *target_rt);
            // For non-top DML HashJoin children, group outputs by `rt_index` in ascending order
            // (`returning:710,722`: `foo_1` before `joinme_1`; `joinme` before `foo_2`).
            let mut cur = &*child;
            while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
                cur = &p.input;
            }
            if matches!(&cur.kind, NodeKind::HashJoin(_)) {
                cols.sort_by_key(|e| match &e.kind {
                    ExprKind::Column(c) => c.rt_index,
                    _ => u32::MAX,
                });
            }
            if !cols.is_empty() {
                child_pend.output = Some((cols, terms_level(child)));
            }
            child_pend.dml_cols = Some((merged_needed, *target_rt));
        }
        let given = ann(st, child, child_pend, outer, visited);
        if params.is_some() {
            outer.pop();
        }
        let mut given = given?;
        under.append(&mut given.out);
        if i == 0 {
            input = given;
        }
    }
    st.stand_ins = crate::explain_names::stand_ins(st, node);
    if let NodeKind::Aggregate(a) = &node.kind {
        // PG has the input compute the keys.
        let scope = Scope { level, qualify, outer: outer.as_slice(), below: &input.under, reads: input.reads };
        let keys = values_of(st, &a.group_keys, &under, scope, &input.windows, &|_| true)?;
        under.extend(keys);
    }
    if let NodeKind::Append(a) = &node.kind {
        // The first input that is read gives the names, also where the first one of the query is not. Each input is a query
        // level of its own.
        if let Some(first) = a.children.first() {
            let scope = Scope { level: terms_level(first), qualify, outer: outer.as_slice(), below: &input.under, reads: input.reads };
            let mut named: Vec<Known> = Vec::new();
            let setop = a.rels.is_empty() || st.setop_inputs.contains_key(&terms_level(first));
            for (v, e) in node.vars.iter().zip(&first.vars) {
                if (!setop && e == v) || matches!(v.kind, ExprKind::Column(_)) || (!setop && matches!(v.kind, ExprKind::Const(_))) {
                    continue;
                }
                let (bare, qualified) = match under.iter().find(|k| k.expr == *e) {
                    Some(known) => (known.bare.clone(), known.qualified.clone()),
                    None => match both_texts(st, e, scope, &input.windows)? {
                        texts if matches!(e.kind, ExprKind::Column(_)) => texts,
                        (bare, qualified) => (format!("({bare})"), format!("({qualified})")),
                    },
                };
                named.push(Known { level, expr: v.clone(), bare, qualified });
            }
            under.retain(|k| !named.iter().any(|n| n.level == k.level && n.expr == k.expr));
            under.extend(named);
        }
    }
    if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final) {
        under.retain(|k| !matches!(k.expr.kind, ExprKind::Aggref(_)) && !k.bare.starts_with("(PARTIAL "));
    }
    let reads = only_reads(node);
    if matches!(&node.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
        && pend.scans.is_empty()
        && let Some(cur) = st.range_names.get(level as usize)
        && cur.len() == 1
        && let Some(next) = st.range_names.get(level as usize + 1)
        && next.len() == 1
        && cur[0].1.len() == next[0].1.len()
        && !cur[0].1.is_empty()
        && !st.ctes.is_empty()
        && st.ctes.iter().any(|c| c.name == next[0].0)
        && !st.scan_terms.contains_key(&(level, 1))
    {
        // An inlined pass-through CTE (`cte2(c) AS (SELECT * FROM cte)`) eliminated under
        // `WHERE false` loses its `HiddenScan`, so record the underlying materialized CTE's
        // name so `Output: (cte.c).f1` matches PG 18.7's pulled-up range entry.
        let cte_name = &next[0].0;
        let terms: Vec<Option<Term>> = next[0]
            .1
            .iter()
            .map(|col| {
                Some(Term {
                    bare: col.clone(),
                    qualified: format!("{cte_name}.{col}"),
                    simple: true,
                    merged: true,
                })
            })
            .collect();
        st.scan_terms.insert((level, 1), terms);
    }
    let windows = window_texts(st, node, Scope { level, qualify, outer: outer.as_slice(), below: &under, reads })?;
    for scan in std::mem::take(&mut pend.scans).iter().rev() {
        note_terms(st, scan, Scope { level: scan.within, qualify, outer: outer.as_slice(), below: &under, reads }, &windows)?;
    }
    if pend.merge_cols.is_some()
        && let NodeKind::Project(p) = &node.kind
        && matches!(p.shown, Some(ShownProject::Subquery { .. }))
    {
        for v in &node.vars {
            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 {
                st.result_outputs.remove(&(level, c.rt_index));
            }
        }
    }
    let scope_pre = Scope { level, qualify, outer: outer.as_slice(), below: &under, reads: false };
    // MIN and MAX answered by InitPlans: compute before `node_props` so a `Result` root shows
    // `(InitPlan 1).col1` instead of the replaced aggregate expression (`inherit:1752`).
    let mut answered: Vec<Known> = Vec::new();
    let mut answered_out: Vec<Known> = Vec::new();
    if let NodeKind::Result(r) = &node.kind {
        for (var, expr) in node.vars.iter().zip(&r.exprs) {
            let aggregates = var.any(&mut |e| matches!(e.kind, ExprKind::Aggref(_)));
            if aggregates && expr.any(&mut |e| matches!(e.kind, ExprKind::SubPlan(_))) {
                let (bare, qualified) = both_texts(st, expr, scope_pre, &windows)?;
                answered_out.push(Known {
                    level,
                    expr: var.clone(),
                    bare: format!("({bare})"),
                    qualified: format!("({qualified})"),
                });
                // A `Group Key` above is named as the input of the node has it (`node_props`): a lone parameter brings
                // its own parentheses there, and PostgreSQL adds none.
                let lone = matches!(expr.kind, ExprKind::SubPlan(_));
                let wrap = |text: String| if lone { text } else { format!("({text})") };
                answered.push(Known { level, expr: var.clone(), bare: wrap(bare), qualified: wrap(qualified) });
            }
        }
    }
    let props_under: Vec<Known>;
    let props_below = if answered.is_empty() {
        under.as_slice()
    } else {
        let mut combined = under.clone();
        for known in &answered {
            combined.retain(|k| k.expr != known.expr);
            combined.push(known.clone());
        }
        props_under = combined;
        props_under.as_slice()
    };
    let mut props = node_props(st, node, &pend, outer.as_slice(), props_below, &input, &windows)?;
    if push_gather_target
        && let Some((exprs, _)) = &pend.output
    {
        for prop in &mut props {
            if prop.key == "Output"
                && let PropValue::List(items) = &mut prop.value
                && items.len() == exprs.len()
            {
                for (item, expr) in items.iter_mut().zip(exprs) {
                    if !matches!(expr.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_))
                        && !(item.starts_with('(') && item.ends_with(')'))
                    {
                        *item = format!("({item})");
                    }
                }
            }
        }
    }
    if let NodeKind::HashJoin(h) = &mut node.kind
        && st.ctx.options.verbose
    {
        let parent_out = pend.output.as_ref().map(|(exprs, _)| exprs.as_slice()).unwrap_or(&node.vars);
        let ordered_outer = reorder_hash_scan_output(&mut h.outer, parent_out, &h.outer_keys, &h.inner_keys, h.qual.as_ref());
        let ordered_inner = reorder_hash_scan_output(&mut h.inner, parent_out, &h.outer_keys, &h.inner_keys, h.qual.as_ref());
        let _ = ordered_outer;
        let scope = Scope { level, qualify, outer: outer.as_slice(), below: &under, reads: false };
        if let Some(items) = ordered_inner {
            props.push(Prop { key: HASH_OUTPUT.into(), value: PropValue::List(items) });
        } else {
            let mut inner_n = &h.inner;
            while let NodeKind::Project(p) = &inner_n.kind && p.shown.is_none() {
                inner_n = &p.input;
            }
            let inner_is_join = matches!(&inner_n.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_));
            props.extend(hash_output(st, &h.inner, scope, pend.dml_cols.is_some() || pend.merge_cols.is_some() || inner_is_join)?);
        }
    }
    node.props = props;
    ann_owned_subplans(st, node, &under, outer, visited)?;
    let computed = |v: &BoundExpr| match &node.kind {
        NodeKind::Sort(s) => s.keys.iter().any(|k| k.expr == *v),
        NodeKind::WindowAgg(w) => w.partition_by.iter().chain(w.order_by.iter().map(|k| &k.expr)).any(|e| e == v),
        NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_) => {
            matches!(&v.kind, ExprKind::Column(c) if scan_term(st, level, c).is_some_and(|t| !t.simple) && !under.iter().any(|k| k.level == level && k.expr == *v))
        }
        NodeKind::Materialize(_) | NodeKind::Memoize(_) => false,
        _ => true,
    };
    let scope = Scope { level, qualify, outer: outer.as_slice(), below: &under, reads: false };
    let mut out = if pend.merge_cols.is_some()
        && matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })))
    {
        Vec::new()
    } else {
        values_of(st, &node.vars, &under, scope, &windows, &computed)?
    };
    if matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Partial) {
        for known in &mut out {
            if matches!(known.expr.kind, ExprKind::Aggref(_)) {
                let inner_b = known.bare.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&known.bare);
                let inner_q = known.qualified.strip_prefix('(').and_then(|s| s.strip_suffix(')')).unwrap_or(&known.qualified);
                known.bare = format!("(PARTIAL {inner_b})");
                known.qualified = format!("(PARTIAL {inner_q})");
            }
        }
    }
    for known in answered_out {
        out.retain(|k| k.expr != known.expr);
        out.push(known);
    }
    let mut gs_known = Vec::with_capacity(gs_const_keys.len());
    for k in gs_const_keys {
        let text = render_one(st, &k, scope)?;
        let wrapped = if encloses_whole(&text) { text } else { format!("({text})") };
        gs_known.push(Known { level, expr: k, bare: wrapped.clone(), qualified: wrapped });
    }
    for known in answered {
        under.retain(|k| k.expr != known.expr);
        under.push(known);
    }
    under.extend(gs_known);
    Ok(Given { under, out, windows, reads })
}

/// When a `SeqScan` beneath a `HashJoin` exposes `tableoid` (and no row identity `ctid`), reorder its
/// `Output` list to match PostgreSQL's `build_base_rel_tlists` order: parent target list columns first,
/// then `Hash Cond` (including `SubPlan` args), then `Join Filter`, then the scan's own `Filter`.
fn hidden_seq_scan_mut(node: &mut PlanNode) -> Option<&mut PlanNode> {
    if matches!(&node.kind, NodeKind::SeqScan(_)) {
        return Some(node);
    }
    match &mut node.kind {
        NodeKind::Project(p) if p.shown.is_none() => hidden_seq_scan_mut(&mut p.input),
        _ => None,
    }
}

fn reorder_hash_scan_output(
    child: &mut PlanNode,
    parent_vars: &[BoundExpr],
    outer_keys: &[BoundExpr],
    inner_keys: &[BoundExpr],
    join_qual: Option<&BoundExpr>,
) -> Option<Vec<String>> {
    let child_vars = child.vars.clone();
    let has_tableoid = child_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == -6));
    let has_rowid = child_vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && (c.attnum == crate::planner::ROWID_ATTNUM || c.attnum == -1)));
    if !has_tableoid || has_rowid {
        return None;
    }
    let rt = child_vars
        .iter()
        .find_map(|v| match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.attnum == -6 => Some(c.rt_index),
            _ => None,
        })?;
    let scan = hidden_seq_scan_mut(child)?;
    let NodeKind::SeqScan(seq) = &scan.kind else { return None };
    let mut order: Vec<i16> = Vec::new();
    let mut collect = |e: &BoundExpr| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == 0
                && c.rt_index == rt
                && !order.contains(&c.attnum)
            {
                order.push(c.attnum);
            }
            true
        });
    };
    for e in parent_vars {
        collect(e);
    }
    for (l, r) in outer_keys.iter().zip(inner_keys) {
        collect(l);
        collect(r);
    }
    if let Some(q) = join_qual {
        collect(q);
    }
    if let Some(f) = &seq.filter {
        collect(f);
    }
    let visible_attnums: Vec<Option<i16>> = child_vars
        .iter()
        .filter(|e| !crate::index::is_unread(e) && **e != crate::agg::grouping_mask())
        .map(|expr| match &expr.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt => Some(c.attnum),
            _ => None,
        })
        .collect();
    let prop = scan.props.iter_mut().find(|p| p.key == "Output")?;
    let PropValue::List(items) = &mut prop.value else { return None };
    if visible_attnums.len() != items.len() {
        return None;
    }
    let mut ranked: Vec<(usize, String)> = visible_attnums
        .into_iter()
        .zip(items.iter().cloned())
        .enumerate()
        .map(|(orig, (attnum, text))| {
            let pos = attnum
                .and_then(|a| order.iter().position(|&x| x == a))
                .unwrap_or(order.len() + orig);
            (pos, text)
        })
        .collect();
    ranked.sort_by_key(|(pos, _)| *pos);
    let reordered: Vec<String> = ranked.into_iter().map(|(_, text)| text).collect();
    *items = reordered.clone();
    Some(reordered)
}

/// The output of the `Hash` node over `inner`: the same columns, by the names that `scope` has for what is computed there.
fn hash_output(st: &PlannerState<'_>, inner: &PlanNode, scope: Scope<'_>, preserve_order: bool) -> Result<Option<Prop>> {
    let shown = |p: &&Prop| p.key == "Output";
    // A projection has no node of its own, the one below it shows its columns.
    let mut below = inner;
    while let (None, NodeKind::Project(p)) = (below.props.iter().find(shown), &below.kind) {
        below = &p.input;
    }
    let columns: Vec<&BoundExpr> = inner.vars.iter().filter(|e| !crate::index::is_unread(e)).collect();
    let Some(own) = below.props.iter().find(shown) else {
        if matches!(&below.kind, NodeKind::Append(_)) && !columns.is_empty() {
            let scope = Scope { qualify: multi_relation(st), ..scope };
            let items = columns.into_iter().map(|e| render_one(st, e, scope)).collect::<Result<Vec<_>>>()?;
            return Ok(Some(Prop { key: HASH_OUTPUT.into(), value: PropValue::List(items) }));
        }
        return Ok(None);
    };
    let same = !preserve_order && matches!(&own.value, PropValue::List(items) if items.len() == columns.len());
    let value = if same {
        let scope = Scope { qualify: multi_relation(st), ..scope };
        PropValue::List(columns.into_iter().map(|e| render_one(st, e, scope)).collect::<Result<_>>()?)
    } else {
        own.value.clone()
    };
    Ok(Some(Prop { key: HASH_OUTPUT.into(), value }))
}

/// Note what the columns of the sub-select read by `scan` are called, now that the node `scope` is known for that computes
/// them or passes them on.
fn note_terms(st: &mut PlannerState<'_>, scan: &HiddenScan, scope: Scope<'_>, windows: &[(BoundExpr, WindowText)]) -> Result<()> {
    let mut terms: Vec<Option<Term>> = Vec::new();
    for (v, e) in scan.vars.iter().zip(&scan.exprs) {
        let ExprKind::Column(c) = &v.kind else { continue };
        let Some(slot) = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1)) else { continue };
        let known = scope.below.iter().find(|k| k.level == scope.level && k.expr == *e);
        let below = match &e.kind {
            ExprKind::Column(c) => scan_term(st, scope.level, c).cloned(),
            _ => None,
        };
        let term = match (known, below) {
            (Some(known), _) => Term { bare: known.bare.clone(), qualified: known.qualified.clone(), simple: true, merged: scan.merged },
            (None, Some(term)) => Term { merged: term.merged && scan.merged, ..term },
            (None, None) => {
                let (bare, qualified) = both_texts(st, e, scope, windows)?;
                Term { bare, qualified, simple: matches!(e.kind, ExprKind::Column(_)), merged: scan.merged }
            }
        };
        if terms.len() <= slot {
            terms.resize(slot + 1, None);
        }
        terms[slot] = Some(term);
    }
    st.scan_terms.insert((scan.level, scan.rt_index), terms);
    Ok(())
}

/// Resolve a leaf scan's `rt_index`, falling back to a unique alias match in `range_names[level]`
/// for zero-column tables (e.g. `onerow()`) whose scans have empty `vars`.
fn leaf_scan_rt(st: &PlannerState<'_>, node: &PlanNode, level: u32) -> Option<u32> {
    if let Some((_, rt)) = crate::explain_names::scanned_table(node) {
        return Some(rt);
    }
    let table = match &node.kind {
        NodeKind::SeqScan(s) => &s.table,
        NodeKind::IndexScan(s) => &s.table,
        NodeKind::BitmapHeapScan(s) => &s.table,
        NodeKind::ForeignScan(s) => &s.table,
        NodeKind::VirtualScan(s) => &s.table,
        _ => return None,
    };
    if table.alias.is_empty() {
        return None;
    }
    let names = st.range_names.get(level as usize)?;
    let mut found: Option<u32> = None;
    for (idx, (alias, _)) in names.iter().enumerate() {
        if alias == &table.alias {
            if found.is_some() {
                return None;
            }
            found = Some(idx as u32 + 1);
        }
    }
    found
}

/// Collect base `rt_index`es evaluated anywhere in `node`'s subtree (including zero-column scans
/// and dropped `Semi`/`Anti` sides) so `attr_needed_extras` treats them as covered.
fn collect_covered_rts(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    covered: &mut crate::optimizer::relids::Relids,
) {
    match &node.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::CteScan(_)
        | NodeKind::WorkTableScan(_)
        | NodeKind::ForeignScan(_)
        | NodeKind::VirtualScan(_) => {
            if node.level == level {
                if let Some(rt) = leaf_scan_rt(st, node, level) {
                    *covered = covered.with(rt);
                }
                for v in &node.vars {
                    if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                        *covered = covered.with(c.rt_index);
                    }
                }
            }
        }
        NodeKind::Project(p) => {
            if let Some(scan) = &p.scan
                && (matches!(p.shown, Some(ShownProject::Subquery { .. })) || !scan.merged) {
                    if scan.level == level {
                        *covered = covered.with(scan.rt_index);
                    }
                    return;
                }
            collect_covered_rts(st, &p.input, level, covered);
        }
        NodeKind::NestedLoop(n) => {
            collect_covered_rts(st, &n.outer, level, covered);
            collect_covered_rts(st, &n.inner, level, covered);
        }
        NodeKind::HashJoin(h) => {
            collect_covered_rts(st, &h.outer, level, covered);
            collect_covered_rts(st, &h.inner, level, covered);
        }
        NodeKind::MergeJoin(m) => {
            collect_covered_rts(st, &m.left, level, covered);
            collect_covered_rts(st, &m.right, level, covered);
        }
        NodeKind::Append(a) => {
            for &rt in &a.rels {
                *covered = covered.with(rt);
            }
            for child in &a.children {
                collect_covered_rts(st, child, level, covered);
            }
        }
        NodeKind::Aggregate(a) => collect_covered_rts(st, &a.input, level, covered),
        NodeKind::Sort(s) => collect_covered_rts(st, &s.input, level, covered),
        NodeKind::Materialize(m) => collect_covered_rts(st, &m.input, level, covered),
        NodeKind::Memoize(m) => collect_covered_rts(st, &m.input, level, covered),
        NodeKind::Filter(f) => collect_covered_rts(st, &f.input, level, covered),
        _ => {}
    }
}

/// Collect base `rt_index`es produced by `node`'s subtree (excluding dropped `Semi`/`Anti` sides and
/// stopping at unmerged `Subquery Scan` / aggregating boundaries) plus `(rt, attnum)` columns seen in `vars`.
fn collect_output_rts(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    rts: &mut crate::optimizer::relids::Relids,
    covered: &mut crate::optimizer::relids::Relids,
    available: &mut Vec<(u32, i16)>,
) {
    if node.level == level {
        for v in &node.vars {
            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                let col = (c.rt_index, c.attnum);
                if !available.contains(&col) {
                    available.push(col);
                }
            }
        }
    }
    match &node.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_)
        | NodeKind::CteScan(_)
        | NodeKind::WorkTableScan(_)
        | NodeKind::ForeignScan(_)
        | NodeKind::VirtualScan(_) => {
            if node.level == level {
                if let Some(rt) = leaf_scan_rt(st, node, level) {
                    *covered = covered.with(rt);
                }
                for v in &node.vars {
                    if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                        *rts = rts.with(c.rt_index);
                        *covered = covered.with(c.rt_index);
                    }
                }
            }
        }
        NodeKind::Project(p) => {
            if let Some(scan) = &p.scan
                && (matches!(p.shown, Some(ShownProject::Subquery { .. })) || !scan.merged) {
                    if scan.level == level {
                        *rts = rts.with(scan.rt_index);
                        *covered = covered.with(scan.rt_index);
                    }
                    return;
                }
            collect_output_rts(st, &p.input, level, rts, covered, available);
        }
        NodeKind::NestedLoop(n) => {
            match n.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &n.outer, level, rts, covered, available);
                    collect_covered_rts(st, &n.inner, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &n.outer, level, covered);
                    collect_output_rts(st, &n.inner, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &n.outer, level, rts, covered, available);
                    collect_output_rts(st, &n.inner, level, rts, covered, available);
                }
            }
        }
        NodeKind::HashJoin(h) => {
            match h.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &h.outer, level, rts, covered, available);
                    collect_covered_rts(st, &h.inner, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &h.outer, level, covered);
                    collect_output_rts(st, &h.inner, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &h.outer, level, rts, covered, available);
                    collect_output_rts(st, &h.inner, level, rts, covered, available);
                }
            }
        }
        NodeKind::MergeJoin(m) => {
            match m.join_type {
                JoinType::Semi | JoinType::Anti => {
                    collect_output_rts(st, &m.left, level, rts, covered, available);
                    collect_covered_rts(st, &m.right, level, covered);
                }
                JoinType::RightSemi | JoinType::RightAnti => {
                    collect_covered_rts(st, &m.left, level, covered);
                    collect_output_rts(st, &m.right, level, rts, covered, available);
                }
                _ => {
                    collect_output_rts(st, &m.left, level, rts, covered, available);
                    collect_output_rts(st, &m.right, level, rts, covered, available);
                }
            }
        }
        NodeKind::Aggregate(a) if a.strategy == AggStrategy::Hashed && a.aggs.is_empty() && a.grouping_sets.is_none() => {
            collect_output_rts(st, &a.input, level, rts, covered, available);
        }
        NodeKind::Append(a) => {
            if !a.rels.is_empty() {
                for &rt in &a.rels {
                    *rts = rts.with(rt);
                    *covered = covered.with(rt);
                }
                for child in &a.children {
                    if child.level == level {
                        for v in &child.vars {
                            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 {
                                let col = (c.rt_index, c.attnum);
                                if !available.contains(&col) {
                                    available.push(col);
                                }
                            }
                        }
                    }
                    // Map partition-child columns onto the parent RTE via `append_rels`.
                    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(child)
                        && let Some(ar) = st.append_rels.get(&(level, scan_rt))
                    {
                        for v in &child.vars {
                            if let ExprKind::Column(c) = &v.kind && c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt {
                                let col = (ar.parent, c.attnum);
                                if !available.contains(&col) {
                                    available.push(col);
                                }
                            }
                        }
                    }
                }
            }
        }
        NodeKind::Sort(s) => collect_output_rts(st, &s.input, level, rts, covered, available),
        NodeKind::Materialize(m) => collect_output_rts(st, &m.input, level, rts, covered, available),
        NodeKind::Memoize(m) => collect_output_rts(st, &m.input, level, rts, covered, available),
        NodeKind::Filter(f) => collect_output_rts(st, &f.input, level, rts, covered, available),
        _ => {}
    }
}

/// Return PG 18.7 `attr_needed` columns that belong to `node`'s subtree (or are projected there as
/// a PHV `PlaceHolderVar`), are still needed at a higher join (excluding final targetlist bit 0),
/// and were pruned from `node.vars` by `narrow::cut_plan`. The boolean is `true` when the column is
/// a PHV sourced from outside `node`'s own base rels (e.g. `(t1.f1)` on `Sort` in `join:10765`).
fn render_attr_needed_output(
    st: &PlannerState<'_>,
    node: &PlanNode,
    attr_extras: &[(BoundExpr, bool)],
    join_order: &Option<Vec<(u32, i16)>>,
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
) -> Result<Option<Prop>> {
    if attr_extras.is_empty() {
        return Ok(None);
    }
    let mut extra_items = Vec::with_capacity(attr_extras.len());
    let mut extra_cols = Vec::with_capacity(attr_extras.len());
    for (col, is_phv) in attr_extras {
        let rendered = render_with_windows(st, col, scope, windows.to_vec())?;
        let text = if *is_phv && matches!(&node.kind, NodeKind::Sort(_)) {
            format!("({rendered})")
        } else {
            rendered
        };
        if !extra_items.contains(&text) {
            let col_key = match &col.kind {
                ExprKind::Column(c) if !is_phv => Some((c.rt_index, c.attnum)),
                _ => None,
            };
            extra_items.push(text);
            extra_cols.push(col_key);
        }
    }
    if let Some(order) = join_order {
        reorder_join_output_items(&mut extra_items, &extra_cols, order);
    }
    Ok((!extra_items.is_empty()).then(|| prop_list("Output", extra_items)))
}

type AttrNeededExtras = (Vec<(BoundExpr, bool)>, Option<Vec<(u32, i16)>>);

fn attr_needed_extras(
    st: &PlannerState<'_>,
    node: &PlanNode,
    level: u32,
    existing: &[BoundExpr],
    outer_names: &[Vec<String>],
    has_parent: bool,
) -> AttrNeededExtras {
    if !has_parent {
        return (Vec::new(), None);
    }
    let eligible = matches!(
        &node.kind,
        NodeKind::SeqScan(_)
            | NodeKind::NestedLoop(_)
            | NodeKind::HashJoin(_)
            | NodeKind::MergeJoin(_)
            | NodeKind::Sort(_)
            | NodeKind::Materialize(_)
            | NodeKind::Memoize(_)
            | NodeKind::Project(_)
    ) || matches!(&node.kind, NodeKind::IndexScan(s) if s.index_only.is_none())
        || matches!(&node.kind, NodeKind::Aggregate(a) if a.strategy == AggStrategy::Hashed && a.aggs.is_empty() && a.grouping_sets.is_none());
    if !eligible {
        return (Vec::new(), None);
    }
    let mut rts = crate::optimizer::relids::Relids::EMPTY;
    let mut covered = crate::optimizer::relids::Relids::EMPTY;
    let mut available = Vec::new();
    collect_output_rts(st, node, level, &mut rts, &mut covered, &mut available);
    let base_covered = covered;
    let is_join_or_hidden_join = matches!(&node.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_))
        || matches!(&node.kind, NodeKind::Project(p) if p.shown.is_none() && matches!(&p.input.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_)));
    let join_order = if is_join_or_hidden_join && !base_covered.is_empty() {
        let key: Vec<u32> = base_covered.iter().collect();
        st.join_target_orders.get(&(level, key)).cloned()
    } else {
        None
    };
    let Some(needed) = st.attr_needed.get(&level) else { return (Vec::new(), join_order) };
    let max_rt = st.range_names.get(level as usize).map_or(0, |v| v.len() as u32);
    if max_rt == 0 || rts.is_empty() {
        return (Vec::new(), join_order);
    }
    // Include outer-join parent rels from `append_rels` so partition-child references resolve as covered.
    for (&(lvl, _child_rt), ar) in &st.append_rels {
        if lvl == level && base_covered.has(ar.parent) {
            covered = covered.with(_child_rt);
        }
    }
    let mut extras = Vec::new();
    for &((rt, attnum), at) in needed {
        if attnum <= 0 || at.is_empty() {
            continue;
        }
        let needed_at_higher_join = at.iter().any(|r| r != 0 && r <= max_rt && !covered.has(r));
        if !needed_at_higher_join {
            continue;
        }
        // PG 18.7 retains a PlaceHolderVar (`st.computed`) in `Sort` / `Nested Loop` output when
        // it is needed at a higher join and `narrow::cut_plan` kept only a compound expression
        // (such as a `MergeJoin` sort key) computed from its underlying column (`join:10765`).
        if let Some(comp) = st.computed.get(&(level, rt)) {
            if !comp.members.is_empty()
                && comp.members.iter().all(|&m| base_covered.has(m))
                && let Some((_, phv_expr)) = comp.exprs.iter().find(|(a, _)| *a == attnum)
                && let ExprKind::Column(pc) = &pgarbor_sql::predicate::strip_relabel(phv_expr).kind
                && pc.levels_up == 0
                && pc.attnum > 0
                && !base_covered.has(pc.rt_index)
            {
                let phv_col = (pc.rt_index, pc.attnum);
                let phv_bound = BoundExpr::column(0, phv_col.0, phv_col.1, TypeId::of(0));
                let phv_text = render_one(st, &phv_bound, Scope { level, qualify: multi_relation(st), outer: outer_names, below: &[], reads: false }).ok();
                let in_compound = existing.iter().any(|e| {
                    !matches!(&pgarbor_sql::predicate::strip_relabel(e).kind, ExprKind::Column(_))
                        && e.any(&mut |x| match &x.kind {
                            ExprKind::Column(c) => {
                                c.levels_up == 0 && ((c.rt_index == rt && c.attnum == attnum) || (c.rt_index == phv_col.0 && c.attnum == phv_col.1))
                            }
                            ExprKind::OuterRef(o) => {
                                phv_text.as_deref().is_some_and(|t| {
                                    outer_names.get(o.levels_up as usize).and_then(|v| v.get(o.index as usize)).map(String::as_str) == Some(t)
                                })
                            }
                            _ => false,
                        })
                });
                let already = existing.iter().any(|e| {
                    matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && ((c.rt_index == rt && c.attnum == attnum) || (c.rt_index == phv_col.0 && c.attnum == phv_col.1)))
                });
                if in_compound && !already {
                    extras.push((phv_bound, true));
                }
            }
            continue;
        }
        if !rts.has(rt) {
            continue;
        }
        if !available.contains(&(rt, attnum)) {
            continue;
        }
        let already = existing.iter().any(|e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum));
        if already {
            continue;
        }
        extras.push((BoundExpr::column(0, rt, attnum, TypeId::of(0)), false));
    }
    (extras, join_order)
}

fn reorder_join_output_items(
    items: &mut [String],
    item_cols: &[Option<(u32, i16)>],
    join_order: &[(u32, i16)],
) {
    if items.len() < 2 || items.len() != item_cols.len() {
        return;
    }
    // Only reorder plain-Var slots when no non-Var/PHV expression precedes a plain Var, so
    // PHVs emitted inline by `build_joinrel_tlist` keep their relative position (`subselect:2604`,
    // `join:5758, 10896`).
    if item_cols.iter().skip_while(|c| c.is_some()).any(|c| c.is_some()) {
        return;
    }
    let prefix = item_cols.iter().take_while(|c| c.is_some()).count();
    let mut paired: Vec<(usize, String)> = items[..prefix]
        .iter()
        .cloned()
        .zip(item_cols[..prefix].iter().copied())
        .enumerate()
        .map(|(orig_idx, (text, col))| {
            let pos = col
                .and_then(|c| join_order.iter().position(|o| *o == c))
                .unwrap_or(join_order.len() + orig_idx);
            (pos, text)
        })
        .collect();
    paired.sort_by_key(|(pos, _)| *pos);
    for (dst, (_, src)) in items[..prefix].iter_mut().zip(paired) {
        *dst = src;
    }
}

/// For a pushed-down `Filter:` evaluated after an outer join nulls one or both inputs, do not
/// reuse non-`Var` expressions computed below the join on the nullable side (`join:6592`:
/// `COALESCE(b.q1, '1'::bigint) > 0`), while preserving `PlaceHolderVar` `Column` entries.
fn outer_join_filter_scope<'a>(
    join_type: JoinType,
    sc_up: Scope<'a>,
    outer_out: &[Known],
    buf: &'a mut Vec<Known>,
) -> Scope<'a> {
    if !matches!(join_type, JoinType::Left | JoinType::Right | JoinType::Full) {
        return sc_up;
    }
    *buf = sc_up
        .below
        .iter()
        .filter(|k| {
            if matches!(k.expr.kind, ExprKind::Column(_)) {
                return true;
            }
            let from_outer = outer_out.iter().any(|o| o.level == k.level && o.expr == k.expr);
            match join_type {
                JoinType::Left => from_outer,
                JoinType::Right => !from_outer,
                JoinType::Full => false,
                _ => true,
            }
        })
        .cloned()
        .collect();
    Scope { below: buf.as_slice(), ..sc_up }
}

/// The properties of a shown node, in PG `ExplainNode` order: `Output` (VERBOSE), then the node's own
/// properties, then the `Filter` (or `One-Time Filter`) that comes from the Filter nodes above it.
fn node_props(
    st: &PlannerState<'_>,
    node: &PlanNode,
    pend: &Pending,
    outer: &[Vec<String>],
    below: &[Known],
    input: &Given,
    windows: &[(BoundExpr, WindowText)],
) -> Result<Vec<Prop>> {
    let verbose = st.ctx.options.verbose;
    let up = verbose || multi_relation(st);
    let level = terms_level(node);
    let reads = only_reads(node);
    let sc_scan = Scope { level, qualify: verbose, outer, below, reads };
    let sc_up = Scope { qualify: up, ..sc_scan };
    // PG deparses the keys of an aggregation as its input has them.
    let sc_keys = Scope { below: &input.under, reads: input.reads, ..sc_up };
    let mut props: Vec<Prop> = Vec::new();
    if verbose {
        let in_index: Vec<BoundExpr>;
        let projected: Vec<BoundExpr>;
        let src: Option<(&[BoundExpr], u32)> = match &pend.output {
            // PG `show_plan_tlist`: "not real helpful".
            _ if matches!(node.kind, NodeKind::Append(_)) => None,
            Some((exprs, lvl)) => {
                // PG `create_scan_plan`: an unfiltered `SeqScan` on the outer side of a `NestedLoop`
                // uses its physical targetlist (`use_physical_tlist`, `subselect:2833`).
                if pend.is_nl_outer
                    && pend.filters.is_empty()
                    && let NodeKind::SeqScan(s) = &node.kind
                    && s.filter.is_none()
                    && exprs.len() < node.vars.len()
                    && let Some((_, scan_rt)) = crate::explain_names::scanned_table(node)
                    && exprs.iter().all(|e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt))
                {
                    Some((node.vars.as_slice(), level))
                } else {
                    Some((exprs.as_slice(), *lvl))
                }
            }
            None => match &node.kind {
                NodeKind::Result(r) => {
                    if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
                        && !node.vars.is_empty()
                        && r.exprs.iter().all(BoundExpr::is_null_const)
                    {
                        Some((node.vars.as_slice(), level))
                    } else {
                        Some((r.exprs.as_slice(), level))
                    }
                }
                NodeKind::ProjectSet(p) => {
                    projected = p.exprs.iter().map(|e| over_input(e, &p.input)).collect();
                    Some((projected.as_slice(), level))
                }
                NodeKind::Project(p) if p.scan.is_none() => {
                    projected = p.exprs.iter().map(|e| over_input(e, &p.input)).collect();
                    Some((projected.as_slice(), level))
                }
                // A bitmap has no target list; its `vars` only name the columns of `Index Cond`.
                NodeKind::BitmapIndexScan(_) => None,
                // PG's target list of ModifyTable is its RETURNING list, read from the statement's rows.
                NodeKind::ModifyTable(m) if !m.returning.is_empty() => {
                    let row = st.dml_rows.get(&level).map(|r| r.returning_row(&m.target)).unwrap_or_default();
                    let columns = m.target.meta.columns.len();
                    projected = m.returning.iter().map(|e| crate::explain_rows::name_whole_rows(over_row(e, &row), columns)).collect();
                    Some((projected.as_slice(), level))
                }
                NodeKind::IndexScan(IndexScan { index_only: Some(only), .. }) => {
                    let read = |a: &i16| {
                        let listed = |l: &Vec<bool>| usize::try_from(a - 1).ok().is_some_and(|i| l.get(i) == Some(&true));
                        only.listed.as_ref().is_none_or(listed)
                    };
                    let columns: Vec<i16> = only.columns.iter().copied().filter(read).collect();
                    in_index = entry_columns(&node.vars, &columns);
                    Some((in_index.as_slice(), level))
                }
                _ if node.vars.is_empty() => None,
                _ => Some((node.vars.as_slice(), level)),
            },
        };
        if let Some((exprs, lvl)) = src {
            let is_partial_agg = matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Partial);
            let is_final_agg = matches!(&node.kind, NodeKind::Aggregate(a) if a.split == AggSplit::Final);
            let final_below: Vec<Known>;
            let scope_below = if is_final_agg {
                final_below = sc_up.below.iter().filter(|k| !matches!(k.expr.kind, ExprKind::Aggref(_))).cloned().collect();
                final_below.as_slice()
            } else if pend.merge_cols.is_some()
                && matches!(&node.kind, NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })))
            {
                &[]
            } else {
                sc_up.below
            };
            // PG `show_plan_tlist`: Vars are prefixed only when the range table has several entries.
            let scope = Scope {
                level: lvl,
                qualify: multi_relation(st) && !st.scratch.contains_key(DUMMY_SINGLE_REL),
                below: scope_below,
                ..sc_up
            };
            let mut items = Vec::with_capacity(exprs.len());
            // The mask column of grouping sets is no expression of the query.
            let mask = crate::agg::grouping_mask();
            let view_target = match &node.kind {
                NodeKind::ModifyTable(m) if !m.returning.is_empty() && m.target.meta.kind == pgarbor_catalog::model::RelKind::View => {
                    Some((m.target.rt, m.target.table.alias.as_str(), &m.target.meta.columns))
                }
                _ => None,
            };
            for e in exprs.iter().filter(|e| !crate::index::is_unread(e) && **e != mask) {
                let mut text = if let (Some((rt, alias, cols)), ExprKind::Column(c)) = (view_target, &e.kind)
                    && c.levels_up == 0
                    && c.rt_index == rt
                    && c.attnum > 0
                    && let Some(col) = cols.iter().find(|col| col.attnum == c.attnum)
                {
                    if scope.qualify && !alias.is_empty() {
                        format!("{alias}.{}", col.name)
                    } else {
                        col.name.clone()
                    }
                } else if pend.sort_result_exprs.contains(e) {
                    render_with_windows(st, e, Scope { below: &[], ..scope }, windows.to_vec())?
                } else {
                    render_with_windows(st, e, scope, windows.to_vec())?
                };
                if is_partial_agg && matches!(e.kind, ExprKind::Aggref(_)) {
                    text = format!("PARTIAL {text}");
                }
                items.push(text);
            }
            if !items.is_empty() {
                if let NodeKind::Aggregate(a) = &node.kind
                    && a.strategy == AggStrategy::Sorted
                    && a.grouping_sets.is_none()
                {
                    for key in &a.group_keys {
                        if !key.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_))) {
                            continue;
                        }
                        let text = render_with_windows(st, key, scope, windows.to_vec())?;
                        // PG wraps a resjunk SubPlan group key in `GroupAggregate`'s `Output:` (`groupingsets:599,632`).
                        let wrapped = if !text.starts_with("((") && (matches!(&key.kind, ExprKind::SubPlan(_)) || !encloses_whole(&text)) {
                            format!("({text})")
                        } else {
                            text
                        };
                        let already = exprs.iter().any(|e| e == key) || items.contains(&wrapped);
                        if !already {
                            items.push(wrapped);
                        }
                    }
                }
                if let NodeKind::SeqScan(s) = &node.kind && !pend.row_change {
                    let mut extra_cols: Vec<BoundExpr> = Vec::new();
                    for col in &pend.ancestor_subplan_cols {
                        if !extra_cols.contains(col) && !exprs.contains(col) && node.vars.contains(col) {
                            extra_cols.push(col.clone());
                        }
                    }
                    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
                        for col in &pend.nl_outer_whole_rows {
                            if matches!(&col.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0 && c.rt_index == scan_rt)
                                && !extra_cols.contains(col)
                                && !exprs.contains(col)
                            {
                                extra_cols.push(col.clone());
                            }
                        }
                    }
                    for col in extra_cols {
                        let text = render_with_windows(st, &col, scope, windows.to_vec())?;
                        if !items.contains(&text) {
                            items.push(text);
                        }
                    }
                    // PG `create_scan_plan`: a parameterized SeqScan emitting a lateral/PHV
                    // expression referencing another relation disables `use_physical_tlist` and
                    // keeps its own Vars referenced by its pushed-down join filter first
                    // (`subselect:2431, 2544`: `t3.q2, (t2.q1 + 1)` and `t3.q1, t2.q2`).
                    if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
                        let has_outer_output = exprs.iter().any(|e| {
                            e.any(&mut |x| matches!(&x.kind, ExprKind::OuterRef(_)))
                        });
                        if has_outer_output {
                            let mut filter_own: Vec<BoundExpr> = Vec::new();
                            for f in s.filter.iter().chain(pend.filters.iter().map(|(e, _)| e)) {
                                if !f.any(&mut |x| matches!(&x.kind, ExprKind::OuterRef(_))) {
                                    continue;
                                }
                                f.walk(&mut |x: &BoundExpr| {
                                    if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && c.rt_index == scan_rt)
                                        && !filter_own.contains(x)
                                        && !exprs.contains(x)
                                    {
                                        filter_own.push(x.clone());
                                    }
                                    true
                                });
                            }
                            let mut prepend: Vec<String> = Vec::new();
                            for col in filter_own {
                                let text = render_with_windows(st, &col, scope, windows.to_vec())?;
                                if !items.contains(&text) && !prepend.contains(&text) {
                                    prepend.push(text);
                                }
                            }
                            if !prepend.is_empty() {
                                prepend.append(&mut items);
                                items = prepend;
                            }
                        }
                    }
                }
                if let NodeKind::Sort(s) = &node.kind
                    && {
                        let mut cur = &s.input;
                        while let NodeKind::Project(p) = &cur.kind && p.shown.is_none() {
                            cur = &p.input;
                        }
                        matches!(&cur.kind, NodeKind::SeqScan(_))
                    }
                {
                    let mut extra_cols: Vec<BoundExpr> = Vec::new();
                    for e in exprs.iter().filter(|e| !crate::index::is_unread(e) && **e != mask) {
                        e.walk(&mut |x: &BoundExpr| {
                            if let ExprKind::SubPlan(sp) = &x.kind && sp.kind != SubLinkKind::Row {
                                for arg in &sp.args {
                                    if matches!(&arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0)
                                        && !extra_cols.contains(arg)
                                        && !exprs.contains(arg)
                                    {
                                        extra_cols.push(arg.clone());
                                    }
                                }
                            }
                            true
                        });
                    }
                    for col in extra_cols {
                        let text = render_with_windows(st, &col, scope, windows.to_vec())?;
                        if !items.contains(&text) {
                            items.push(text);
                        }
                    }
                }
                let wrap_merge_on_self = matches!(&node.kind, NodeKind::Sort(_)) && !pend.merge_sort_exprs.is_empty();
                let from_setop_result = matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result) && under_setop_append(&p.input));
                let merge_append_result_keys: Vec<BoundExpr> = match &node.kind {
                    NodeKind::Project(p) if p.shown == Some(ShownProject::Result) => {
                        let mut cur = &p.input;
                        while let NodeKind::Project(hp) = &cur.kind && hp.shown.is_none() {
                            cur = &hp.input;
                        }
                        match &cur.kind {
                            NodeKind::Append(a) if !a.merge.is_empty() => a
                                .merge
                                .iter()
                                .filter(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)))
                                .map(|k| k.expr.clone())
                                .collect(),
                            _ => Vec::new(),
                        }
                    }
                    _ => Vec::new(),
                };
                let gs_sort_consts: Vec<BoundExpr> = if pend.wrap_const_sort {
                    if let NodeKind::Sort(s) = &node.kind {
                        s.keys
                            .iter()
                            .filter(|k| matches!(pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)).kind, ExprKind::Const(_)))
                            .map(|k| k.expr.clone())
                            .collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                for (item, expr) in items.iter_mut().zip(exprs.iter().filter(|e| !crate::index::is_unread(e) && **e != mask)) {
                    let target = pgarbor_sql::predicate::strip_relabel(key_expr(st, expr));
                    let inner = match &target.kind {
                        ExprKind::Cast(c) => pgarbor_sql::predicate::strip_relabel(&c.arg),
                        _ => target,
                    };
                    let from_term = matches!(&inner.kind, ExprKind::Column(c) if scan_term(st, scope.level, c).is_some_and(|t| !t.simple));
                    let from_const_or_cast = matches!(target.kind, ExprKind::Const(_) | ExprKind::Cast(_));
                    let from_gs_sort_const = matches!(target.kind, ExprKind::Const(_))
                        && gs_sort_consts.iter().any(|k| pgarbor_sql::predicate::strip_relabel(key_expr(st, k)) == target);
                    let from_merge_sort = wrap_merge_on_self && pend.merge_sort_exprs.contains(expr);
                    let from_merge_append_result = !item.starts_with("((") && merge_append_result_keys.iter().any(|k| k == expr);
                    let should_wrap = from_merge_sort
                        || from_merge_append_result
                        || (!encloses_whole(item)
                            && ((from_setop_result && (from_const_or_cast || from_term))
                                || from_gs_sort_const
                                || (from_term && matches!(&node.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result)))
                                || (matches!(target.kind, ExprKind::Const(_))
                                    && sc_keys.below.iter().chain(sc_up.below.iter()).any(|k| {
                                        k.level == sc_up.level
                                            && pgarbor_sql::predicate::strip_relabel(key_expr(st, &k.expr)) == target
                                    }))));
                    if should_wrap {
                        *item = format!("({item})");
                    }
                }
                let (attr_extras, join_order) = if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
                    attr_needed_extras(st, node, lvl, exprs, scope.outer, pend.has_parent)
                } else {
                    (Vec::new(), None)
                };
                // Track `(rt_index, attnum)` of each base-column item for insertion and join targetlist ordering.
                let mut item_cols: Vec<Option<(u32, i16)>> = exprs
                    .iter()
                    .filter(|e| !crate::index::is_unread(e) && **e != mask)
                    .map(|e| match &e.kind {
                        ExprKind::Column(c) if c.levels_up == 0 && !st.computed.contains_key(&(lvl, c.rt_index)) => Some((c.rt_index, c.attnum)),
                        _ => None,
                    })
                    .collect();
                item_cols.resize(items.len(), None);
                if !attr_extras.is_empty() {
                    for (col, is_phv) in &attr_extras {
                        let rendered = render_with_windows(st, col, scope, windows.to_vec())?;
                        let text = if *is_phv && matches!(&node.kind, NodeKind::Sort(_)) {
                            format!("({rendered})")
                        } else {
                            rendered.clone()
                        };
                        if items.iter().any(|it| *it == text || *it == rendered) {
                            continue;
                        }
                        let col_key = if *is_phv {
                            None
                        } else {
                            match &col.kind {
                                ExprKind::Column(c) => Some((c.rt_index, c.attnum)),
                                _ => None,
                            }
                        };
                        let insert_at = if let Some((rt, _)) = col_key {
                            item_cols
                                .iter()
                                .position(|r| match r {
                                    Some((existing_rt, _)) => *existing_rt > rt,
                                    None => true,
                                })
                                .unwrap_or(items.len())
                        } else {
                            item_cols.iter().position(Option::is_none).unwrap_or(items.len())
                        };
                        items.insert(insert_at, text);
                        item_cols.insert(insert_at, col_key);
                    }
                }
                if let Some(order) = &join_order {
                    reorder_join_output_items(&mut items, &item_cols, order);
                }
                props.push(prop_list("Output", items));
            } else if let NodeKind::Project(p) = &node.kind
                && matches!(p.shown, Some(ShownProject::Subquery { .. }))
                && let Some(scan) = &p.scan
                && !pend.filters.is_empty()
            {
                let mut sub_cols: Vec<BoundExpr> = Vec::new();
                for (f, f_lvl) in &pend.filters {
                    if *f_lvl != lvl {
                        continue;
                    }
                    f.walk(&mut |x: &BoundExpr| {
                        if matches!(&x.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && c.attnum > 0)
                            && !sub_cols.contains(x)
                        {
                            sub_cols.push(x.clone());
                        }
                        true
                    });
                }
                if !sub_cols.is_empty() {
                    let mut sub_items = Vec::with_capacity(sub_cols.len());
                    for col in &sub_cols {
                        sub_items.push(render_with_windows(st, col, scope, windows.to_vec())?);
                    }
                    props.push(prop_list("Output", sub_items));
                }
            } else if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
                let (attr_extras, join_order) = attr_needed_extras(st, node, lvl, exprs, scope.outer, pend.has_parent);
                if let Some(prop) = render_attr_needed_output(st, node, &attr_extras, &join_order, scope, windows)? {
                    props.push(prop);
                }
            }
        } else if pend.dml_cols.is_none() && pend.merge_cols.is_none() && !pend.row_change {
            let (attr_extras, join_order) = attr_needed_extras(st, node, level, &[], sc_up.outer, pend.has_parent);
            if !attr_extras.is_empty() {
                let scope = Scope {
                    level,
                    qualify: multi_relation(st) && !st.scratch.contains_key(DUMMY_SINGLE_REL),
                    ..sc_up
                };
                if let Some(prop) = render_attr_needed_output(st, node, &attr_extras, &join_order, scope, windows)? {
                    props.push(prop);
                }
            }
        }
    }
    let pend_all = &pend.filters;
    let (pend_const, pend_var): (Vec<_>, Vec<_>) = pend_all.iter().cloned().partition(|(e, _)| match &node.kind {
        // PG: a pseudoconstant qual may read the levels above (they are parameters here), but nothing volatile.
        NodeKind::Result(_) => !e.any(&mut |x: &BoundExpr| is_of_this_level(x)) && !crate::cte::expr_volatile(e),
        _ => is_constant(e),
    });
    let unique = match &node.kind {
        NodeKind::NestedLoop(n) => Some(n.inner_unique),
        NodeKind::HashJoin(n) => Some(n.inner_unique),
        NodeKind::MergeJoin(n) => Some(n.inner_unique),
        _ => None,
    };
    if let Some(unique) = unique {
        props.push(Prop { key: INNER_UNIQUE.to_string(), value: PropValue::Bool(unique) });
    }
    match &node.kind {
        NodeKind::Filter(f) if f.gate => {
            if let Some(text) = all_of(st, &[(f.predicate.clone(), level)], sc_up)? {
                props.push(prop_text("One-Time Filter", text));
            }
            push_filter(st, &mut props, "Filter", None, &pend_var, sc_up)?;
        }
        NodeKind::Result(r) => {
            let once: Vec<(BoundExpr, u32)> = r.one_time_filter.iter().map(|f| (f.clone(), level)).chain(pend_const).collect();
            if let Some(text) = all_of(st, &once, sc_up)? {
                props.push(prop_text("One-Time Filter", text));
            }
            push_filter(st, &mut props, "Filter", None, &pend_var, sc_up)?;
        }
        NodeKind::Project(_) => push_filter(st, &mut props, "Filter", None, pend_all, Scope { qualify: true, ..sc_up })?,
        NodeKind::SeqScan(s) => {
            push_sampling_prop(st, &mut props, s.sample.as_deref(), sc_scan)?;
            if let Some(tid) = &s.tid {
                props.push(prop_text("TID Cond", render_one(st, &tid.cond(), sc_scan)?));
            }
            push_filter(st, &mut props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::IndexScan(s) => {
            // An Index Only Scan reads an indexed expression from the index, which PG shows as a column of the index
            // that is not a `Var`: in parentheses.
            let mut read = below.to_vec();
            if s.index_only.is_some() {
                let order_by = s.method.iter().flat_map(|m| &m.order_by);
                for key in s.index_cond.iter().chain(order_by).filter_map(indexed_expression) {
                    let (bare, qualified) = both_texts(st, key, sc_scan, &[])?;
                    read.push(Known { level, expr: key.clone(), bare: format!("({bare})"), qualified: format!("({qualified})") });
                }
            }
            let sc_cond = Scope { below: &read, ..sc_scan };
            if !s.index_cond.is_empty() {
                let mut conds = s.index_cond.clone();
                if let Some((_, scan_rt)) = crate::explain_names::scanned_table(node) {
                    crate::qual_order::order_index_cond(st.ctx.env, scan_rt, &mut conds, &mut [], pend.in_nestloop_inner);
                }
                // PG `equivclass.c:578`: `canonicalize_ec_expression` wraps a `text` Var/Column
                // equated to a `name` Var/Column (`nameeqtext`, op 254) in a `RelabelType` to
                // match the EC's `C` collation, and `ruleutils.c` prints it (`subselect:3126`).
                for cond in &mut conds {
                    if let ExprKind::Op(o) = &mut cond.kind
                        && o.op.op == 254
                        && o.args.len() == 2
                        && matches!(&pgarbor_sql::predicate::strip_relabel(&o.args[0]).kind, ExprKind::Column(_))
                        && matches!(&pgarbor_sql::predicate::strip_relabel(&o.args[1]).kind, ExprKind::Column(_) | ExprKind::OuterRef(_))
                        && o.args[1].ty.oid == pgarbor_types::oids::TEXT
                    {
                        let arg = std::mem::replace(&mut o.args[1], BoundExpr::bool_const(false));
                        let plan = pgarbor_types::cast::CastPlan {
                            from: TypeId::TEXT,
                            to: TypeId::TEXT,
                            context: pgarbor_types::cast::CastContext::Implicit,
                            steps: vec![pgarbor_types::cast::CastStep::Relabel],
                        };
                        o.args[1] = BoundExpr {
                            collation: arg.collation,
                            ..BoundExpr::new(
                                ExprKind::Cast(Box::new(pgarbor_sql::ir::CastExpr {
                                    arg,
                                    plan,
                                    form: pgarbor_sql::ir::CoercionForm::Explicit,
                                })),
                                TypeId::TEXT,
                            )
                        };
                    }
                }
                let text = render_one(st, &BoundExpr::and_all(conds), sc_cond)?;
                props.push(prop_text("Index Cond", text));
            }
            if let Some(m) = s.method.as_ref().filter(|m| !m.order_by.is_empty()) {
                let texts = m.order_by.iter().map(|e| render_one(st, e, sc_cond)).collect::<Result<Vec<_>>>()?;
                props.push(prop_text("Order By", texts.join(", ")));
            }
            push_filter(st, &mut props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::BitmapHeapScan(s) => {
            if !s.recheck.is_empty() {
                let text = render_one(st, &BoundExpr::and_all(s.recheck.clone()), sc_scan)?;
                props.push(prop_text("Recheck Cond", text));
            }
            push_filter(st, &mut props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::BitmapIndexScan(s) => {
            // A partial index can be searched for its predicate alone.
            if !s.index_cond.is_empty() {
                let text = render_one(st, &BoundExpr::and_all(s.index_cond.clone()), sc_scan)?;
                props.push(prop_text("Index Cond", text));
            }
        }
        NodeKind::ForeignScan(s) => {
            push_filter(st, &mut props, "Filter", s.filter.as_ref(), pend_all, sc_scan)?;
            for (label, value) in &s.explain {
                props.push(prop_text(label, value.clone()));
            }
            if let Some(size) = s.file_size {
                props.push(prop_text("Foreign File Size", format!("{size} b")));
            }
        }
        NodeKind::VirtualScan(v) => {
            push_sampling_prop(st, &mut props, v.sample.as_deref(), sc_scan)?;
            push_filter(st, &mut props, "Filter", v.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::ValuesScan(v) => push_filter(st, &mut props, "Filter", v.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::FunctionScan(f) => {
            if verbose {
                let calls: Vec<BoundExpr> = f.funcs.iter().map(|item| item.expr.clone()).collect();
                let key = if table_function_name(f).is_some() { "Table Function Call" } else { "Function Call" };
                props.push(prop_text(key, render_all(st, &calls, sc_scan)?.join(", ")));
            }
            push_filter(st, &mut props, "Filter", f.filter.as_ref(), pend_all, sc_scan)?;
        }
        NodeKind::CteScan(c) => push_filter(st, &mut props, "Filter", c.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::WorkTableScan(w) => push_filter(st, &mut props, "Filter", w.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::TransitionScan(t) => push_filter(st, &mut props, "Filter", t.filter.as_ref(), pend_all, sc_scan)?,
        NodeKind::NestedLoop(n) => {
            if let Some(q) = &n.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(n.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, &mut props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::HashJoin(h) => {
            if let Some(cond) = hash_cond_text(st, h, sc_up)? {
                props.push(prop_text("Hash Cond", cond));
            }
            if let Some(q) = &h.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(h.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, &mut props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::MergeJoin(m) => {
            if let Some(cond) = merge_cond_text(st, m, sc_up)? {
                props.push(prop_text("Merge Cond", cond));
            }
            if let Some(q) = &m.qual {
                props.push(prop_text("Join Filter", render_one(st, q, sc_up)?));
            }
            let mut filtered_below = Vec::new();
            let sc_filter = outer_join_filter_scope(m.join_type, sc_up, &input.out, &mut filtered_below);
            push_filter(st, &mut props, "Filter", None, pend_all, sc_filter)?;
        }
        NodeKind::Aggregate(a) => {
            // When a single partitioned table is pruned to a dummy Result (`One-Time Filter: false`),
            // PG has no expanded child RTEs, so unqualified `Group Key: c` is printed.
            let dummy_single = matches!(
                &a.input.kind,
                NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const)
            ) && !st.ctx.options.verbose
                && st.range_names.iter().map(|l| l.len()).sum::<usize>() <= 1;
            let sc_agg_keys = if dummy_single { Scope { qualify: false, ..sc_keys } } else { sc_keys };
            agg_key_props(st, &mut props, a, sc_agg_keys)?;
            if a.aggs.is_empty() && !a.group_keys.is_empty() && a.grouping_sets.is_none() {
                let mut visited = Vec::new();
                let out_has = pend.output.as_ref().is_some_and(|(exprs, _)| exprs_contain_grouping(st, exprs, &mut visited));
                if out_has || exprs_contain_grouping(st, &node.vars, &mut visited) {
                    props.push(Prop { key: HAS_GROUPING_PROP.to_string(), value: PropValue::Bool(true) });
                }
            }
            // The parts below a final step hand on states, so its aggregates are not columns of its input.
            let sc_having = if a.split == AggSplit::Final { Scope { below: &[], ..sc_up } } else { sc_up };
            push_filter(st, &mut props, "Filter", a.having.as_ref(), pend_all, sc_having)?;
        }
        NodeKind::WindowAgg(w) => {
            // PG deparses a key in the input node's terms: a key the input computes itself has one pair of
            // parentheses, one it only passes on from further down has two.
            let computes = node.children().first().is_some_and(|c| {
                use NodeKind as K;
                matches!(c.kind, K::SeqScan(_) | K::IndexScan(_) | K::BitmapHeapScan(_) | K::ForeignScan(_) | K::VirtualScan(_) | K::ValuesScan(_) | K::FunctionScan(_) | K::CteScan(_) | K::Result(_) | K::Project(_) | K::Aggregate(_))
            });
            let sc_window = if computes { Scope { below: &input.under, ..sc_up } } else { sc_up };
            props.push(prop_text("Window", window_text(st, w, sc_window)?));
            if let Some(run) = &w.run_condition {
                let text = render_with_windows(st, run, sc_up, windows.to_vec())?;
                props.push(prop_text("Run Condition", text));
            }
            // The functions of the windows below are columns of the input, shown in parentheses.
            push_filter(st, &mut props, "Filter", w.filter.as_ref(), pend_all, sc_up)?;
        }
        NodeKind::Memoize(m) => {
            let keys = render_all(st, &m.keys, Scope { qualify: true, ..sc_up })?;
            // PostgreSQL shows the keys as one text in every format.
            props.push(Prop { key: "Cache Key".to_string(), value: PropValue::Text(keys.join(", ")) });
            let mode = if m.binary { "binary" } else { "logical" };
            props.push(Prop { key: "Cache Mode".to_string(), value: PropValue::Text(mode.to_string()) });
        }
        NodeKind::Sort(s) => {
            if !s.keys.is_empty() {
                let mut items: Vec<String> = Vec::with_capacity(s.keys.len());
                // The keys that the input is sorted by are shown without their direction.
                let mut presorted: Vec<String> = Vec::with_capacity(s.presorted);
                let wrap_const = pend.wrap_const_sort || under_setop_append(&s.input) || under_grouping_sets(&s.input);
                for (i, k) in s.keys.iter().enumerate() {
                    let mapped_key = if !pend.merge_sort_exprs.is_empty() {
                        map_expr_to_member(node, &k.expr).map(|expr| SortKeySpec { expr, ..k.clone() })
                    } else {
                        None
                    };
                    let key_ref = mapped_key.as_ref().unwrap_or(k);
                    items.push(sort_key_text(st, key_ref, sc_up, wrap_const)?);
                    if i < s.presorted {
                        let bare = if let ExprKind::Collate(c) = &key_ref.expr.kind { &c.arg } else { &key_ref.expr };
                        presorted.push(key_text(st, bare, sc_up)?);
                    }
                }
                props.push(prop_list("Sort Key", items));
                if !presorted.is_empty() {
                    props.push(prop_list("Presorted Key", presorted));
                }
            }
            push_filter(st, &mut props, "Filter", None, pend_all, sc_up)?;
        }
        NodeKind::Append(a) if !a.merge.is_empty() => {
            // Non-setop Merge Append keys are already in parent terms; don't substitute child-join
            // `Known` aliases/parens from `a.children.first()` (PG `partition_join:838`).
            let setop = a.rels.is_empty() || a.children.first().is_some_and(|first| st.setop_inputs.contains_key(&terms_level(first)));
            let sc_merge = if setop { sc_up } else { Scope { below: &[], ..sc_up } };
            let items = a.merge.iter().map(|k| sort_key_text(st, k, sc_merge, false)).collect::<Result<Vec<_>>>()?;
            props.push(prop_list("Sort Key", items));
            push_filter(st, &mut props, "Filter", None, pend_all, sc_up)?;
        }
        NodeKind::Distinct(d) => {
            // Hashed: the keys are the grouping keys. Sorted (`Unique`): PG never prints `Group Key`.
            if matches!(d.strategy, DistinctStrategy::Hashed) {
                let mut items: Vec<String> = Vec::with_capacity(d.key_slots.len());
                for slot in &d.key_slots {
                    let e = match d.input.vars.get(*slot as usize) {
                        Some(e) => e,
                        None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "could not deparse variable")),
                    };
                    // PG deparses the key as the input has it: in parentheses only when the input passes it up from
                    // below ([`Known`]), as an `Append` does with what its members compute. A constant stays one
                    // above a scan or an inheritance tree (PG `fix_upper_expr`); above the members of a set
                    // operation it is a column of theirs.
                    // EXPLAIN shows no node for a projection: what it computes is of the node below it.
                    let mut source: &PlanNode = &d.input;
                    while let NodeKind::Project(p) = &source.kind {
                        if p.shown.is_some() {
                            break;
                        }
                        source = &p.input;
                    }
                    let constant = matches!(e.kind, ExprKind::Const(_));
                    let passed_up = match &source.kind {
                        NodeKind::Append(a) => !constant || a.rels.is_empty(),
                        _ => false,
                    };
                    let mut text = render_one(st, e, sc_keys)?;
                    let column = matches!(key_expr(st, e).kind, ExprKind::Column(_) | ExprKind::InputRef(_));
                    if passed_up
                        && !column
                        && !encloses_whole(&text)
                        && (constant || !sc_keys.below.iter().any(|k| k.level == sc_keys.level && k.expr == *e))
                    {
                        text = format!("({text})");
                    }
                    items.push(text);
                }
                if !items.is_empty() {
                    props.push(prop_list("Group Key", items));
                }
            }
            push_filter(st, &mut props, "Filter", None, pend_all, sc_up)?;
        }
        NodeKind::ModifyTable(m) => {
            if let Some(ins) = &m.insert
                && let Some(cs) = &ins.on_conflict {
                    let resolution = match &cs.action {
                        ConflictPlanAction::DoNothing => "NOTHING",
                        ConflictPlanAction::DoUpdate { .. } => "UPDATE",
                    };
                    props.push(prop_text("Conflict Resolution", resolution.to_string()));
                    if !cs.arbiter_indexes.is_empty() {
                        let mut names: Vec<String> = Vec::with_capacity(cs.arbiter_indexes.len());
                        for oid in &cs.arbiter_indexes {
                            match st.ctx.env.snapshot().index(*oid) {
                                Some(index) => names.push(index.name.clone()),
                                None => {
                                    return Err(PgError::new(SqlState::INTERNAL_ERROR, "arbiter index not found"));
                                }
                            }
                        }
                        props.push(prop_list("Conflict Arbiter Indexes", names));
                    }
                    if let ConflictPlanAction::DoUpdate { where_: Some(w), .. } = &cs.action {
                        let row = st.dml_rows.get(&sc_up.level).map(|r| r.conflict_row(&m.target)).unwrap_or_default();
                        let read = crate::explain_rows::name_whole_rows(over_row(w, &row), row.len() / 2);
                        props.push(prop_text("Conflict Filter", render_one(st, &read, sc_up)?));
                    }
                }
            push_filter(st, &mut props, "Filter", None, pend_all, sc_up)?;
        }
        _ => push_filter(st, &mut props, "Filter", None, pend_all, sc_up)?,
    }
    Ok(props)
}

/// The indexed expression an index condition or ordering operator compares, if it is not a plain column.
fn indexed_expression(cond: &BoundExpr) -> Option<&BoundExpr> {
    let ExprKind::Op(op) = &cond.kind else { return None };
    op.args.first().filter(|key| matches!(key.kind, ExprKind::FuncCall(_) | ExprKind::Op(_)))
}

/// Annotate a whole finished (but not yet finalized) plan: root, every `SubPlanDef::plan`, every CTE body.
pub fn annotate_plan(st: &mut PlannerState<'_>, root: &mut PlanNode) -> Result<()> {
    let converted = std::mem::take(&mut st.converted);
    let mut named = Ok(());
    each_node(st, root, &mut |node| {
        if named.is_ok() {
            named = crate::subplan::name_subplans(&converted, node);
        }
    });
    named?;
    // Which sub-selects keep a scan of their own decides which range entries are named.
    let names = st.range_names.clone();
    let mut marked = Ok(());
    each_tree(st, root, &mut |tree| {
        if marked.is_ok() {
            marked = mark_shown(&names, tree, false, None, None);
        }
    });
    marked?;
    each_tree(st, root, &mut |tree| show_inherited_projection(tree));
    let partitioned_rts: std::collections::HashSet<(u32, u32)> = {
        let snap = st.ctx.env.snapshot();
        st.range_tables
            .iter()
            .filter_map(|(&key, &oid)| snap.is_partitioned(oid).then_some(key))
            .collect()
    };
    each_tree(st, root, &mut |tree| show_sort_append_result(&partitioned_rts, tree));
    each_tree(st, root, &mut |tree| show_gather_merge_sort_result(tree));
    crate::explain_names::name_ranges(st, root);
    crate::optimizer::parallel_append_agg::align_nested_append_aliases(st, root);
    let mut result = Ok(());
    each_tree(st, root, &mut |tree| {
        if result.is_ok() {
            result = show_shared_subplans(tree, &mut Vec::new());
        }
    });
    result?;
    annotate_all(st, root)
}

/// PostgreSQL computes the new values of an UPDATE above the `Append` of an inheritance tree, in a `Result` of its
/// own, because an `Append` computes nothing. A partitioned table has them computed by each member's scan.
fn show_inherited_projection(node: &mut PlanNode) {
    for child in node.children_mut() {
        show_inherited_projection(child);
    }
    let NodeKind::ModifyTable(m) = &mut node.kind else { return };
    let inherited = !m.target.members.is_empty() && m.target.meta.kind != pgarbor_catalog::model::RelKind::PartitionedTable;
    let computes = m.update.as_ref().is_some_and(|u| {
        u.assignments.iter().any(|(_, value)| !matches!(value.kind, ExprKind::InputRef(_) | ExprKind::Column(_)))
    });
    // A join or a scan computes the values itself, but the scans of an inheritance tree are planned apart from them.
    let mut shown = &m.input;
    while let NodeKind::Project(p) = &shown.kind
        && p.shown.is_none()
    {
        shown = &p.input;
    }
    let apart = matches!(shown.kind, NodeKind::Append(_) | NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_));
    if !inherited || !computes || !apart {
        return;
    }
    let (vars, out, est) = (m.input.vars.clone(), m.input.out.clone(), m.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut m.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    m.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    m.input.vars = vars;
    m.input.est = est;
}

/// PostgreSQL computes non-column `ORDER BY` expressions above an unmerged inheritance `Append` in a
/// `Result` node (`inherit.out:1667`), because an `Append` cannot project expressions. Partitioned
/// `Append`s (both table scans and partitionwise joins) drop old paths and project below the `Append`
/// per `planner.c:8088`, so they never emit `Result -> Append`.
fn show_sort_append_result(partitioned_rts: &std::collections::HashSet<(u32, u32)>, node: &mut PlanNode) {
    for child in node.children_mut() {
        show_sort_append_result(partitioned_rts, child);
    }
    let NodeKind::Sort(s) = &mut node.kind else { return };
    let mut cur = &s.input;
    while let NodeKind::Project(p) = &cur.kind
        && p.shown.is_none()
    {
        cur = &p.input;
    }
    let NodeKind::Append(a) = &cur.kind else { return };
    let level = terms_level(cur);
    let is_partitioned_append = a.rels.len() > 1
        || a.rels.iter().any(|rt| partitioned_rts.contains(&(level, *rt)));
    if !a.merge.is_empty() || a.rels.is_empty() || is_partitioned_append {
        return;
    }
    let computed = s
        .keys
        .iter()
        .any(|k| !matches!(pgarbor_sql::predicate::strip_relabel(&k.expr).kind, ExprKind::Column(_) | ExprKind::Const(_)) && !cur.vars.contains(&k.expr));
    if !computed {
        return;
    }
    let (vars, out, est) = (s.input.vars.clone(), s.input.out.clone(), s.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut s.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    s.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    s.input.vars = vars;
    s.input.est = est;
}

/// PostgreSQL places a `Result` between `Gather Merge` and `Sort` under a `ProjectSet` when the
/// `Sort` output order (sort keys first) differs from the `Gather Merge` target list order
/// (`select_parallel:1254`).
fn show_gather_merge_sort_result(node: &mut PlanNode) {
    for child in node.children_mut() {
        show_gather_merge_sort_result(child);
    }
    let NodeKind::ProjectSet(ps) = &mut node.kind else { return };
    let ps_exprs = ps.exprs.clone();
    let ps_input_vars = ps.input.vars.clone();
    let mut g_node = &mut ps.input;
    while let NodeKind::Project(p) = &g_node.kind && p.shown.is_none() {
        g_node = match &mut g_node.kind {
            NodeKind::Project(p) => &mut p.input,
            _ => return,
        };
    }
    let NodeKind::Gather(g) = &mut g_node.kind else { return };
    if g.merge.is_empty() || g.input.vars.len() < 2 {
        return;
    }
    let mut s_cur = &g.input;
    while let NodeKind::Project(p) = &s_cur.kind && p.shown.is_none() {
        s_cur = &p.input;
    }
    let NodeKind::Sort(s) = &s_cur.kind else { return };
    if s.keys.is_empty() {
        return;
    }
    let mut query_order: Vec<BoundExpr> = Vec::new();
    for e in &ps_exprs {
        for c in columns_of(std::slice::from_ref(&over_row(e, &ps_input_vars))) {
            if g.input.vars.contains(&c) && !query_order.contains(&c) {
                query_order.push(c);
            }
        }
    }
    for v in &g.input.vars {
        if !query_order.contains(v) {
            query_order.push(v.clone());
        }
    }
    let mut sort_order: Vec<BoundExpr> = Vec::new();
    for k in &s.keys {
        let ke = over_input(&k.expr, &s.input);
        if g.input.vars.contains(&ke) && !sort_order.contains(&ke) {
            sort_order.push(ke);
        }
    }
    for v in &query_order {
        if !sort_order.contains(v) {
            sort_order.push(v.clone());
        }
    }
    if query_order == sort_order {
        return;
    }
    let (vars, out, est) = (g.input.vars.clone(), g.input.out.clone(), g.input.est);
    let exprs = (0u32..).zip(&out).map(|(i, col)| BoundExpr::new(ExprKind::InputRef(i), col.ty)).collect();
    let input = std::mem::replace(&mut g.input, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut project = ProjectNode::new(input, exprs);
    project.shown = Some(ShownProject::Result);
    g.input = PlanNode::new(NodeKind::Project(Box::new(project)), out);
    g.input.vars = vars;
    g.input.est = est;
}

/// A node finds what a lower node computed by the expression as it was written. Where that holds a
/// sub-select, write the sub-plan into both, so that the node above names the sub-plan too. `known` lists
/// `(as written, with its sub-plans)` for the nodes below, each with its query level.
fn show_shared_subplans(node: &mut PlanNode, known: &mut Vec<(u32, BoundExpr, BoundExpr)>) -> Result<()> {
    let outside = known.len();
    for child in node.children_mut() {
        show_shared_subplans(child, known)?;
    }
    let level = node.level;
    let replace = |e: &mut BoundExpr, known: &[(u32, BoundExpr, BoundExpr)]| -> Result<()> {
        if known.is_empty() || !e.contains_sublink() {
            return Ok(());
        }
        let taken = std::mem::replace(e, BoundExpr::bool_const(false));
        *e = taken.transform_down(&mut |part| {
            Ok(match known.iter().find(|(at, written, _)| *at == level && *written == part) {
                Some((_, _, planned)) => (planned.clone(), false),
                None => (part, true),
            })
        })?;
        Ok(())
    };
    let below: Vec<_> = known.split_off(outside);
    crate::setrefs::for_each_expr_mut(&mut node.kind, &mut |e, _| replace(e, &below))?;
    for e in node.vars.iter_mut().chain(node.ordering.iter_mut().map(|k| &mut k.expr)) {
        replace(e, &below)?;
    }
    let own: Vec<BoundExpr> = match &node.kind {
        NodeKind::Project(p) => p.exprs.clone(),
        NodeKind::Aggregate(a) => {
            let keys = a.group_keys.iter().cloned();
            keys.chain(node.vars.iter().skip(a.group_keys.len()).zip(&a.aggs).map(|(v, c)| planned_aggregate(v, c))).collect()
        }
        _ => Vec::new(),
    };
    known.extend(below);
    for (var, planned) in node.vars.iter_mut().zip(own) {
        if var.contains_sublink() && !matches!(planned.kind, ExprKind::InputRef(_)) && *var != planned {
            let written = std::mem::replace(var, planned.clone());
            known.push((level, written, planned));
        }
    }
    // HAVING reads the node's own columns.
    crate::setrefs::for_each_expr_mut(&mut node.kind, &mut |e, row| match row {
        crate::setrefs::Scope::Own => replace(e, known),
        _ => Ok(()),
    })
}

/// The aggregate `var` with the arguments that `call` evaluates.
fn planned_aggregate(var: &BoundExpr, call: &AggCall) -> BoundExpr {
    let mut planned = var.clone();
    if let ExprKind::Aggref(a) = &mut planned.kind {
        a.args.clone_from(&call.args);
        a.direct_args.clone_from(&call.direct_args);
        a.filter = call.filter.clone().map(Box::new);
        for (sort, key) in a.order_by.iter_mut().zip(&call.order_by) {
            sort.expr.clone_from(&key.expr);
        }
    }
    planned
}

/// Every node of the plan, sub-plans after the tree that uses them.
pub(crate) fn each_node(st: &mut PlannerState<'_>, root: &mut PlanNode, f: &mut dyn FnMut(&mut PlanNode)) {
    fn walk(node: &mut PlanNode, f: &mut dyn FnMut(&mut PlanNode)) {
        f(node);
        for child in node.children_mut() {
            walk(child, f);
        }
    }
    each_tree(st, root, &mut |tree| walk(tree, f));
}

/// The root of the plan, then its WITH queries and sub-plans (matching PG `ExplainPrintPlan` order).
fn each_tree(st: &mut PlannerState<'_>, root: &mut PlanNode, walk: &mut dyn FnMut(&mut PlanNode)) {
    walk(root);
    for cte in &mut st.ctes {
        match &mut cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => walk(n),
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                walk(non_recursive);
                walk(recursive);
            }
        }
    }
    for sub in &mut st.subplans {
        walk(&mut sub.plan);
    }
}

/// Render a finalized plan as EXPLAIN output lines in the format of `options` (delegates to
/// `explain_fmt`): `Text` -> lines; `Json`/`Yaml`/`Xml` -> the document split into lines by `\n`
/// (the executor wraps them as the single-column result `QUERY PLAN`; JSON is ONE row containing the
/// whole document).
pub fn explain_plan(
    plan: &Plan,
    options: &ExplainOptions,
    session: &crate::explain_fmt::ExplainSession,
) -> Result<Vec<String>> {
    crate::explain_fmt::render(plan, options, session)
}

/// Is `kind` rendered as a node in the EXPLAIN tree? (`Project` and `Filter` are folded into their
/// child, see the label table.) Fully implemented.
pub fn is_shown(kind: &NodeKind) -> bool {
    match kind {
        NodeKind::Project(p) => p.shown.is_some(),
        NodeKind::Filter(f) => f.gate,
        NodeKind::BindCtes(_) => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{
        CteScan, DistinctNode, FilterNode, HashJoinNode, IndexBounds, IndexRef, IndexScan, NestedLoopNode,
        ResultNode, ScanDirection, SeqScan, SetOpCmd, SetOpNode, ValuesScan,
    };
    use pgarbor_types::TypeId;

    fn tref(name: &str, alias: &str) -> TableRef {
        TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid: 16384,
            schema: "public".to_string(),
            name: name.to_string(),
            alias: alias.to_string(),
            ncols: 1,
            col_types: vec![TypeId::BOOL],
        }
    }

    fn seq(name: &str, alias: &str) -> PlanNode {
        let scan = SeqScan { table: tref(name, alias), filter: None, with_rowid: false, system: Vec::new(), needed: vec![true], sample: None, tid: None };
        PlanNode::new(NodeKind::SeqScan(scan), Vec::new())
    }

    fn index_scan(direction: ScanDirection) -> PlanNode {
        let index = IndexRef {
            oid: 16385,
            name: "t_pkey".to_string(),
            unique: true,
            primary: true,
            nulls_not_distinct: false,
            keys: Vec::new(),
        };
        let scan = IndexScan {
            table: tref("t", "t"),
            index,
            bounds: IndexBounds::default(),
            index_cond: Vec::new(),
            tested: Vec::new(),
            recheck_index_cond: false,
            filter: None,
            direction,
            with_rowid: false, system: Vec::new(),
            needed: vec![true],
            method: None,
            index_only: None,
        };
        PlanNode::new(NodeKind::IndexScan(scan), Vec::new())
    }

    fn hash_join(join_type: JoinType) -> PlanNode {
        let join = HashJoinNode {
            inner_unique: false,
            join_type,
            outer: seq("u", "u"),
            inner: seq("t", "t"),
            outer_keys: Vec::new(),
            inner_keys: Vec::new(),
            eq_ops: Vec::new(),
            qual: None,
            parallel: false,
        };
        PlanNode::new(NodeKind::HashJoin(Box::new(join)), Vec::new())
    }

    fn nested_loop(join_type: JoinType) -> PlanNode {
        let join = NestedLoopNode {
            inner_unique: false,
            join_type,
            outer: seq("u", "u"),
            inner: seq("t", "t"),
            qual: None,
            inner_params: Vec::new(),
        };
        PlanNode::new(NodeKind::NestedLoop(Box::new(join)), Vec::new())
    }

    fn aggregate(strategy: AggStrategy) -> PlanNode {
        let agg = AggregateNode {
            split: Default::default(),
            strategy,
            input: seq("t", "t"),
            group_keys: Vec::new(),
            aggs: Vec::new(),
            grouping_sets: None,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
            expected_groups: vec![1.0],
            having: None,
        };
        PlanNode::new(NodeKind::Aggregate(Box::new(agg)), Vec::new())
    }

    fn distinct(strategy: DistinctStrategy) -> PlanNode {
        let node = DistinctNode { strategy, input: seq("t", "t"), key_slots: vec![0], collations: vec![0] };
        PlanNode::new(NodeKind::Distinct(Box::new(node)), Vec::new())
    }

    #[test]
    fn scan_labels_follow_pg_format() {
        assert_eq!(node_label(&seq("t", "t"), false).unwrap(), "Seq Scan on t");
        assert_eq!(node_label(&seq("t", "x"), false).unwrap(), "Seq Scan on t x");
        assert_eq!(node_label(&seq("t", "t"), true).unwrap(), "Seq Scan on public.t");
        assert_eq!(node_label(&seq("Weird Name", "Weird Name"), false).unwrap(), "Seq Scan on \"Weird Name\"");
        let values = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new());
        assert_eq!(node_label(&values, false).unwrap(), "Values Scan on \"*VALUES*\"");
    }

    #[test]
    fn index_scan_labels_follow_direction() {
        let forward = index_scan(ScanDirection::Forward);
        assert_eq!(node_label(&forward, false).unwrap(), "Index Scan using t_pkey on t");
        let backward = index_scan(ScanDirection::Backward);
        assert_eq!(node_label(&backward, false).unwrap(), "Index Scan Backward using t_pkey on t");
    }

    #[test]
    fn join_labels_omit_inner_word() {
        assert_eq!(node_label(&hash_join(JoinType::Inner), false).unwrap(), "Hash Join");
        assert_eq!(node_label(&hash_join(JoinType::Left), false).unwrap(), "Hash Left Join");
        assert_eq!(node_label(&hash_join(JoinType::Full), false).unwrap(), "Hash Full Join");
        assert_eq!(node_label(&hash_join(JoinType::RightSemi), false).unwrap(), "Hash Right Semi Join");
        assert_eq!(node_label(&hash_join(JoinType::RightAnti), false).unwrap(), "Hash Right Anti Join");
        assert_eq!(node_label(&nested_loop(JoinType::Inner), false).unwrap(), "Nested Loop");
        assert_eq!(node_label(&nested_loop(JoinType::Left), false).unwrap(), "Nested Loop Left Join");
        assert_eq!(node_label(&nested_loop(JoinType::Anti), false).unwrap(), "Nested Loop Anti Join");
    }

    #[test]
    fn aggregate_and_distinct_labels() {
        assert_eq!(node_label(&aggregate(AggStrategy::Plain), false).unwrap(), "Aggregate");
        assert_eq!(node_label(&aggregate(AggStrategy::Hashed), false).unwrap(), "HashAggregate");
        assert_eq!(node_label(&aggregate(AggStrategy::Sorted), false).unwrap(), "GroupAggregate");
        assert_eq!(node_label(&distinct(DistinctStrategy::Hashed), false).unwrap(), "HashAggregate");
        assert_eq!(node_label(&distinct(DistinctStrategy::Sorted), false).unwrap(), "Unique");
    }

    #[test]
    fn key_text_adds_parentheses_only_when_the_text_is_not_already_one_group() {
        assert!(encloses_whole("(g % 1000)"));
        assert!(encloses_whole("((a) + (b))"));
        assert!(encloses_whole("(')' || x)"));
        assert!(!encloses_whole("(a) + (b)"));
        assert!(!encloses_whole("distinct_func(1)"));
        assert!(!encloses_whole("(a"));
    }

    #[test]
    fn set_op_and_result_labels() {
        let set_op = SetOpNode { cmd: SetOpCmd::IntersectAll, sorted: false, left: seq("t", "t"), right: seq("u", "u"), collations: vec![0] };
        let node = PlanNode::new(NodeKind::SetOp(Box::new(set_op)), Vec::new());
        assert_eq!(node_label(&node, false).unwrap(), "HashSetOp Intersect All");
        let result = ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() };
        let node = PlanNode::new(NodeKind::Result(result), Vec::new());
        assert_eq!(node_label(&node, false).unwrap(), "Result");
    }

    #[test]
    fn filter_label_is_the_child_label() {
        let filter = FilterNode { input: seq("t", "t"), predicate: BoundExpr::bool_const(true), gate: false };
        let node = PlanNode::new(NodeKind::Filter(Box::new(filter)), Vec::new());
        assert_eq!(node_label(&node, false).unwrap(), "Seq Scan on t");
    }

    #[test]
    fn cte_and_worktable_scan_labels_avoid_unimplemented() {
        let cte_bare = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 0, alias: String::new(), filter: None }), Vec::new());
        assert_eq!(node_label(&cte_bare, false).unwrap(), "CTE Scan");

        let cte_alias = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 0, alias: "r".into(), filter: None }), Vec::new());
        assert_eq!(node_label(&cte_alias, false).unwrap(), "CTE Scan on r");

        let cte_quoted = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 1, alias: "My CTE".into(), filter: None }), Vec::new());
        assert_eq!(node_label(&cte_quoted, false).unwrap(), "CTE Scan on \"My CTE\"");

        let wt_bare = PlanNode::new(
            NodeKind::WorkTableScan(crate::plan::WorkTableScan { cte_id: 0, alias: String::new(), filter: None }),
            Vec::new(),
        );
        assert_eq!(node_label(&wt_bare, false).unwrap(), "WorkTable Scan");

        let wt_alias = PlanNode::new(
            NodeKind::WorkTableScan(crate::plan::WorkTableScan { cte_id: 0, alias: "rec".into(), filter: None }),
            Vec::new(),
        );
        assert_eq!(node_label(&wt_alias, false).unwrap(), "WorkTable Scan on rec");
    }

    #[test]
    fn annotate_constant_scan_filter() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let options = PlanOptions { for_explain: true, ..PlanOptions::default() };
        let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(vec![("t".to_string(), vec!["a".to_string()])]);
        let mut node = seq("t", "t");
        if let NodeKind::SeqScan(scan) = &mut node.kind {
            scan.filter = Some(BoundExpr::bool_const(false));
        }
        annotate_plan(&mut st, &mut node).expect("annotate");
        assert_eq!(node.props.len(), 1);
        assert_eq!(node.props[0].key, "Filter");
        assert_eq!(node.props[0].value, PropValue::Text("false".to_string()));
    }

    #[test]
    fn annotate_preserves_full_part_agg_prop() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions { for_explain: true, ..PlanOptions::default() }, rows_written: None, notices: Default::default(), functions: Default::default() };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(vec![("t".to_string(), vec!["a".to_string()])]);
        let mut node = seq("t", "t");
        let spec = crate::parallel::DeferredGatherSpec { workers: 2, single_copy: false, is_merge: false, hidden: false, serial: vec![1], append_aware: true, est: crate::plan::Estimate::default(), split_agg: None };
        node.hints = crate::parallel::PlanHints { deferred_gather: Some(Box::new(spec.clone())), planner_handled: true, full_part_agg: true };
        annotate_plan(&mut st, &mut node).expect("annotate");
        assert!(node.hints.full_part_agg && node.hints.planner_handled);
        assert_eq!(node.hints.deferred_gather.as_deref(), Some(&spec));
        assert!(!node.props.iter().any(|p| p.key.starts_with("__pgarbor_")));
    }

    #[test]
    fn explain_parallel_hash_and_workers_planned_text() {
        let mut join = hash_join(JoinType::RightSemi);
        if let NodeKind::HashJoin(h) = &mut join.kind {
            h.parallel = true;
        }
        let mut gather = PlanNode::new(
            NodeKind::Gather(Box::new(crate::plan::GatherNode {
                input: join,
                workers: 2,
                single_copy: false,
                merge: Vec::new(),
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            Vec::new(),
        );
        gather.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(2) });
        let plan = crate::plan::Plan {
            kind: crate::plan::PlanKind::Select,
            root: gather,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            view_access: Vec::new(),
            depends_on_role: false,
            deps: Default::default(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            catalog_version: pgarbor_catalog::CatalogVersion::default(),
        };
        let opts = pgarbor_sql::ir::ExplainOptions { costs: false, ..Default::default() };
        let lines = crate::explain_fmt::render(&plan, &opts, &crate::explain_fmt::ExplainSession::default()).expect("render");
        assert!(lines.iter().any(|l| l == "  Workers Planned: 2"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("Parallel Hash Right Semi Join")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("->  Parallel Hash")), "{lines:?}");
    }

    #[test]
    fn reorder_hash_scan_output_places_tableoid_in_target_order() {
        let col = |attnum: i16, ty: TypeId| BoundExpr::column(0, 1, attnum, ty);
        let mut scan = seq("hjtest_1", "hjtest_1");
        scan.vars = vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(4, TypeId::BOOL)];
        scan.props.push(prop_list(
            "Output",
            vec![
                "hjtest_1.a".into(),
                "hjtest_1.b".into(),
                "hjtest_1.id".into(),
                "hjtest_1.tableoid".into(),
            ],
        ));
        let mut proj = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(scan, vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(-6, TypeId::OID)]))),
            Vec::new(),
        );
        proj.vars = vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(-6, TypeId::OID)];
        let parent_vars = vec![col(1, TypeId::TEXT), col(-6, TypeId::OID)];
        let outer_keys = vec![col(3, TypeId::INT4), col(2, TypeId::INT4)];
        let inner_keys = vec![BoundExpr::column(0, 2, 2, TypeId::INT4), BoundExpr::column(0, 2, 4, TypeId::INT4)];
        let reordered = reorder_hash_scan_output(&mut proj, &parent_vars, &outer_keys, &inner_keys, None).expect("reordered");
        assert_eq!(reordered, vec!["hjtest_1.a", "hjtest_1.tableoid", "hjtest_1.id", "hjtest_1.b"]);
    }

    #[test]
    fn finalize_hash_agg_strips_partial_before_note_terms() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let options = PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() };
        let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(vec![("pagg_test".to_string(), vec!["y".to_string(), "x".to_string()])]);
        st.enter_level(vec![("a1".to_string(), vec!["y".to_string(), "t".to_string()])]);
        let y = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let x = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let agg = BoundExpr::new(
            ExprKind::Aggref(Box::new(pgarbor_sql::ir::Aggref {
                agg: 3538,
                name: "string_agg".to_string(),
                args: vec![x],
                direct_args: Vec::new(),
                kind: pgarbor_types::catalog_data::AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                variadic: false,
                levels_up: 0,
            })),
            TypeId::TEXT,
        );
        let call = AggCall {
            agg: 3538,
            name: "string_agg".to_string(),
            args: Vec::new(),
            direct_args: Vec::new(),
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            result_type: TypeId::TEXT,
            arg_types: vec![TypeId::TEXT],
        };
        let mut partial = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                input: seq("pagg_test", "pagg_test"),
                strategy: AggStrategy::Hashed,
                split: AggSplit::Partial,
                group_keys: vec![y.clone()],
                aggs: vec![call.clone()],
                having: None,
                grouping_sets: None,
                expected_groups: Vec::new(),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            Vec::new(),
        );
        partial.vars = vec![y.clone(), agg.clone()];
        let mut final_agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                input: partial,
                strategy: AggStrategy::Hashed,
                split: AggSplit::Final,
                group_keys: vec![y.clone()],
                aggs: vec![call],
                having: None,
                grouping_sets: None,
                expected_groups: Vec::new(),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
            })),
            Vec::new(),
        );
        final_agg.vars = vec![y.clone(), agg.clone()];
        let mut pend = Pending::default();
        pend.scans.push(HiddenScan {
            level: 1,
            rt_index: 1,
            merged: true,
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::TEXT)],
            exprs: vec![y, agg],
            within: 0,
        });
        let mut outer = Vec::new();
        let given = ann_shown(&mut st, &mut final_agg, pend, &mut outer, &mut []).expect("ann_shown");
        let term = st.scan_terms.get(&(1, 1)).and_then(|v| v.get(1)).and_then(|o| o.as_ref()).expect("recorded term");
        assert!(!term.bare.contains("PARTIAL"), "term leaked PARTIAL: {term:?}");
        assert!(!term.qualified.contains("PARTIAL"), "term leaked PARTIAL: {term:?}");
        assert!(given.out.iter().all(|k| !k.bare.contains("PARTIAL")), "out leaked PARTIAL");
    }

    #[test]
    fn dummy_result_over_inlined_cte_uses_materialized_cte_name() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let options = PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() };
        let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
        let mut st = PlannerState::new(&ctx);
        st.range_names = vec![
            vec![],
            vec![("t".to_string(), vec!["c".to_string()])],
            vec![("cte".to_string(), vec!["c".to_string()])],
        ];
        st.ctes.push(crate::plan::CteDef {
            id: 0,
            name: "cte".to_string(),
            columns: vec![crate::plan::OutCol { name: "c".to_string(), ty: TypeId::RECORD }],
            body: CteBodyPlan::Query(PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new())),
            materialize: true,
        });
        let mut node = PlanNode::new(
            NodeKind::Result(ResultNode {
                exprs: vec![BoundExpr::null(TypeId::RECORD)],
                one_time_filter: Some(BoundExpr::bool_const(false)),
                unscanned: Vec::new(),
            }),
            Vec::new(),
        );
        node.level = 1;
        node.vars = vec![BoundExpr::column(0, 1, 1, TypeId::RECORD)];
        let mut pend = Pending::default();
        pend.output = Some((vec![BoundExpr::column(0, 1, 1, TypeId::RECORD)], 1));
        let mut outer = Vec::new();
        ann_shown(&mut st, &mut node, pend, &mut outer, &mut []).expect("ann_shown");
        let out_prop = node.props.iter().find(|p| p.key == "Output").expect("Output");
        assert_eq!(out_prop.value, PropValue::List(vec!["cte.c".to_string()]));
    }

    #[test]
    fn whole_row_scan_output_prints_star_only_when_no_attr_needed() {
        let mut scan = seq("int8_tbl", "int8_tbl");
        scan.vars = vec![
            BoundExpr::column(0, 1, 1, TypeId::INT8),
            BoundExpr::column(0, 1, 2, TypeId::INT8),
        ];
        let whole = BoundExpr::column(0, 1, 0, TypeId::RECORD);
        let q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
        assert!(whole_row_scan_output(&scan, &[&whole]).is_some());
        assert!(whole_row_scan_output(&scan, &[&whole, &q2]).is_none());
    }

    #[test]
    fn dml_merge_output_prunes_target_data_col_and_orders_empty_partitioned_target() {
        use crate::plan::{MergePlanAction, MergeSpec, ModifyTableNode, ModifyTarget};
        let t_ctid = BoundExpr::column(0, 1, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let t_c = BoundExpr::column(0, 1, 3, TypeId::INT4);
        let s_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let s_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let mut input = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
        input.vars = vec![t_ctid.clone(), t_a.clone(), t_c.clone(), s_a.clone(), s_ctid.clone()];
        let cond = BoundExpr::new(ExprKind::InputRef(2), TypeId::INT4); // t.c
        let on = BoundExpr::new(ExprKind::InputRef(1), TypeId::INT4); // t.a
        let mut meta = pgarbor_sql::ir::TargetTable {
            oid: 100,
            namespace: 2200,
            schema: "public".into(),
            name: "tgt".into(),
            kind: pgarbor_catalog::model::RelKind::Table,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        };
        let spec = MergeSpec {
            source_marker_slot: 4,
            target_slots: vec![Some(1), None, Some(2)],
            on_condition: Some(on),
            actions: vec![MergePlanAction {
                match_kind: pgarbor_sql::ir::MergeMatchKind::Matched,
                condition: Some(cond),
                kind: MergePlanActionKind::DoNothing,
            }],
        };
        let mut m = ModifyTableNode {
            op: ModifyOp::Merge,
            target: ModifyTarget {
                table: tref("tgt", "t"),
                rt: 1,
                members: Vec::new(),
                meta: meta.clone(),
                checks: Vec::new(),
                wco: Vec::new(),
            },
            input: input.clone(),
            rowid_slot: Some(0),
            insert: None,
            update: None,
            returning: Vec::new(),
            returning_extra_from: None,
            target_system: Vec::new(),
            returning_system: Vec::new(),
            returning_versions: false,
            returning_routed_system: false,
            returning_routed_old_system: false,
            merge: Some(spec.clone()),
        };
        let (out, _, part) = dml_merge_output(&m).expect("non-partitioned");
        assert!(!part);
        assert_eq!(out, vec![t_ctid.clone(), s_ctid.clone()]);
        assert!(!out.contains(&t_c));

        meta.kind = pgarbor_catalog::model::RelKind::PartitionedTable;
        m.target.meta = meta;
        m.input = input;
        m.merge = Some(MergeSpec {
            actions: vec![MergePlanAction {
                match_kind: pgarbor_sql::ir::MergeMatchKind::NotMatchedByTarget,
                condition: None,
                kind: MergePlanActionKind::Insert {
                    values: vec![BoundExpr::new(ExprKind::InputRef(3), TypeId::INT4)],
                    spec: InsertSpec {
                        columns: vec![1],
                        defaults: Vec::new(),
                        supplied_checks: Vec::new(),
                        generated: Vec::new(),
                        on_conflict: None,
                    },
                },
            }],
            ..spec
        });
        let (out_p, _, part_p) = dml_merge_output(&m).expect("partition-less partitioned");
        assert!(part_p);
        assert_eq!(out_p, vec![s_a, s_ctid, t_ctid]);
    }

    fn render_explain(env: &pgarbor_catalog::CatalogEnv, sql: &str, verbose: bool, extra_opts: impl FnOnce(&mut crate::context::PlanOptions)) -> String {
        let raw = pgarbor_sql::parse_one(sql).expect("parse");
        let bctx = pgarbor_sql::BindContext {
            env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
        let mut opts = crate::context::PlanOptions { for_explain: true, verbose, ..crate::context::PlanOptions::default() };
        extra_opts(&mut opts);
        let pctx = crate::context::PlanContext {
            env,
            param_types: bound.param_types.clone(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&bound.statement, &pctx).expect("plan");
        let sess = crate::explain_fmt::ExplainSession {
            planner: pctx.options.clone(),
            ..Default::default()
        };
        explain_plan(
            &plan,
            &ExplainOptions { verbose, costs: false, ..ExplainOptions::default() },
            &sess,
        )
        .expect("explain")
        .join("\n")
    }

    #[test]
    fn wave9_9f_explain_shapes() {
        let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        for ddl in [
            "create table i8t (q1 int8, q2 int8)",
            "create table i4t (f1 int4)",
            "create table prt_a (a int4, b int4, c text)",
            "create table prt_b (a int4, b int4, c text)",
            "create table graph0 (f int4, t int4, label text)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("create");
            env = next;
        }
        // groupingsets:572
        let gs = render_explain(
            &env,
            "select * from (select 1 as x, q1, sum(q2) from i8t i1 group by grouping sets(1, 2)) ss where x = 1 and q1 = 123",
            true,
            |o| {
                o.enable_hashagg = false;
            },
        );
        // partition_join:1401-1510 style Merge Cond + Sort Key
        let mj = render_explain(
            &env,
            "select t1.a from prt_a t1 join prt_b t2 on t2.b = (t1.a + t1.b) / 2",
            false,
            |o| {
                o.enable_hashjoin = false;
                o.enable_nestloop = false;
            },
        );
        // with:814,824,925,934
        let w1 = render_explain(
            &env,
            "with recursive search_graph(f, t, label) as (select * from graph0 g union all select g.* from graph0 g, search_graph sg where g.f = sg.t) search breadth first by f, t set seq select * from search_graph order by seq",
            true,
            |_| {},
        );
        let w2 = render_explain(
            &env,
            "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select * from test limit 5",
            true,
            |_| {},
        );
        // subselect:1623
        let ss = render_explain(
            &env,
            "select * from i4t i4, lateral (select i4.f1 > 1 as b, 1 as id from (select random() order by 1) as t1 union all select true as b, 2 as id) as t2 where b and f1 >= 0",
            true,
            |_| {},
        );
        assert!(gs.contains("Output: (1), i1.q1, sum(i1.q2)"), "gs:\n{gs}");
        assert!(gs.contains("Output: (1), i1.q1, i1.q2"), "gs:\n{gs}");
        assert!(gs.contains("Output: 1, i1.q1, i1.q2"), "gs:\n{gs}");
        assert!(mj.contains("Sort Key: (((t1.a + t1.b) / 2))"), "mj:\n{mj}");
        assert!(mj.contains("Merge Cond: ((((t1.a + t1.b) / 2)) = t2.b)") || mj.contains("Merge Cond: (t2.b = (((t1.a + t1.b) / 2)))"), "mj:\n{mj}");
        assert!(w1.contains("ROW(int8inc((sg.seq).\"*DEPTH*\"), g_1.f, g_1.t)"), "w1:\n{w1}");
        assert!(w2.contains("ROW(int8inc((test_1.y).\"*DEPTH*\"), (test_1.x + 1))"), "w2:\n{w2}");
        assert!(ss.contains("Output: i4.f1, ((i4.f1 > 1)), (1)"), "ss:\n{ss}");
    }

    #[test]
    fn wave12_12e_explain_parity() {
        let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        for ddl in [
            "create table int8_tbl(q1 int8, q2 int8)",
            "create table parted_tab (a int, b char) partition by list (a)",
            "create table parted_tab_part1 partition of parted_tab for values in (1)",
            "create table matest0 (id int primary key, name text)",
            "create table matest1 (id int primary key) inherits (matest0)",
            "create table matest2 (id int primary key) inherits (matest0)",
            "create table matest3 (id int primary key) inherits (matest0)",
            "create index matest0i on matest0 ((1 - id))",
            "create index matest1i on matest1 ((1 - id))",
            "create index matest3i on matest3 ((1 - id))",
            "create table int4_tbl (f1 int)",
            "create table inhpar (f1 int, f2 text) partition by range (f1)",
            "create table inhcld1 partition of inhpar for values from (1) to (5)",
            "create table inhcld2 partition of inhpar for values from (5) to (100)",
            "create table part_abc (a int, b text, c bool) partition by list (a)",
            "create table part_abc_1 partition of part_abc for values in (1)",
            "create table part_abc_2 partition of part_abc for values in (2)",
            "create table tenk1_12e (two int, tenthous int)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }
        let render = |sql: &str, verbose: bool, costs: bool, params: Vec<pgarbor_types::TypeId>, f: &dyn Fn(&mut crate::context::PlanOptions)| {
            let raw = pgarbor_sql::parse_one(sql).expect("parse");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: params.clone(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
            let mut opts = crate::context::PlanOptions { for_explain: true, verbose, ..Default::default() };
            f(&mut opts);
            let ctx = crate::context::PlanContext {
                env: &env,
                param_types: params,
                param_values: None,
                options: opts,
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let plan = crate::plan(&bound.statement, &ctx).expect("plan");
            let exp_opts = pgarbor_sql::ir::ExplainOptions { verbose, costs, ..Default::default() };
            crate::explain_fmt::render(&plan, &exp_opts, &crate::explain_fmt::ExplainSession::default())
                .expect("render")
                .join("\n")
        };

        // with:2950: inner CTE t_cte attaches under Seq Scan on int8_tbl i8, not Subquery Scan on ss.
        let with_plan = render(
            "SELECT q1 FROM (WITH t_cte AS MATERIALIZED (SELECT * FROM int8_tbl t) SELECT q1, (SELECT q2 FROM t_cte WHERE t_cte.q1 = i8.q1) AS t_sub FROM int8_tbl i8) ss",
            true,
            false,
            vec![],
            &|_| {},
        );
        assert_eq!(
            with_plan,
            [
                "Subquery Scan on ss",
                "  Output: ss.q1",
                "  ->  Seq Scan on public.int8_tbl i8",
                "        Output: i8.q1, NULL::bigint",
                "        CTE t_cte",
                "          ->  Seq Scan on public.int8_tbl t",
                "                Output: t.q1, t.q2",
            ]
            .join("\n"),
            "with:2950:\n{with_plan}"
        );

        // inherit:698: dummy Result width is 10 (assigned int4 + ctid), not 18.
        let dummy_upd = render("UPDATE parted_tab SET a = 2 WHERE false", false, true, vec![], &|_| {});
        assert!(dummy_upd.contains("->  Result  (cost=0.00..0.00 rows=0 width=10)"), "inherit:698:\n{dummy_upd}");

        // inherit:1752: root Result shows (InitPlan 1).col1 and inner Result shows ((1 - matest0.id)).
        let minmax = render("SELECT min(1 - id) FROM matest0", true, false, vec![], &|o| {
            o.enable_seqscan = false;
        });
        assert!(minmax.contains("Result\n  Output: (InitPlan 1).col1"), "inherit:1752 root:\n{minmax}");
        assert!(minmax.contains("->  Result\n                Output: ((1 - matest0.id))"), "inherit:1752 inner:\n{minmax}");

        // inherit:2088: both partitions keep (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1)
        // without trailing f1/f2 extras, and SubPlan 1 args reference i_1.
        let inh_upd = render(
            "UPDATE inhpar i SET (f1, f2) = (SELECT i.f1, i.f2 || '-' FROM int4_tbl LIMIT 1)",
            true,
            false,
            vec![],
            &|_| {},
        );
        assert!(
            inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_1.tableoid, i_1.ctid\n"),
            "inherit:2088 child 1:\n{inh_upd}"
        );
        assert!(
            inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_2.tableoid, i_2.ctid"),
            "inherit:2088 child 2:\n{inh_upd}"
        );
        assert!(inh_upd.contains("Output: (i_1.f1), ((i_1.f2 || '-'::text))"), "inherit:2088 SubPlan 1:\n{inh_upd}");

        // join:2561: outer-join identity 3 yields ((t1 LJ t2) LJ t3) LJ t4 with Filter: (f1 > 1) on t2.
        let join_plan = render(
            "SELECT * FROM int4_tbl t1 LEFT JOIN (int4_tbl t2 LEFT JOIN int4_tbl t3 ON t2.f1 > 0) ON t2.f1 > 1 LEFT JOIN int4_tbl t4 ON t2.f1 > 2 AND t3.f1 > 3 WHERE t1.f1 = COALESCE(t2.f1, 1)",
            false,
            false,
            vec![],
            &|_| {},
        );
        let p_t1 = join_plan.find("Seq Scan on int4_tbl t1").expect("t1");
        let p_t2 = join_plan.find("Seq Scan on int4_tbl t2").expect("t2");
        let p_t3 = join_plan.find("Seq Scan on int4_tbl t3").expect("t3");
        let p_t4 = join_plan.find("Seq Scan on int4_tbl t4").expect("t4");
        assert!(p_t1 < p_t2 && p_t2 < p_t3 && p_t3 < p_t4, "join:2561 order:\n{join_plan}");
        assert!(join_plan.contains("Join Filter: (t2.f1 > 0)"), "join:2561:\n{join_plan}");
        assert!(join_plan.contains("Filter: (f1 > 1)"), "join:2561:\n{join_plan}");

        // partition_prune:4746,4765: parameter $2 stays in each partition scan's Output:.
        let part_upd = render(
            "UPDATE part_abc SET b = $2 WHERE a = $1 AND b <> 'a' RETURNING *",
            true,
            false,
            vec![TypeId::INT4, TypeId::TEXT],
            &|_| {},
        );
        assert!(part_upd.contains("Output: $2, part_abc_1.tableoid, part_abc_1.ctid"), "part_upd 1:\n{part_upd}");
        assert!(part_upd.contains("Output: $2, part_abc_2.tableoid, part_abc_2.ctid"), "part_upd 2:\n{part_upd}");
    }

    #[test]
    fn wave12_12e_drops_junk_includes_project_set() {
        use crate::plan::{OutCol, ProjectSetNode};
        let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let scan = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: tref("tenk1", "tenk1"),
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true, true],
                sample: None,
                tid: None,
            }),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        );
        let mut ps = PlanNode::new(
            NodeKind::ProjectSet(Box::new(ProjectSetNode { input: scan, exprs: vec![two.clone(), tenthous.clone()] })),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        );
        ps.vars = vec![two.clone(), tenthous];
        let mut top = PlanNode::new(
            NodeKind::Project(Box::new(ProjectNode::new(ps, vec![BoundExpr::input_ref(0, TypeId::INT4)]))),
            vec![OutCol { name: "two".into(), ty: TypeId::INT4 }],
        );
        top.vars = vec![two];
        assert!(drops_junk(&top), "Project dropping resjunk off ProjectSet must be recognized by drops_junk");
    }

    #[test]
    fn wave12_12e_show_gather_merge_sort_result_inserts_result_and_orders_output() {
        use crate::plan::{GatherNode, OutCol, ProjectSetNode, SortKeySpec, SortNode};
        let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let cols = vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }];
        let mut scan = PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: tref("tenk1", "tenk1"),
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true, true],
                sample: None,
                tid: None,
            }),
            cols.clone(),
        );
        scan.vars = vec![two.clone(), tenthous.clone()];
        let sort_key = SortKeySpec { expr: tenthous.clone(), descending: false, nulls_first: false, collation: 0, using_op: None };
        let mut sort = PlanNode::new(
            NodeKind::Sort(Box::new(SortNode { input: scan, keys: vec![sort_key.clone()], limit: None, presorted: 0 })),
            cols.clone(),
        );
        sort.vars = vec![two.clone(), tenthous.clone()];
        let mut gather = PlanNode::new(
            NodeKind::Gather(Box::new(GatherNode {
                input: sort,
                workers: 4,
                single_copy: false,
                merge: vec![sort_key],
                hidden: false,
                serial: Vec::new(),
                append_aware: false,
            })),
            cols.clone(),
        );
        gather.vars = vec![two.clone(), tenthous.clone()];
        let mut ps = PlanNode::new(
            NodeKind::ProjectSet(Box::new(ProjectSetNode { input: gather, exprs: vec![two.clone(), tenthous.clone()] })),
            cols,
        );
        ps.vars = vec![two, tenthous];
        show_gather_merge_sort_result(&mut ps);
        let NodeKind::ProjectSet(ps_n) = &ps.kind else { panic!("expected ProjectSet") };
        let NodeKind::Gather(g_n) = &ps_n.input.kind else { panic!("expected Gather") };
        assert!(matches!(&g_n.input.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result)), "expected Result between Gather Merge and Sort");
    }

    #[test]
    fn wave12_12e_dml_join_output_orders_non_target_rowids_and_keeps_child_keys() {
        use crate::plan::OutCol;
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions { for_explain: true, verbose: true, ..Default::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let foo1_f2 = BoundExpr::column(0, 1, 2, TypeId::TEXT);
        let foo1_oid = BoundExpr::column(0, 1, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
        let foo1_ctid = BoundExpr::column(0, 1, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let joinme_f2j = BoundExpr::column(0, 2, 1, TypeId::TEXT);
        let joinme_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let eq_op = pgarbor_sql::ir::OpRef {
            op: 98,
            proc: 67,
            name: "=".into(),
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
            strict: true,
            collation: 100,
        };
        let mut s_j = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table: tref("joinme", "joinme_1"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true], sample: None, tid: None }),
            vec![OutCol { name: "f2j".into(), ty: TypeId::TEXT }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        s_j.vars = vec![joinme_f2j.clone(), joinme_ctid.clone()];
        let mut s_f = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table: tref("foo", "foo_1"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true], sample: None, tid: None }),
            vec![OutCol { name: "f2".into(), ty: TypeId::TEXT }, OutCol { name: "tableoid".into(), ty: TypeId::OID }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        s_f.vars = vec![foo1_f2.clone(), foo1_oid.clone(), foo1_ctid.clone()];
        let mut hj = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                join_type: JoinType::Inner,
                inner_unique: false,
                outer: s_j,
                inner: s_f,
                outer_keys: vec![joinme_f2j.clone()],
                inner_keys: vec![foo1_f2.clone()],
                eq_ops: vec![eq_op],
                qual: None,
                parallel: false,
            })),
            vec![
                OutCol { name: "f2j".into(), ty: TypeId::TEXT },
                OutCol { name: "ctid".into(), ty: TypeId::TID },
                OutCol { name: "f2".into(), ty: TypeId::TEXT },
                OutCol { name: "tableoid".into(), ty: TypeId::OID },
                OutCol { name: "ctid".into(), ty: TypeId::TID },
            ],
        );
        hj.vars = vec![joinme_f2j.clone(), joinme_ctid.clone(), foo1_f2.clone(), foo1_oid.clone(), foo1_ctid.clone()];
        let cols = dml_child_cols(&st, &hj, &[foo1_f2, foo1_oid, foo1_ctid, joinme_ctid], Some(1));
        assert!(cols.contains(&joinme_f2j), "dml_child_cols must keep child HashJoin's own Hash Cond key: {cols:?}");
    }

    #[test]
    fn wave10_10f_explain_shapes() {
        let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        for ddl in [
            "create table base_tbl (id int primary key, data text, deleted boolean)",
            "create table matest0 (id int primary key, name text)",
            "create table matest1 (id int primary key) inherits (matest0)",
            "create table matest2 (id int primary key) inherits (matest0)",
            "create index matest0i on matest0 ((1 - id))",
            "create index matest1i on matest1 ((1 - id))",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }
        // inherit:1667 (Sort -> Result -> Append with single parens on Result)
        let sort_app = render_explain(&env, "select * from matest0 order by 1 - id", true, |o| {
            o.enable_indexscan = false;
        });
        assert!(sort_app.contains("Output: matest0.id, matest0.name, ((1 - matest0.id))"), "sort_app:\n{sort_app}");
        assert!(sort_app.contains("->  Result\n        Output: matest0.id, matest0.name, (1 - matest0.id)"), "sort_app:\n{sort_app}");

        // inherit:1722 (Merge Append resjunk sort expr on child scans and Sort)
        let merge_app = render_explain(&env, "select * from matest0 order by 1 - id", true, |o| {
            o.enable_seqscan = false;
            o.parallel.append = false;
        });
        assert!(merge_app.contains("Output: matest0_1.id, matest0_1.name, (1 - matest0_1.id)"), "merge_app:\n{merge_app}");
        assert!(merge_app.contains("Output: matest0_2.id, matest0_2.name, (1 - matest0_2.id)"), "merge_app:\n{merge_app}");
        assert!(merge_app.contains("Output: matest0_3.id, matest0_3.name, ((1 - matest0_3.id))"), "merge_app:\n{merge_app}");
        assert!(merge_app.contains("Output: matest0_3.id, matest0_3.name, (1 - matest0_3.id)"), "merge_app:\n{merge_app}");

        // updatable_views:3280/3327 style inherited UPDATE output
        let upd_const = render_explain(&env, "update matest0 set name = 'x' where id = 1", true, |_| {});
        assert!(upd_const.contains("Output: 'x'::text, matest0.tableoid, matest0.ctid"), "upd_const:\n{upd_const}");
        assert!(upd_const.contains("Output: matest0_1.tableoid, matest0_1.ctid"), "upd_const:\n{upd_const}");
        assert!(upd_const.contains("Output: matest0_2.tableoid, matest0_2.ctid"), "upd_const:\n{upd_const}");

        // inherit:1793: Result -> Merge Append without appending parent (1 - t2.id) to t2.
        let ma1793_leaf = render_explain(
            &env,
            "select 1 - id as c from (select id from matest1 t1 union all select id * 2 from matest1 t2) ss order by c",
            true,
            |_| {},
        );
        let expected_1793 = [
            "Result",
            "  Output: ((1 - t1.id))",
            "  ->  Merge Append",
            "        Sort Key: ((1 - t1.id))",
            "        ->  Index Scan using matest1i on public.matest1 t1",
            "              Output: t1.id, (1 - t1.id)",
            "        ->  Sort",
            "              Output: ((t2.id * 2)), ((1 - (t2.id * 2)))",
            "              Sort Key: ((1 - (t2.id * 2)))",
            "              ->  Seq Scan on public.matest1 t2",
            "                    Output: (t2.id * 2), (1 - (t2.id * 2))",
        ]
        .join("\n");
        assert_eq!(ma1793_leaf, expected_1793, "inherit:1793 leaf:\n{ma1793_leaf}");
        assert!(!upd_const.contains("ROW("), "upd_const:\n{upd_const}");
    }

    #[test]
    fn wave11_11d_explain_shapes() {
        let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        for ddl in [
            "create table int8_tbl (q1 int8, q2 int8)",
            "create table gstest5 (id integer primary key, v integer)",
            "create table pagg_tab1 (x int, y int) partition by range (x)",
            "create table pagg_tab1_p1 partition of pagg_tab1 for values from (0) to (10)",
            "create table pagg_tab1_p2 partition of pagg_tab1 for values from (10) to (20)",
            "create table m (k int, v text)",
            "create table a_star (class char, a int, aa int)",
            "create table b_star (b text) inherits (a_star)",
        ] {
            let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
            let bctx = pgarbor_sql::BindContext {
                env: &env,
                session: pgarbor_sql::BindSession { database: "postgres".to_string() },
                io_config: pgarbor_types::IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
            let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
                pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
                pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
                _ => Ok(()),
            })
            .expect("ddl");
            env = next;
        }

        // groupingsets:599 & 632 (resjunk SubPlan group key + SubPlan arg column)
        let gs599 = render_explain(
            &env,
            "select grouping(ss.x) from int8_tbl i1 cross join lateral (select (select i1.q1) as x) ss group by ss.x",
            true,
            |o| o.enable_hashagg = false,
        );
        assert!(gs599.contains("Output: GROUPING((SubPlan 1)), ((SubPlan 2))"), "gs599:\n{gs599}");
        assert!(gs599.contains("Group Key: ((SubPlan 2))"), "gs599:\n{gs599}");
        assert!(gs599.contains("Output: ((SubPlan 2)), i1.q1"), "gs599:\n{gs599}");
        assert!(gs599.contains("Output: (SubPlan 2), i1.q1"), "gs599:\n{gs599}");

        let gs632 = render_explain(
            &env,
            "select (select grouping(ss.x)) from int8_tbl i1 cross join lateral (select (select i1.q1) as x) ss group by ss.x",
            true,
            |o| o.enable_hashagg = false,
        );
        assert!(gs632.contains("Output: (SubPlan 2), ((SubPlan 3))"), "gs632:\n{gs632}");
        assert!(gs632.contains("Group Key: ((SubPlan 3))"), "gs632:\n{gs632}");

        // groupingsets:2363 (GroupAggregate instead of HashAggregate)
        let gs2363 = render_explain(
            &env,
            "select (select grouping(v1)) from (values ((select 1))) v(v1) group by v1",
            false,
            |_| {},
        );
        assert!(gs2363.starts_with("GroupAggregate\n"), "gs2363:\n{gs2363}");
        assert!(!gs2363.contains("Group Key:"), "gs2363:\n{gs2363}");

        // groupingsets:2396 (GROUPING(SubPlan 1) and GROUPING(SubPlan 2) stay distinct)
        let gs2396 = render_explain(
            &env,
            "select grouping((select t1.v from gstest5 t2 where id = t1.id)), \
             (select t1.v from gstest5 t2 where id = t1.id) as s \
             from gstest5 t1 group by grouping sets(v, s) \
             order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0 \
             then (select t1.v from gstest5 t2 where id = t1.id) else null end nulls first",
            true,
            |_| {},
        );
        assert!(gs2396.contains("GROUPING((SubPlan 1))"), "gs2396:\n{gs2396}");
        assert!(gs2396.contains("GROUPING((SubPlan 2))"), "gs2396:\n{gs2396}");
        assert!(gs2396.contains("Hash Key: (SubPlan 3)"), "gs2396:\n{gs2396}");

        // partition_aggregate:490 (live partitioned whole-row cast vs pruned dummy Result)
        let pagg_live = render_explain(&env, "select count(t1) from pagg_tab1 t1", true, |_| {});
        assert!(pagg_live.contains("count(((t1.*)::pagg_tab1))"), "pagg_live:\n{pagg_live}");
        let pagg_pruned = render_explain(&env, "select count(t1) from pagg_tab1 t1 where t1.x = 100", true, |_| {});
        assert!(pagg_pruned.contains("Output: count(t1.*)"), "pagg_pruned:\n{pagg_pruned}");
        assert!(!pagg_pruned.contains("::pagg_tab1"), "pagg_pruned:\n{pagg_pruned}");

        // with:3241 (non-table MERGE source keeps o.k, o.v, o.*)
        let w3241 = render_explain(
            &env,
            "with cte_basic as materialized (select 1 a, 'cte_basic val' b) \
             merge into m using (select 0 k, 'merge source SubPlan' v offset 0) o on m.k = o.k \
             when matched then update set v = (select b || ' merge update' from cte_basic where a = m.k limit 1) \
             when not matched then insert values (o.k, o.v)",
            true,
            |_| {},
        );
        assert!(w3241.contains("Output: m.ctid, o.k, o.v, o.*"), "w3241:\n{w3241}");
        assert!(w3241.contains("Output: o.k, o.v, o.*"), "w3241:\n{w3241}");

        // with:3334 (CTE MERGE source keeps merge_source_cte.*)
        let w3334 = render_explain(
            &env,
            "with merge_source_cte as materialized (select 15 a, 'merge_source_cte val' b) \
             merge into m using (select * from merge_source_cte) o on m.k = o.a \
             when matched then update set v = (select b || merge_source_cte.*::text || ' merge update' from merge_source_cte where a = 15) \
             when not matched then insert values (o.a, o.b || (select merge_source_cte.*::text || ' merge insert' from merge_source_cte))",
            true,
            |_| {},
        );
        assert!(w3334.contains("Output: m.ctid, merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");
        assert!(w3334.contains("Output: merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");

        // with:3622 (DELETE ... USING wcte carries wcte.* and inheritance child column order)
        let w3622 = render_explain(
            &env,
            "with wcte as (insert into int8_tbl values (42, 47) returning q2) \
             delete from a_star using wcte where aa = q2",
            true,
            |_| {},
        );
        assert!(w3622.contains("Output: wcte.*, a_star.tableoid, a_star.ctid"), "w3622:\n{w3622}");
        assert!(w3622.contains("Output: a_star_1.aa, a_star_1.tableoid, a_star_1.ctid"), "w3622:\n{w3622}");
        assert!(w3622.contains("Output: wcte.*, wcte.q2"), "w3622:\n{w3622}");
    }

    #[test]
    fn wave14_14b_dml_child_cols_places_hash_key_before_non_target_tableoid() {
        use crate::plan::OutCol;
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions { for_explain: true, verbose: true, ..Default::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let tref = |name: &str, alias: &str| TableRef {
            check_as: None, select_cols: Vec::new(), select_acl: None, oid: 100, schema: "pg_temp".into(),
            name: name.into(), alias: alias.into(), ncols: 4, col_types: vec![TypeId::INT4, TypeId::TEXT, TypeId::INT4, TypeId::INT8],
        };
        let j_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let j_other = BoundExpr::column(0, 2, 2, TypeId::INT4);
        let j_f2j = BoundExpr::column(0, 2, 1, TypeId::TEXT);
        let f2_f1 = BoundExpr::column(0, 3, 1, TypeId::INT4);
        let f2_f3 = BoundExpr::column(0, 3, 3, TypeId::INT4);
        let f2_ctid = BoundExpr::column(0, 3, crate::planner::ROWID_ATTNUM, TypeId::TID);
        let f2_f2 = BoundExpr::column(0, 3, 2, TypeId::TEXT);
        let f2_oid = BoundExpr::column(0, 3, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
        let eq_op = pgarbor_sql::ir::OpRef { op: 98, proc: 67, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 100 };
        let mut s_j = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table: tref("joinme", "joinme"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true, true], sample: None, tid: None }),
            vec![OutCol { name: "f2j".into(), ty: TypeId::TEXT }, OutCol { name: "other".into(), ty: TypeId::INT4 }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        s_j.vars = vec![j_f2j.clone(), j_other.clone(), j_ctid.clone()];
        let mut s_f = PlanNode::new(
            NodeKind::SeqScan(SeqScan { table: tref("foo", "foo_2"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true; 4], sample: None, tid: None }),
            vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "f2".into(), ty: TypeId::TEXT }, OutCol { name: "f3".into(), ty: TypeId::INT4 }, OutCol { name: "tableoid".into(), ty: TypeId::OID }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
        );
        s_f.vars = vec![f2_f1.clone(), f2_f2.clone(), f2_f3.clone(), f2_oid.clone(), f2_ctid.clone()];
        let mut hj = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                join_type: JoinType::Inner,
                inner_unique: false,
                outer: s_j,
                inner: s_f,
                outer_keys: vec![j_f2j.clone()],
                inner_keys: vec![f2_f2.clone()],
                eq_ops: vec![eq_op],
                qual: None,
                parallel: false,
            })),
            Vec::new(),
        );
        hj.vars = vec![j_ctid.clone(), j_other.clone(), j_f2j.clone(), f2_f1.clone(), f2_f3.clone(), f2_ctid.clone(), f2_f2.clone(), f2_oid.clone()];
        let cols = dml_child_cols(
            &st,
            &hj,
            &[j_ctid.clone(), j_other.clone(), j_f2j.clone(), f2_f1.clone(), f2_f3.clone(), f2_ctid.clone(), f2_oid.clone()],
            Some(1),
        );
        assert_eq!(cols, vec![j_ctid, j_other, j_f2j, f2_f1, f2_f3, f2_ctid, f2_f2, f2_oid]);
    }
}

/// `XMLTABLE` or `JSON_TABLE` as a table function, which PostgreSQL plans as a Table Function Scan.
pub(crate) fn table_function_name(f: &FunctionScan) -> Option<&'static str> {
    match f.funcs.as_slice() {
        [FunctionItem { expr: BoundExpr { kind: ExprKind::Xml(x), .. }, .. }] if matches!(x.op, XmlOp::Table { .. }) => Some("xmltable"),
        [FunctionItem { expr: BoundExpr { kind: ExprKind::JsonTable(_), .. }, .. }] => Some("json_table"),
        _ => None,
    }
}
