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
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef, SubLinkKind, TableSample, TargetTable, TransitionTable};
use pgarbor_types::catalog_data::Volatility;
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
                self.children().into_iter().for_each(|c| c.driving_scans(found))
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
// CONTRACT: public enum layout is shared across workspace crates; boxing variants is a cross-crate breaking change.
#[allow(clippy::large_enum_variant)]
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

/// Scan direction of an index scan.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanDirection {
    Forward,
    Backward,
}

/// Static description of the index used (copied from the catalog so the executor needs no lookup).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexRef {
    pub oid: Oid,
    pub name: String,
    pub unique: bool,
    pub primary: bool,
    pub nulls_not_distinct: bool,
    /// Key columns in index order (INCLUDE columns excluded).
    pub keys: Vec<IndexKeyRef>,
}

/// One key column of an index as needed for key encoding (`keycodec::KeyColumn`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexKeyRef {
    /// Table attnum for column keys; `None` for expression keys. `IndexBounds` values for an
    /// expression key are compared with the stored expression value of type `ty`.
    pub column: Option<i16>,
    pub ty: TypeId,
    pub descending: bool,
    pub nulls_first: bool,
    /// Collation of the entries (`pgarbor_catalog::model::IndexKey::entry_collation`).
    pub collation: Oid,
}

/// Equality (or IN-list) condition on one leading key column.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum KeyEq {
    /// `key = value`. `value` is evaluated once at scan start (`Const`, `Param`, `OuterRef`, stable
    /// expressions). NULL value => the scan returns no rows (strict `=`).
    Value(BoundExpr),
    /// `key = ANY (array)`: the array-valued expression yields values; the scan visits the sorted,
    /// de-duplicated non-NULL elements in key order (reverse for backward scans).
    AnyOf(BoundExpr),
    /// `key IS NULL`: the NULL entries of the key.
    IsNull,
}

/// One end of a range condition on a key column: `(value, inclusive)`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RangeEnd {
    pub value: BoundExpr,
    pub inclusive: bool,
}

/// Bounds of an index scan over `index.keys`. Interpretation (all key encodings via
/// `keycodec::encode_key` with the index's `KeyColumn`s):
/// * `eq[i]` constrains key column `i` for `i < eq.len()` (leading prefix, no gaps);
/// * `lower`/`upper` constrain key column `eq.len()` (None = unbounded on that side) - NULLs are never
///   returned by a range on a non-NULL bound;
/// * `not_null` leaves out the NULLs of key column `eq.len()` when it has neither bound;
/// * everything else is unconstrained. An index scan with empty `eq` and no range reads the whole
///   index in index order (used to satisfy ORDER BY).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexBounds {
    pub eq: Vec<KeyEq>,
    pub lower: Option<RangeEnd>,
    pub upper: Option<RangeEnd>,
    pub not_null: bool,
}

/// Index scan (btree). Output row: table row [+ rowid], exactly like `SeqScan`. The executor walks the
/// index KV range described by `bounds`, fetches each row by rowid, evaluates `recheck`
/// (if any) and `filter`, and emits matching rows in index order (reversed for `Backward`).
/// With `index_only` the row comes from the index entry: its columns, and NULL in every other slot.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexScan {
    pub table: TableRef,
    pub index: IndexRef,
    pub bounds: IndexBounds,
    /// The conditions the index handles (for EXPLAIN `Index Cond`), in executable form. Evaluated as a
    /// recheck over the produced row only if `recheck_index_cond`.
    pub index_cond: Vec<BoundExpr>,
    /// Positions in `index_cond` of the conditions `bounds` does not enforce. An entry that fails one is not in
    /// the result of the index search, so no counter shows it.
    pub tested: Vec<usize>,
    pub recheck_index_cond: bool,
    /// Remaining quals (`Filter`), AND semantics.
    pub filter: Option<BoundExpr>,
    pub direction: ScanDirection,
    pub with_rowid: bool,
    /// System columns appended after that slot, by `attnum` (module docs).
    pub system: Vec<i16>,
    pub needed: Vec<bool>,
    /// `Index Only Scan`: nothing above the scan or in its quals reads a column outside the index.
    pub index_only: Option<IndexOnly>,
    /// How to search an index of another method than btree, which has no `bounds`.
    pub method: Option<MethodSearch>,
}

/// Index scan of a method that returns rows one at a time (`amgettuple`) but keeps them in no order of its own:
/// hash, GiST and SP-GiST.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MethodSearch {
    /// The conditions behind `index_cond`; the whole index is read without any.
    pub probes: Vec<IndexProbe>,
    /// `key OP value` over the table row (EXPLAIN `Order By`). The rows come by ascending result, NULL last, the
    /// first expression before the others; in no particular order when empty.
    pub order_by: Vec<BoundExpr>,
    /// PG `amcanbackward`: hash indexes, not GiST or SP-GiST.
    pub backward: bool,
}

impl MethodSearch {
    /// The values of the conditions, evaluated before the scan.
    pub fn values(&self) -> impl Iterator<Item = &BoundExpr> {
        self.probes.iter().filter_map(|p| p.test.value())
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut BoundExpr> {
        self.probes.iter_mut().filter_map(|p| p.test.value_mut())
    }
}

/// What an index-only scan reads.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexOnly {
    /// Table columns the entries hold, in index order: key columns, then INCLUDE columns.
    pub columns: Vec<i16>,
    /// Every column of the index can be returned. PG lists them all then, and otherwise only those the
    /// nodes above read (`use_physical_tlist`).
    pub all_returnable: bool,
    /// The table's columns the nodes above read, where that is what EXPLAIN lists.
    pub listed: Option<Vec<bool>>,
}

