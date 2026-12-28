//! [`CatalogEnv`]: a snapshot plus the session's resolved search_path and roles. This is the
//! object the binder, planner, executor and virtual relations hold: it implements
//! `pgarbor_types::TypeEnv` (`crate::typeenv`, CAT-05) and the name-resolution API
//! (`crate::resolve`, CAT-04). Cheap to clone (Arc'd parts). Fully implemented.
use crate::search_path::{resolve_search_path, ResolvedSearchPath, SearchPath};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::anon_record::RecordShapes;
use std::sync::Arc;

/// `(parent, children)` of plain inheritance, see [`CatalogEnv::with_kept_members`].
pub type KeptMembers = std::sync::Arc<Vec<(Oid, Vec<Oid>)>>;

/// Snapshot + session naming context.
// CONTRACT
#[derive(Clone, Debug)]
pub struct CatalogEnv {
    snapshot: CatalogSnapshot,
    kept_members: KeptMembers,
    /// The `search_path` setting behind `path`; `None` when the caller fixed the path itself.
    setting: Option<Arc<SearchPath>>,
    path: Arc<ResolvedSearchPath>,
    /// What stored text sees instead of `path`: `pg_catalog` alone.
    stored_path: Arc<ResolvedSearchPath>,
    current_user: Oid,
    session_user: Oid,
    database: Oid,
    /// The `row_security` GUC (amendment pgarbor-catalog-policies-rules); `true` unless the session set it off.
    row_security: bool,
    /// `session_replication_role = replica` (PG `SessionReplicationRole`): rules enabled `R` fire, `O` do not.
    replica_role: bool,
    restricted_kinds: (bool, bool),
    /// The `check_function_bodies` GUC; `false` skips SQL and PL/pgSQL body validation at CREATE FUNCTION.
    check_function_bodies: bool,
    /// The `standard_conforming_strings` GUC; `false` lexes plain `'...'` literals of PL/pgSQL bodies with backslash escapes.
    standard_strings: bool,
    escape_string_warning: bool,
    /// The `icu_validation_level` GUC; `None` = `disabled`.
    icu_validation_level: Option<Severity>,
    /// `plpgsql.extra_errors` and `plpgsql.extra_warnings` as bits (`CatalogEnv::XCHECK_*`).
    plpgsql_extra_errors: u8,
    plpgsql_extra_warnings: u8,
    /// The output GUCs (DateStyle, TimeZone, ...) that printed definitions re-bind and print with.
    io_config: pgarbor_types::IoConfig,
    /// Non-empty while re-binding stored text (`stored_names`).
    pub(crate) stored: crate::stored_names::NameFrames,
    /// Conversions recorded by the stored expressions being re-bound, innermost last.
    pub(crate) stored_casts: crate::stored_names::CastFrames,
    /// Catalog as last committed, to tell apart enum labels this transaction added itself.
    committed: Option<CatalogSnapshot>,
    /// See [`CatalogEnv::with_transaction_catalog`].
    transaction_catalog: Option<CatalogSnapshot>,
    /// See [`CatalogEnv::with_shown_catalog`].
    shown_catalog: Option<CatalogSnapshot>,
    /// See [`CatalogEnv::with_indexed_later`].
    indexed_later: Vec<Oid>,
    /// The ids in flight when the transaction's snapshot was taken: the first id past the finished ones, and
    /// those below it that still ran.
    snapshot_xids: Option<(u64, Vec<u64>)>,
    changed_catalog: bool,
    /// Catalogs of other branches; `None` without a database behind the environment.
    branch_catalogs: Option<crate::branch_read::BranchCatalogsRef>,
    /// Anonymous record descriptors of the owning session (`TypeEnv::record_shapes`).
    pub(crate) record_shapes: Arc<RecordShapes>,
    pub(crate) collations: crate::open_collations::OpenCollations,
    /// The table a CREATE TABLE is binding expressions for (`pending`).
    pub(crate) pending: crate::pending::PendingSlot,
    /// `TypeEnv::reg_as_oid`.
    pub(crate) reg_as_oid: bool,
    /// `TypeEnv::reads_role_oids`.
    pub(crate) reads_role_oids: bool,
    /// The `reg*` values whose names have been looked up for output, when a caller asks.
    pub(crate) reg_seen: Option<RegSeen>,
    /// Prints stored definitions for this session (`printer`).
    pub(crate) printer: Option<Arc<dyn crate::printer::DefinitionPrinter>>,
    /// A catalog scan is listing definitions ([`CatalogEnv::for_listing`]).
    pub(crate) listing: bool,
}

