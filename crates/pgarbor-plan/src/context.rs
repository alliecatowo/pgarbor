//! Planner inputs and per-statement state. Fully implemented, frozen (v1).

use std::collections::HashMap;

use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundCte, BoundExpr};
use pgarbor_types::{Datum, IoConfig, TypeId};

use crate::plan::{CteBind, CteDef, SubPlanDef};
use crate::wanted::Wanted;

/// Planner switches (PG `enable_*` GUCs and EXPLAIN needs).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PlanOptions {
    /// For EXPLAIN of a generic plan: the values of the parameters, by which partitions are left out as when it starts.
    pub start_params: Option<Vec<pgarbor_types::Datum>>,
    pub enable_seqscan: bool,
    pub enable_indexscan: bool,
    pub enable_self_join_elimination: bool,
    pub enable_indexonlyscan: bool,
    pub enable_bitmapscan: bool,
    pub enable_tidscan: bool,
    pub enable_hashjoin: bool,
    pub enable_mergejoin: bool,
    pub enable_nestloop: bool,
    pub enable_hashagg: bool,
    pub enable_incremental_sort: bool,
    pub enable_sort: bool,
    pub enable_presorted_aggregate: bool,
    pub enable_group_by_reordering: bool,
    pub enable_distinct_reordering: bool,
    pub enable_material: bool,
    pub enable_memoize: bool,
    /// How long a FROM list may get by merging its parts, how long a list of explicit joins, and from how many items
    /// on the search is not exhaustive (`geqo`, `geqo_threshold`; `usize::MAX` with `geqo` off).
    pub from_collapse_limit: usize,
    pub join_collapse_limit: usize,
    pub geqo_threshold: usize,
    pub enable_partition_pruning: bool,
    pub enable_partitionwise_join: bool,
    pub enable_partitionwise_aggregate: bool,
    pub constraint_exclusion: ConstraintExclusion,
    pub parallel: crate::parallel::ParallelOptions,
    /// Collect EXPLAIN properties (`explain::annotate_plan` runs before setrefs). Set when planning the
    /// inner statement of EXPLAIN.
    pub for_explain: bool,
    /// `EXPLAIN VERBOSE`: affects only property generation (qualified columns, `Output:` lines).
    pub verbose: bool,
    /// Default row estimate for a table without statistics.
    pub default_table_rows: f64,
    /// The share of the rows a cursor is expected to fetch (`cursor_tuple_fraction`) while planning the query of
    /// `DECLARE`; 0 when all rows are read.
    pub cursor_fraction: f64,
    /// The query is that of a `SCROLL` cursor: the plan must support going backwards.
    pub cursor_scroll: bool,
    /// `work_mem` in bytes.
    pub work_mem: f64,
    /// What a hash table may take, in bytes: `work_mem * hash_mem_multiplier`.
    pub hash_mem: f64,
    /// Planner cost constants (`seq_page_cost`, `random_page_cost`, `effective_cache_size`, `cpu_*_cost`).
    pub cost: CostParams,
    /// Session output settings: EXPLAIN prints constants (`'01-01-1997'::date`) the way the session shows them.
    pub io_config: IoConfig,
}

/// Planner cost constants (PG `optimizer/path/costsize.c` and the 6 `EXPLAIN (SETTINGS)` cost GUCs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CostParams {
    pub seq_page_cost: f64,
    pub random_page_cost: f64,
    /// `effective_cache_size` in 8kB disk pages.
    pub effective_cache_size: f64,
    pub cpu_tuple_cost: f64,
    pub cpu_index_tuple_cost: f64,
    pub cpu_operator_cost: f64,
}

impl CostParams {
    pub const DEFAULT: CostParams = CostParams {
        seq_page_cost: 1.0,
        random_page_cost: 4.0,
        effective_cache_size: 524_288.0,
        cpu_tuple_cost: 0.01,
        cpu_index_tuple_cost: 0.005,
        cpu_operator_cost: 0.0025,
    };

    #[inline]
    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }
}

impl Default for CostParams {
    fn default() -> CostParams {
        Self::DEFAULT
    }
}

/// `constraint_exclusion`: which tables are left out of a plan because their constraints contradict the query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintExclusion {
    Off,
    /// The members of inheritance trees.
    Partition,
    On,
}

