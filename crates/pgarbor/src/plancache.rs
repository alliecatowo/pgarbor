//! Dependency-based cached plan invalidation modeled on PostgreSQL 18.7
//! `src/backend/utils/cache/plancache.c` (`RevalidateCachedQuery`, `CheckCachedPlan`,
//! `PlanCacheRelCallback`, `PlanCacheObjectCallback`, `PlanCacheRoleCallback`).
//!
//! Tracks relation OIDs, type OIDs, function OIDs, resolved `search_path`, role/RLS context,
//! `session_replication_role`, statistics stamp, and optional composite attribute versions
//! for cached plans used by prepared statements, portals, PL/pgSQL statements, and SQL
//! functions.
//!
//! Per PostgreSQL 18.7 `setrefs.c` (`extract_query_dependencies`) and `plancache.c`:
//! * Query-level invalidation (`PlanSource`) drops both the rewritten query and the generic plan.
//! * Generic-plan-only invalidation (e.g. `depends_on_role` role change or planner-only
//!   dependencies such as newly added indexes or statistics) drops only the generic plan.
//! * Folded composite `Const` values do NOT add their composite type OID or backing table OID
//!   to `PlanDeps::relations` / `PlanDeps::types`: altering the row type therefore keeps the
//!   cached plan and its folded datum stamp intact, and deforming/reading that datum after the
//!   `ALTER` raises `22P07` (`row type of datum tuple was altered after the datum's creation`).
use pgarbor_catalog::invalidation::{self, PlanDeps};
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, ResolvedSearchPath};
use pgarbor_common::Oid;
use pgarbor_plan::plan::Plan;
use pgarbor_types::TypeEnv;

/// PG `plancache.c` `choose_custom_plan`: auto mode builds custom plans for the first 5 executions.
pub const CUSTOM_PLAN_LIMIT: i64 = 5;

/// PG default `DEFAULT_CPU_OPERATOR_COST`, used in `cached_plan_cost` for planning effort estimate.
pub const CPU_OPERATOR_COST: f64 = 0.0025;

/// Estimated cost of a cached plan, matching PG 18.7 `plancache.c::cached_plan_cost`.
/// When `include_planner` is true, adds `1000.0 * cpu_operator_cost * (nrelations + 1)` to model
/// the cost of constructing a custom plan on each execution.
pub fn cached_plan_cost(plan: &Plan, include_planner: bool) -> f64 {
    let base = plan.root.est.total_cost;
    let mut result = if base.is_finite() { base } else { 0.0 };
    if include_planner {
        let nrelations = plan.deps.relations.len();
        result += 1000.0 * CPU_OPERATOR_COST * (nrelations as f64 + 1.0);
    }
    result
}

/// Decide whether to build a custom plan or reuse/build a generic plan, matching PG 18.7
/// `plancache.c::choose_custom_plan`:
/// * Statements without parameters always use a generic plan.
/// * `force_generic_plan` / `force_custom_plan` override `auto`.
/// * In `auto` mode, builds custom plans until `CUSTOM_PLAN_LIMIT` (5) custom plans have run;
///   thereafter, tries a generic plan once (`generic_cost == None`) and prefers the generic plan
///   whenever `generic_cost <= avg_custom_cost`.
pub fn choose_custom_plan(
    mode: &str,
    param_count: usize,
    num_custom_plans: i64,
    total_custom_cost: f64,
    generic_cost: Option<f64>,
) -> bool {
    if param_count == 0 {
        return false;
    }
    match mode {
        "force_generic_plan" => false,
        "force_custom_plan" => true,
        _ => {
            if num_custom_plans < CUSTOM_PLAN_LIMIT {
                return true;
            }
            let Some(g_cost) = generic_cost else {
                return false;
            };
            let avg_custom_cost = total_custom_cost / num_custom_plans as f64;
            g_cost > avg_custom_cost
        }
    }
}

/// Snapshot of a composite type's attribute version at plan/fold time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompositeAttrVersion {
    pub type_oid: Oid,
    /// Number of attributes inspected (PG `attnum` upper bound).
    pub natts: usize,
    /// Attribute version (`pg_attver`) of attribute `natts` when recorded.
    pub version: u64,
}

