//! The physical plan: what `pgarbor_plan::plan` returns and `pgarbor_exec` runs. Plain data, fully
//! implemented, frozen (v1). THIS FILE IS THE PLAN/EXEC CONTRACT: the executor codes against it.
//!
//! ## Shape
//! ```text
//! Plan { kind, root: PlanNode, subplans: Vec<SubPlanDef>, ctes: Vec<CteDef>, output: Vec<ColumnDesc>,
//!        param_types, deps }
//! PlanNode { kind: NodeKind, out: Vec<OutCol>, est: Estimate, props: Vec<Prop> }
//! ```
//! Execution model: pull-based (volcano) iterators over **rows = `Vec<Datum>`**. Every node produces
//! rows of exactly `PlanNode::width()` values, described by `out` (name + type per slot).
//!
//! ## Expressions inside a plan
//! After `setrefs::finalize` (the last planner pass) every `BoundExpr` stored in a node is
//! *executable*: it contains `Const`, `Param`, `InputRef(slot)` (slot of the node's INPUT row, see each
//! node's "input row" rule), `OuterRef` (parameters of an enclosing rescan, see below), `FuncCall`,
//! `Op`, `Bool`, `Case`, ..., `SubPlan` and `Grouping{mask_slot: Some}`. It never contains
//! `Column`, `SubLink`, `Aggref`, `WindowFunc` (`pgarbor_sql::ir::expr` module docs, rule 3).
//! While the planner is still building the tree, the same fields hold bind-time expressions
//! (`Column{rt_index, attnum}`); `setrefs` converts them by matching against the child's output
//! expressions (`PlanNode::vars`, kept only until finalization).
//!
//! **Input row of a node**: scans: the node's own produced row; Filter/Sort/Limit/...: the child's row;
//! joins: `outer_row ++ inner_row` (NestedLoop/HashJoin: probe/outer first; MergeJoin: left ++ right;
//! Semi/Anti joins evaluate `qual` over `outer ++ inner` but OUTPUT only the outer row);
//! Project/ProjectSet/Aggregate/WindowAgg: the child's row.
//!
//! ## Parameters of rescans (`OuterRef`)
//! `ExprKind::OuterRef { levels_up: 0, index: i }` inside a node's subtree refers to value `i` of the
//! parameter vector supplied by the nearest enclosing *rescanning parent*:
//! * `NestedLoop::inner_params[i]` (expressions over the OUTER row, evaluated once per outer row,
//!   before (re)starting the inner subtree) — index nested-loop joins;
//! * `SubPlanRef::args[i]` for a correlated sub-plan;
//! * `CteScan`/`RecursiveUnion` have no parameters.
//!
//! `levels_up: n` skips `n` further such boundaries (a sub-plan inside a sub-plan referring two
//! levels out). An *uncorrelated* sub-plan is executed once and its result cached.
//!
//! ## Sub-query boundaries
//! A sub-query in FROM (derived table, expanded view, inlined CTE) is planned recursively and appears in
//! the parent's tree as its own plan nodes. The planner puts a pass-through `Project` on top of it whose
//! expressions are the child's own output expressions and whose `vars` are the parent's `Column{rt_index,
//! attnum}` references; `setrefs` removes projections that turned out to be the identity on their child's
//! row (same width, `InputRef(0..n)`). The executor therefore never sees "subquery scan" nodes.
//!
//! ## Row identity
//! Scans with `with_rowid = true` append one trailing slot: the row's identity (`tid::from_rowid` of the storage
//! key's rowid; amendment plan-ctid-slot). UPDATE/DELETE/SELECT FOR UPDATE rely on it. The columns listed in
//! `system` follow it: `ctid`, `xmin`, `cmin`, `xmax`, `cmax` of the row's version (amendment
//! pgarbor-common-row-versions).
//! Dropped columns appear as `Null` in the table-row part (slot = attnum - 1). `needed[i] == false`
//! tells the scan it may leave slot `i` as `Null` without decoding.
use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, TableSample};
use pgarbor_types::TypeId;

