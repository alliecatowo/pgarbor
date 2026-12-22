//! [`CatalogEnv`]: a snapshot plus the session's resolved search_path and roles. This is the
//! object the binder, planner, executor and virtual relations hold: it implements
//! `pgarbor_types::TypeEnv` (`crate::typeenv`, CAT-05) and the name-resolution API
//! (`crate::resolve`, CAT-04). Cheap to clone (Arc'd parts). Fully implemented.
use crate::search_path::{resolve_search_path, ResolvedSearchPath, SearchPath};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::anon_record::RecordShapes;
use std::sync::Arc;

/// Snapshot + session naming context.
// CONTRACT
#[derive(Clone, Debug)]
pub struct CatalogEnv {
    snapshot: CatalogSnapshot,
    path: Arc<ResolvedSearchPath>,
    current_user: Oid,
    session_user: Oid,
    database: Oid,
    /// The `row_security` GUC (amendment pgarbor-catalog-policies-rules); `true` unless the session set it off.
    row_security: bool,
    /// The `check_function_bodies` GUC; `false` skips SQL and PL/pgSQL body validation at CREATE FUNCTION.
    check_function_bodies: bool,
    /// Set while re-binding stored query text (`stored_names`).
    pub(crate) stored: Option<crate::stored_names::Frames>,
    /// Conversions recorded by the stored expressions being re-bound, innermost last.
    pub(crate) stored_casts: crate::stored_names::CastFrames,
    /// Catalog as last committed, to tell apart enum labels this transaction added itself.
    committed: Option<CatalogSnapshot>,
    /// Anonymous record descriptors of the owning session (`TypeEnv::record_shapes`).
    pub(crate) record_shapes: Arc<RecordShapes>,
}

impl CatalogEnv {
    /// Resolve `search_path` for `current_user` (its name looked up in the snapshot; an unknown
    /// role resolves `$user` to nothing) and build the env. Database = `postgres` (5).
    pub fn new(snapshot: CatalogSnapshot, search_path: &SearchPath, current_user: Oid) -> Result<CatalogEnv> {
        let user_name = snapshot.role_name(current_user).unwrap_or("").to_string();
        let resolved = resolve_search_path(&snapshot, search_path, &user_name, None)?;
        Ok(CatalogEnv::with_resolved(snapshot, resolved, current_user))
    }

    /// Build from an already resolved path (session_user = current_user, database = 5).
    pub fn with_resolved(snapshot: CatalogSnapshot, path: ResolvedSearchPath, current_user: Oid) -> CatalogEnv {
        CatalogEnv {
            snapshot,
            path: Arc::new(path),
            current_user,
            session_user: current_user,
            database: crate::builtin::POSTGRES_DATABASE,
            row_security: true,
            check_function_bodies: true,
            stored: None,
            stored_casts: Default::default(),
            committed: None,
            record_shapes: Arc::default(),
        }
    }

    /// Builtin default path ([pg_catalog, public]) as the bootstrap superuser. For tests/bootstrap.
    pub fn with_default_path(snapshot: CatalogSnapshot) -> CatalogEnv {
        CatalogEnv::with_resolved(snapshot, ResolvedSearchPath::builtin_default(), crate::builtin::BOOTSTRAP_SUPERUSER)
    }

    /// Same session context over a different snapshot (after DDL / invalidation). The search path is
    /// NOT re-resolved; callers that changed schemas must call `new` again (PG recomputes the path
    /// on every namespace invalidation; pgarbor does it per statement in the session layer).
    pub fn with_snapshot(&self, snapshot: CatalogSnapshot) -> CatalogEnv {
        CatalogEnv { snapshot, ..self.clone() }
    }

    /// Same env resolving the names of the stored text `sql` by its recorded dependencies `deps`
    /// instead of the search_path (`stored_names`).
    pub fn for_stored_text(&self, sql: &str, deps: &[crate::model::ObjectAddress]) -> CatalogEnv {
        let catalog_only = ResolvedSearchPath {
            explicit: Vec::new(),
            effective: vec![crate::builtin::PG_CATALOG_NAMESPACE],
            effective_for_relations: vec![crate::builtin::PG_CATALOG_NAMESPACE],
            creation_namespace: None,
            temp_namespace: self.path.temp_namespace,
        };
        CatalogEnv {
            path: Arc::new(catalog_only),
            stored: Some(crate::stored_names::frames(sql, deps)),
            ..self.clone()
        }
    }

    /// Same env acting as `user`: everything else is kept, and `path` is resolved again because
    /// `$user` and schema USAGE depend on the user.
    pub fn with_current_user(&self, user: Oid, path: &SearchPath) -> Result<CatalogEnv> {
        let user_name = self.snapshot.role_name(user).unwrap_or("");
        let resolved = resolve_search_path(&self.snapshot, path, user_name, self.path.temp_namespace)?;
        Ok(CatalogEnv { path: Arc::new(resolved), current_user: user, ..self.clone() })
    }

    /// Same env with explicit session user / database.
    pub fn with_session(mut self, session_user: Oid, database: Oid) -> CatalogEnv {
        self.session_user = session_user;
        self.database = database;
        self
    }

    /// Same env with the `check_function_bodies` setting.
    pub fn with_check_function_bodies(mut self, on: bool) -> CatalogEnv {
        self.check_function_bodies = on;
        self
    }

    /// The `check_function_bodies` GUC as of statement start.
    pub fn check_function_bodies(&self) -> bool {
        self.check_function_bodies
    }

    /// Same env with the `row_security` setting.
    pub fn with_record_shapes(mut self, shapes: Arc<RecordShapes>) -> CatalogEnv {
        self.record_shapes = shapes;
        self
    }

    /// The registry to hand to another environment of the same session.
    pub fn shared_record_shapes(&self) -> Arc<RecordShapes> {
        self.record_shapes.clone()
    }

    pub fn with_row_security(mut self, on: bool) -> CatalogEnv {
        self.row_security = on;
        self
    }

    /// Same env with the last committed catalog of the branch. Without it every label of the
    /// snapshot counts as committed.
    pub fn with_committed(mut self, committed: Option<CatalogSnapshot>) -> CatalogEnv {
        self.committed = committed;
        self
    }

    /// The last committed catalog set by [`CatalogEnv::with_committed`].
    pub fn committed(&self) -> Option<&CatalogSnapshot> {
        self.committed.as_ref()
    }

    /// The `row_security` GUC as of statement start.
    pub fn row_security(&self) -> bool {
        self.row_security
    }

    pub fn snapshot(&self) -> &CatalogSnapshot {
        &self.snapshot
    }
    pub fn path(&self) -> &ResolvedSearchPath {
        &self.path
    }
    /// Effective search order for types/functions/operators.
    pub fn search_path(&self) -> &[Oid] {
        &self.path.effective
    }
    pub fn current_user(&self) -> Oid {
        self.current_user
    }
    pub fn session_user(&self) -> Oid {
        self.session_user
    }
    pub fn database(&self) -> Oid {
        self.database
    }
    /// Unqualified-CREATE target, or 3F000 `no schema has been selected to create in`.
    pub fn creation_namespace(&self) -> Result<Oid> {
        self.path.creation_namespace.ok_or_else(crate::errors::no_schema_selected)
    }
}