impl ConstraintExclusion {
    /// The value of the setting: the name `partition` or a boolean.
    pub fn named(setting: &str) -> ConstraintExclusion {
        match setting.to_ascii_lowercase().as_str() {
            "partition" => ConstraintExclusion::Partition,
            "on" | "true" | "yes" | "1" => ConstraintExclusion::On,
            _ => ConstraintExclusion::Off,
        }
    }
}

impl Default for PlanOptions {
    fn default() -> PlanOptions {
        PlanOptions {
            start_params: None,
            enable_seqscan: true,
            enable_indexscan: true,
            enable_self_join_elimination: true,
            enable_indexonlyscan: true,
            enable_bitmapscan: true,
            enable_tidscan: true,
            enable_hashjoin: true,
            enable_mergejoin: true,
            enable_nestloop: true,
            enable_hashagg: true,
            enable_incremental_sort: true,
            enable_sort: true,
            enable_presorted_aggregate: true,
            enable_group_by_reordering: true,
            enable_distinct_reordering: true,
            enable_material: true,
            enable_memoize: true,
            from_collapse_limit: 8,
            join_collapse_limit: 8,
            geqo_threshold: 12,
            enable_partition_pruning: true,
            enable_partitionwise_join: false,
            enable_partitionwise_aggregate: false,
            constraint_exclusion: ConstraintExclusion::Partition,
            for_explain: false,
            verbose: false,
            default_table_rows: 1000.0,
            cursor_fraction: 0.0,
            parallel: Default::default(),
            cursor_scroll: false,
            work_mem: 4_194_304.0,
            hash_mem: 8_388_608.0,
            cost: CostParams::DEFAULT,
            io_config: IoConfig::default(),
        }
    }
}

/// What was written to a table so far. `None` for a table nobody counts.
pub type RowsWrittenFn<'a> = Box<dyn Fn(Oid) -> Result<Option<RowsWritten>> + 'a>;

/// Plan-time evaluator for immutable, non-SRF PL/pgSQL functions with all-constant arguments.
/// Returns `None` cleanly on error or when the function cannot be folded at plan time.
pub type EvalPlpgsqlFn = std::rc::Rc<dyn Fn(Oid, &[Datum], &[TypeId], TypeId, Oid) -> Option<Datum>>;

thread_local! {
    static PLPGSQL_EVAL_STACK: std::cell::RefCell<Vec<(u64, EvalPlpgsqlFn)>> = const { std::cell::RefCell::new(Vec::new()) };
    static PLPGSQL_EVAL_NEXT_ID: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
    static PLPGSQL_EVALUATING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ACTIVE_COST: std::cell::Cell<CostParams> = const { std::cell::Cell::new(CostParams::DEFAULT) };
}

/// RAII guard restoring the previous thread-local [`CostParams`] on drop.
pub struct CostParamsGuard(CostParams);

impl Drop for CostParamsGuard {
    fn drop(&mut self) {
        ACTIVE_COST.with(|c| c.set(self.0));
    }
}

/// Install `params` for the current thread until the returned guard is dropped.
pub fn install_cost_params(params: CostParams) -> CostParamsGuard {
    let prev = ACTIVE_COST.with(|c| {
        let old = c.get();
        c.set(params);
        old
    });
    CostParamsGuard(prev)
}

/// Active planner cost parameters (defaults when no override is installed).
#[inline]
pub fn active_cost_params() -> CostParams {
    ACTIVE_COST.with(std::cell::Cell::get)
}

#[inline]
pub(crate) fn seq_page_cost() -> f64 {
    active_cost_params().seq_page_cost
}

#[inline]
pub(crate) fn random_page_cost() -> f64 {
    active_cost_params().random_page_cost
}

#[inline]
pub(crate) fn effective_cache_size() -> f64 {
    active_cost_params().effective_cache_size
}

#[inline]
pub(crate) fn cpu_tuple_cost() -> f64 {
    active_cost_params().cpu_tuple_cost
}

#[inline]
pub(crate) fn cpu_index_tuple_cost() -> f64 {
    active_cost_params().cpu_index_tuple_cost
}

#[inline]
pub(crate) fn cpu_operator_cost() -> f64 {
    active_cost_params().cpu_operator_cost
}

/// RAII registration removing the scoped [`EvalPlpgsqlFn`] when dropped (safe across out-of-order drops).
pub struct PlpgsqlEvalGuard {
    id: u64,
}