// ---------------------------------------------------------------------------------------------
// Plan, output, properties
// ---------------------------------------------------------------------------------------------

/// What kind of statement the plan implements (decides the command tag and result handling).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// `SELECT`/`VALUES`/`TABLE`: rows returned to the client, tag `SELECT n`.
    Select,
    /// `INSERT`: tag `INSERT 0 n`; rows returned only with RETURNING.
    Insert,
    /// `UPDATE`: tag `UPDATE n`.
    Update,
    /// `DELETE`: tag `DELETE n`.
    Delete,
    /// `MERGE`: tag `MERGE n`.
    Merge,
    /// `CREATE TABLE AS` / `SELECT INTO` / `CREATE MATERIALIZED VIEW ... AS` / `REFRESH MATERIALIZED
    /// VIEW`: the root yields the rows to store; the executor creates/fills the table.
    Populate,
}

/// One result column as reported in RowDescription (ARCHITECTURE §10).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDesc {
    pub name: String,
    pub type_id: TypeId,
    /// OID of the table the column comes from, 0 if not a plain table column.
    pub table_oid: Oid,
    /// Attribute number inside `table_oid`, 0 if not a plain table column.
    pub column_attnum: i16,
}

/// One produced slot of a node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct OutCol {
    pub name: String,
    pub ty: TypeId,
}

/// Planner estimates (not used for correctness; EXPLAIN prints them when `COSTS` is on).
/// PGArbor has no table statistics: row counts come from defaults documented in `cost.rs`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    pub startup_cost: f64,
    pub total_cost: f64,
    pub rows: f64,
    /// Average row width in bytes.
    pub width: u32,
}

impl Default for Estimate {
    fn default() -> Estimate {
        Estimate { startup_cost: 0.0, total_cost: 0.0, rows: 1.0, width: 0 }
    }
}

/// Value of an EXPLAIN property.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum PropValue {
    Text(String),
    List(Vec<String>),
    Int(i64),
    /// A number already written with its digits, such as a time in milliseconds.
    Number(String),
    Bool(bool),
    /// Properties under a name of their own, in the formats that nest.
    Group(Vec<Prop>),
}

/// One EXPLAIN property line of a node (`Filter: (a = 1)`, `Index Cond: (a = 1)`, `Sort Key: b, a DESC`,
/// `Group Key: b`, `Hash Cond: (t.a = u.a)`). Filled by `explain::annotate_plan` BEFORE `setrefs`
/// (while expressions can still be rendered with bind-time names).
/// Which part of an aggregation a node does (PG `AggSplit`).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AggSplit {
    #[default]
    Simple,
    /// Runs in each participant of a `Gather`, or on each partition of an `Append`, and hands on its transition states.
    Partial,
    /// Combines the transition states of the `Partial` node below.
    Final,
}

/// Runs its input in parallel threads (PG `Gather`, and `Gather Merge` with `merge` keys). The scans that
/// [`PlanNode::driving_scans`] finds hand each of their rows to one participant; all else runs in each.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct GatherNode {
    pub input: PlanNode,
    /// Workers planned.
    pub workers: u32,
    /// One worker runs the whole input and the leader takes no part (`debug_parallel_query`).
    pub single_copy: bool,
    /// The input of each participant is sorted by these keys, and the output keeps that order.
    pub merge: Vec<SortKeySpec>,
    /// `debug_parallel_query = regress`: EXPLAIN leaves the node out.
    pub hidden: bool,
    /// Places among the input's [`PlanNode::driving_scans`] of the members of a parallel Append that have no partial
    /// path (`parallel_workers = 0`): EXPLAIN does not call them parallel.
    pub serial: Vec<usize>,
    /// Whether an Append below is a parallel one (`enable_parallel_append`).
    pub append_aware: bool,
}