/// What decides how names in SQL text bind: two environments with the same context give the same
/// text the same meaning. Holds no catalog alive.
#[derive(Clone, Debug)]
pub struct BindingContext {
    snapshot: std::sync::Weak<crate::snapshot::SnapshotInner>,
    path: Arc<ResolvedSearchPath>,
    current_user: Oid,
    session_user: Oid,
    row_security: bool,
    replica_role: bool,
    restricted_kinds: (bool, bool),
}

/// The kind and OID of each `reg*` value named while writing values.
pub type RegSeen = Arc<std::sync::Mutex<Vec<(pgarbor_types::context::RegKind, pgarbor_common::Oid)>>>;

impl CatalogEnv {
    /// The [`BindingContext`] of this environment.
    pub fn binding_context(&self) -> BindingContext {
        BindingContext {
            snapshot: Arc::downgrade(&self.snapshot.inner),
            path: Arc::clone(&self.path),
            current_user: self.current_user,
            session_user: self.session_user,
            row_security: self.row_security,
            replica_role: self.replica_role,
            restricted_kinds: self.restricted_kinds,
        }
    }

    /// Whether SQL text bound under `context` would bind the same way here. A snapshot is
    /// immutable, so the same snapshot is the same catalog.
    pub fn binds_like(&self, context: &BindingContext) -> bool {
        std::ptr::eq(context.snapshot.as_ptr(), Arc::as_ptr(&self.snapshot.inner))
            && (Arc::ptr_eq(&context.path, &self.path) || context.path == self.path)
            && context.current_user == self.current_user
            && context.session_user == self.session_user
            && context.row_security == self.row_security
            && context.replica_role == self.replica_role
            && context.restricted_kinds == self.restricted_kinds
    }

    /// Resolve `search_path` for `current_user` (its name looked up in the snapshot; an unknown
    /// role resolves `$user` to nothing) and build the env. Database = `postgres` (5).
    pub fn new(snapshot: CatalogSnapshot, search_path: &SearchPath, current_user: Oid) -> Result<CatalogEnv> {
        let resolved = ResolvedSearchPath::default();
        Ok(CatalogEnv::with_resolved(snapshot, resolved, current_user).with_setting(search_path))
    }

    fn with_setting(mut self, search_path: &SearchPath) -> CatalogEnv {
        self.setting = Some(Arc::new(search_path.clone()));
        self.resolve_path();
        self
    }

    /// Resolve the setting again: which schemas it reaches depends on the catalog, the current user
    /// and its privileges, the database and the temporary namespace (PG `recomputeNamespacePath`).
    fn resolve_path(&mut self) {
        if let Some(setting) = &self.setting {
            let temp = self.path.temp_namespace;
            let resolved = resolve_search_path(&self.snapshot, setting, self.current_user, self.database, temp);
            if *self.path != resolved {
                self.path = Arc::new(resolved);
            }
        }
    }

    pub fn with_branch_catalogs(mut self, catalogs: crate::branch_read::BranchCatalogsRef) -> CatalogEnv {
        self.branch_catalogs = Some(catalogs);
        self
    }

    pub fn branch_catalogs(&self) -> Option<&crate::branch_read::BranchCatalogsRef> {
        self.branch_catalogs.as_ref()
    }