impl Drop for PlpgsqlEvalGuard {
    fn drop(&mut self) {
        PLPGSQL_EVAL_STACK.with(|stack| {
            let mut stack = stack.borrow_mut();
            if let Some(pos) = stack.iter().rposition(|(id, _)| *id == self.id) {
                stack.remove(pos);
            }
        });
    }
}

/// Install a thread-local PL/pgSQL evaluator for the lifetime of the returned guard.
/// Kept off `PlanContext` fields so existing `PlanContext { .. }` constructors remain unchanged.
pub fn install_plpgsql_evaluator(eval: EvalPlpgsqlFn) -> PlpgsqlEvalGuard {
    let id = PLPGSQL_EVAL_NEXT_ID.with(|next| {
        let id = next.get();
        next.set(id.wrapping_add(1).max(1));
        id
    });
    PLPGSQL_EVAL_STACK.with(|stack| stack.borrow_mut().push((id, eval)));
    PlpgsqlEvalGuard { id }
}

/// Invoke the active plan-time PL/pgSQL evaluator, returning `None` if none is installed,
/// if already inside a plan-time PL/pgSQL call (re-entrancy guard), or if evaluation fails.
pub(crate) fn try_eval_plpgsql(
    func: Oid,
    args: &[Datum],
    arg_types: &[TypeId],
    result_ty: TypeId,
    collation: Oid,
) -> Option<Datum> {
    if PLPGSQL_EVALUATING.with(|flag| flag.get()) {
        return None;
    }
    let eval = PLPGSQL_EVAL_STACK.with(|stack| stack.borrow().last().map(|(_, f)| std::rc::Rc::clone(f)))?;
    struct ResetEvaluating;
    impl Drop for ResetEvaluating {
        fn drop(&mut self) {
            PLPGSQL_EVALUATING.with(|flag| flag.set(false));
        }
    }
    PLPGSQL_EVALUATING.with(|flag| flag.set(true));
    let _reset = ResetEvaluating;
    eval(func, args, arg_types, result_ty, collation)
}

/// The table sizes one plan was made with, so that the same plan can be made again.
#[derive(Debug, Default)]
pub struct PlannedSizes(std::cell::RefCell<HashMap<Oid, Option<RowsWritten>>>);

impl PlannedSizes {
    /// The size of `table` when it was first asked for, which `live` tells then.
    pub fn of(&self, table: Oid, live: impl FnOnce() -> Result<Option<RowsWritten>>) -> Result<Option<RowsWritten>> {
        if let Some(known) = self.0.borrow().get(&table) {
            return Ok(*known);
        }
        let now = live()?;
        self.0.borrow_mut().insert(table, now);
        Ok(now)
    }
}

/// Everything `plan()` needs.
pub struct PlanContext<'a> {
    pub env: &'a CatalogEnv,
    /// Final parameter types of the statement (`BindOutput::param_types`).
    pub param_types: Vec<TypeId>,
    /// Parameter VALUES when planning for a specific execution ("custom plan": `Param` nodes may be
    /// folded to constants for index selection). `None` = generic plan: keep `Param`.
    pub param_values: Option<Vec<Datum>>,
    pub options: PlanOptions,
    /// Tells how far tables have grown since ANALYZE or VACUUM counted them. Estimates only: a plan gives the
    /// right rows whatever the size of the table is when it runs.
    pub rows_written: Option<RowsWrittenFn<'a>>,
    /// Notices raised by functions folded at plan time; the caller reports them.
    pub notices: std::cell::RefCell<Vec<pgarbor_common::PgError>>,
    /// Calls of SQL functions are replaced by the function's body.
    pub functions: crate::inline::FunctionInlining<'a>,
}

/// First range index that stands for an aggregate of an enclosing query (see
/// [`PlannerState::outer_aggs`]). Range tables never come near it.
pub const OUTER_AGG_RT: u32 = 1 << 30;
/// First range index that stands for a grouping key that reads no row (see [`PlannerState::fixed_keys`]).
pub const FIXED_KEY_RT: u32 = 1 << 29;

/// One WITH list visible to a query level: the bound CTEs and the first `CteDef` id reserved for its
/// materialized members.
#[derive(Debug)]
pub struct CteScope {
    pub ctes: Vec<BoundCte>,
    pub base: u32,
    /// Query level around the query that owns the WITH list: what an outer reference of a member's body
    /// refers to first, wherever the member is used.
    pub parent_level: Option<u32>,
}

