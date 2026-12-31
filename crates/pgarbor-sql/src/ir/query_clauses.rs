//! Query clauses, set operations, CTEs, and [`BoundQuery`] / [`BoundSelect`].

use std::sync::Arc;

use pgarbor_common::Oid;
use pgarbor_types::TypeId;

use super::{FromItem, OutputColumn, RangeEntry, TargetEntry};
use crate::ir::expr::{BoundExpr, OpRef, SortExpr};

/// How a query level is locked (`FOR UPDATE` ...). PG `LockClauseStrength`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockStrength {
    Update,
    NoKeyUpdate,
    Share,
    KeyShare,
}

impl LockStrength {
    /// `FOR UPDATE` etc., as PostgreSQL writes the clause in messages (`LCS_asString`).
    pub fn clause(self) -> &'static str {
        match self {
            LockStrength::Update => "FOR UPDATE",
            LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
            LockStrength::Share => "FOR SHARE",
            LockStrength::KeyShare => "FOR KEY SHARE",
        }
    }
}

/// `NOWAIT` / `SKIP LOCKED`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWait {
    Block,
    NoWait,
    SkipLocked,
}

/// `FOR UPDATE [OF t] [NOWAIT|SKIP LOCKED]`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct LockingClause {
    pub strength: LockStrength,
    pub wait: LockWait,
    /// Range-table indexes (of the select that owns the clause) to lock; empty = all.
    pub of: Vec<u32>,
}

/// Which grouping a SELECT performs. `exprs` are indexes into the target list.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupBy {
    /// Distinct grouping expressions (target-list indexes), in first-appearance order.
    pub exprs: Vec<usize>,
    /// `None` = plain `GROUP BY exprs` (or no GROUP BY). `Some(sets)` = GROUPING SETS / ROLLUP /
    /// CUBE expanded to explicit sets; each set lists indexes into `exprs`. `GROUP BY ()` is
    /// `Some(vec![vec![]])`.
    pub sets: Option<Vec<Vec<usize>>>,
    /// With `sets`: the clause as it was written, for the text of a stored query.
    pub written: Vec<GroupingItem>,
    /// `GROUP BY DISTINCT`: `sets` holds no set twice.
    pub distinct: bool,
}

/// One item of a `GROUP BY` with grouping sets; the numbers are indexes into `GroupBy::exprs`.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupingItem {
    /// Plain keys; inside `Sets` one set (`()` is empty).
    Keys(Vec<usize>),
    Rollup(Vec<Vec<usize>>),
    Cube(Vec<Vec<usize>>),
    /// Never holds another `Sets`: PostgreSQL merges a nested list into the one around it.
    Sets(Vec<GroupingItem>),
}

/// SELECT DISTINCT forms.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DistinctSpec {
    None,
    /// `SELECT DISTINCT`: all non-junk target entries.
    All,
    /// `SELECT DISTINCT ON (e1, e2)`: target-list indexes, in written order.
    On(Vec<usize>),
}

/// Window frame mode.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

/// One frame boundary.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    /// `N PRECEDING`: offset expression already coerced (int8 for ROWS/GROUPS; the ordering
    /// column's "offset type" for RANGE, e.g. interval for timestamps).
    Preceding(BoundExpr),
    CurrentRow,
    Following(BoundExpr),
    UnboundedFollowing,
}

/// `EXCLUDE ...`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameExclusion {
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

/// A window definition (`WINDOW w AS (...)` or an inline `OVER (...)`). PG `WindowClause`.
/// A named reference with modifications is merged by the binder, so a `WindowDef` is always
/// complete.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WindowDef {
    pub name: Option<String>,
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<SortExpr>,
    pub units: FrameUnits,
    pub start: FrameBound,
    pub end: FrameBound,
    pub exclusion: FrameExclusion,
    /// The frame was not written: default `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`
    /// (with ORDER BY) or the whole partition (without). EXPLAIN / deparse omit default frames.
    pub frame_is_default: bool,
    /// The frame was written with `BETWEEN`; `ROWS UNBOUNDED PRECEDING` is deparsed as it was written.
    pub between: bool,
    /// The named window this one copies (`OVER (w ...)`, `v AS (w ...)`), for the deparser.
    pub copies: Option<String>,
    /// The ORDER BY is the copied window's.
    pub copied_order: bool,
}

/// One ORDER BY key of a query. `target_idx` indexes the body's target list (SELECT) or output
/// columns (VALUES / set operations).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub target_idx: usize,
    pub descending: bool,
    pub nulls_first: bool,
    /// `ORDER BY x USING op`.
    pub using_op: Option<OpRef>,
}

/// A simple SELECT block (FROM / WHERE / GROUP BY / HAVING / DISTINCT / windows / projection).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundSelect {
    pub range_table: Vec<RangeEntry>,
    /// Top-level comma-separated FROM items (implicitly cross-joined). Empty = `SELECT` without FROM
    /// (one row).
    pub from: Vec<FromItem>,
    pub where_: Option<BoundExpr>,
    /// Projection list including junk entries (module docs).
    pub target_list: Vec<TargetEntry>,
    pub group_by: GroupBy,
    pub having: Option<BoundExpr>,
    pub distinct: DistinctSpec,
    pub windows: Vec<WindowDef>,
    /// Any `Aggref` with `levels_up == 0` in target list / having / order keys (=> grouped query
    /// even without GROUP BY).
    pub has_aggs: bool,
    pub has_windows: bool,
    /// A set-returning function appears in the target list (planner adds a ProjectSet).
    pub has_target_srfs: bool,
    /// Any sub-link anywhere in the block.
    pub has_sublinks: bool,
}

