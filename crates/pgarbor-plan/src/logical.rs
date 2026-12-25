//! The logical plan: relational algebra with bind-time expressions, the input of the rewrite
//! passes (`simplify`, `pushdown`, `subplan`) and of the physical planner. Plain data, fully
//! implemented, frozen (v1).
//!
//! ## Conventions
//! * Expressions are BIND-TIME (`ExprKind::Column{levels_up: 0, rt_index, attnum}`, `Aggref`,
//!   `WindowFunc`, `SubLink`). Columns of enclosing queries (`levels_up >= 1`) stay as they are until
//!   `setrefs`/`subplan` turn them into `OuterRef`s.
//! * Every node lists the bind-time expression that produces each of its output slots in `vars` (PG's
//!   target list) and the slot names/types in `out`. A parent's expression is translated to input slots
//!   by structural matching against the child's `vars` (`setrefs`). Scans list every column of their
//!   range entry; `Project` lists its expressions; `Aggregate` lists `group_exprs ++ aggrefs`; `Window`
//!   lists `child.vars ++ window funcs`; joins list `left.vars ++ right.vars`.
//! * `rels` = the set of range-table indexes (of the query level being planned) whose columns the
//!   node's `vars` still expose directly (used by pushdown to decide where a qual can be evaluated).
//! * Sub-queries in FROM (`RangeKind::Subquery`) become `ScanSource::Subquery(Box<LogicalPlan>)`: the
//!   child plan is planned recursively; the scan exposes the child's output slots as the columns of
//!   its range entry (`Column{rt_index: k, attnum: i+1}` <-> child slot `i`).
//! * View references were already expanded to sub-queries by the binder.
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, FrameBound, FrameExclusion, FrameUnits, GroupBy, LockStrength, LockWait, TableSample, TransitionTable};
use pgarbor_types::TypeId;

use crate::plan::{FunctionItem, JoinType, OutCol, SetOpCmd, SortKeySpec, TableRef};

/// A logical plan node plus the bookkeeping common to all nodes.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalPlan {
    pub node: LogicalNode,
    /// Bind-time expression producing each output slot (module docs).
    pub vars: Vec<BoundExpr>,
    /// Name and type of each output slot (parallel to `vars`).
    pub out: Vec<OutCol>,
    /// Range-table indexes whose columns this node exposes (sorted, unique).
    pub rels: Vec<u32>,
    /// Query level id (index into `PlannerState::range_names`) in whose range table the node's
    /// bind-time `Column`s are expressed. Assigned by `build::build_query` (one fresh level per query
    /// block, including sub-queries, CTE bodies and sub-plans).
    pub level: u32,
}

impl LogicalPlan {
    /// Number of output slots.
    pub fn width(&self) -> usize {
        self.vars.len()
    }
}

/// Logical node variants.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum LogicalNode {
    Scan(Box<LogicalScan>),
    Join(Box<LogicalJoin>),
    /// Residual quals that cannot be pushed lower (above an outer join, HAVING-free post filters).
    Filter(Box<LogicalFilter>),
    Aggregate(Box<LogicalAggregate>),
    Window(Box<LogicalWindow>),
    Project(Box<LogicalProject>),
    Sort(Box<LogicalSort>),
    Limit(Box<LogicalLimit>),
    Distinct(Box<LogicalDistinct>),
    SetOp(Box<LogicalSetOp>),
    LockRows(Box<LogicalLockRows>),
    /// The level's WITH queries read columns from around it ([`crate::plan::BindCtesNode`]).
    BindCtes(Box<LogicalBindCtes>),
}