impl PlanNode {
    /// A node that has all of this one but what it does.
    pub(crate) fn clone_without_children(&self, kind: NodeKind) -> PlanNode {
        PlanNode { kind, out: self.out.clone(), est: self.est, props: self.props.clone(), hints: self.hints.clone(), vars: self.vars.clone(), ordering: self.ordering.clone(), level: self.level }
    }

    /// The scans whose rows the participants of a `Gather` above this node share out among them: those on
    /// the outer side all the way down.
    pub fn driving_scans<'a>(&'a self, found: &mut Vec<&'a PlanNode>) {
        match &self.kind {
            NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => found.push(self),
            NodeKind::HashJoin(n) => {
                n.outer.driving_scans(found);
                if n.parallel {
                    n.inner.driving_scans(found);
                }
            }
            NodeKind::NestedLoop(n) => n.outer.driving_scans(found),
            NodeKind::MergeJoin(n) => n.left.driving_scans(found),
            NodeKind::Append(_) => self.children().into_iter().for_each(|c| c.driving_scans(found)),
            NodeKind::Project(_)
            | NodeKind::Filter(_)
            | NodeKind::Sort(_)
            | NodeKind::Aggregate(_)
            | NodeKind::Distinct(_)
            | NodeKind::Limit(_) => {
                self.children().into_iter().for_each(|c| c.driving_scans(found));
            }
            _ => {}
        }
    }
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Prop {
    pub key: String,
    pub value: PropValue,
}

/// One view a statement reads: who needs `SELECT` on which of its columns.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewAccess {
    pub view: Oid,
    /// Referenced attnums (empty: any one column will do).
    pub select_cols: Vec<i16>,
    pub check_as: Option<Oid>,
}

/// A complete plan.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub kind: PlanKind,
    pub root: PlanNode,
    /// Sub-plans referenced by `ExprKind::SubPlan(SubPlanRef { plan_id, .. })` (index = `plan_id`).
    pub subplans: Vec<SubPlanDef>,
    /// Common table expressions referenced by `CteScan { cte_id }` (index = `cte_id`) or executed
    /// eagerly (data-modifying CTEs).
    pub ctes: Vec<CteDef>,
    /// Result columns (empty for DML without RETURNING). For `Populate` plans: the columns of the
    /// table to create.
    pub output: Vec<ColumnDesc>,
    /// Parameter types `$1..$n` (final), same as `BindOutput::param_types`.
    pub param_types: Vec<TypeId>,
    /// `SELECT` checks on the views the statement reads, made before the plan runs.
    pub view_access: Vec<ViewAccess>,
    /// A function put into the plan reads a table with row-level security, so the plan is good only for the
    /// role it was made for (PG `PlannedStmt::dependsOnRole`).
    pub depends_on_role: bool,
    /// Objects the plan depends on (for `invalidation::plan_is_stale`).
    pub deps: PlanDeps,
    /// Privileges that no scan checks: `SELECT` on relations the query names in a part the plan dropped, and
    /// `UPDATE` on relations whose rows it locks.
    pub unscanned: Vec<pgarbor_sql::ir::RulePrivilege>,
    /// Partitioned tables the plan reads partitions of. They are locked before it runs: DETACH PARTITION
    /// CONCURRENTLY waits for their readers (amendment pgarbor-plan-partitioned-tables).
    pub partitioned: Vec<Oid>,
    /// Catalog snapshot version the plan was made against.
    pub catalog_version: CatalogVersion,
}

// ---------------------------------------------------------------------------------------------
// Nodes
// ---------------------------------------------------------------------------------------------

/// A plan tree node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PlanNode {
    pub kind: NodeKind,
    /// Produced slots; `out.len()` is the row width.
    pub out: Vec<OutCol>,
    pub est: Estimate,
    /// EXPLAIN properties (empty unless the plan was made for EXPLAIN).
    pub props: Vec<Prop>,
    /// Planner scratch: bind-time expression that produces each output slot (parallel to `out`).
    /// Used by `setrefs` to translate the parent's expressions; empty after finalization.
    pub vars: Vec<BoundExpr>,
    /// Planner scratch: ordering the node's output is known to have (bind-time key expressions); lets
    /// the planner skip redundant sorts. Empty after finalization.
    pub ordering: Vec<SortKeySpec>,
    /// Planner scratch: query level naming bind-time columns (`PlannerState::range_names[level]`);
    /// needed by `explain::annotate_plan`, reset to 0 by `setrefs`.
    pub level: u32,
    pub hints: crate::parallel::PlanHints,
}

