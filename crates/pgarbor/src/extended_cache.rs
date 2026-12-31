//! Unnamed-statement plan-cache helpers for [`crate::extended`].
use pgarbor_common::Result;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_types::text::encoding::UTF8;

use crate::plancache::{self, CachedPlanMeta, PlanInvalidation};
use crate::prepared::PreparedStatement;
use crate::session::{cacheable_command_name, ExtendedCacheEntry, PlanCacheGucSnapshot, Session};
use crate::txn_block::BlockState;
use crate::types::TypeId;

impl Session {
    /// True when the stored prepared statement matches the session's current catalog snapshot and
    /// tracked GUC epoch with no pending invalidation or role mismatch, allowing `bind_message` to
    /// skip a redundant `ensure_current` clone before `open_portal_with_guc` validates once.
    pub(super) fn prepared_is_current_with_guc(&self, name: &str, guc_snap: &PlanCacheGucSnapshot) -> bool {
        if self.prepared.is_invalidated() {
            return false;
        }
        let (Some(ps), Some(env)) = (self.prepared.get(name), self.env.as_ref()) else {
            return false;
        };
        let Some(old_snap) = ps.bound_snapshot.as_ref() else {
            return false;
        };
        if ps.raw.is_none() {
            return true;
        }
        if guc_snap.discard_caches > 0 || self.env_guc_epoch() != Some(guc_snap.planner_guc_epoch) {
            return false;
        }
        let snap = env.snapshot();
        old_snap.ptr_eq(snap)
            && ps.catalog_version == snap.version()
            && ps.bound_role.is_none()
            && ps.bound_replica == env.replica_role()
            && env.current_user() == self.user_oid
            && env.session_user() == self.session_user_oid
            && env.database() == self.database_oid
            && ps.generic_plan.as_ref().is_none_or(|g| g.role.is_none_or(|r| r == env.current_user()))
    }

