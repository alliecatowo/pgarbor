//! Binding stored catalog expressions and caching the resulting IR per scope and catalog version.
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};

use pgarbor_catalog::model::StoredExpr;
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::coerce::coerce_assignment;
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, BoundArg, ExprCtx};
use pgarbor_sql::binder::stored::{bind_stored_expr, spell_out_row};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_sql::source::SourceMap;
use pgarbor_types::anon_record::RecordShapes;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use crate::context::SessionEnv;

use super::{hash_value, is_timestamp_sensitive_sql};

/// Parse and bind a catalog expression (`StoredExpr::sql`) in the scope of relation `rel_oid`:
/// creates a `BindContext` from `se` (env, `BindSession{database: se.services.database_name()}`,
/// `se.io`, `se.statement_ts`, no declared params) and a throwaway `Binder`
/// (`pgarbor_sql::binder::stored::bind_stored_expr`, `ExprCtx::check()`/`column_default()` as
/// appropriate). Columns bind to `Column{levels_up:0, rt_index:1, attnum}`; apply
/// [`columns_to_input_refs`] to make the result executable over a table row. Class 42 bind errors
/// are reported as they are; any other failure is XX000 `could not bind stored expression`.
pub fn bind_stored_text(se: &SessionEnv, stored: &StoredExpr, rel_oid: Oid) -> Result<BoundExpr> {
    bind_stored_text_as(se, stored, rel_oid, None)
}

/// Like [`bind_stored_text`] for a column DEFAULT: the bound text is assignment-coerced to the
/// column type (PG `build_column_default` / `cookDefault` store the cast; the deparsed text drops
/// the implicit cast, so `nextval()` (bigint) for an int4 column must be recast here or the value
/// has the wrong datum variant).
pub fn bind_column_default_text(
    se: &SessionEnv,
    stored: &StoredExpr,
    rel_oid: Oid,
    col_name: &str,
    col_type: TypeId,
) -> Result<BoundExpr> {
    bind_stored_text_as(se, stored, rel_oid, Some((col_name, col_type)))
}

const BOUND_EXPR_CACHE_MAX: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BoundExprCacheKey {
    database_oid: Oid,
    env_scope: usize,
    catalog_version: CatalogVersion,
    rel_oid: Oid,
    sql_hash: u64,
    sql_len: usize,
    expr_ctx_tag: u8,
    target_type: Option<TypeId>,
    io_hash: u64,
    search_path_hash: u64,
    current_user: Oid,
    temp_namespace: Option<Oid>,
}

struct BoundExprCacheEntry {
    owner: Weak<RecordShapes>,
    io: IoConfig,
    search_path: Vec<Oid>,
    sql: String,
    depends_on: Vec<pgarbor_catalog::model::ObjectAddress>,
    casts: Vec<pgarbor_catalog::model::StoredCast>,
    xml_names: Vec<Vec<String>>,
    shapes: Vec<pgarbor_catalog::model::RelShape>,
    generated_aliases: Vec<String>,
    expr: Arc<BoundExpr>,
}

pub(super) struct BoundExprCache {
    map: HashMap<BoundExprCacheKey, BoundExprCacheEntry>,
    order: VecDeque<BoundExprCacheKey>,
    #[cfg(test)]
    pub(super) hits: std::cell::Cell<u64>,
    #[cfg(test)]
    pub(super) misses: std::cell::Cell<u64>,
}

impl BoundExprCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            #[cfg(test)]
            hits: std::cell::Cell::new(0),
            #[cfg(test)]
            misses: std::cell::Cell::new(0),
        }
    }

    fn get(
        &self,
        key: &BoundExprCacheKey,
        owner: &Arc<RecordShapes>,
        io: &IoConfig,
        search_path: &[Oid],
        stored: &StoredExpr,
    ) -> Option<Arc<BoundExpr>> {
        if let Some(entry) = self.map.get(key)
            && entry.owner.upgrade().is_some_and(|arc| Arc::ptr_eq(&arc, owner))
            && entry.io == *io
            && entry.search_path == search_path
            && entry.sql == stored.sql
            && entry.depends_on == stored.depends_on
            && entry.casts == stored.casts
            && entry.xml_names == stored.xml_names
            && entry.shapes == stored.shapes
            && entry.generated_aliases == stored.generated_aliases
        {
            #[cfg(test)]
            self.hits.set(self.hits.get() + 1);
            return Some(Arc::clone(&entry.expr));
        }
        #[cfg(test)]
        self.misses.set(self.misses.get() + 1);
        None
    }

    fn prune_dead(&mut self) {
        self.map.retain(|_, entry| entry.owner.strong_count() > 0);
        self.order.retain(|k| self.map.contains_key(k));
    }

    fn insert(
        &mut self,
        key: BoundExprCacheKey,
        owner: Weak<RecordShapes>,
        io: IoConfig,
        search_path: Vec<Oid>,
        stored: &StoredExpr,
        expr: Arc<BoundExpr>,
    ) {
        let entry = BoundExprCacheEntry {
            owner,
            io,
            search_path,
            sql: stored.sql.clone(),
            depends_on: stored.depends_on.clone(),
            casts: stored.casts.clone(),
            xml_names: stored.xml_names.clone(),
            shapes: stored.shapes.clone(),
            generated_aliases: stored.generated_aliases.clone(),
            expr,
        };
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.map.entry(key) {
            e.insert(entry);
            return;
        }
        if self.map.len() >= BOUND_EXPR_CACHE_MAX {
            self.prune_dead();
        }
        while self.map.len() >= BOUND_EXPR_CACHE_MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key);
        self.map.insert(key, entry);
    }
}