impl PlanNode {
    /// Node with no properties/vars and default estimate.
    pub fn new(kind: NodeKind, out: Vec<OutCol>) -> PlanNode {
        PlanNode { kind, out, est: Estimate::default(), props: Vec::new(), hints: Default::default(), vars: Vec::new(), ordering: Vec::new(), level: 0 }
    }
    /// The query level whose range table names the columns in `vars`.
    pub fn vars_level(&self) -> u32 {
        match &self.kind {
            NodeKind::Project(p) => p.scan.as_ref().map_or(self.level, |scan| scan.level),
            _ => self.level,
        }
    }
    /// Number of produced slots.
    pub fn width(&self) -> usize {
        self.out.len()
    }
    /// Output slot types.
    pub fn out_types(&self) -> Vec<TypeId> {
        self.out.iter().map(|c| c.ty).collect()
    }
    /// Direct children in execution order (outer/probe/left first). Sub-plans and CTEs are NOT
    /// children (they are reached through `Plan::subplans` / `Plan::ctes`).
    /// PG `ExecSupportsBackwardScan`: a `DECLARE` without `[NO] SCROLL` is scrollable only then.
    pub fn supports_backward_scan(&self) -> bool {
        let children = self.children();
        match &self.kind {
            // A sample scan cannot go back.
            NodeKind::SeqScan(scan) => scan.sample.is_none(),
            NodeKind::IndexScan(s) => s.method.as_ref().is_none_or(|m| m.backward),
            NodeKind::VirtualScan(scan) => scan.sample.is_none(),
            NodeKind::ForeignScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::TransitionScan(_)
            | NodeKind::Materialize(_) => true,
            NodeKind::Sort(sort) => sort.presorted == 0,
            NodeKind::Append(append) if !append.merge.is_empty() => false,
            // PostgreSQL's scan of JSON_TABLE and XMLTABLE (`TableFuncScan`) cannot go back.
            NodeKind::FunctionScan(scan) => !scan.funcs.iter().any(|f| match &f.expr.kind {
                ExprKind::JsonTable(_) => true,
                ExprKind::Xml(xml) => matches!(xml.op, pgarbor_sql::ir::XmlOp::Table { .. }),
                _ => false,
            }),
            // These pass the question to their input; a `Result` without one cannot go back.
            NodeKind::Result(_)
            | NodeKind::Filter(_)
            | NodeKind::Project(_)
            | NodeKind::BindCtes(_)
            | NodeKind::Limit(_)
            | NodeKind::Append(_) => {
                !children.is_empty() && children.iter().all(|c| c.supports_backward_scan())
            }
            _ => false,
        }
    }