/// Metadata kept alongside a cached plan source and its optional generic plan.
#[derive(Clone, Debug)]
pub struct CachedPlanMeta {
    /// Snapshot the query source was last validated against.
    pub query_snapshot: CatalogSnapshot,
    /// Dependency set for the rewritten query (`extract_query_dependencies`).
    pub query_deps: PlanDeps,
    /// Snapshot the generic plan was last validated against (if one is cached).
    pub plan_snapshot: Option<CatalogSnapshot>,
    /// Dependency set for the generic plan (`PlannedStmt::relationOids` + `invalItems`).
    pub plan_deps: Option<PlanDeps>,
    /// Resolved `search_path` at bind time (`CachedPlanSource.search_path`).
    pub search_path: ResolvedSearchPath,
    /// `(current_user, row_security)` when `depends_on_rls` is true.
    pub rewrite_role: Option<(Oid, bool)>,
    /// `current_user` when the generic plan depends on role (`CachedPlan.planRoleId`).
    pub plan_role: Option<Oid>,
    /// Whether `session_replication_role` was `replica` at bind time.
    pub replica_role: bool,
    /// Composite attribute versions recorded for types explicitly checked by a caller.
    pub attr_versions: Vec<CompositeAttrVersion>,
}

/// Result of revalidating a cached plan entry against the current catalog environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanInvalidation {
    /// Both the rewritten query and the cached generic plan remain valid.
    Valid,
    /// The rewritten query remains valid, but the cached generic plan must be rebuilt.
    ReplanGenericOnly,
    /// The query must be re-analyzed/re-bound and any cached generic plan discarded.
    RebindAndReplan,
}

/// Record the current attribute version of each composite type in `type_oids`.
/// Non-composite types and unknown OIDs are skipped.
pub fn record_composite_attr_versions(env: &dyn TypeEnv, type_oids: &[Oid]) -> Vec<CompositeAttrVersion> {
    let mut out = Vec::new();
    for &oid in type_oids {
        if let Some(now) = env.row_version(oid, usize::MAX) {
            out.push(CompositeAttrVersion { type_oid: oid, natts: now.natts, version: now.version });
        }
    }
    out
}

/// True when any recorded composite attribute version no longer matches `env`.
/// Adding a trailing attribute keeps earlier attributes' versions unchanged; altering an
/// attribute in `1..=natts` bumps its version and returns `true`.
pub fn composite_versions_changed(env: &dyn TypeEnv, recorded: &[CompositeAttrVersion]) -> bool {
    recorded.iter().any(|entry| {
        env.row_version(entry.type_oid, entry.natts)
            .is_none_or(|now| now.version != entry.version)
    })
}

/// Merge `views` into `deps.relations` without duplicating OIDs.
pub fn merge_view_deps(mut deps: PlanDeps, views: &[Oid]) -> PlanDeps {
    for &view in views {
        if !deps.relations.contains(&view) {
            deps.relations.push(view);
        }
    }
    deps
}

/// Decide whether a cached plan source and its optional generic plan remain valid under `env`.
///
/// Mirrors PG 18.7 `RevalidateCachedQuery` + `CheckCachedPlan`:
/// * `debug_discard_caches > 0` forces a full rebind and replan.
/// * A changed `search_path`, RLS rewrite role/setting, or `session_replication_role` forces
///   a full rebind and replan.
/// * Catalog changes touching `query_deps` (or roles/memberships when `rewrite_role` is set)
///   force a full rebind and replan.
/// * Changes touching only `plan_deps`, `plan_role`, or `stats_stamp` invalidate only the
///   generic plan.
pub fn check_validity(
    meta: &CachedPlanMeta,
    env: &CatalogEnv,
    debug_discard_caches: i64,
) -> PlanInvalidation {
    if debug_discard_caches > 0 {
        return PlanInvalidation::RebindAndReplan;
    }
    if meta.search_path != *env.path() {
        return PlanInvalidation::RebindAndReplan;
    }
    if meta.rewrite_role.is_some_and(|role| role != (env.current_user(), env.row_security())) {
        return PlanInvalidation::RebindAndReplan;
    }
    if meta.replica_role != env.replica_role() {
        return PlanInvalidation::RebindAndReplan;
    }

    let new_snap = env.snapshot();
    let query_inv = invalidation::diff(&meta.query_snapshot, new_snap);
    if !query_inv.is_empty() {
        if meta.rewrite_role.is_some() && query_inv.roles {
            return PlanInvalidation::RebindAndReplan;
        }
        if invalidation::plan_is_stale(&meta.query_deps, &query_inv, &meta.query_snapshot, new_snap) {
            return PlanInvalidation::RebindAndReplan;
        }
    }

    if meta.plan_role.is_some_and(|role| role != env.current_user()) {
        return PlanInvalidation::ReplanGenericOnly;
    }

    if let (Some(plan_snap), Some(plan_deps)) = (meta.plan_snapshot.as_ref(), meta.plan_deps.as_ref()) {
        if plan_snap.data().stats_stamp != new_snap.data().stats_stamp {
            return PlanInvalidation::ReplanGenericOnly;
        }
        let plan_inv = invalidation::diff(plan_snap, new_snap);
        if !plan_inv.is_empty() && invalidation::plan_is_stale(plan_deps, &plan_inv, plan_snap, new_snap) {
            return PlanInvalidation::ReplanGenericOnly;
        }
    }

    PlanInvalidation::Valid
}