/// What a `Gather` has to know of the plan below it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Below {
    /// Places among the driving scans of the node built last of those that one participant reads as a whole.
    pub serial: Vec<usize>,
    pub append_aware: bool,
}

/// Saved `EXISTS` alternative for a hashed `ANY` sub-plan produced by `try_exists_to_any` so
/// inherited/partitioned child scans can choose the cheaper alternative per child row count
/// (PG `setrefs.c` `fix_alternative_subplan`, `subselect:1138`).
#[derive(Clone, Debug)]
pub struct AltSubPlan {
    pub exists_def: SubPlanDef,
    pub exists_args: Vec<BoundExpr>,
    pub exists_per_probe: f64,
    pub hash_build: f64,
    pub hash_per_probe: f64,
    pub assigned_exists_id: Option<u32>,
}

/// Mutable state threaded through the planner modules for one statement.
pub struct PlannerState<'a> {
    pub ctx: &'a PlanContext<'a>,
    /// The statement may use workers (PG `parallelModeOK`).
    pub(crate) parallel_mode_ok: bool,
    /// Guard preventing `createplan::no_rows` from re-entering `optimizer::paths`.
    pub(crate) in_no_rows: bool,
    /// Of the node that a path built last.
    pub(crate) below: Below,
    /// FROM lists met so far (`LogicalJoin::from_list`).
    pub(crate) from_lists: u32,
    /// Sub-plans created so far (index = `plan_id`).
    pub subplans: Vec<SubPlanDef>,
    /// Inlined `ANY`/`ALL` test expressions for EXPLAIN, keyed by `plan_id` (with `Param(0)` standing
    /// for `(plan).col1`). Stored here rather than on `SubPlanDef` to avoid widening its literal shape.
    pub subplan_tests: HashMap<u32, BoundExpr>,
    /// Deferred `EXISTS` alternatives keyed by the hashed `ANY` `plan_id`.
    pub alt_subplans: HashMap<u32, AltSubPlan>,
    /// Next 0-based PG `glob->subplans` sequence number (shared between sub-plans and materialized CTEs).
    pub next_plan_num: u32,
    /// CTEs planned so far (index = `cte_id`).
    pub ctes: Vec<CteDef>,
    /// What the initplans of the query level being planned cost (`initplans::charged`).
    pub(crate) initplan_cost: f64,
    /// The rows of the first term of each recursive query, by `cte_id`.
    pub(crate) recursion_seeds: std::collections::HashMap<u32, f64>,
    /// For EXPLAIN: `(level, sub-link, sub-plan)` of every conversion (`subplan::name_subplans`).
    pub converted: Vec<(u32, BoundExpr, BoundExpr)>,
    /// Sub-links planned before their node is made, so that a path can be costed with them: level, as written, planned.
    pub(crate) preplanned: Vec<(u32, BoundExpr, BoundExpr)>,
    /// Preplanned `GROUPING(...)` argument expressions `(level, nested, written_arg, planned_arg)` allocated
    /// before `compute_keys` so `GROUPING`'s own sub-plans get PG's earlier `SubPlan N` numbers
    /// without being stolen by grouping keys. `nested` distinguishes `GROUPING(...)` inside a
    /// compound expression (e.g. `CASE WHEN GROUPING(...) = 0`) from a top-level target entry.
    pub(crate) grouping_subplans: Vec<(u32, bool, BoundExpr, BoundExpr)>,
    /// True while processing sub-links inside `GroupingExpr::exprs` so they never collide with `preplanned`.
    pub(crate) in_grouping: bool,
    /// Set while a row comparison with a sub-select is planned: the sub-plan its fields read, once one of them
    /// has been planned.
    pub(crate) row_shared: Option<Option<(std::sync::Arc<pgarbor_sql::ir::BoundQuery>, pgarbor_sql::ir::SubPlanRef)>>,
    pub(crate) planning_ahead: bool,
    /// CTEs of the WITH lists being planned whose bodies read outer columns, with those columns as the level that owns
    /// the list names them (`cte::unregister_ctes` hands them to `BindCtes`).
    pub cte_binds: Vec<CteBind>,
    /// Bound CTE definitions of each enclosing query level (innermost last), for CteScan planning.
    pub cte_scopes: Vec<std::sync::Arc<CteScope>>,
    /// `cte_scopes` as it stood when each query level (index = level id) was entered. Sub-links and
    /// sub-selects are converted to physical plans after `build_query` has left their WITH scopes, so
    /// `planner::plan_logical` re-installs this snapshot while converting a level.
    pub level_cte_scopes: Vec<Vec<std::sync::Arc<CteScope>>>,
    /// What relations the plan names but does not scan require (`Plan::unscanned`).
    pub unscanned: Vec<pgarbor_sql::ir::RulePrivilege>,
    /// Partitioned tables the plan reads partitions of (`Plan::partitioned`).
    pub partitioned: Vec<pgarbor_common::Oid>,
    /// Views the plan reads (for `Plan::view_access`).
    pub view_access: Vec<crate::plan::ViewAccess>,
    /// Grouping expressions whose value is read above the grouping: folding stops at them (`simplify::simplify_expr`).
    pub grouped_values: Vec<BoundExpr>,
    /// Grouping expressions that read columns until a sub-query pulled up made them constant.
    pub pulled_grouping_keys: Vec<BoundExpr>,
    /// Sub-selects that a column of a pulled-up sub-query stood for. PG looks for a window's run condition before
    /// that pull-up, where it still reads the column.
    pub pulled_sublinks: Vec<BoundExpr>,
    /// Who scans each table, for who may see its statistics.
    pub stat_readers: Vec<crate::relstats::StatReader>,
    /// See `Plan::depends_on_role`.
    pub depends_on_role: bool,
    pub dep_relations: Vec<Oid>,
    pub dep_types: Vec<Oid>,
    pub dep_functions: Vec<Oid>,
    /// Range table names of EVERY query level seen so far, indexed by level id (never popped):
    /// (alias, column names by attnum-1). Registered by `build::build_query` via [`PlannerState::enter_level`].
    pub range_names: Vec<Vec<(String, Vec<String>)>>,
    /// The table behind a range entry, by `(level, rt_index)`: EXPLAIN reads the collation of its columns.
    pub(crate) range_tables: std::collections::HashMap<(u32, u32), Oid>,
    /// What the columns of merged sub-queries stand for, by `(level, rt_index)` ([`crate::placeholder`]).
    pub(crate) computed: std::collections::HashMap<(u32, u32), std::rc::Rc<crate::placeholder::Computed>>,
    /// Which `LATERAL` entries read which values of merged sub-queries that are computed at one entry: `(level, value, reader)`.
    pub(crate) value_readers: Vec<(u32, u32, u32)>,
    /// Outer columns referenced inside a `LATERAL` subquery before `pull_up_subqueries` may drop
    /// unused tableless subqueries (PG `find_lateral_references` inspects the raw subquery).
    pub(crate) lateral_reads: std::collections::HashMap<(u32, u32), Vec<pgarbor_sql::ir::BoundExpr>>,
    /// Branch query levels of `LATERAL` `UNION ALL` subqueries (PG `flatten_simple_union_all` makes
    /// their branches appendrel children at the enclosing level, so `levels_up == 1` params are
    /// local `SubPlan` params rather than `InitPlan`s; `join:7239`).
    pub(crate) lateral_setop_branches: std::collections::HashSet<u32>,
    /// Some `FROM` clause has the row of a sub-query without one ([`crate::one_row`]).
    pub(crate) has_one_rows: bool,
    /// Parent query level for resolving correlated references across derived-table boundaries.
    pub level_parents: Vec<Option<u32>>,
    /// Levels of set operations. The binder opens no scope for them: an arm's `levels_up` count skips
    /// the level and goes on to the one around it.
    pub setop_levels: Vec<u32>,
    /// Aggregates of a query that are written inside its sub-selects, in the owning query's terms
    /// (`agg::lift_outer_aggregates`); a reference is `Column{rt_index: OUTER_AGG_RT + index}`.
    pub outer_aggs: Vec<pgarbor_sql::ir::BoundExpr>,
    /// Keys of grouping sets that read no row, such as `now()` (`agg::name_fixed_keys`); a reference to the
    /// key as the groups have it is `Column{rt_index: FIXED_KEY_RT + index}`.
    pub fixed_keys: Vec<pgarbor_sql::ir::BoundExpr>,
    /// Aggregates that stand for such a key as the rows of a group have it, with the key.
    pub(crate) fixed_values: Vec<(pgarbor_sql::ir::BoundExpr, pgarbor_sql::ir::BoundExpr)>,
    /// The grouping keys of each query level, which EXPLAIN shows as the arguments of `GROUPING`.
    pub group_keys: std::collections::HashMap<u32, Vec<pgarbor_sql::ir::BoundExpr>>,
    /// Functionally dependent output columns appended to `group_exprs` for grouping sets
    /// (PG carries them outside `groupingSets`; EXPLAIN omits them from `Hash Key` / `Group Key`).
    pub dependent_group_keys: std::collections::HashMap<u32, Vec<usize>>,
    /// Level ids of the query blocks currently being built (innermost last).
    pub level_stack: Vec<u32>,
    /// Level id stamped on nodes created by [`PlannerState::new_node`]; `planner::plan_logical` sets it to
    /// `LogicalPlan::level` while converting a logical node and restores it afterwards.
    pub cur_level: u32,
    /// Planner scratch by key (module-private bookkeeping).
    pub scratch: HashMap<&'static str, i64>,
    /// `(level, rt_index)` of table scans that include inheritance children / partitions
    /// (`inherit.rs`, amendment pgarbor-plan-05).
    pub inherit_scans: Vec<(u32, u32)>,
    /// By query level and range entry: the entries that `inherit::expand` made for members of inheritance trees. They
    /// follow those of the query in `range_names`.
    pub append_rels: std::collections::BTreeMap<(u32, u32), crate::inherit::AppendRel>,
    /// The bounds of the partitioned tables of the plan.
    /// Partitioned tables scanned partition by partition: by query level and range entry, the columns of the
    /// partition key. Only those with one level of partitions and plain columns as keys.
    pub(crate) partitioned_scans: HashMap<(u32, u32), crate::partition_agg::PartNode>,
    bounds: HashMap<Oid, std::rc::Rc<crate::partprune::PartitionBounds>>,
    /// For EXPLAIN: see `explain_names::stand_ins`, for the node that is shown next.
    pub(crate) stand_ins: HashMap<(u32, u32), u32>,
    /// For EXPLAIN: the range entries, by query level, that no scan of the plan reads because a dummy relation took their
    /// place. Their columns have no table name (PG `select_rtable_names_for_explain` with `ExplainPreScanNode`).
    pub(crate) unshown: std::collections::HashSet<(u32, u32)>,
    /// By query level and range entry: the columns the query names, in that order. Only for EXPLAIN VERBOSE.
    pub named_columns: std::collections::HashMap<(u32, u32), Vec<i16>>,
    /// Some table of the statement has row security conditions (PG `qual_security_level > 0`): the
    /// other conditions of every table are then above level 0.
    pub row_secured: bool,
    /// Levels of the sub-selects that PostgreSQL makes part of the query around them. Only for EXPLAIN.
    pub merged_levels: std::collections::HashSet<u32>,
    /// Levels of the inputs of set operations, each with whether it is one relation without conditions, which
    /// PostgreSQL makes a member of the `UNION ALL` itself (`is_safe_append_member`).
    pub(crate) setop_inputs: std::collections::HashMap<u32, bool>,
    /// `(level, rt_index)` of the views whose conditions must not mix with those of the query around them.
    pub barrier_scans: std::collections::HashSet<(u32, u32)>,
    /// Range entries of locking queries whose rows are copied (see `SubqueryScan::copied`).
    pub copied_scans: std::collections::HashSet<(u32, u32)>,
    /// What the columns of the sub-selects in FROM are called that EXPLAIN shows no node for.
    pub(crate) scan_terms: crate::explain_scan::ScanTerms,
    /// By query level of a data-modifying statement: how its rows of more than one version are laid out. Only for EXPLAIN.
    pub(crate) dml_rows: std::collections::HashMap<u32, crate::explain_rows::DmlRows>,
    /// Query level and range entry of the table an UPDATE or DELETE being planned changes. Its scan becomes the
    /// dummy relation like any other when it can have no rows, unlike the scan of a row lock.
    pub(crate) changed_scan: Option<(u32, u32)>,
    /// By query level and range entry of a sub-select without FROM: its outputs that read no column, by
    /// attnum-1. It runs as a bare `Result`, and EXPLAIN shows a reference to one as `(expression)`.
    pub result_outputs: std::collections::HashMap<(u32, u32), Vec<Option<pgarbor_sql::ir::BoundExpr>>>,
    /// What the nodes above the one that is planned next want of its rows. Taken by the first node that decides
    /// itself what it reads.
    pub wanted: Option<Wanted>,
    /// PG `attr_needed` captured by `optimizer::createplan` (in `needed_order`) for `EXPLAIN (VERBOSE)` `Output:` retention.
    pub(crate) attr_needed: AttrNeededMap,
    /// PG `joinrel->reltarget->exprs` column order captured by `optimizer::createplan` for `EXPLAIN (VERBOSE)`.
    pub(crate) join_target_orders: JoinTargetOrderMap,
    /// The statement has an `ORDER BY` somewhere.
    pub orders_rows: bool,
}