/// What a leaf scan reads.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ScanSource {
    /// Base table or virtual catalog relation (`is_virtual` = `oid < 16384`).
    Table { table: TableRef, is_virtual: bool },
    /// Base table read through `TABLESAMPLE`: always a sequential scan, never an index path.
    Sample { table: TableRef, sample: Box<TableSample> },
    Subquery(LogicalPlan),
    Function { funcs: Vec<FunctionItem>, with_ordinality: bool },
    Values { rows: Vec<Vec<BoundExpr>> },
    /// CTE reference (`cte_id` indexes `PlannerState::ctes` / `Plan::ctes`).
    Cte { cte_id: u32 },
    /// The working table of the enclosing recursive CTE.
    WorkTable { cte_id: u32 },
    /// A transition table of the running trigger function.
    Transition { name: String, table: TransitionTable },
    /// `SELECT` without FROM: exactly one empty row.
    OneRow,
}

impl ScanSource {
    /// A `Table` source turned into `Sample` when a `TABLESAMPLE` clause is present.
    pub(crate) fn sampled(self, sample: Option<Box<TableSample>>) -> ScanSource {
        match (self, sample) {
            (ScanSource::Table { table, .. }, Some(sample)) => ScanSource::Sample { table, sample },
            (source, _) => source,
        }
    }
}

/// A row security condition of a scan and its security level. The conditions of the statement itself come after all of
/// them.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub level: u32,
    pub qual: BoundExpr,
    /// True once `planner::scan_conditions` has placed `qual` into `LogicalScan::quals`.
    pub merged: bool,
}

/// A leaf scan with its pushed-down quals.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalScan {
    /// Range-table index (1-based) of the entry this scan produces (0 for `OneRow`).
    pub rt_index: u32,
    pub source: ScanSource,
    /// AND-ed conjuncts evaluated by the scan (bind-time terms, only this rt_index's columns plus outer
    /// references).
    pub quals: Vec<BoundExpr>,
    /// Row security conditions, which come first: no function that could tell of a row they hide sees it.
    /// `planner::scan_conditions` puts them in front of `quals`, too.
    pub policies: Vec<Policy>,
    /// The scan needs the rowid slot (UPDATE/DELETE target, FOR UPDATE).
    pub with_rowid: bool,
    /// System columns the statement reads (`attnum` -1..-5), appended after the row identity slot.
    pub system: Vec<i16>,
    /// The columns of the entry the query reads. `None` where nobody collected them: any may be read.
    pub reads: Option<ScanReads>,
}

/// The columns a query reads from one range entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScanReads {
    /// Attribute numbers in ascending order: 0 for the whole row, negative ones for system columns.
    pub columns: Vec<i16>,
    /// Those of `columns` that only the conditions `tested_by` read, as long as the scan still has all of
    /// these: an index that guarantees a condition makes reading its columns unnecessary.
    pub only_tested: Vec<i16>,
    pub tested_by: Vec<BoundExpr>,
    /// Those of `columns` that something else than the scan's own conditions reads.
    pub above: Vec<i16>,
}

/// A join of two logical inputs.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalJoin {
    pub join_type: JoinType,
    pub left: LogicalPlan,
    pub right: LogicalPlan,
    /// Join conditions (`ON` quals and WHERE conjuncts that pushdown moved to this join), AND-ed.
    pub quals: Vec<BoundExpr>,
    /// The right side references columns of the left side (LATERAL): must be a nested loop with
    /// parameters.
    pub lateral: bool,
    /// `(rt_index, attnum)` of the columns read above the join, if the query was searched for them.
    pub above: Option<Vec<(u32, i16)>>,
    /// Set for the joins that stand for the commas of one FROM list: the list, and how many of its items come after
    /// the right side (PG `FromExpr`; `from_collapse_limit` and not `join_collapse_limit` is for these).
    pub from_list: Option<(u32, usize)>,
}

/// Residual filter.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalFilter {
    pub input: LogicalPlan,
    pub quals: Vec<BoundExpr>,
    pub above: Option<Vec<(u32, i16)>>,
}

/// Grouping/aggregation. Output vars: `group_exprs ++ aggrefs` (and the grouping mask when `sets`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalAggregate {
    pub input: LogicalPlan,
    pub group_exprs: Vec<BoundExpr>,
    /// `Some(sets)`: indexes into `group_exprs` per grouping set.
    pub grouping_sets: Option<Vec<Vec<usize>>>,
    /// Distinct `Aggref` expressions (structural equality) used by target list / HAVING / ORDER BY.
    pub aggrefs: Vec<BoundExpr>,
    /// HAVING conjuncts in terms of the aggregate output.
    pub having: Vec<BoundExpr>,
}