/// True when a bound portal's plan must be replanned between `old` and `new`.
/// Bound portals ignore `search_path` changes (names were resolved at Bind time); only
/// changes to objects recorded in `deps` trigger replanning.
pub fn portal_needs_replan(deps: &PlanDeps, old: &CatalogSnapshot, new: &CatalogSnapshot) -> bool {
    let inv = invalidation::diff(old, new);
    if inv.is_empty() {
        return false;
    }
    let mut portal_deps = deps.clone();
    portal_deps.uses_search_path = false;
    invalidation::plan_is_stale(&portal_deps, &inv, old, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::search_path::SearchPath;
    use pgarbor_catalog::testing::{bootstrapped, run};
    use pgarbor_types::TypeId;

    fn table_spec(name: &str, col_ty: Oid) -> CreateTableSpec {
        CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::of(col_ty))],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    fn meta_for(env: &CatalogEnv, query_deps: PlanDeps, plan_deps: Option<PlanDeps>) -> CachedPlanMeta {
        let snap = env.snapshot().clone();
        CachedPlanMeta {
            query_snapshot: snap.clone(),
            query_deps,
            plan_snapshot: plan_deps.as_ref().map(|_| snap),
            plan_deps,
            search_path: env.path().clone(),
            rewrite_role: None,
            plan_role: None,
            replica_role: env.replica_role(),
            attr_versions: Vec::new(),
        }
    }

    #[test]
    fn unrelated_ddl_and_const_rowtype_alter_keep_cached_plan() {
        let (mut kv, env) = bootstrapped().expect("bootstrap");
        let env1 = run(&mut kv, &env, |t| t.create_table(&table_spec("t1", 23)).map(|_| ())).expect("t1").1;
        let t1 = env1.snapshot().user_relations().find(|r| r.name == "t1").expect("t1 oid").oid;
        let env2 = run(&mut kv, &env1, |t| t.create_table(&table_spec("t2", 23)).map(|_| ())).expect("t2").1;

        // Plan depends only on t1 (not t2).
        let deps = PlanDeps { relations: vec![t1], types: Vec::new(), functions: Vec::new(), uses_search_path: true };
        let meta = meta_for(&env1, deps.clone(), Some(deps));
        assert_eq!(check_validity(&meta, &env2, 0), PlanInvalidation::Valid);

        // `debug_discard_caches > 0` forces rebind + replan.
        assert_eq!(check_validity(&meta, &env2, 1), PlanInvalidation::RebindAndReplan);

        // Composite Const plan has empty deps: creating/altering t2 keeps it valid.
        let const_deps = PlanDeps { uses_search_path: true, ..PlanDeps::default() };
        let const_meta = meta_for(&env1, const_deps.clone(), Some(const_deps));
        assert_eq!(check_validity(&const_meta, &env2, 0), PlanInvalidation::Valid);
    }

    #[test]
    fn generic_plan_only_dep_and_role_invalidate_only_plan() {
        let (mut kv, env) = bootstrapped().expect("bootstrap");
        let env1 = run(&mut kv, &env, |t| t.create_table(&table_spec("t1", 23)).map(|_| ())).expect("t1").1;
        let t1 = env1.snapshot().user_relations().find(|r| r.name == "t1").expect("t1 oid").oid;
        let env2 = run(&mut kv, &env1, |t| t.create_table(&table_spec("t2", 23)).map(|_| ())).expect("t2").1;
        let t2 = env2.snapshot().user_relations().find(|r| r.name == "t2").expect("t2 oid").oid;
        let env3 = run(&mut kv, &env2, |t| t.create_table(&table_spec("t3", 23)).map(|_| ())).expect("t3").1;

        let qdeps = PlanDeps { relations: vec![t1], ..PlanDeps::default() };
        let pdeps = PlanDeps { relations: vec![t1, t2], ..PlanDeps::default() };
        let mut meta = meta_for(&env2, qdeps, Some(pdeps));
        meta.query_snapshot = env1.snapshot().clone();
        // t3 changed neither t1 nor t2.
        assert_eq!(check_validity(&meta, &env3, 0), PlanInvalidation::Valid);

        // Changing plan role invalidates only the generic plan.
        meta.plan_role = Some(999_999);
        assert_eq!(check_validity(&meta, &env3, 0), PlanInvalidation::ReplanGenericOnly);

        // Changing search_path forces full rebind.
        meta.plan_role = None;
        let alt_path = SearchPath { items: vec![pgarbor_catalog::search_path::SearchPathItem::Name("pg_catalog".into())] };
        let alt_env = CatalogEnv::new(env3.snapshot().clone(), &alt_path, 10).expect("env");
        assert_ne!(meta.search_path, *alt_env.path());
        assert_eq!(check_validity(&meta, &alt_env, 0), PlanInvalidation::RebindAndReplan);
    }

    #[test]
    fn merge_view_deps_deduplicates() {
        let deps = PlanDeps { relations: vec![10, 20], ..PlanDeps::default() };
        let merged = merge_view_deps(deps, &[20, 30]);
        assert_eq!(merged.relations, vec![10, 20, 30]);
    }

    #[test]
    fn choose_custom_plan_matches_pg_cost_rule() {
        // No parameters always chooses generic.
        assert!(!choose_custom_plan("auto", 0, 0, 0.0, None));
        assert!(!choose_custom_plan("force_custom_plan", 0, 0, 0.0, None));

        // Explicit modes override auto.
        assert!(!choose_custom_plan("force_generic_plan", 1, 0, 0.0, Some(9999.0)));
        assert!(choose_custom_plan("force_custom_plan", 1, 10, 100.0, Some(0.0)));

        // Auto mode runs 5 custom plans first.
        assert!(choose_custom_plan("auto", 1, 0, 0.0, None));
        assert!(choose_custom_plan("auto", 1, 4, 40.0, None));

        // After 5 custom plans, unknown generic cost tries generic once.
        assert!(!choose_custom_plan("auto", 1, 5, 50.0, None));

        // Generic chosen iff generic_cost <= avg_custom_cost.
        assert!(!choose_custom_plan("auto", 1, 5, 50.0, Some(9.5)));
        assert!(!choose_custom_plan("auto", 1, 5, 50.0, Some(10.0)));
        assert!(choose_custom_plan("auto", 1, 5, 50.0, Some(10.5)));
    }

    #[test]
    fn cached_plan_cost_includes_pg_planner_overhead() {
        use pgarbor_plan::plan::{Estimate, NodeKind, PlanKind, PlanNode, ResultNode};
        let node = PlanNode {
            kind: NodeKind::Result(ResultNode {
                exprs: Vec::new(),
                one_time_filter: None,
                unscanned: Vec::new(),
            }),
            out: Vec::new(),
            est: Estimate { startup_cost: 0.0, total_cost: 12.5, rows: 1.0, width: 4 },
            props: Vec::new(), hints: Default::default(),
            vars: Vec::new(),
            ordering: Vec::new(),
            level: 0,
        };
        let plan = Plan {
            kind: PlanKind::Select,
            root: node,
            subplans: Vec::new(),
            ctes: Vec::new(),
            output: Vec::new(),
            param_types: Vec::new(),
            deps: PlanDeps { relations: vec![101, 102], ..PlanDeps::default() },
            view_access: Vec::new(),
            unscanned: Vec::new(),
            partitioned: Vec::new(),
            depends_on_role: false,
            catalog_version: pgarbor_catalog::CatalogVersion::default(),
        };
        assert_eq!(cached_plan_cost(&plan, false), 12.5);
        assert!((cached_plan_cost(&plan, true) - (12.5 + 1000.0 * CPU_OPERATOR_COST * 3.0)).abs() < 1e-9);
    }
}