impl IndexBounds {
    pub fn values(&self) -> impl Iterator<Item = &BoundExpr> {
        let eq = self.eq.iter().filter_map(|k| match k {
            KeyEq::Value(e) | KeyEq::AnyOf(e) => Some(e),
            KeyEq::IsNull => None,
        });
        eq.chain(self.lower.iter().map(|r| &r.value)).chain(self.upper.iter().map(|r| &r.value))
    }
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut BoundExpr> {
        let eq = self.eq.iter_mut().filter_map(|k| match k {
            KeyEq::Value(e) | KeyEq::AnyOf(e) => Some(e),
            KeyEq::IsNull => None,
        });
        eq.chain(self.lower.iter_mut().map(|r| &mut r.value)).chain(self.upper.iter_mut().map(|r| &mut r.value))
    }
}

/// Heap side of a bitmap scan. Output row: table row [+ rowid], in the order of the index entries (`ctid`), exactly like
/// `SeqScan`. `recheck` holds the conditions the indexes were searched for; the executor evaluates
/// it only for rows whose bitmap entry asks for it. `filter` is always evaluated.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BitmapHeapScan {
    pub table: TableRef,
    pub source: PlanNode,
    /// `Recheck Cond`, AND semantics.
    pub recheck: Vec<BoundExpr>,
    /// Remaining quals (`Filter`), AND semantics.
    pub filter: Option<BoundExpr>,
    pub with_rowid: bool,
    /// System columns appended after that slot, by `attnum` (module docs).
    pub system: Vec<i16>,
    pub needed: Vec<bool>,
}

/// Search of an index of any access method (`pgarbor_catalog::index_am`). A row is in the result when it
/// passes every probe. Output rows are `(first rowid int8, last rowid int8, recheck bool)`: ascending
/// disjoint rowid ranges (rowids are u64, stored bit for bit). A range with `recheck` may contain
/// rows that do not match (and rowids without a row); without it every live row of the range matches.
/// `PlanNode::vars` are the columns of the table, so `index_cond` can be deparsed.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BitmapIndexScan {
    pub table: TableRef,
    pub index: IndexRef,
    /// Conditions of an index of another method than btree.
    pub probes: Vec<IndexProbe>,
    /// Key range of a btree index; it has no `probes`.
    pub bounds: Option<IndexBounds>,
    /// The conditions behind `probes` or `bounds`, for EXPLAIN `Index Cond`.
    pub index_cond: Vec<BoundExpr>,
    /// As in [`IndexScan`]: conditions over the table row that `bounds` does not enforce.
    pub tested: Vec<usize>,
}

/// One condition on key column `column` (0-based) of an index.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexProbe {
    pub column: u16,
    pub test: ProbeTest,
}

/// The condition of an [`IndexProbe`]. `strategy` is the operator's `pg_amop.amopstrategy` in the operator
/// family of the key. Values are evaluated once per scan start (`Const`, `Param`, `OuterRef`, stable
/// expressions); a NULL value matches nothing (every indexable operator is strict).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeTest {
    /// `key OP value`.
    Op { op: OpRef, strategy: i16, value: BoundExpr },
    /// `key OP ANY (array)`: the value is the array.
    AnyOf { op: OpRef, strategy: i16, values: BoundExpr },
    /// `key IS NULL` (true) / `key IS NOT NULL` (false).
    Null(bool),
}

impl ProbeTest {
    /// The value expression, if the test has one.
    pub fn value(&self) -> Option<&BoundExpr> {
        match self {
            ProbeTest::Op { value, .. } | ProbeTest::AnyOf { values: value, .. } => Some(value),
            ProbeTest::Null(_) => None,
        }
    }
    pub fn value_mut(&mut self) -> Option<&mut BoundExpr> {
        match self {
            ProbeTest::Op { value, .. } | ProbeTest::AnyOf { values: value, .. } => Some(value),
            ProbeTest::Null(_) => None,
        }
    }
}

/// Scan of a virtual catalog relation. Output row: relation columns (`ncols`), then the `system`
/// columns (`attnum`s, as on [`SeqScan`]). `eq_filters` are
/// `(attnum, value)` equality hints passed to `ScanRequest`; `filter` is the complete qual (always
/// re-applied by the executor).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualScan {
    pub table: TableRef,
    pub system: Vec<i16>,
    pub eq_filters: Vec<(i16, BoundExpr)>,
    pub filter: Option<BoundExpr>,
    pub sample: Option<Box<TableSample>>,
}

/// `VALUES` list. Output row: one value per column. Cell expressions may use `OuterRef`/`Param`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ValuesScan {
    pub rows: Vec<Vec<BoundExpr>>,
    pub filter: Option<BoundExpr>,
    /// `*VALUES*`, or that with a number where the plan has several.
    pub alias: String,
    /// `true` when every cell in `rows` is a plain `ExprKind::Const(_)` (excluding `regclass`
    /// constants, which carry relation dependencies). Planner passes skip O(N) AST walks over
    /// `rows` when this is set. Any pass that replaces `rows` with non-const expressions must
    /// clear this to `false`.
    pub all_const: bool,
}

impl ValuesScan {
    pub fn new(rows: Vec<Vec<BoundExpr>>, filter: Option<BoundExpr>) -> ValuesScan {
        ValuesScan { rows, filter, alias: "*VALUES*".to_string(), all_const: false }
    }