    pub fn children(&self) -> Vec<&PlanNode> {
        match &self.kind {
            NodeKind::Result(_)
            | NodeKind::SeqScan(_)
            | NodeKind::IndexScan(_)
            | NodeKind::BitmapIndexScan(_)
            | NodeKind::VirtualScan(_)
            | NodeKind::ForeignScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::FunctionScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::TransitionScan(_) => Vec::new(),
            NodeKind::BitmapHeapScan(n) => vec![&n.source],
            NodeKind::BitmapAnd(inputs) | NodeKind::BitmapOr(inputs) => inputs.iter().collect(),
            NodeKind::Filter(n) => vec![&n.input],
            NodeKind::Project(n) => vec![&n.input],
            NodeKind::ProjectSet(n) => vec![&n.input],
            NodeKind::NestedLoop(n) => vec![&n.outer, &n.inner],
            NodeKind::HashJoin(n) => vec![&n.outer, &n.inner],
            NodeKind::MergeJoin(n) => vec![&n.left, &n.right],
            NodeKind::Aggregate(n) => vec![&n.input],
            NodeKind::WindowAgg(n) => vec![&n.input],
            NodeKind::Sort(n) => vec![&n.input],
            NodeKind::Limit(n) => vec![&n.input],
            NodeKind::Distinct(n) => vec![&n.input],
            NodeKind::SetOp(n) => vec![&n.left, &n.right],
            NodeKind::Append(n) => n.children.iter().collect(),
            NodeKind::Materialize(n) => vec![&n.input],
            NodeKind::Gather(n) => vec![&n.input],
            NodeKind::Memoize(n) => vec![&n.input],
            NodeKind::LockRows(n) => vec![&n.input],
            NodeKind::BindCtes(n) => vec![&n.input],
            NodeKind::ModifyTable(n) => vec![&n.input],
        }
    }
    /// Mutable children (same order as [`PlanNode::children`]).
    pub fn children_mut(&mut self) -> Vec<&mut PlanNode> {
        match &mut self.kind {
            NodeKind::Result(_)
            | NodeKind::SeqScan(_)
            | NodeKind::IndexScan(_)
            | NodeKind::BitmapIndexScan(_)
            | NodeKind::VirtualScan(_)
            | NodeKind::ForeignScan(_)
            | NodeKind::ValuesScan(_)
            | NodeKind::FunctionScan(_)
            | NodeKind::CteScan(_)
            | NodeKind::WorkTableScan(_)
            | NodeKind::TransitionScan(_) => Vec::new(),
            NodeKind::BitmapHeapScan(n) => vec![&mut n.source],
            NodeKind::BitmapAnd(inputs) | NodeKind::BitmapOr(inputs) => inputs.iter_mut().collect(),
            NodeKind::Filter(n) => vec![&mut n.input],
            NodeKind::Project(n) => vec![&mut n.input],
            NodeKind::ProjectSet(n) => vec![&mut n.input],
            NodeKind::NestedLoop(n) => vec![&mut n.outer, &mut n.inner],
            NodeKind::HashJoin(n) => vec![&mut n.outer, &mut n.inner],
            NodeKind::MergeJoin(n) => vec![&mut n.left, &mut n.right],
            NodeKind::Aggregate(n) => vec![&mut n.input],
            NodeKind::WindowAgg(n) => vec![&mut n.input],
            NodeKind::Sort(n) => vec![&mut n.input],
            NodeKind::Limit(n) => vec![&mut n.input],
            NodeKind::Distinct(n) => vec![&mut n.input],
            NodeKind::SetOp(n) => vec![&mut n.left, &mut n.right],
            NodeKind::Append(n) => n.children.iter_mut().collect(),
            NodeKind::Materialize(n) => vec![&mut n.input],
            NodeKind::Gather(n) => vec![&mut n.input],
            NodeKind::Memoize(n) => vec![&mut n.input],
            NodeKind::LockRows(n) => vec![&mut n.input],
            NodeKind::BindCtes(n) => vec![&mut n.input],
            NodeKind::ModifyTable(n) => vec![&mut n.input],
        }
    }
    /// [`PlanNode::children_mut`], each with the number of nested loops whose inner side holds it when
    /// `loops` of them hold this node. That is the `levels_up` of an `OuterRef` that must skip them all.
    pub(crate) fn children_mut_in_loops(&mut self, loops: u32) -> impl Iterator<Item = (&mut PlanNode, u32)> {
        let is_loop = matches!(self.kind, NodeKind::NestedLoop(_));
        let deeper = move |i: usize| loops + u32::from(is_loop && i == 1);
        self.children_mut().into_iter().enumerate().map(move |(i, child)| (child, deeper(i)))
    }
}

