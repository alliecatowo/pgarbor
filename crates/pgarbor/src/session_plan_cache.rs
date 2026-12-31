use std::borrow::Cow;
use std::rc::Rc;

use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result};
use pgarbor_types::TypeId;

use super::cache::{
    ExtendedCacheEntry, PlanCacheGucSnapshot, SimpleCacheEntry, PLAN_CACHE_CAPACITY,
    SESSION_PLAN_CACHES,
};
use super::Session;
use crate::plancache::CachedPlanMeta;
use crate::prepared::GenericPlan;

impl Session {
    /// `(hits, misses)` for this session's bounded LRU Parse+Bind+Plan cache.
    pub fn plan_cache_stats(&self) -> (u64, u64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|c| c.borrow().get(&key).map_or((0, 0), |s| (s.hits, s.misses)))
    }
    pub(crate) fn clear_plan_cache(&self) {
        let key = self.plan_cache_key();
        let _ = SESSION_PLAN_CACHES.try_with(|c| { c.borrow_mut().remove(&key); });
    }
    /// Current [`crate::stmt_log::StmtLogConfig`], cached by `self.guc.generation()`.
    /// When the GUC generation is unchanged, this is a single `u64` compare with zero allocations.
    #[inline]
    pub(crate) fn stmt_log_config(&self) -> crate::stmt_log::StmtLogConfig {
        let generation = self.guc.generation();
        let (cached_gen, cached) = self.stmt_log_cache.get();
        if cached_gen == generation {
            return cached;
        }
        let cfg = crate::stmt_log::StmtLogConfig::from_guc(&self.guc);
        self.stmt_log_cache.set((generation, cfg));
        cfg
    }

    /// Log a statement error to the server log according to `log_min_messages`,
    /// `log_error_verbosity`, and `log_min_error_statement`.
    pub fn log_error_statement(&self, err: &PgError, sql: &str, params_detail: Option<&str>) {
        let cfg = self.stmt_log_config();
        if let Some((_lvl, message)) = cfg.format_error_statement(err, sql, params_detail) {
            crate::database::emit_server_log(&self.db.inner, &message);
        }
    }

    /// Statement text of a prepared statement (for wire-layer error logging).
    pub fn prepared_statement_sql(&self, name: &str) -> Option<&str> {
        self.prepared.get(name).map(|ps| ps.text.as_str())
    }

    /// Statement text of a live portal (for wire-layer error logging).
    pub fn portal_sql(&self, name: &str) -> Option<&str> {
        self.portals.get(name).map(|p| p.text.as_str())
    }

    /// Formatted parameter list (`$1 = ...`) for a live portal, respecting
    /// `log_parameter_max_length_on_error` (default `0`: omit parameters on error) and
    /// `log_min_messages` (for wire-layer error logging). Call *before* executing or describing
    /// a portal because failure/completion may clear it.
    pub fn portal_params_detail(&self, name: &str) -> Option<String> {
        let cfg = self.stmt_log_config();
        let limit = cfg.parameter_max_length_on_error;
        if limit == 0 || cfg.log_min_messages > crate::stmt_log::LogMessageLevel::Error {
            return None;
        }
        let portal = self.portals.get(name)?;
        self.format_portal_params(portal, limit)
    }

    pub(crate) fn plan_cache_guc_snapshot(&self) -> PlanCacheGucSnapshot {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|c| c.borrow_mut().entry(key).or_default().guc_snapshot(&self.guc))
    }

    pub(crate) fn env_guc_epoch(&self) -> Option<u64> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| caches.borrow().get(&key).and_then(|c| c.env_guc_epoch))
    }

    pub(crate) fn set_env_guc_epoch(&self, epoch: Option<u64>) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            map.entry(key).or_default().env_guc_epoch = epoch;
        });
    }

    /// Reuse `self.env` without re-reading/re-parsing ~20 GUCs when the catalog snapshot pointer,
    /// tracked GUC epoch, user/session/database OIDs, and read-only catalog state are all unchanged.
    /// Falls back to full `refresh_env()` on any mismatch.
    pub(crate) fn fast_refresh_env(&mut self, guc_epoch: u64) -> Result<CatalogEnv> {
        let can_fast = self.kept_members.is_empty()
            && self.env.as_ref().is_some_and(|env| {
                env.current_user() == self.user_oid
                    && env.session_user() == self.session_user_oid
                    && env.database() == self.database_oid
                    && matches!(env.as_of_snapshot(), Cow::Borrowed(_))
            })
            && self.txn.as_ref().is_some_and(|t| {
                t.has_snapshot()
                    && !t.has_written()
                    && t.snapshot_with_catalog().is_none()
                    && t.indexed_later().next().is_none()
            })
            && self.env_guc_epoch() == Some(guc_epoch);
        if can_fast {
            let snap = {
                let txn = self
                    .txn
                    .as_mut()
                    .ok_or_else(|| PgError::internal("catalog environment requested without a transaction"))?;
                let kv = txn.kv("SELECT");
                self.db.inner.catalog_cache.snapshot(&kv)?
            };
            if let Some(old) = self.env.as_ref()
                && old.snapshot().ptr_eq(&snap)
                    && old.snapshot().version() == snap.version()
                    && old.snapshot().reads_same_partitions(&snap)
                    && old.committed().is_none_or(|c| c.ptr_eq(&snap))
                {
                    return Ok(old.clone());
                }
        }
        let env = self.refresh_env()?;
        let record_epoch = self.kept_members.is_empty()
            && self.txn.as_ref().is_some_and(|t| {
                t.has_snapshot()
                    && !t.has_written()
                    && t.snapshot_with_catalog().is_none()
                    && t.indexed_later().next().is_none()
            })
            && matches!(env.as_of_snapshot(), Cow::Borrowed(_));
        self.set_env_guc_epoch(record_epoch.then_some(guc_epoch));
        Ok(env)
    }

    /// Look up a cached simple plan and refresh the tracked GUC snapshot in one TLS borrow.
    pub(crate) fn lookup_simple_plan_with_guc(
        &self,
        sql: &str,
    ) -> Option<(Rc<SimpleCacheEntry>, PlanCacheGucSnapshot)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let (last_used, entry) = cache.simple.get_mut(sql)?;
            *last_used = tick;
            let entry = Rc::clone(entry);
            let guc_snap = cache.guc_snapshot(&self.guc);
            Some((entry, guc_snap))
        })
    }

    /// Look up a cached unnamed extended plan and refresh the tracked GUC snapshot in one TLS borrow.
    pub(crate) fn lookup_extended_plan_with_guc(
        &self,
        sql: &str,
        declared: &[TypeId],
    ) -> Option<(u64, Rc<ExtendedCacheEntry>, PlanCacheGucSnapshot)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let entries = cache.extended.get_mut(sql)?;
            let (last_used, hits, entry) = entries.iter_mut().find(|(_, _, e)| e.declared == declared)?;
            *last_used = tick;
            let hits = *hits;
            let entry = Rc::clone(entry);
            let guc_snap = cache.guc_snapshot(&self.guc);
            Some((hits, entry, guc_snap))
        })
    }

    pub(crate) fn record_plan_cache_hit(&self) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.hits += 1;
            }
        });
    }

    pub(crate) fn record_plan_cache_miss(&self) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            map.entry(key).or_default().misses += 1;
        });
    }

    pub(crate) fn remove_simple_plan(&self, sql: &str) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.simple.remove(sql);
            }
        });
    }

    pub(crate) fn insert_simple_plan(&self, sql: String, entry: SimpleCacheEntry) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.entry(key).or_default();
            if !cache.simple.contains_key(&sql) && cache.total_len() >= PLAN_CACHE_CAPACITY {
                cache.evict_one_lru();
            }
            let tick = cache.next_tick();
            cache.simple.insert(sql, (tick, Rc::new(entry)));
        });
    }

    pub(crate) fn lookup_extended_plan(
        &self,
        sql: &str,
        declared: &[TypeId],
    ) -> Option<(u64, Rc<ExtendedCacheEntry>)> {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.get_mut(&key)?;
            let tick = cache.next_tick();
            let entries = cache.extended.get_mut(sql)?;
            let (last_used, hits, entry) = entries.iter_mut().find(|(_, _, e)| e.declared == declared)?;
            *last_used = tick;
            Some((*hits, Rc::clone(entry)))
        })
    }

    pub(crate) fn bump_extended_plan_hit(&self, sql: &str, declared: &[TypeId]) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key) {
                cache.hits += 1;
                if let Some(entries) = cache.extended.get_mut(sql)
                    && let Some((_, hits, _)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        *hits = hits.saturating_add(1);
                    }
            }
        });
    }

    pub(crate) fn remove_extended_plan(&self, sql: &str, declared: &[TypeId]) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key)
                && let Some(entries) = cache.extended.get_mut(sql) {
                    entries.retain(|(_, _, e)| e.declared != declared);
                    if entries.is_empty() {
                        cache.extended.remove(sql);
                    }
                }
        });
    }

    pub(crate) fn insert_extended_plan(&self, sql: String, entry: ExtendedCacheEntry) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            let mut map = caches.borrow_mut();
            let cache = map.entry(key).or_default();
            let exists = cache
                .extended
                .get(&sql)
                .is_some_and(|entries| entries.iter().any(|(_, _, e)| e.declared == entry.declared));
            if !exists && cache.total_len() >= PLAN_CACHE_CAPACITY {
                cache.evict_one_lru();
            }
            let tick = cache.next_tick();
            let entries = cache.extended.entry(sql).or_default();
            if let Some((last_used, hits, existing)) = entries.iter_mut().find(|(_, _, e)| e.declared == entry.declared) {
                *last_used = tick;
                *hits = 0;
                *existing = Rc::new(entry);
            } else {
                entries.push((tick, 0, Rc::new(entry)));
            }
        });
    }

    pub(crate) fn set_extended_generic_plan(
        &self,
        sql: &str,
        declared: &[TypeId],
        generic: GenericPlan,
        generic_cost: f64,
        meta: CachedPlanMeta,
    ) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key)
                && let Some(entries) = cache.extended.get_mut(sql)
                    && let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.generic_plan = Some(generic);
                        updated.generic_cost = Some(generic_cost);
                        updated.meta = meta;
                    }
        });
    }

    pub(crate) fn set_extended_generic_cost(&self, sql: &str, declared: &[TypeId], generic_cost: f64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key)
                && let Some(entries) = cache.extended.get_mut(sql)
                    && let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.generic_plan = None;
                        updated.generic_cost = Some(generic_cost);
                    }
        });
    }

    pub(crate) fn record_extended_custom_plan(&self, sql: &str, declared: &[TypeId], cost: f64) {
        let key = self.plan_cache_key();
        SESSION_PLAN_CACHES.with(|caches| {
            if let Some(cache) = caches.borrow_mut().get_mut(&key)
                && let Some(entries) = cache.extended.get_mut(sql)
                    && let Some((_, _, entry)) = entries.iter_mut().find(|(_, _, e)| e.declared == declared) {
                        let updated = Rc::make_mut(entry);
                        updated.custom_plans = updated.custom_plans.saturating_add(1);
                        updated.total_custom_cost += cost;
                    }
        });
    }
}