/// One window definition with the window functions that use it. Output vars: `input.vars ++ funcs`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalWindow {
    pub input: LogicalPlan,
    pub name: String,
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<SortKeySpec>,
    pub units: FrameUnits,
    pub start: FrameBound,
    pub end: FrameBound,
    pub exclusion: FrameExclusion,
    /// See `FrameSpec`.
    pub frame_is_default: bool,
    pub between: bool,
    /// Distinct `WindowFunc` expressions using this window.
    pub funcs: Vec<BoundExpr>,
    /// Conditions on those functions taken from the query around (`WindowAggNode::run_condition`).
    pub run_condition: Vec<BoundExpr>,
    /// Whether no other window reads this one.
    pub top: bool,
}

/// Projection (target list evaluation). Output vars = `exprs`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalProject {
    pub input: LogicalPlan,
    pub exprs: Vec<BoundExpr>,
    /// Number of leading entries that are real output columns; the remaining ones are junk (ORDER BY /
    /// DISTINCT ON helpers) removed by a final projection after sorting/distinct.
    pub n_visible: usize,
    /// Some `exprs` contain set-returning functions (=> `ProjectSet`).
    pub has_srf: bool,
}

/// Sort.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalSort {
    pub input: LogicalPlan,
    pub keys: Vec<SortKeySpec>,
}

/// LIMIT / OFFSET.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalLimit {
    pub input: LogicalPlan,
    pub count: Option<BoundExpr>,
    pub offset: Option<BoundExpr>,
    pub with_ties: bool,
    /// Sort keys of the input used for WITH TIES comparison.
    pub ties_keys: Vec<SortKeySpec>,
}

/// DISTINCT / DISTINCT ON over the input's output slots.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalDistinct {
    pub input: LogicalPlan,
    /// Slots forming the key (all visible slots for plain DISTINCT).
    pub key_slots: Vec<u32>,
    /// `DISTINCT ON`: the input must be ordered so the first row per key is the wanted one.
    pub on: bool,
}

/// Set operation. `Union` (non-ALL) and `UnionAll` are expressed as `UnionAll` + `LogicalDistinct`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalSetOp {
    pub kind: LogicalSetKind,
    pub left: LogicalPlan,
    pub right: LogicalPlan,
    /// `BoundExpr::collation` of each column.
    pub collations: Vec<pgarbor_common::Oid>,
}

/// Set operation kinds.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogicalSetKind {
    UnionAll,
    Setop(SetOpCmd),
}

/// Top of a query level some of whose WITH queries read outer columns.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalBindCtes {
    pub input: LogicalPlan,
    pub binds: Vec<crate::plan::CteBind>,
}

/// Row locking above a join tree (`FOR UPDATE`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalLockRows {
    pub input: LogicalPlan,
    /// The tables to lock, in this order; the scan of each has `with_rowid`.
    pub tables: Vec<LockedTable>,
    /// The query is a `security_barrier` view: a condition on its rows goes below the locks only if it can tell
    /// nothing of the rows that the view hides.
    pub barrier: bool,
}

/// One table of [`LogicalLockRows`].
#[derive(Clone, Debug, PartialEq)]
pub struct LockedTable {
    pub table: Oid,
    pub rt_index: u32,
    pub strength: LockStrength,
    pub wait: LockWait,
    /// Whose privilege to lock it counts, if not that of the current user.
    pub check_as: Option<Oid>,
}

/// Convenience: the type list of a plan's output.
pub fn out_types(p: &LogicalPlan) -> Vec<TypeId> {
    p.out.iter().map(|c| c.ty).collect()
}

/// `GroupBy` helper: positions of the grouping expressions in the target list (re-exported for the
/// builders).
pub fn group_target_indexes(g: &GroupBy) -> &[usize] {
    &g.exprs
}