    /// What stored text sees: it was written under an empty search_path, where the session's temporary relations are
    /// still visible without their schema.
    fn stored_search_path(temp_namespace: Option<Oid>) -> ResolvedSearchPath {
        let catalog = crate::builtin::PG_CATALOG_NAMESPACE;
        ResolvedSearchPath {
            explicit: Vec::new(),
            effective: vec![catalog],
            effective_for_relations: temp_namespace.into_iter().chain([catalog]).collect(),
            creation_namespace: None,
            temp_namespace,
        }
    }

    /// Build from an already resolved path (session_user = current_user, database = 5).
    pub fn with_resolved(snapshot: CatalogSnapshot, path: ResolvedSearchPath, current_user: Oid) -> CatalogEnv {
        let stored_path = Self::stored_search_path(path.temp_namespace);
        CatalogEnv {
            kept_members: KeptMembers::default(),
            snapshot,
            setting: None,
            stored_path: Arc::new(stored_path),
            path: Arc::new(path),
            current_user,
            session_user: current_user,
            database: crate::builtin::POSTGRES_DATABASE,
            row_security: true,
            replica_role: false,
            restricted_kinds: (false, false),
            check_function_bodies: true,
            standard_strings: true,
            escape_string_warning: true,
            icu_validation_level: Some(Severity::Warning),
            plpgsql_extra_errors: 0,
            plpgsql_extra_warnings: 0,
            io_config: pgarbor_types::IoConfig::default(),
            stored: Default::default(),
            stored_casts: Default::default(),
            pending: Default::default(),
            committed: None,
            transaction_catalog: None,
            indexed_later: Vec::new(),
            shown_catalog: None,
            snapshot_xids: None,
            changed_catalog: false,
            branch_catalogs: None,
            record_shapes: Arc::default(),
            reg_as_oid: false,
            reads_role_oids: false,
            reg_seen: None,
            printer: None,
            listing: false,
            collations: Default::default(),
        }
    }

    /// Builtin default path ([pg_catalog, public]) as the bootstrap superuser. For tests/bootstrap.
    pub fn with_default_path(snapshot: CatalogSnapshot) -> CatalogEnv {
        CatalogEnv::with_resolved(snapshot, ResolvedSearchPath::builtin_default(), crate::builtin::BOOTSTRAP_SUPERUSER)
    }

    /// Same session context over a different snapshot (after DDL / invalidation). The search path
    /// follows the schemas, roles and privileges of the new snapshot, as in PG.
    pub fn with_snapshot(&self, snapshot: CatalogSnapshot) -> CatalogEnv {
        let mut env = CatalogEnv { snapshot, ..self.clone() };
        env.resolve_path();
        env
    }

    /// Same env acting as `user`: everything else is kept, and `path` is resolved again because
    /// `$user` and schema USAGE depend on the user.
    pub fn with_current_user(&self, user: Oid, path: &SearchPath) -> Result<CatalogEnv> {
        Ok(CatalogEnv { current_user: user, ..self.clone() }.with_setting(path))
    }

    /// This environment for a catalog scan, which lists the definitions of many objects. One that no longer
    /// binds must not hide the others: it is listed as it was written, and using or printing that object
    /// alone reports why.
    pub fn for_listing(&self) -> CatalogEnv {
        CatalogEnv { listing: true, ..self.clone() }
    }

    /// Same env acting as the bootstrap superuser, with the search path left as it is: for reading what the
    /// catalog stores, which takes no privilege on the objects it names.
    pub fn with_full_privileges(&self) -> CatalogEnv {
        CatalogEnv { current_user: crate::builtin::BOOTSTRAP_SUPERUSER, setting: None, ..self.clone() }
    }

    /// Same env for the session whose temporary namespace is `temp` (the namespace need not exist
    /// yet); `path` is the setting this env was resolved from.
    pub fn with_temp_namespace(mut self, temp: Oid, path: &SearchPath) -> Result<CatalogEnv> {
        // Stored text writes a temporary relation without a schema, as one that is always in sight.
        self.stored_path = Arc::new(ResolvedSearchPath {
            temp_namespace: Some(temp),
            effective_for_relations: vec![temp, crate::builtin::PG_CATALOG_NAMESPACE],
            ..(*self.stored_path).clone()
        });
        self.path = Arc::new(ResolvedSearchPath { temp_namespace: Some(temp), ..(*self.path).clone() });
        Ok(self.with_setting(path))
    }