    pub fn new_const_checked(rows: Vec<Vec<BoundExpr>>, filter: Option<BoundExpr>, all_const: bool) -> ValuesScan {
        ValuesScan { rows, filter, alias: "*VALUES*".to_string(), all_const }
    }
}

/// Rows of a transition table of the running trigger function (amendment
/// pgarbor-sql-transition-tables). PG "Named Tuplestore Scan".
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionScan {
    /// Its REFERENCING name.
    pub name: String,
    pub table: TransitionTable,
    pub filter: Option<BoundExpr>,
}

/// One function of a function scan.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionItem {
    /// `FuncCall` (set-returning or scalar). A set-returning call yields 0..n rows; a scalar call one.
    pub expr: BoundExpr,
    /// Types of the columns this function contributes (1 for scalar SRFs; N for composite/OUT).
    pub columns: Vec<TypeId>,
    /// Names of those columns (errors about a column definition list name them).
    pub names: Vec<String>,
}

/// `FROM f(...)` / `ROWS FROM(f(), g())` / `unnest(...)` / `WITH ORDINALITY`. Several functions are
/// zipped: row i takes row i of each function, shorter ones padded with NULLs. Output row: columns of
/// all functions in order, then `ordinality bigint` (1-based) if `with_ordinality`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionScan {
    pub funcs: Vec<FunctionItem>,
    pub with_ordinality: bool,
    /// The name of the range table entry (EXPLAIN).
    pub alias: String,
    /// Schema of the function, if there is only one (EXPLAIN).
    pub schema: String,
    pub filter: Option<BoundExpr>,
}

impl FunctionScan {
    /// The name of the function, if there is only one and it is not a value with a syntax of its own (`CURRENT_DATE`).
    pub fn function_name(&self) -> Option<&str> {
        match self.funcs.as_slice() {
            [FunctionItem { expr: BoundExpr { kind: ExprKind::FuncCall(call), .. }, .. }] => Some(&call.name),
            _ => None,
        }
    }
}

/// CTE reference. Output row: the CTE's output columns. `filter` over that row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CteScan {
    pub cte_id: u32,
    /// The name of the range table entry (EXPLAIN).
    pub alias: String,
    pub filter: Option<BoundExpr>,
}

/// Top of a query level whose WITH queries read columns from around it: every (re)start of the level gives them the
/// present values of those columns and forgets what they, and what depends on them, returned for the values before.
/// Output row = the input's. EXPLAIN does not show it.
#[derive(Clone, Debug, PartialEq)]
pub struct BindCtesNode {
    pub input: PlanNode,
    pub binds: Vec<CteBind>,
    /// Every CTE of the level that depends on the values: those of `binds` and the ones that read them.
    pub ctes: Vec<u32>,
    /// The sub-plans of the level that depend on the values in the same way.
    pub subplans: Vec<u32>,
}

/// The body of CTE `cte_id` reads `params[i]` as `OuterRef { levels_up: 0, index: i }`.
#[derive(Clone, Debug, PartialEq)]
pub struct CteBind {
    pub cte_id: u32,
    pub params: Vec<BoundExpr>,
}

/// Working-table scan (only inside the recursive term of `CteDef::Recursive`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WorkTableScan {
    pub cte_id: u32,
    /// The name of the range table entry (EXPLAIN).
    pub alias: String,
    pub filter: Option<BoundExpr>,
}

/// Row filter: passes rows whose `predicate` is TRUE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FilterNode {
    pub input: PlanNode,
    pub predicate: BoundExpr,
    /// The predicate reads no row of its level: it is evaluated once, before the input is read, and EXPLAIN shows a
    /// `Result` with a `One-Time Filter` (PG gating `Result`).
    pub gate: bool,
}

/// Projection: output row = `exprs` evaluated over the input row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectNode {
    pub input: PlanNode,
    pub exprs: Vec<BoundExpr>,
    /// Set if this is the boundary of a sub-select in FROM.
    pub scan: Option<Box<SubqueryScan>>,
    /// How EXPLAIN shows it; `None` makes it part of the node below, and leaves the executor free to drop it.
    pub shown: Option<ShownProject>,
    /// Keep all original input columns across `narrow::cut_plan` (used for `NestLoopParam` PHV wrappers,
    /// matching PG `createplan.c:4489-4543` appending PHVs to `outer->targetlist` without dropping base cols).
    pub keep_input: bool,
}

impl ProjectNode {
    pub fn new(input: PlanNode, exprs: Vec<BoundExpr>) -> ProjectNode {
        ProjectNode { input, exprs, scan: None, shown: None, keep_input: false }
    }
}

/// The boundary between a sub-select in FROM and the query around it (PG `SubqueryScan`). The projection evaluates the
/// sub-select's terms; its `vars` are the columns of the range entry, terms of the query around it.
#[derive(Clone, Debug, PartialEq)]
pub struct SubqueryScan {
    /// Query level of the range entry, and its number there.
    pub level: u32,
    pub rt_index: u32,
    /// Columns of the sub-select's plan, with those it only sorts by.
    pub width: usize,
    /// PostgreSQL makes a sub-select like this one part of the query around it.
    pub merged: bool,
    /// The parent takes the rows as they are, whatever columns it reads (PG `use_physical_tlist`).
    pub whole: bool,
    /// Beside `FOR UPDATE` and its like, a sub-select that is not locked has its row copied (PG `ROW_MARK_COPY`): the
    /// scan returns that row too.
    pub copied: bool,
}