/// `VALUES (..), (..)` after common-type resolution: every cell of column `i` already coerced to
/// `types[i]`. May contain `SetToDefault` only when it is an INSERT source.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundValues {
    pub rows: Vec<Vec<BoundExpr>>,
    pub types: Vec<TypeId>,
}

/// UNION / INTERSECT / EXCEPT.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

/// A set operation. Both children's output columns have been coerced to `types` by the binder
/// (casts inserted into the children's target lists / VALUES cells; PG `coerce_setop_columns`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SetOpBody {
    pub op: SetOpKind,
    /// `ALL`: keep duplicates.
    pub all: bool,
    pub left: Box<BoundQuery>,
    pub right: Box<BoundQuery>,
    /// Result column types (common types) and names (the left child's names).
    pub types: Vec<TypeId>,
    /// Collation of each output column, with the values of `BoundExpr::collation`; empty until
    /// `binder::collation` sets it.
    pub collations: Vec<Oid>,
}

/// Query body variants.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum QueryBody {
    Select(Box<BoundSelect>),
    Values(BoundValues),
    SetOp(SetOpBody),
}

/// Body of a CTE: a query, or a data-modifying statement with RETURNING.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum CteBody {
    /// Shared: every nested `WITH` scope the planner opens holds its CTEs.
    Query(Arc<BoundQuery>),
    /// `WITH x AS (INSERT/UPDATE/DELETE ... RETURNING ...)`; always a `BoundStatement::Insert|Update|Delete`.
    Modify(Box<crate::ir::stmt::BoundStatement>),
}

/// One `WITH` item. PG `CommonTableExpr`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCte {
    pub name: String,
    /// Output columns after any column-alias list.
    pub columns: Vec<OutputColumn>,
    pub body: CteBody,
    /// Declared `WITH RECURSIVE` AND actually self-referencing: the body is
    /// `SetOp(Union)` whose left child is the non-recursive term and right child the recursive term
    /// (which contains a `RangeKind::Cte { recursive_self: true }` entry).
    pub recursive: bool,
    /// `MATERIALIZED` (Some(true)), `NOT MATERIALIZED` (Some(false)) or unspecified.
    pub materialized: Option<bool>,
    /// Number of references (>1 forces materialization when unspecified; 0 allowed for DML CTEs).
    pub ref_count: u32,
    /// The `SEARCH` / `CYCLE` clauses already rewritten into `body`, kept so that a stored definition
    /// prints as written.
    pub search_cycle: Option<Box<SearchCycle>>,
    /// How many of `columns` were named by a column-alias list, which a stored definition prints back.
    pub aliases: usize,
    /// What the statement as written needs on its target when a rule put another in its place as the body.
    pub requires: Vec<crate::ir::RulePrivilege>,
}

/// The `SEARCH` / `CYCLE` clauses of a recursive WITH item. PG `CTESearchClause` / `CTECycleClause`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SearchCycle {
    pub search: Option<SearchClause>,
    pub cycle: Option<CycleClause>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SearchClause {
    pub breadth: bool,
    pub columns: Vec<String>,
    pub sequence: String,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CycleClause {
    pub columns: Vec<String>,
    pub mark: String,
    pub path: String,
}

/// A complete query expression (what appears in parentheses, in a view, in INSERT ... SELECT).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundQuery {
    pub ctes: Vec<BoundCte>,
    pub body: QueryBody,
    /// Result columns (non-junk), the RowDescription source.
    pub output: Vec<OutputColumn>,
    pub order_by: Vec<SortKey>,
    /// `LIMIT n` / `FETCH FIRST n ROWS` (int8; NULL or absent = no limit).
    pub limit: Option<BoundExpr>,
    pub offset: Option<BoundExpr>,
    /// `FETCH FIRST n ROWS WITH TIES`.
    pub limit_with_ties: bool,
    /// The clause was written `LIMIT ALL` (or `LIMIT NULL`): no limit, but PG's parse tree keeps the NULL
    /// count, so the stored view definition prints it back.
    pub limit_all: bool,
    pub locking: Vec<LockingClause>,
}

impl BoundQuery {
    /// Number of non-junk output columns.
    pub fn width(&self) -> usize {
        self.output.len()
    }
    /// Output column types.
    pub fn output_types(&self) -> Vec<TypeId> {
        self.output.iter().map(|c| c.ty).collect()
    }
    /// The simple SELECT block if the body is one.
    pub fn as_select(&self) -> Option<&BoundSelect> {
        match &self.body {
            QueryBody::Select(s) => Some(s),
            _ => None,
        }
    }
}

impl BoundSelect {
    /// An empty block (no FROM, no targets).
    pub fn empty() -> BoundSelect {
        BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            target_list: Vec::new(),
            group_by: GroupBy::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        }
    }
    /// Non-junk target entries.
    pub fn visible_targets(&self) -> impl Iterator<Item = &TargetEntry> {
        self.target_list.iter().filter(|t| !t.junk)
    }
}

/// Name of the range entry holding the rows a rule's action reads. No query can write it.
pub const RULE_ROWS_ALIAS: &str = "*rule_rows*";