thread_local! {
    pub(super) static BOUND_EXPR_CACHE: RefCell<BoundExprCache> = RefCell::new(BoundExprCache::new());
    static STORED_TEXT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(super) struct StoredTextGuard;

impl StoredTextGuard {
    pub(super) fn enter() -> Self {
        STORED_TEXT_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self
    }
}

impl Drop for StoredTextGuard {
    fn drop(&mut self) {
        STORED_TEXT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn bound_expr_cache_key(
    se: &SessionEnv,
    shapes: &Arc<RecordShapes>,
    stored: &StoredExpr,
    rel_oid: Oid,
    target_type: Option<TypeId>,
) -> BoundExprCacheKey {
    BoundExprCacheKey {
        database_oid: se.env.database(),
        env_scope: Arc::as_ptr(shapes) as usize,
        catalog_version: se.env.snapshot().version(),
        rel_oid,
        sql_hash: hash_value(stored.sql.as_str()),
        sql_len: stored.sql.len(),
        expr_ctx_tag: u8::from(target_type.is_some()),
        target_type,
        io_hash: hash_value(&se.io),
        search_path_hash: hash_value(se.env.search_path()),
        current_user: se.env.current_user(),
        temp_namespace: se.env.existing_temp_namespace(),
    }
}

fn bind_stored_text_as(
    se: &SessionEnv,
    stored: &StoredExpr,
    rel_oid: Oid,
    target: Option<(&str, TypeId)>,
) -> Result<BoundExpr> {
    let nested = STORED_TEXT_DEPTH.with(|d| d.get() > 0);
    let _guard = StoredTextGuard::enter();
    let ver = se.env.snapshot().version();
    let cacheable = !nested
        && ver.over == 0
        && ver.shared_over == 0
        && se.stored_env.is_none()
        && se.env.renamed_labels().is_empty()
        && !is_timestamp_sensitive_sql(&stored.sql);
    let cache_bundle = if cacheable {
        let shapes = se.env.shared_record_shapes();
        let key = bound_expr_cache_key(se, &shapes, stored, rel_oid, target.map(|(_, ty)| ty));
        if let Some(hit) = BOUND_EXPR_CACHE.with(|c| {
            c.borrow().get(&key, &shapes, &se.io, se.env.search_path(), stored)
        }) {
            return Ok((*hit).clone());
        }
        Some((shapes, key))
    } else {
        None
    };
    let env = se.stored_text_env();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: se.services.database_name() },
        io_config: se.io.clone(),
        statement_timestamp: se.txn_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(&stored.sql);
    let mut binder = Binder::new(&ctx, &src);
    let bound = match bind_stored_expr(&mut binder, stored, rel_oid, ExprCtx::check()) {
        Ok(expr) => expr,
        // Unimplemented features of a stored expression keep their 0A000 so they are not masked.
        Err(e) if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED => return Err(e),
        // An expression that no longer type-checks after `ALTER COLUMN TYPE` reports what parsing
        // it anew reports (class 42), as PG does when it rebuilds constraints and indexes. The
        // position would point into the stored text, so it is dropped.
        Err(mut e) if e.sqlstate.class() == "42" => {
            e.position = None;
            return Err(e);
        }
        Err(_) => return Err(PgError::internal("could not bind stored expression")),
    };
    let bound = match env.snapshot().relation(rel_oid) {
        Some(rel) => spell_out_row(bound, rel_oid, rel.columns.iter().map(|c| (c.name.as_str(), c.type_id, c.dropped)))?,
        None => bound,
    };
    let result = match target {
        None => bound,
        // The text leaves the implicit cast to the column type out; the casts recorded with it do not.
        Some((name, ty)) => {
            let _casts = env.enter_stored_casts(stored);
            coerce_assignment(&mut binder, &BoundArg::new(bound, None), name, ty)?
        }
    };
    if let Some((shapes, key)) = cache_bundle {
        BOUND_EXPR_CACHE.with(|c| {
            c.borrow_mut().insert(
                key,
                Arc::downgrade(&shapes),
                se.io.clone(),
                se.env.search_path().to_vec(),
                stored,
                Arc::new(result.clone()),
            );
        });
    }
    Ok(result)
}

/// Rewrite bind-time `Column{levels_up: 0, rt_index: 1, attnum}` into `InputRef(attnum - 1)` (uses
/// `BoundExpr::transform` from `pgarbor_sql::ir::expr_walk`). Other column references (outer
/// levels, rt_index != 1, whole-row, system columns) are an error XX000 (they cannot occur in
/// stored table expressions). Sub-links are not allowed in stored expressions either.
pub fn columns_to_input_refs(expr: BoundExpr) -> Result<BoundExpr> {
    expr.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
        let BoundExpr { kind, ty, collation } = node;
        match kind {
            ExprKind::Column(c) => {
                if c.levels_up == 0 && c.rt_index == 1 && c.attnum >= 1 {
                    Ok(BoundExpr::input_ref((c.attnum - 1) as u32, ty))
                } else {
                    Err(PgError::internal("could not bind stored expression: unexpected column reference"))
                }
            }
            ExprKind::OuterRef(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_) => {
                Err(PgError::internal("could not bind stored expression: unexpected sub-query or outer reference"))
            }
            other => Ok(BoundExpr { kind: other, ty, collation }),
        }
    })
}