/// The node PostgreSQL has where a projection of ours stands.
#[derive(Clone, Debug, PartialEq)]
pub enum ShownProject {
    /// `Subquery Scan on alias`.
    Subquery { alias: String },
    /// `Result`: a projection on a node that cannot project itself.
    Result,
}

/// Projection with set-returning functions. For each input row evaluate all `exprs`; an expression
/// that is a top-level `FuncCall` with `retset` (or contains one nested inside non-SRF expressions) is
/// a SRF: all SRFs advance in lock step, producing `max(len)` rows, shorter ones padded with NULL; an
/// input row where every SRF yields zero rows produces no output. Non-SRF expressions repeat.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSetNode {
    pub input: PlanNode,
    pub exprs: Vec<BoundExpr>,
}

/// Join type of join nodes. Semi/Anti come from EXISTS/IN rewriting and are output-only-outer.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JoinType {
    Inner,
    Left,
    Right,
    Full,
    /// Emit each outer row once if some inner row satisfies `qual`.
    Semi,
    /// Emit each outer row for which NO inner row satisfies `qual`.
    Anti,
    /// Emit each inner row once if some outer row satisfies `qual`: a semijoin that hashes the side it returns.
    RightSemi,
    /// Emit each inner row for which no outer row satisfies `qual`.
    RightAnti,
}

/// Nested loop join. For each outer row: evaluate `inner_params` over it (-> `OuterRef{0,i}` values),
/// (re)start `inner`, join. Supports `Inner`, `Left`, `Semi`, `Anti` (the planner swaps sides for
/// RIGHT and uses hash/merge for FULL). `qual` is evaluated over `outer ++ inner`; for outer joins a
/// failing/absent match emits `outer ++ NULLs`. Output: `outer ++ inner` (`Semi`/`Anti`: outer only).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct NestedLoopNode {
    /// An outer row has at most one partner by the conditions on the keys (EXPLAIN `Inner Unique`).
    pub inner_unique: bool,
    pub join_type: JoinType,
    pub outer: PlanNode,
    pub inner: PlanNode,
    pub qual: Option<BoundExpr>,
    pub inner_params: Vec<BoundExpr>,
}

/// Hash join. The INNER child is the build side. `outer_keys[i]` is evaluated over the outer row,
/// `inner_keys[i]` over the inner row; keys are compared with `compare::not_distinct`-style equality
/// after hashing with `compare::hash_datum` (`=` operator semantics: NULL keys never match).
/// `qual` (residual join filter, may be None) is evaluated over `outer ++ inner`. Supports all
/// join types; `Right`/`Full` emit unmatched build rows as `NULLs ++ inner`. Output: `outer ++ inner`
/// (`Semi`/`Anti`: outer only).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct HashJoinNode {
    /// An outer row has at most one partner by the conditions on the keys (EXPLAIN `Inner Unique`).
    pub inner_unique: bool,
    pub join_type: JoinType,
    pub outer: PlanNode,
    pub inner: PlanNode,
    pub outer_keys: Vec<BoundExpr>,
    pub inner_keys: Vec<BoundExpr>,
    pub eq_ops: Vec<OpRef>,
    pub qual: Option<BoundExpr>,
    /// The participants of the `Gather` above fill one hash table together, each with its share of the inner rows (PG
    /// `Parallel Hash`).
    pub parallel: bool,
}

/// One merge key.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MergeKey {
    pub expr: BoundExpr,
    pub descending: bool,
    pub nulls_first: bool,
}

/// Merge join; both inputs are sorted by their keys (the planner inserts `Sort`). `left_keys`/
/// `right_keys` are evaluated over the respective child rows and compared pairwise with the type's
/// ordering (`compare::cmp_sort`, NULLs per `nulls_first`; NULL keys never match). Supports all join
/// types. Output `left ++ right` (`Semi`/`Anti`: left only).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MergeJoinNode {
    /// An outer row has at most one partner by the conditions on the keys (EXPLAIN `Inner Unique`).
    pub inner_unique: bool,
    pub join_type: JoinType,
    pub left: PlanNode,
    pub right: PlanNode,
    pub left_keys: Vec<MergeKey>,
    pub right_keys: Vec<MergeKey>,
    pub qual: Option<BoundExpr>,
}

/// Aggregation strategy.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggStrategy {
    /// No grouping: one output row for the whole input (even for empty input).
    Plain,
    /// Hash table keyed by `group_keys`; output order unspecified.
    Hashed,
    /// Input is sorted by `group_keys`; groups are consecutive.
    Sorted,
}

/// An aggregate call to evaluate (`agg::make_aggregate(AggSpec{..})`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct AggCall {
    pub agg: Oid,
    pub name: String,
    /// Aggregated arguments over the input row.
    pub args: Vec<BoundExpr>,
    /// Direct arguments (ordered-set aggregates: `percentile_cont(0.5)`); evaluated once per group over
    /// the group's FIRST input row (they are constants, parameters or group keys).
    pub direct_args: Vec<BoundExpr>,
    pub distinct: bool,
    pub filter: Option<BoundExpr>,
    /// `agg(x ORDER BY ...)` / `WITHIN GROUP (ORDER BY ...)` sort keys over the input row.
    pub order_by: Vec<SortKeySpec>,
    pub star: bool,
    pub result_type: TypeId,
    pub arg_types: Vec<TypeId>,
}

