use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef, SubLinkKind, TargetTable};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

use super::{AggSplit, OutCol, PlanNode, TableRef};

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
// CONTRACT
#[allow(clippy::large_enum_variant, reason = "Public CONTRACT enum CteBodyPlan shared across workspace crates; boxing variants is a cross-crate breaking change.")]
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
