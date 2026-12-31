//! Planner options, cost parameters, and thread-local evaluation hooks for [`super`].
use pgarbor_common::{Oid, Result};
use pgarbor_catalog::model::stats::RowsWritten;
use pgarbor_types::{Datum, IoConfig, TypeId};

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