/// Aggregation. Output row: `group_keys` values (in order) ++ one value per `AggCall` ++ (only when
/// `grouping_sets` is `Some`) the grouping mask `int8` (bit k set = key k is NOT in the current set).
/// `Plain` has no keys: always exactly one row. With `grouping_sets` each set is aggregated
/// separately; keys not in the set output NULL. `having` is evaluated over the OUTPUT row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateNode {
    pub strategy: AggStrategy,
    pub input: PlanNode,
    pub group_keys: Vec<BoundExpr>,
    pub aggs: Vec<AggCall>,
    pub grouping_sets: Option<Vec<Vec<usize>>>,
    /// Groups expected for each grouping set, or for the one there is without them. Hash tables are made for so many.
    pub expected_groups: Vec<f64>,
    pub having: Option<BoundExpr>,
    pub split: AggSplit,
    /// With grouping sets over keys: how `grouping_sets` is computed, in runs of consecutive sets.
    pub rollups: Vec<Rollup>,
    /// Positions in `group_keys` of keys that the others determine: they are not sorted by, nor printed.
    pub dependent: Vec<usize>,
    /// Without grouping sets: the positions in `group_keys` of the keys in the sequence in which they are taken, which is
    /// the one EXPLAIN prints (PG `get_useful_group_keys_orderings`). Empty: as they are stored.
    pub key_order: Vec<usize>,
}

/// A run of grouping sets computed in one way. `Hashed` if any is hashed, else `Sorted`, is the strategy of the node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Rollup {
    /// One set, in a hash table. Otherwise the sets, each a prefix of the one before, are found in rows in the order of
    /// `keys`: the input's for the first such rollup, sorted again for each further one.
    pub hashed: bool,
    /// How many of `grouping_sets` belong to it.
    pub sets: usize,
    /// The keys of its longest set, in the order of the members.
    pub keys: Vec<SortKeySpec>,
}

/// A window function call.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WindowCall {
    pub func: Oid,
    pub name: String,
    pub args: Vec<BoundExpr>,
    /// Aggregate used as window function (`sum(x) OVER`) rather than `row_number()` & co.
    pub is_agg: bool,
    pub star: bool,
    pub filter: Option<BoundExpr>,
    pub ignore_nulls: bool,
    pub result_type: TypeId,
    pub arg_types: Vec<TypeId>,
}

/// Window frame (copied from the bound `WindowDef`; offsets are executable expressions).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FrameSpec {
    pub units: pgarbor_sql::ir::FrameUnits,
    pub start: pgarbor_sql::ir::FrameBound,
    pub end: pgarbor_sql::ir::FrameBound,
    pub exclusion: pgarbor_sql::ir::FrameExclusion,
    /// No frame was written, so EXPLAIN shows none.
    pub is_default: bool,
    /// EXPLAIN shows both bounds (`BETWEEN .. AND ..`).
    pub between: bool,
}

/// Window aggregation for ONE window definition. The input is sorted by `partition_by` then
/// `order_by`. Output row: input row ++ one value per `funcs`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WindowAggNode {
    pub input: PlanNode,
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<SortKeySpec>,
    pub frame: FrameSpec,
    /// Name for EXPLAIN (`w1`, or the WINDOW clause name).
    pub window_name: String,
    pub funcs: Vec<WindowCall>,
    /// Holds for the first rows of a partition only: at the first row where it fails no later row of
    /// the partition can pass, so the functions are not computed any further. Reads the output row.
    pub run_condition: Option<BoundExpr>,
    /// The run conditions of the windows below, checked by the topmost one over its output row.
    pub filter: Option<BoundExpr>,
    /// The topmost window drops the rows its run condition ends; one below another passes them on,
    /// with NULL results.
    pub top: bool,
}

/// One sort key.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SortKeySpec {
    pub expr: BoundExpr,
    pub descending: bool,
    pub nulls_first: bool,
    /// Collation OID (0 = default; v1 sorts by code point regardless).
    pub collation: Oid,
    /// `USING <op>`; None = the type's default `<` (asc) / `>` (desc).
    pub using_op: Option<OpRef>,
}

impl SortKeySpec {
    /// Whether sorting by this key orders the values of `e` as well: the same expression under the same
    /// collation, which an ICU `COLLATE` clause may write around one of the two.
    pub fn orders(&self, e: &BoundExpr) -> bool {
        fn plain(e: &BoundExpr) -> &BoundExpr {
            match &e.kind {
                ExprKind::Collate(c) if e.collation != 0 => plain(&c.arg),
                _ => e,
            }
        }
        self.expr.collation == e.collation && plain(&self.expr) == plain(e)
    }
}

/// Sort. Output = input rows ordered by `keys` (stable not required). `limit`: if Some(n) only the
/// first n rows after sorting (offset already added) are needed (top-N heap sort allowed).
/// With `presorted` above 0 the input already has the order of that many of the first keys, and the rows
/// that are equal on these are sorted batch by batch (`Incremental Sort`). It is less than `keys.len()`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SortNode {
    pub input: PlanNode,
    pub keys: Vec<SortKeySpec>,
    pub limit: Option<u64>,
    /// How many of the first `keys` the input is sorted by already: each run of equal values is sorted
    /// by itself (PG's Incremental Sort). 0 sorts the whole input.
    pub presorted: usize,
}

/// LIMIT/OFFSET/FETCH. `count`/`offset` are evaluated once at start (`Param`/`Const`/stable): NULL =
/// no limit / 0 offset; negative -> 2201W `LIMIT must not be negative` / 2201X `OFFSET must not be
/// negative`. `with_ties`: after `count` rows continue while the next row's `ties_keys` equal the last
/// emitted row's (input must be sorted by them).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LimitNode {
    pub input: PlanNode,
    pub count: Option<BoundExpr>,
    pub offset: Option<BoundExpr>,
    pub with_ties: bool,
    pub ties_keys: Vec<SortKeySpec>,
}