    /// The session's temporary namespace, when it has been created.
    /// The inheritance tree `tables`, its root first, without the temporary tables of other sessions below
    /// the root: no statement reads them through their permanent parents (PG `RELATION_IS_OTHER_TEMP` in `expand_inherited_rtentry`).
    /// The children that inheritance parents had when an earlier attempt at this statement listed them. PG lists
    /// them before it locks them (`find_all_inheritors`) and does not look again after a wait.
    pub fn with_kept_members(mut self, kept: KeptMembers) -> CatalogEnv {
        self.kept_members = kept;
        self
    }

    pub fn keeps_members(&self) -> bool {
        !self.kept_members.is_empty()
    }

    /// `CatalogSnapshot::inheritance_tree`, with the kept children of a parent in place of its present ones. A
    /// kept child that no longer exists is left out.
    pub fn inheritance_members(&self, parent: Oid) -> Vec<Oid> {
        if !self.keeps_members() {
            return self.snapshot.inheritance_tree(parent);
        }
        let mut out = vec![parent];
        let mut next = 0;
        while let Some(&table) = out.get(next) {
            next += 1;
            let children = match self.kept_members.iter().find(|(p, _)| *p == table) {
                Some((_, kept)) => kept.iter().copied().filter(|c| self.snapshot.relation(*c).is_some()).collect(),
                None => self.snapshot.ordered_children(table),
            };
            for child in children {
                if !out.contains(&child) {
                    out.push(child);
                }
            }
        }
        out
    }

    pub fn without_other_temp(&self, mut tables: Vec<Oid>) -> Vec<Oid> {
        let own = self.path.temp_namespace;
        let root = tables.first().copied();
        tables.retain(|oid| {
            Some(*oid) == root
                || self.snapshot.relation(*oid).is_none_or(|r| {
                    r.persistence != crate::model::Persistence::Temp || Some(r.namespace) == own
                })
        });
        tables
    }
    /// PG `get_namespace_name_or_temp`: the session's own temporary schema is named `pg_temp` in deparsed
    /// text (function, operator, type and relation names), whatever its number.
    pub fn namespace_name_or_temp(&self, namespace: Oid, name: &str) -> String {
        if Some(namespace) == self.path.temp_namespace { "pg_temp".to_string() } else { name.to_string() }
    }

    pub fn existing_temp_namespace(&self) -> Option<Oid> {
        self.path.temp_namespace.filter(|t| self.snapshot.namespace(*t).is_some())
    }

    /// Whether the search path comes from this setting.
    pub fn follows(&self, search_path: &SearchPath) -> bool {
        self.setting.as_deref() == Some(search_path)
    }

    /// Same env with explicit session user / database.
    pub fn with_session(mut self, session_user: Oid, database: Oid) -> CatalogEnv {
        self.session_user = session_user;
        self.database = database;
        self.collations = Default::default();
        // The owner of the database holds the privileges of `pg_database_owner`.
        self.resolve_path();
        self
    }

    /// PL/pgSQL extra checks PG `plpgsql_extra_errors` / `plpgsql_extra_warnings` name (bits of the consts).
    pub const XCHECK_SHADOWVAR: u8 = 1 << 1;
    pub const XCHECK_TOOMANYROWS: u8 = 1 << 2;
    pub const XCHECK_STRICTMULTIASSIGNMENT: u8 = 1 << 3;

    /// Same env with the `plpgsql.extra_errors` and `plpgsql.extra_warnings` checks.
    pub fn with_plpgsql_extra_checks(mut self, errors: u8, warnings: u8) -> CatalogEnv {
        self.plpgsql_extra_errors = errors;
        self.plpgsql_extra_warnings = warnings;
        self
    }

    /// The checks of `plpgsql.extra_errors` (raised as errors).
    pub fn plpgsql_extra_errors(&self) -> u8 {
        self.plpgsql_extra_errors
    }

