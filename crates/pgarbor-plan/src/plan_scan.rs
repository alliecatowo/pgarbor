use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef, TableSample, TransitionTable};
use pgarbor_types::TypeId;

use super::{PlanNode, TableRef};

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