/// How a `Distinct` node de-duplicates.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistinctStrategy {
    /// Hash table of seen keys; output order unspecified.
    Hashed,
    /// Input sorted so equal keys are adjacent: emit the first row of each run.
    Sorted,
}

/// DISTINCT / DISTINCT ON. `key_slots` are input-row slots forming the dedup key (all non-junk output
/// slots for plain DISTINCT; the DISTINCT ON expressions' slots otherwise). Rows are compared with
/// `compare::not_distinct` (NULLs equal). Output = the FIRST input row of each key. Output row = input
/// row (junk columns, if any, are stripped by a Project above).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct DistinctNode {
    pub strategy: DistinctStrategy,
    pub input: PlanNode,
    pub key_slots: Vec<u32>,
    /// `BoundExpr::collation` of each key slot.
    pub collations: Vec<Oid>,
}

/// INTERSECT / EXCEPT variant.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpCmd {
    Intersect,
    IntersectAll,
    Except,
    ExceptAll,
}

/// INTERSECT/EXCEPT [ALL]. Rows are compared on ALL slots with `not_distinct` equality. Output row =
/// left row layout. Semantics: `Intersect` distinct rows present on both sides; `IntersectAll` each
/// row min(l, r) times; `Except` distinct rows of left absent from right; `ExceptAll` max(l - r, 0)
/// copies.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SetOpNode {
    pub cmd: SetOpCmd,
    /// Both inputs are sorted on all columns, ascending with NULLs last, and are merged (`SetOp`); the output then has
    /// that order. Without it the right side is hashed (`HashSetOp`).
    pub sorted: bool,
    pub left: PlanNode,
    pub right: PlanNode,
    /// `BoundExpr::collation` of each column.
    pub collations: Vec<Oid>,
}

/// Append (UNION ALL): all children produce the same slot types; rows are emitted child by child. With `merge` keys,
/// each child is sorted by them and so is the output (`Merge Append`). The keys are over the output row.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppendNode {
    pub children: Vec<PlanNode>,
    pub merge: Vec<SortKeySpec>,
    /// Planner scratch: the range entries whose rows the children have together (PG `apprelids`). None for `UNION`.
    pub rels: Vec<u32>,
    /// How the executor finds the children it can leave out.
    pub prune: Option<Box<crate::partprune::PruneTree>>,
    /// Children left out when the plan started (EXPLAIN `Subplans Removed`).
    pub removed: usize,
    /// Planner scratch: the children are the aggregates of one partition each.
    pub partitionwise: bool,
}

/// Materialize.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MaterializeNode {
    pub input: PlanNode,
}

/// `Memoize`: keeps the rows its input returned for the values of `keys`, and returns them again when the enclosing nested
/// loop restarts it with the same ones. Output = input rows.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MemoizeNode {
    pub input: PlanNode,
    /// The parameters of the nested loop that the input reads (`OuterRef { levels_up: 0, .. }`).
    pub keys: Vec<BoundExpr>,
    /// `Cache Mode: binary`: values are the same only if their bytes are, since the input may tell them apart. Otherwise
    /// the input only compares them with `=`.
    pub binary: bool,
}

/// Row lock strengths (same as `pgarbor_sql::ir::LockStrength`).
pub use pgarbor_sql::ir::{LockStrength, LockWait};

/// One locked table of a `LockRows` node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LockTarget {
    pub table_oid: Oid,
    /// Input slot holding that table's rowid. For a row of another member of the table's inheritance tree it is
    /// `ROW(member oid, rowid)`, as for UPDATE.
    pub rowid_slot: u32,
    /// Input slot of its first column.
    pub start: u32,
    /// Input slots holding system columns of the row, with their `attnum`.
    pub system: Vec<(u32, i16)>,
    /// The rows can come from any member of the table's inheritance tree.
    pub inherited: bool,
    pub strength: LockStrength,
    pub wait: LockWait,
    /// Whose UPDATE privilege counts, if not that of the current user: the owner of the view that reads the table.
    pub check_as: Option<Oid>,
}

/// `FOR UPDATE ...`: for each input row take a key lock (`KvWrite` row lock via the txn's lock hook) on
/// every `targets` row; `SkipLocked` drops rows that cannot be locked, `NoWait` raises 55P03
/// `could not obtain lock on row in relation "t"`. Output = input row.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LockRowsNode {
    pub input: PlanNode,
    pub targets: Vec<LockTarget>,
}

// ---------------------------------------------------------------------------------------------
// DML
// ---------------------------------------------------------------------------------------------

/// Operation of a `ModifyTable`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifyOp {
    Insert,
    Update,
    Delete,
    /// MERGE (amendment pgarbor-plan-merge-wco).
    Merge,
}