    /// The checks of `plpgsql.extra_warnings` (raised as warnings).
    pub fn plpgsql_extra_warnings(&self) -> u8 {
        self.plpgsql_extra_warnings
    }

    /// The session's output settings: a definition printed for this environment is bound and printed
    /// with them (PG prints a stored parse tree through the reading session's output functions).
    pub fn with_io_config(mut self, io: pgarbor_types::IoConfig) -> CatalogEnv {
        self.io_config = io;
        self
    }

    /// The output settings of [`CatalogEnv::with_io_config`].
    pub fn io_config(&self) -> &pgarbor_types::IoConfig {
        &self.io_config
    }

    /// Same env with the `icu_validation_level` setting (`None` = `disabled`).
    pub fn with_icu_validation_level(mut self, level: Option<Severity>) -> CatalogEnv {
        self.icu_validation_level = level;
        self
    }
    pub fn icu_validation_level(&self) -> Option<Severity> {
        self.icu_validation_level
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

    /// Same env with the `standard_conforming_strings` setting.
    pub fn with_standard_strings(mut self, on: bool) -> CatalogEnv {
        self.standard_strings = on;
        self
    }

    /// Same env with the `escape_string_warning` setting.
    pub fn with_escape_string_warning(mut self, on: bool) -> CatalogEnv {
        self.escape_string_warning = on;
        self
    }

    /// The `escape_string_warning` GUC as of statement start.
    pub fn escape_string_warning(&self) -> bool {
        self.escape_string_warning
    }

    /// The `standard_conforming_strings` GUC as of statement start.
    pub fn standard_strings(&self) -> bool {
        self.standard_strings
    }

    /// Same env with the `row_security` setting.
    pub fn with_record_shapes(mut self, shapes: Arc<RecordShapes>) -> CatalogEnv {
        self.record_shapes = shapes;
        self
    }

    /// Same env reading (or not) role OIDs in `aclitem` input (`TypeEnv::reads_role_oids`).
    pub fn with_reads_role_oids(mut self, reads: bool) -> CatalogEnv {
        self.reads_role_oids = reads;
        self
    }

    /// Same env writing `reg*` values as OIDs (`TypeEnv::reg_as_oid`).
    pub fn with_reg_as_oid(mut self) -> CatalogEnv {
        self.reg_as_oid = true;
        self
    }

    /// Same env noting in `seen` every `reg*` value it is asked to name.
    pub fn with_reg_seen(mut self, seen: RegSeen) -> CatalogEnv {
        self.reg_seen = Some(seen);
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

    /// The `session_replication_role` GUC is `replica` as of statement start.
    /// `restrict_nonsystem_relation_kind`: whether views and foreign tables of users are refused.
    pub fn with_restricted_kinds(mut self, views_and_foreign_tables: (bool, bool)) -> CatalogEnv {
        self.restricted_kinds = views_and_foreign_tables;
        self
    }

    /// Fails if `restrict_nonsystem_relation_kind` refuses the user's view `name`.
    pub fn check_view_access(&self, oid: Oid, name: &str) -> Result<()> {
        if self.restricted_kinds.0 && oid >= pgarbor_common::ids::FIRST_NORMAL_OID {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("access to non-system view \"{name}\" is restricted"),
            ));
        }
        Ok(())
    }