pub(crate) type AttrNeededMap = std::collections::HashMap<u32, Vec<((u32, i16), crate::optimizer::relids::Relids)>>;
pub(crate) type JoinTargetOrderMap = std::collections::HashMap<(u32, Vec<u32>), Vec<(u32, i16)>>;

impl<'a> PlannerState<'a> {
    pub fn new(ctx: &'a PlanContext<'a>) -> PlannerState<'a> {
        PlannerState {
            from_lists: 0,
            parallel_mode_ok: false,
            in_no_rows: false,
            below: Below::default(),
            ctx,
            subplans: Vec::new(),
            subplan_tests: HashMap::new(),
            alt_subplans: HashMap::new(),
            next_plan_num: 0,
            initplan_cost: 0.0,
            recursion_seeds: Default::default(),
            ctes: Vec::new(),
            cte_binds: Vec::new(),
            converted: Vec::new(),
            preplanned: Vec::new(),
            grouping_subplans: Vec::new(),
            in_grouping: false,
            row_shared: None,
            planning_ahead: false,
            wanted: None,
            orders_rows: false,
            result_outputs: Default::default(),
            cte_scopes: Vec::new(),
            level_cte_scopes: Vec::new(),
            partitioned: Vec::new(),
            view_access: Vec::new(),
            grouped_values: Vec::new(),
            pulled_grouping_keys: Vec::new(),
            pulled_sublinks: Vec::new(),
            stat_readers: Vec::new(),
            unscanned: Vec::new(),
            depends_on_role: false,
            dep_relations: Vec::new(),
            dep_types: Vec::new(),
            dep_functions: Vec::new(),
            range_names: Vec::new(),
            range_tables: Default::default(),
            computed: Default::default(),
            value_readers: Vec::new(),
            lateral_reads: Default::default(),
            lateral_setop_branches: Default::default(),
            has_one_rows: false,
            level_parents: Vec::new(),
            setop_levels: Vec::new(),
            outer_aggs: Vec::new(),
            fixed_keys: Vec::new(),
            fixed_values: Vec::new(),
            group_keys: Default::default(),
            dependent_group_keys: Default::default(),
            level_stack: Vec::new(),
            cur_level: 0,
            scratch: HashMap::new(),
            inherit_scans: Vec::new(),
            append_rels: Default::default(),
            partitioned_scans: Default::default(),
            bounds: HashMap::new(),
            stand_ins: HashMap::new(),
            unshown: Default::default(),
            named_columns: Default::default(),
            row_secured: false,
            merged_levels: Default::default(),
            setop_inputs: Default::default(),
            barrier_scans: Default::default(),
            copied_scans: Default::default(),
            scan_terms: Default::default(),
            dml_rows: Default::default(),
            changed_scan: None,
            attr_needed: Default::default(),
            join_target_orders: Default::default(),
        }
    }
    /// The bounds of the partitions of `rel`.
    pub(crate) fn partition_bounds(&mut self, rel: &pgarbor_catalog::model::Relation) -> pgarbor_common::Result<std::rc::Rc<crate::partprune::PartitionBounds>> {
        if let Some(known) = self.bounds.get(&rel.oid) {
            return Ok(known.clone());
        }
        let env = self.ctx.env;
        let bounds = std::rc::Rc::new(crate::partprune::PartitionBounds::of(env, env.snapshot(), rel)?);
        self.bounds.insert(rel.oid, bounds.clone());
        Ok(bounds)
    }
    /// The scan of range entry `rt_index` at query level `level` expands to its inheritance tree.
    pub(crate) fn note_inherit_scan(&mut self, level: u32, rt_index: u32) {
        if !self.inherit_scans.contains(&(level, rt_index)) {
            self.inherit_scans.push((level, rt_index));
        }
    }
    pub fn is_inherit_scan(&self, level: u32, rt_index: u32) -> bool {
        self.inherit_scans.contains(&(level, rt_index))
    }
    /// Register a new query level with its range table names; returns the level id (also pushed on
    /// `level_stack`; pop with [`PlannerState::leave_level`]).
    pub fn enter_level(&mut self, names: Vec<(String, Vec<String>)>) -> u32 {
        let id = self.range_names.len() as u32;
        self.range_names.push(names);
        self.level_parents.push(self.level_stack.last().copied());
        self.level_cte_scopes.push(self.cte_scopes.clone());
        self.level_stack.push(id);
        id
    }
    /// The level `levels_up` query levels out of `level`, counted as the binder counts scopes.
    pub fn level_above(&self, level: u32, levels_up: u32) -> Option<u32> {
        let mut at = level;
        for _ in 0..levels_up {
            at = self.level_parent(at)?;
        }
        Some(at)
    }
    /// How many levels out of `root`, whose plan holds it, a column is that a node of `level` names with `levels_up`;
    /// 0 for a column of that plan. A WITH query put in the place of its reader is not below `root` when that is the
    /// query with the WITH clause or one inside it, but beside it: it is then shallower than where it runs (PG
    /// `inline_cte` shifts the references instead). The members of a set operation are as deep as the set operation.
    pub fn levels_out(&self, level: u32, root: u32, levels_up: u32) -> u32 {
        // The levels from `from` outwards with their distance; the last one is what is around the statement.
        let outwards = |from: u32| {
            let next = |(at, depth): &(Option<u32>, u32)| (*at).map(|l| (self.level_parent(l), depth + 1));
            std::iter::successors(Some((Some(from), 0u32)), next)
        };
        for (at, depth) in outwards(level) {
            if let Some((_, above)) = outwards(root).find(|(l, _)| *l == at) {
                // `at` is where the two ways out meet. A target short of it is inside the plan.
                return if levels_up < depth { 0 } else { above + (levels_up - depth) };
            }
        }
        levels_up
    }
    fn level_parent(&self, level: u32) -> Option<u32> {
        let mut parent = self.level_parents.get(level as usize).copied().flatten()?;
        while self.setop_levels.contains(&parent) {
            parent = self.level_parents.get(parent as usize).copied().flatten()?;
        }
        Some(parent)
    }
    /// Leave the innermost query level (the names stay registered).
    pub fn leave_level(&mut self) {
        self.level_stack.pop();
    }
    /// The innermost query level currently being built (0 when none).
    pub fn current_level(&self) -> u32 {
        self.level_stack.last().copied().unwrap_or(0)
    }
    /// New plan node stamped with `cur_level`.
    pub fn new_node(&self, kind: crate::plan::NodeKind, out: Vec<crate::plan::OutCol>) -> crate::plan::PlanNode {
        let mut n = crate::plan::PlanNode::new(kind, out);
        n.level = self.cur_level;
        n
    }
    /// Record a relation dependency (dedup).
    ///
    /// 55000 `foreign-data wrapper "x" has no handler` for a foreign table: planning needs its wrapper.
    pub fn note_relation(&mut self, oid: Oid) -> pgarbor_common::Result<()> {
        let snap = self.ctx.env.snapshot();
        if snap.relation(oid).is_some_and(|r| r.kind == pgarbor_catalog::model::RelKind::ForeignTable) {
            self.ctx.env.check_foreign_table_access(oid)?;
            if pgarbor_catalog::ddl::foreign::table_handler(snap, oid).is_some() {
                self.note_dependency(oid);
                return Ok(());
            }
            return Err(pgarbor_catalog::ddl::foreign::no_access(snap, oid));
        }
        self.note_dependency(oid);
        Ok(())
    }
    /// Record a relation an expression names, without opening it.
    pub fn note_dependency(&mut self, oid: Oid) {
        if !self.dep_relations.contains(&oid) {
            self.dep_relations.push(oid);
        }
    }
}