/// INSERT specifics. The input child produces rows with ONE value per entry of `columns`, in that order
/// (values already assignment-coerced; no `SetToDefault` left). For every other live column the executor
/// computes the value from `defaults` (planner-prepared: column DEFAULT, identity `nextval(..)`, or
/// `Const(NULL)`), then generated columns from `generated`, assembling a full row of `table.ncols`
/// slots (dropped = NULL). `Const(NULL)` is also used for explicit nothing.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct InsertSpec {
    /// attnums supplied by the input row, in input order.
    pub columns: Vec<i16>,
    /// For attnums NOT in `columns` (and for supplied columns replaced by `OVERRIDING USER VALUE`):
    /// the expression evaluated per row over no input (volatile functions such as `nextval` run once per
    /// row). Includes an entry for EVERY live attnum not in `columns` that is not a stored generated column.
    pub defaults: Vec<(i16, BoundExpr)>,
    /// Domain checks of supplied columns that must run in attnum order with `defaults`: expression over
    /// the row built so far (`InputRef(attnum-1)`), whose result replaces that column.
    pub supplied_checks: Vec<(i16, BoundExpr)>,
    /// Stored generated columns: expression over the FULL NEW ROW (`InputRef(attnum-1)`), evaluated
    /// after defaults, in dependency (attnum) order.
    pub generated: Vec<(i16, BoundExpr)>,
    pub on_conflict: Option<ConflictSpec>,
}

/// `ON CONFLICT` handling.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ConflictSpec {
    /// Unique/PK index OIDs whose violation is "the conflict" (empty + `any_unique` = all unique
    /// indexes of the table).
    pub arbiter_indexes: Vec<Oid>,
    pub any_unique: bool,
    /// System columns of the existing row that `action` reads; they follow both rows of its input.
    pub system: Vec<i16>,
    pub action: ConflictPlanAction,
}

/// What to do on conflict.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictPlanAction {
    DoNothing,
    /// `SET` assignments `(attnum, value)` and optional `WHERE`, evaluated over
    /// `existing_row ++ excluded_row` (each `table.ncols` slots: existing = slots `0..n`, excluded =
    /// `n..2n`; the planner rewrote `excluded.c` / `t.c` references accordingly); then generated columns
    /// are recomputed and CHECKs re-run. Raises 21000 if a row is affected twice.
    DoUpdate { assignments: Vec<(i16, BoundExpr)>, where_: Option<BoundExpr> },
}

/// UPDATE specifics. The input child produces: `table row (ncols) ++ rowid ++ extra FROM columns`
/// (the target scan has `with_rowid`). `assignments` are `(attnum, value)` with `value` over the input row;
/// the new row = old row with assignments applied (`SetToDefault` replaced by the column default
/// expression), then `generated` recomputed (over the new row), NOT NULL / CHECK re-validated.
/// A target row matched by several input rows is updated once (first match; PG semantics).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateSpec {
    pub assignments: Vec<(i16, BoundExpr)>,
    pub generated: Vec<(i16, BoundExpr)>,
    /// `(target attnum, method)` over the input row, for a value taken unchanged from a column declared with
    /// another compression method (amendment plan-carried-compression).
    pub carried: Vec<(i16, BoundExpr)>,
}

/// A member of an inheritance tree that a statement on its parent changes.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangedMember {
    /// Its range entry.
    pub rt: u32,
    pub table: TableRef,
}

/// Table-level facts needed by DML execution (from `pgarbor_sql::ir::TargetTable` plus planner output).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ModifyTarget {
    pub table: TableRef,
    /// Range entry of `table`.
    pub rt: u32,
    /// The members of the inheritance tree of `table` whose rows can change, for EXPLAIN.
    pub members: Vec<ChangedMember>,
    /// Full target description (names, not-null flags, identity) for error messages and constraint
    /// reporting.
    pub meta: TargetTable,
    /// CHECK constraints rewritten over the NEW row (`InputRef(attnum-1)`), `(constraint oid, name, expr)`.
    pub checks: Vec<(Oid, String, BoundExpr)>,
    /// View check options and row-security WITH CHECKs (amendment pgarbor-plan-merge-wco), `expr` rewritten over
    /// the NEW row (`InputRef(attnum-1)`) like `checks`.
    pub wco: Vec<pgarbor_sql::ir::TargetWco>,
}

/// INSERT / UPDATE / DELETE.
///
/// Input row layouts: INSERT see [`InsertSpec`]; UPDATE see [`UpdateSpec`]; DELETE: `table row ++ rowid ++
/// extra USING columns`. `rowid_slot` = slot of the target rowid (UPDATE/DELETE).
/// Executor duties for each affected row: enforce NOT NULL (23502 `null value in column "a" of
/// relation "t" violates not-null constraint`), CHECKs (23514 `new row for relation "t" violates check
/// constraint "c"`), unique indexes (23505 `duplicate key value violates unique constraint "i"`),
/// foreign keys, index maintenance, domain constraints (inside expressions), then RETURNING.
/// **Output**: if `returning` is empty the node emits no rows (only counts: `rows_affected`); else it
/// emits one row per affected row: `returning` expressions evaluated over the RETURNING INPUT ROW =
/// `[new table row (INSERT/UPDATE) | deleted row (DELETE)] (ncols slots) ++ [input row slots from
/// `returning_extra_from` onward: the extra FROM/USING columns]`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ModifyTableNode {
    pub op: ModifyOp,
    pub target: ModifyTarget,
    pub input: PlanNode,
    pub rowid_slot: Option<u32>,
    pub insert: Option<InsertSpec>,
    pub update: Option<UpdateSpec>,
    pub returning: Vec<BoundExpr>,
    pub returning_extra_from: Option<u32>,
    /// Slots of the input row that hold system columns of the target, with their `attnum`.
    pub target_system: Vec<(u32, i16)>,
    /// System columns (`attnum` -1..-5) that follow every `tableoid` of the RETURNING input row: those of
    /// the row version the change wrote, for a deleted row of the one it ended.
    pub returning_system: Vec<i16>,
    /// The RETURNING input row of INSERT, UPDATE and DELETE ends with the rows before and after the change:
    /// `.. ++ tableoid ++ old (ncols) ++ old tableoid ++ new (ncols) ++ new tableoid`, all NULL for a row
    /// that does not exist (amendment pgarbor-sql-returning-old-new). For MERGE the input row ends with
    /// `returning_system` of the changed row, of the old and of the new one.
    pub returning_versions: bool,
    /// The target is partitioned and RETURNING reads `xmin`, `xmax`, `cmin` or `cmax` of the new row: PG
    /// holds some rows routed to a partition in a slot without them and fails when it returns one
    /// (amendment pgarbor-plan-returning-routed).
    pub returning_routed_system: bool,
    /// RETURNING reads transaction system columns of `old` in an UPDATE or MERGE of a partitioned
    /// table, which a moved row may not have either.
    pub returning_routed_old_system: bool,
    /// `ModifyOp::Merge` only (amendment pgarbor-plan-merge-wco).
    pub merge: Option<MergeSpec>,
}