    /// Fails if `restrict_nonsystem_relation_kind` refuses the user's foreign table `oid`.
    pub fn check_foreign_table_access(&self, oid: Oid) -> Result<()> {
        if self.restricted_kinds.1 && oid >= pgarbor_common::ids::FIRST_NORMAL_OID {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "access to non-system foreign table is restricted",
            ));
        }
        Ok(())
    }

    pub fn with_replica_role(mut self, on: bool) -> CatalogEnv {
        self.replica_role = on;
        self
    }

    pub fn replica_role(&self) -> bool {
        self.replica_role
    }

    /// Same env with the last committed catalog of the branch. Without it every label of the
    /// snapshot counts as committed.
    pub fn with_committed(mut self, committed: Option<CatalogSnapshot>) -> CatalogEnv {
        self.committed = committed;
        self
    }

    /// Tables this transaction indexed from rows newer than its snapshot: their indexes may miss rows it sees.
    pub fn with_indexed_later(mut self, tables: Vec<Oid>) -> CatalogEnv {
        self.indexed_later = tables;
        self
    }

    /// The ids in flight at the transaction's snapshot, for [`CatalogEnv::snapshot_shows`].
    pub fn with_snapshot_xids(mut self, xids: Option<(u64, Vec<u64>)>) -> CatalogEnv {
        self.snapshot_xids = xids;
        self
    }

    /// Whether the transaction's snapshot shows what `xid` wrote, once it committed.
    pub fn snapshot_shows(&self, xid: u64) -> bool {
        self.snapshot_xids.as_ref().is_none_or(|(xmax, running)| xid < *xmax && !running.contains(&xid))
    }

    /// Same env for a transaction whose snapshot is older than the catalog it looks names up in: `catalog` is
    /// the committed one as of that snapshot. `changed`: the transaction itself changed the catalog.
    pub fn with_transaction_catalog(mut self, catalog: Option<CatalogSnapshot>, changed: bool) -> CatalogEnv {
        self.transaction_catalog = catalog;
        self.changed_catalog = changed;
        self
    }

    /// The catalog of the transaction's snapshot with the transaction's own changes, for one that changed
    /// the catalog after others had.
    pub fn with_shown_catalog(mut self, catalog: Option<CatalogSnapshot>) -> CatalogEnv {
        self.shown_catalog = catalog;
        self
    }

    /// The env that shows catalog tables read as tables: those follow the transaction's snapshot. A
    /// transaction that changed the catalog sees its changes too.
    pub fn as_of_snapshot(&self) -> std::borrow::Cow<'_, CatalogEnv> {
        let shown = match self.changed_catalog {
            true => &self.shown_catalog,
            false => &self.transaction_catalog,
        };
        match shown {
            Some(catalog) => {
                std::borrow::Cow::Owned(CatalogEnv { snapshot: catalog.clone(), ..self.clone() })
            }
            _ => std::borrow::Cow::Borrowed(self),
        }
    }

    /// The enum labels renamed since the transaction's snapshot, whose rows still store the old names
    /// ([`CatalogSnapshot::labels_renamed_since`]).
    pub fn renamed_labels(&self) -> Vec<(Oid, String, String)> {
        self.transaction_catalog.as_ref().map_or_else(Vec::new, |then| self.snapshot.labels_renamed_since(then))
    }

    /// Whether `index` leads to all rows of its table that the transaction's snapshot shows. One made after
    /// that snapshot does not, unless its table is as new or this transaction made it.
    pub fn index_covers_snapshot(&self, index: &crate::model::Index) -> bool {
        // Indexed by this transaction from rows newer than its snapshot.
        if self.indexed_later.contains(&index.table) {
            return false;
        }
        self.transaction_catalog.as_ref().is_none_or(|then| {
            then.index(index.oid).is_some()
                || then.relation(index.table).is_none()
                || self.committed.as_ref().is_some_and(|now| now.index(index.oid).is_none())
        })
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
        if self.stored.active() {
            &self.stored_path
        } else {
            &self.path
        }
    }

    /// The session's path even inside stored text, for definitions stored before the dependencies on
    /// their text search configurations and dictionaries were recorded.
    pub(crate) fn session_path(&self) -> &ResolvedSearchPath {
        &self.path
    }
    /// Effective search order for types/functions/operators.
    pub fn search_path(&self) -> &[Oid] {
        &self.path().effective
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
    /// Encoding of the session's database.
    pub fn database_encoding(&self) -> i32 {
        self.collations.database_text(|| self.read_database_text()).encoding
    }
    /// Unqualified-CREATE target, or 3F000 `no schema has been selected to create in`.
    pub fn creation_namespace(&self) -> Result<Oid> {
        self.path().creation_namespace.ok_or_else(crate::errors::no_schema_selected)
    }
}