/// Node variants (module docs for the row layout of each).
// CONTRACT
#[allow(clippy::large_enum_variant, reason = "Public CONTRACT enum NodeKind shared across workspace crates; boxing variants is a cross-crate breaking change.")]
#[derive(Clone, Debug, PartialEq)]
pub enum NodeKind {
    /// One row of constant-ish expressions, no input (`SELECT 1`, `INSERT ... VALUES` single row
    /// source, one-time false filter).
    Result(ResultNode),
    SeqScan(SeqScan),
    IndexScan(IndexScan),
    /// Rows of a table named by the bitmap its child produces (`BitmapIndexScan`, `BitmapAnd` or `BitmapOr`).
    BitmapHeapScan(Box<BitmapHeapScan>),
    /// Child of `BitmapHeapScan` / `BitmapAnd` / `BitmapOr` only: a bitmap of rowids (see [`BitmapIndexScan`]).
    BitmapIndexScan(BitmapIndexScan),
    /// Union of the bitmaps of its children.
    BitmapOr(Vec<PlanNode>),
    /// Rows in all of the bitmaps of its children. A child is not run once no row is left.
    BitmapAnd(Vec<PlanNode>),
    /// Virtual `pg_catalog`/`information_schema` relation (`pgarbor_catalog::vrel::scan`).
    VirtualScan(VirtualScan),
    ValuesScan(ValuesScan),
    FunctionScan(FunctionScan),
    /// Reads a CTE's materialized result (`Plan::ctes[cte_id]`).
    CteScan(CteScan),
    /// Reads the working table of the enclosing `CteDef::Recursive` (previous iteration's rows).
    WorkTableScan(WorkTableScan),
    /// Reads a transition table of the running trigger function.
    TransitionScan(TransitionScan),
    Filter(Box<FilterNode>),
    Project(Box<ProjectNode>),
    /// Projection with set-returning functions (`SELECT generate_series(1,3), a`).
    ProjectSet(Box<ProjectSetNode>),
    NestedLoop(Box<NestedLoopNode>),
    HashJoin(Box<HashJoinNode>),
    MergeJoin(Box<MergeJoinNode>),
    Aggregate(Box<AggregateNode>),
    WindowAgg(Box<WindowAggNode>),
    Sort(Box<SortNode>),
    Limit(Box<LimitNode>),
    /// DISTINCT / DISTINCT ON (PG `Unique`/HashAggregate-as-distinct).
    Distinct(Box<DistinctNode>),
    /// INTERSECT / EXCEPT (UNION is `Append` + `Distinct`).
    SetOp(Box<SetOpNode>),
    Append(AppendNode),
    /// Buffers its input so it can be rescanned (inner side of a nested loop).
    Materialize(Box<MaterializeNode>),
    /// The inner side of a nested loop with a cache in front of it.
    Memoize(Box<MemoizeNode>),
    /// `SELECT ... FOR UPDATE/SHARE`.
    LockRows(Box<LockRowsNode>),
    /// Gives the WITH queries of a level the outer columns they read.
    BindCtes(Box<BindCtesNode>),
    ModifyTable(Box<ModifyTableNode>),
    Gather(Box<GatherNode>),
    ForeignScan(Box<ForeignScan>),
}

/// The scan of a foreign table, which the handler of its wrapper carries out. Output row as `SeqScan`.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignScan {
    pub table: TableRef,
    /// The output has a row identity slot before the system columns, as a scan for a row lock does.
    pub with_rowid: bool,
    pub system: Vec<i16>,
    /// The quals computed here.
    pub filter: Option<BoundExpr>,
    /// The lines the wrapper adds to EXPLAIN.
    pub explain: Vec<(&'static str, String)>,
    /// The line EXPLAIN adds with costs: the size of the file.
    pub file_size: Option<i64>,
}