/// MERGE specifics (amendment pgarbor-plan-merge-wco). The input is the join of the target scan (with rowid)
/// and the source; every expression below is over that INPUT row (`InputRef`). `rowid_slot` of the node
/// is NULL when no target row matched; `source_marker_slot` is NULL when no source row matched.
/// Actions are tried in order; the first whose `match_kind` fits and whose `condition` is TRUE runs.
/// RETURNING input row: `image (ncols) ++ old row (ncols) ++ new row (ncols) ++ input row ++ [action
/// text]` where image = new row for INSERT/UPDATE and the deleted row for DELETE; missing old/new rows
/// are all NULL.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeSpec {
    pub source_marker_slot: u32,
    /// Input slot of each target attnum (index = attnum - 1; `None` for dropped columns): the old row.
    pub target_slots: Vec<Option<u32>>,
    /// The join condition over the INPUT row. READ COMMITTED EvalPlanQual re-checks it against the
    /// latest target version (a concurrently updated row may no longer join its source row).
    pub on_condition: Option<BoundExpr>,
    pub actions: Vec<MergePlanAction>,
}

/// One WHEN clause of a MERGE.
#[derive(Clone, Debug, PartialEq)]
pub struct MergePlanAction {
    pub match_kind: pgarbor_sql::ir::MergeMatchKind,
    pub condition: Option<BoundExpr>,
    pub kind: MergePlanActionKind,
}

/// What a MERGE WHEN clause does.
#[derive(Clone, Debug, PartialEq)]
pub enum MergePlanActionKind {
    /// UPDATE: `spec.assignments` over the input row, `spec.generated` over the new row.
    Update(UpdateSpec),
    Delete,
    /// INSERT: `values[i]` (over the input row) feeds `spec.columns[i]`; `spec.defaults`/`generated` as
    /// for INSERT.
    Insert { values: Vec<BoundExpr>, spec: InsertSpec },
    DoNothing,
}

// ---------------------------------------------------------------------------------------------
// Sub-plans and CTEs
// ---------------------------------------------------------------------------------------------

/// A sub-plan referenced by `ExprKind::SubPlan`.
///
/// Evaluation by `kind` (PG semantics): `Exists`: true iff the plan yields a row (stop at first);
/// `Scalar`: first column of the single row, NULL for none, 21000 `more than one row returned by a
/// subquery used as an expression` for more; `Array`: array of the single column; `Row`: composite
/// of the row; `Any`/`All`: three-valued `test op ANY/ALL (plan column(s))` using `SubPlanRef::ops` over the
/// plan's output columns (`use_hash`: build a hash set of the plan output once; NULL-aware: if no match
/// and the set contained a NULL (or the test is NULL) the result is NULL).
/// `n_params` = length of `SubPlanRef::args`; the plan reads them as `OuterRef{levels_up: 0, index}`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubPlanDef {
    pub id: u32,
    /// 0-based PG `glob->subplans` sequence number (shared with materialized CTEs) for EXPLAIN labels.
    pub plan_num: u32,
    pub kind: SubLinkKind,
    pub plan: PlanNode,
    pub n_params: u32,
    /// No parameter from the owning level (PG `parParam == NIL`); indirect outer references still appear in `args`.
    pub is_initplan: bool,
    pub volatility: Volatility,
}

/// CTE body.
// CONTRACT: public enum layout is shared across workspace crates; boxing variants is a cross-crate breaking change.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum CteBodyPlan {
    /// Plain query: executed lazily on first reference, result buffered; referenced by `CteScan`.
    Query(PlanNode),
    /// `WITH RECURSIVE`: iterate `recursive` (which reads `WorkTableScan{cte_id}`) until it yields no
    /// rows; `union_all == false` de-duplicates (against everything produced so far). Result = all rows
    /// produced (non-recursive term first).
    Recursive {
        non_recursive: PlanNode,
        recursive: PlanNode,
        union_all: bool,
        /// `BoundExpr::collation` of each column.
        collations: Vec<Oid>,
    },
    /// Data-modifying CTE (`INSERT/UPDATE/DELETE ... RETURNING`): executed exactly once, EAGERLY at
    /// statement start (even if unreferenced); its RETURNING rows are buffered for `CteScan`s.
    Modify(PlanNode),
}

/// One CTE of the plan.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CteDef {
    pub id: u32,
    pub name: String,
    pub body: CteBodyPlan,
    pub columns: Vec<OutCol>,
    /// Always buffer the result (referenced more than once, `MATERIALIZED`, recursive or DML);
    /// `false` = single-reference non-recursive CTE inlined by the planner (then it does not appear here).
    pub materialize: bool,
}