    pub(super) fn maybe_populate_extended_generic_plan(
        &mut self,
        sql: &str,
        declared: &[TypeId],
        guc_snap: &PlanCacheGucSnapshot,
    ) {
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return;
        }
        let Some((hits, entry)) = self.lookup_extended_plan(sql, declared) else {
            return;
        };
        if entry.generic_plan.is_some() || entry.generic_cost.is_some() {
            return;
        }
        // For 0-param queries, `open_portal` already built and stored the generic plan on `""`;
        // reuse it directly on the very first execute instead of re-planning a second time.
        let built = match self.prepared.get("").and_then(|p| p.generic_plan.clone()) {
            Some(existing) => existing,
            None if hits > 0 => match self.build_plan(&entry.statement, entry.param_types.clone(), None) {
                Ok(b) => b,
                Err(_) => return,
            },
            None => return,
        };
        let g_cost = plancache::cached_plan_cost(&built.plan, false);
        if !entry.param_types.is_empty() && entry.custom_plans > 0 && !guc_snap.force_generic_plan {
            let avg_custom = entry.total_custom_cost / entry.custom_plans as f64;
            if g_cost > avg_custom {
                // Record the higher generic cost so subsequent unnamed executes stay on custom
                // plans without repeatedly rebuilding and discarding the losing generic plan.
                self.set_extended_generic_cost(sql, declared, g_cost);
                if let Some(ps) = self.prepared.get_mut("") {
                    ps.generic_cost = Some(g_cost);
                    ps.generic_plan = None;
                }
                return;
            }
        }
        if let Some(env) = self.env.as_ref()
            && cacheable_command_name(
                &entry.statement,
                env,
                &built.plan.deps,
                built.plan.depends_on_role,
            )
            .is_some()
            {
                let plan_deps = plancache::merge_view_deps(built.plan.deps.clone(), &entry.views);
                let mut meta = entry.meta.clone();
                meta.query_deps = plan_deps.clone();
                meta.plan_deps = Some(plan_deps);
                meta.plan_role = built.role;
                self.set_extended_generic_plan(sql, declared, built, g_cost, meta);
            }
    }

    /// Restore the unnamed prepared statement from the per-session LRU plan cache when valid.
    /// Returns `Ok(true)` on cache hit, `Ok(false)` on miss/invalidation.
    pub(super) fn try_restore_cached_extended(&mut self, sql: &str, declared: &[TypeId]) -> Result<bool> {
        if self.block == BlockState::Failed
            || !(self.opts.converts_text || self.guc.text_codec().is_ok_and(|c| c.server == UTF8))
            || self.stmt_log_config().any_debug_or_stats()
            || self.guc.auto_explain_config().is_some()
            || self.txn_sampled.get()
        {
            return Ok(false);
        }
        let Some((_, entry, guc_snap)) = self.lookup_extended_plan_with_guc(sql, declared) else {
            return Ok(false);
        };
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return Ok(false);
        }
        if entry.planner_guc_epoch != guc_snap.planner_guc_epoch
            || entry.search_path_raw != guc_snap.search_path_raw
            || entry.current_user != self.user_oid
            || entry.session_user != self.session_user_oid
        {
            self.remove_extended_plan(sql, declared);
            return Ok(false);
        }
        if let Some(txn) = self.txn.as_mut() {
            txn.begin_statement()?;
        }
        let env = self.fast_refresh_env(guc_snap.planner_guc_epoch)?;
        let snap = env.snapshot();
        let temp_present = snap.namespace(self.temp_namespace_oid()).is_some();
        let ptr_valid = snap.ptr_eq(&entry.meta.query_snapshot)
            && entry.meta.plan_snapshot.as_ref().is_none_or(|ps| snap.ptr_eq(ps))
            && entry.meta.rewrite_role.is_none()
            && entry.meta.plan_role.is_none()
            && entry.meta.replica_role == env.replica_role();
        if entry.catalog_version != snap.version()
            || entry.stats_stamp != snap.data().stats_stamp
            || entry.temp_schema_present != temp_present
            || (!ptr_valid
                && plancache::check_validity(&entry.meta, &env, guc_snap.discard_caches)
                    != PlanInvalidation::Valid)
        {
            self.remove_extended_plan(sql, declared);
            return Ok(false);
        }
        if let Err(e) = self.lock_prepared(&entry.statement) {
            if is_catalog_retry(&e) {
                self.remove_extended_plan(sql, declared);
                return Ok(false);
            }
            return Err(e);
        }
        let prepare_time = self.statement_timestamp()?;
        let has_generic = entry.generic_plan.is_some();
        self.prepared.put(PreparedStatement {
            views: entry.views.clone(),
            name: String::new(),
            text: sql.to_string(),
            raw: entry.raw.clone(),
            cursor: None,
            declared: declared.to_vec(),
            param_types: entry.param_types.clone(),
            columns: entry.columns.clone(),
            bound: Some(entry.statement.clone()),
            catalog_version: snap.version(),
            generic_plan: entry.generic_plan.clone(),
            generic_cost: entry.generic_cost,
            from_sql: false,
            prepare_time,
            generic_plans: 0,
            custom_plans: if has_generic { plancache::CUSTOM_PLAN_LIMIT } else { entry.custom_plans },
            total_custom_cost: entry.total_custom_cost,
            query_id: entry.query_id,
            bound_path: env.path().clone(),
            bound_replica: env.replica_role(),
            bound_role: None,
            bound_snapshot: Some(snap.clone()),
        });
        self.bump_extended_plan_hit(sql, declared);
        Ok(true)
    }

    pub(super) fn maybe_cache_extended_unnamed(&mut self, sql: &str, declared: &[TypeId]) {
        if self.block == BlockState::Failed
            || !(self.opts.converts_text || self.guc.text_codec().is_ok_and(|c| c.server == UTF8))
            || self.stmt_log_config().any_debug_or_stats()
            || self.guc.auto_explain_config().is_some()
            || self.txn_sampled.get()
        {
            return;
        }
        let guc_snap = self.plan_cache_guc_snapshot();
        if guc_snap.discard_caches > 0 || guc_snap.force_custom_plan {
            return;
        }
        let Some(ps) = self.prepared.get("") else {
            return;
        };
        let Some(statement) = ps.bound.clone() else {
            return;
        };
        if ps.bound_role.is_some() {
            return;
        }
        let Some(env) = self.env.as_ref() else {
            return;
        };
        let snap = env.snapshot().clone();
        let deps = pgarbor_catalog::invalidation::PlanDeps {
            relations: ps.views.clone(),
            types: Vec::new(),
            functions: Vec::new(),
            uses_search_path: true,
        };
        let Some(_) = cacheable_command_name(&statement, env, &deps, false) else {
            return;
        };
        let meta = CachedPlanMeta {
            query_snapshot: snap.clone(),
            query_deps: deps.clone(),
            plan_snapshot: Some(snap.clone()),
            plan_deps: Some(deps),
            search_path: env.path().clone(),
            rewrite_role: None,
            plan_role: None,
            replica_role: env.replica_role(),
            attr_versions: Vec::new(),
        };
        self.insert_extended_plan(
            sql.to_string(),
            ExtendedCacheEntry {
                declared: declared.to_vec(),
                raw: ps.raw.clone(),
                statement,
                param_types: ps.param_types.clone(),
                columns: ps.columns.clone(),
                views: ps.views.clone(),
                query_id: ps.query_id,
                generic_plan: ps.generic_plan.clone(),
                generic_cost: ps.generic_cost,
                custom_plans: ps.custom_plans,
                total_custom_cost: ps.total_custom_cost,
                meta,
                catalog_version: snap.version(),
                stats_stamp: snap.data().stats_stamp,
                search_path_raw: guc_snap.search_path_raw,
                planner_guc_epoch: guc_snap.planner_guc_epoch,
                current_user: self.user_oid,
                session_user: self.session_user_oid,
                temp_schema_present: snap.namespace(self.temp_namespace_oid()).is_some(),
            },
        );
    }
}