/// Reference to a base table used by scan and DML nodes.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TableRef {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    /// Alias in the query (`FROM t x` -> `x`), equal to `name` when none.
    pub alias: String,
    /// Number of attribute slots INCLUDING dropped columns.
    pub ncols: u32,
    /// Column types by attnum-1 (dropped: `TypeId::of(0)`).
    pub col_types: Vec<TypeId>,
    /// The role whose privileges the scan or write checks instead of the current user's (rule actions).
    pub check_as: Option<Oid>,
    /// Attnums the statement reads, for the column privileges of built-in catalogs.
    pub select_cols: Vec<i16>,
    /// The relation whose ACL the scan checks `SELECT` on, for `select_cols` (empty: any one column
    /// will do). `None`: the statement does not read the relation. An inheritance child names its
    /// parent here.
    pub select_acl: Option<pgarbor_common::Oid>,
}

/// `Result`: evaluates `exprs` once (over no input row; `OuterRef`/`Param` allowed). If
/// `one_time_filter` is `Some` and evaluates to anything but TRUE, produces no rows.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ResultNode {
    pub exprs: Vec<BoundExpr>,
    pub one_time_filter: Option<BoundExpr>,
    /// Relations whose scans this node replaces: never opened, but their `SELECT` privileges are
    /// still checked (PG `ExecCheckPermissions` covers the whole range table).
    pub unscanned: Vec<UnscannedRelation>,
}

/// What the privilege check of a removed scan needs.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct UnscannedRelation {
    pub table: TableRef,
    pub is_virtual: bool,
}

/// Sequential scan. Output row: table row (`ncols` slots) [+ rowid]. `filter` is evaluated over the
/// produced row; rows where it is not TRUE are dropped.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SeqScan {
    pub table: TableRef,
    pub filter: Option<BoundExpr>,
    pub with_rowid: bool,
    /// System columns appended after that slot, by `attnum` (module docs).
    pub system: Vec<i16>,
    /// Per attnum-1: the column is read by some ancestor expression (others may stay Null).
    /// Computed by `narrow` (amendment pgarbor-plan-narrow-rows).
    pub needed: Vec<bool>,
    /// `TABLESAMPLE`: the rows are sampled before `filter` is applied.
    pub sample: Option<Box<TableSample>>,
    /// The rows are looked up by ctid. `filter` has the other quals only.
    pub tid: Option<Box<TidSearch>>,
}

/// `Tid Scan`, or `Tid Range Scan` when the tests are ends of a range.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TidSearch {
    /// `TID Cond` over the produced row: one of them holds, or all of them for a range.
    pub conds: Vec<BoundExpr>,
    /// What each of `conds` compares ctid with.
    pub tests: Vec<TidTest>,
}

/// Values are evaluated once per scan start; NULL matches nothing.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum TidTest {
    /// `ctid = value`.
    Equal(BoundExpr),
    /// `ctid = ANY (array)`.
    AnyOf(BoundExpr),
    /// `CURRENT OF cursor`.
    Current,
    /// `ctid < value` and the like: the range ends at `value`, which belongs to it if `inclusive`.
    End { upper: bool, inclusive: bool, value: BoundExpr },
}

impl TidSearch {
    pub fn is_range(&self) -> bool {
        self.tests.iter().all(|t| matches!(t, TidTest::End { .. }))
    }
    /// The conditions as one.
    pub fn cond(&self) -> BoundExpr {
        if self.is_range() { BoundExpr::and_all(self.conds.clone()) } else { BoundExpr::or_all(self.conds.clone()) }
    }
    pub fn values(&self) -> impl Iterator<Item = &BoundExpr> {
        self.tests.iter().filter_map(|t| match t {
            TidTest::Equal(v) | TidTest::AnyOf(v) | TidTest::End { value: v, .. } => Some(v),
            TidTest::Current => None,
        })
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut BoundExpr> {
        self.tests.iter_mut().filter_map(|t| match t {
            TidTest::Equal(v) | TidTest::AnyOf(v) | TidTest::End { value: v, .. } => Some(v),
            TidTest::Current => None,
        })
    }
}

#[path = "plan_scan.rs"]
mod plan_scan;
#[path = "plan_ops.rs"]
mod plan_ops;
pub use self::plan_scan::*;
pub use self::plan_ops::*;
