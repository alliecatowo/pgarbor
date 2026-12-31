//! Name resolution over a [`CatalogEnv`] (PG `catalog/namespace.c`: `RangeVarGetRelid`,
//! `LookupExplicitNamespace`, `TypenameGetTypid`, `FuncnameGetCandidates`, `RelationIsVisible`,
//! `TypeIsVisible`, `FunctionIsVisible`; `utils/adt/regproc.c` `stringToQualifiedNameList`).
//! Lease CAT-04.
//!
//! All names are EXACT (the binder has already case-folded unquoted identifiers and stripped
//! quotes). `schema = Some(s)` means the name was qualified (`s.name`).
//!
//! Rules:
//! - **Relations** (`lookup_class`): qualified → only that schema; a missing schema yields `None`
//!   (callers then raise 42P01 `relation "nos.x" does not exist`, which is what PG says for
//!   `SELECT * FROM nos.x`). Unqualified → first match along `path().effective_for_relations`.
//!   Builtin system relations live in pg_catalog (11) / information_schema (13293) and are found
//!   through `snapshot.class_in_namespace` like user relations.
//! - **Creation targets** (`creation_namespace_for`): qualified → schema must exist (3F000
//!   `schema "nos" does not exist`); `pg_catalog`, `pg_toast` → 42501 `permission denied to
//!   create "pg_catalog.x"` + DETAIL (`errors::system_catalog_create_denied`); `information_schema`
//!   is allowed (PG allows superusers). Unqualified → `env.creation_namespace()`, with the same
//!   pg_catalog check.
//! - **Types** (`lookup_type`): qualified → user types in that schema (`snapshot.user_type_in_namespace`)
//!   or, for `pg_catalog` / `information_schema`, builtin types via
//!   `pgarbor_types::registry::builtin_env().type_by_name(Some(schema), name)`. Unqualified → walk
//!   `path().effective`; at the pg_catalog position consult the builtin registry
//!   (`registry::type_by_name`), at information_schema the builtin info-schema domains, elsewhere
//!   user types. Note: SQL aliases (`integer`, `varchar`) are NOT handled here (that is
//!   `pgarbor_types::names`), only catalog typnames (`int4`, `_int4`, `mood`, `_mood`).
//! - **Functions** (`function_candidates`): builtin procs from
//!   `pgarbor_types::catalog_data::procs_named(name)` whose `namespace` is in the searched set
//!   (pg_catalog procs, plus the few information_schema procs such as `_pg_expandarray`), plus user
//!   `Function`s (`snapshot.functions_in_namespace`). Each candidate's `path_pos` = position of its
//!   namespace in `path().effective` (qualified call → only that namespace, path_pos 0). Builtin
//!   candidates: `FuncCandidate{oid, name, arg_types, arg_names (proargnames restricted to IN args,
//!   "" when absent), variadic, ndefaults, ret, retset, kind}`; user candidates from
//!   `Function::in_arg_types()` etc. Returns an empty Vec when nothing matches (the binder raises
//!   42883). Qualified with a missing schema → 3F000 `schema "x" does not exist`.
//! - **Roles** (`role_oid`): 42704 `role "x" does not exist`. Special names `public` → 0 only where
//!   the caller asks (`GRANT ... TO PUBLIC` is parsed by the binder, not here).
//! - **Collations** (`collation_oid`): builtin collations in pg_catalog (`default` 100, `C` 950,
//!   `POSIX` 951, `pg_c_utf8`, `ucs_basic`, `unicode` ...) by exact name (encoding -1 or 6);
//!   42704 `collation "x" for encoding "UTF8" does not exist`.
//! - **Visibility** (PG `*IsVisible`): an object is visible iff its namespace is in the relevant
//!   search order AND no object of the same name (same identity for functions: name + IN arg types)
//!   appears earlier in that order.
//! - **Display names** (`qualified_class_name`, `qualified_type_name`): `quote_identifier(name)`,
//!   prefixed with `quote_identifier(schema).` when not visible (PG `generate_relation_name` /
//!   regclassout style). Quoting via `pgarbor_types::text::format::quote_identifier`.
//!
//! Errors are built with `crate::errors`.
use crate::acl::RoleGraph;
use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::{Persistence, Relation};
use crate::snapshot::{ClassRef, UserTypeRef};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data;
use pgarbor_types::registry;

#[path = "resolve_func.rs"]
mod func;

/// Start of a schema name that pins a call to one function, followed by its OID (the wire's fast path). The zero
/// byte keeps it apart from every name a client can send.
pub const PINNED_FUNCTION: &str = "\0oid ";

impl CatalogEnv {
    /// Schema OID by name, or None (PG `get_namespace_oid`: `pg_temp` is no schema's name; see
    /// `explicit_namespace` for references to objects inside one).
    // CONTRACT
    pub fn lookup_namespace(&self, name: &str) -> Option<Oid> {
        self.snapshot().namespace_by_name(name).map(|n| n.oid)
    }

    /// Schema OID by name, or 3F000 `schema "x" does not exist`.
    // CONTRACT
    pub fn namespace_oid(&self, name: &str) -> Result<Oid> {
        self.lookup_namespace(name).ok_or_else(|| crate::errors::schema_does_not_exist(name))
    }

    /// [`Self::explicit_namespace`], or 3F000 `schema "x" does not exist`.
    pub fn explicit_namespace_oid(&self, name: &str) -> Result<Oid> {
        self.explicit_namespace(name).ok_or_else(|| crate::errors::schema_does_not_exist(name))
    }

    /// pg_class object by possibly-qualified name (see module docs), `Ok(None)` when not found.
    // CONTRACT
    pub fn lookup_class(&self, schema: Option<&str>, name: &str) -> Result<Option<ClassRef>> {
        match schema {
            Some(s) if self.explicit_namespace(s).is_none() => Ok(None),
            Some(s) => Ok(self.class_in_ns(self.namespace_for_use(s)?, name)),
            None => {
                if let Some(oid) = self.stored_class(name)? {
                    let ns = self.snapshot().class_identity(oid).map(|c| c.0);
                    return Ok(ns.and_then(|ns| self.class_in_ns(ns, name)));
                }
                for ns in &self.path().effective_for_relations {
                    if let Some(c) = self.class_in_ns(*ns, name) {
                        return Ok(Some(c));
                    }
                }
                Ok(None)
            }
        }
    }

    /// pg_class object `name` in the namespace with oid `ns`, without the search path (`None` when
    /// absent). For commands that resolve a name in the namespace of another object (cluster.c).
    pub fn lookup_class_in_namespace(&self, ns: Oid, name: &str) -> Option<ClassRef> {
        self.class_in_ns(ns, name)
    }

    /// Like `lookup_class` but 42P01 `relation "x" does not exist` when not found.
    // CONTRACT
    pub fn resolve_class(&self, schema: Option<&str>, name: &str) -> Result<ClassRef> {
        self.lookup_class(schema, name)?.ok_or_else(|| crate::errors::relation_does_not_exist(schema, name))
    }

    /// The error for a relation name that a utility command could not resolve (PG `RangeVarGetRelidExtended`):
    /// 3F000 when a named schema does not exist, else 42P01. Such commands give no cursor position.
    pub fn missing_relation(&self, schema: Option<&str>, name: &str) -> pgarbor_common::PgError {
        match schema {
            Some(s) if self.explicit_namespace(s).is_none() => crate::errors::schema_does_not_exist(s),
            _ => crate::errors::relation_does_not_exist(schema, name),
        }
    }

    /// Resolve a FROM-clause / DML-target name to a `Relation` (table, view, matview, composite
    /// type, partitioned table, system table/view). Missing → 42P01 `relation "x" does not exist`.
    /// An index → 42809 `cannot open relation "t_pkey"` + DETAIL
    /// `This operation is not supported for indexes.` (`errors::operation_not_supported_for`).
    /// A sequence is NOT a `Relation`: callers that accept sequences (PG allows
    /// `SELECT * FROM seq` → columns last_value, log_cnt, is_called) must use `resolve_class`
    /// first; here a sequence → 42809 `cannot open relation "s"` + DETAIL
    /// `This operation is not supported for sequences.`
    // CONTRACT
    pub fn resolve_relation(&self, schema: Option<&str>, name: &str) -> Result<&Relation> {
        match self.resolve_class(schema, name)? {
            ClassRef::Relation(oid) => {
                self.snapshot().relation(oid).ok_or_else(|| crate::errors::cache_lookup_failed("relation", oid))
            }
            ClassRef::Index(_) | ClassRef::SystemIndex(_) => Err(crate::errors::operation_not_supported_for(
                &format!("cannot open relation \"{name}\""),
                "indexes",
            )),
            ClassRef::Sequence(_) => Err(crate::errors::operation_not_supported_for(
                &format!("cannot open relation \"{name}\""),
                "sequences",
            )),
        }
    }

    /// Target schema for CREATE of `name` (see module docs).
    // CONTRACT
    pub fn creation_namespace_for(&self, schema: Option<&str>, name: &str) -> Result<Oid> {
        let ns = match schema {
            Some(s) => self.explicit_namespace(s).ok_or_else(|| crate::errors::schema_does_not_exist(s))?,
            None => self.creation_namespace()?,
        };
        if ns == builtin::PG_CATALOG_NAMESPACE || crate::temp_schema::is_toast_namespace(ns) {
            let ns_name = self.snapshot().namespace(ns).map(|n| n.name.as_str()).unwrap_or("pg_catalog");
            return Err(crate::errors::system_catalog_create_denied(ns_name, name));
        }
        Ok(ns)
    }

    /// [`creation_namespace_for`](Self::creation_namespace_for) for a function, operator or domain,
    /// which a superuser may also create in `pg_catalog`: only its relations are closed to them.
    pub fn object_creation_namespace_for(&self, schema: Option<&str>, name: &str) -> Result<Oid> {
        let ns = match schema {
            Some(s) => self.explicit_namespace(s),
            None => self.path().creation_namespace,
        };
        if ns == Some(builtin::PG_CATALOG_NAMESPACE)
            && RoleGraph::build(self.snapshot(), self.database())?.is_superuser(self.current_user())
        {
            return Ok(builtin::PG_CATALOG_NAMESPACE);
        }
        self.creation_namespace_for(schema, name)
    }

    /// Target schema and persistence of a new relation (PG `RangeVarAdjustRelationPersistence`):
    /// `TEMP` goes to the session's temporary namespace, and a relation created there is temporary.
    pub fn relation_creation_target(
        &self,
        schema: Option<&str>,
        name: &str,
        persistence: Persistence,
    ) -> Result<(Oid, Persistence)> {
        let temp = self.path().temp_namespace;
        let ns = match (schema, persistence, temp) {
            (None, Persistence::Temp, Some(t)) => t,
            (None, Persistence::Temp, None) => return Err(PgError::unimplemented("CAT-11", "temporary tables")),
            _ => self.creation_namespace_for(schema, name)?,
        };
        let own = temp == Some(ns);
        let other = !own && self.snapshot().namespace(ns).is_some_and(|n| n.name.starts_with("pg_temp_"));
        let invalid = |message: &str| Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, message));
        if other {
            return invalid("cannot create relations in temporary schemas of other sessions");
        }
        match persistence {
            Persistence::Temp if !own => invalid("cannot create temporary relation in non-temporary schema"),
            Persistence::Unlogged if own => invalid("only temporary relations may be created in temporary schemas"),
            _ if own => Ok((ns, Persistence::Temp)),
            _ => Ok((ns, persistence)),
        }
    }

    /// CREATE privilege on schema `ns` for the current user (superuser, owner or ACL grant), else 42501
    /// `permission denied for schema <name>`. Lets the binder raise the error with a source position
    /// (PG `RangeVarGetAndCheckCreationNamespace`); the catalog transaction re-checks at execution.
    pub fn check_schema_create(&self, ns: Oid) -> Result<()> {
        self.check_schema_privilege(ns, crate::model::acl_mode::CREATE)
    }

    /// Schema named explicitly in a reference to an object inside it (PG `LookupExplicitNamespace`):
    /// 3F000 when it does not exist, 42501 without USAGE on it. A stored definition named its objects
    /// when it was created and PG keeps their OIDs, so reading it again needs no USAGE.
    pub fn namespace_for_use(&self, name: &str) -> Result<Oid> {
        let ns = self.explicit_namespace(name).ok_or_else(|| crate::errors::schema_does_not_exist(name))?;
        if !self.stored.active() {
            self.check_schema_privilege(ns, crate::model::acl_mode::USAGE)?;
        }
        Ok(ns)
    }

    /// Whether `role` holds TEMPORARY on the current database.
    pub(crate) fn may_create_temp(&self, role: Oid) -> Result<bool> {
        let snap = self.snapshot();
        if role == builtin::BOOTSTRAP_SUPERUSER || snap.role(role).is_some_and(|r| r.superuser) {
            return Ok(true);
        }
        let missing = || crate::errors::cache_lookup_failed("database", self.database());
        let db = snap.database(self.database()).ok_or_else(missing)?;
        let eff = crate::acl::effective_acl(crate::acl::AclObject::Database, db.owner, db.acl.as_ref())?;
        let graph = crate::acl::RoleGraph::build(snap, self.database())?;
        crate::acl::has_privilege(&graph, role, db.owner, &eff, crate::model::acl_mode::CREATE_TEMP)
    }

    /// CREATE on this session's temporary schema `ns`, which a role holds exactly while it holds TEMPORARY on the
    /// database (PG `pg_namespace_aclmask`). Before the first temporary object there is no schema yet, and the
    /// error names the database (PG `InitTempTableNamespace`).
    pub(crate) fn check_temp_create(&self, role: Oid, ns: Oid) -> Result<()> {
        if self.may_create_temp(role)? {
            return Ok(());
        }
        let snap = self.snapshot();
        if let Some(schema) = snap.namespace(ns) {
            return Err(crate::errors::permission_denied_for("schema", &schema.name));
        }
        let shown = snap.database(self.database()).map(|d| d.name.clone()).unwrap_or_default();
        Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("permission denied to create temporary tables in database \"{shown}\""),
        ))
    }

    fn check_schema_privilege(&self, ns: Oid, mode: u32) -> Result<()> {
        if self.path().temp_namespace == Some(ns) {
            return match mode {
                crate::model::acl_mode::CREATE => self.check_temp_create(self.current_user(), ns),
                _ => Ok(()),
            };
        }
        let Some(schema) = self.snapshot().namespace(ns) else {
            return Ok(());
        };
        if crate::acl::SchemaRights::new(self.snapshot(), self.database(), self.current_user()).allow(schema, mode) {
            Ok(())
        } else {
            Err(crate::errors::permission_denied_for("schema", &schema.name))
        }
    }

    /// `mode` (`acl_mode` bit) privilege on `rel` for the current user, else 42501 `permission denied for
    /// table <name>`. Used where PG checks a relation privilege while it looks up the relation of a utility
    /// statement (`CREATE TABLE ... LIKE`, `REINDEX TABLE`).
    pub fn check_relation_privilege(&self, rel: &crate::model::Relation, mode: u32) -> Result<()> {
        match self.has_relation_privilege(rel, mode)? {
            true => Ok(()),
            false => Err(crate::errors::permission_denied_for(rel.kind.privilege_word(), &rel.name)),
        }
    }

    /// USAGE on a type for the current user (42501 `permission denied for type t`). Arrays go by their element
    /// type, which the message then names (PG `aclcheck_error_type`), as `names` sees it.
    pub fn require_type_usage(&self, oid: Oid, names: &CatalogEnv) -> Result<()> {
        use crate::acl::{effective_acl, has_privilege, AclObject, RoleGraph};
        use crate::snapshot::UserTypeRef;
        let snap = self.snapshot();
        let element = snap.privilege_type(oid);
        let Some((owner, acl)) = snap.type_owner_acl(element) else { return Ok(()) };
        let user = self.current_user();
        // The default ACL lets everyone use the type.
        if acl.is_none() || snap.role(user).is_some_and(|r| r.superuser) {
            return Ok(());
        }
        let graph = RoleGraph::build(snap, self.database())?;
        let acl = effective_acl(AclObject::Type, owner, acl)?;
        if has_privilege(&graph, user, owner, &acl, crate::model::acl_mode::USAGE)? {
            return Ok(());
        }
        let shown = match snap.user_type(oid) {
            Some(UserTypeRef::TypeArray(array_of)) => array_of,
            Some(UserTypeRef::RowTypeArray(_)) => element,
            None if pgarbor_types::catalog_data::builtin_type(oid).is_some_and(|t| t.category == b'A') => element,
            _ => oid,
        };
        let shown = pgarbor_types::names::display_name(names, shown);
        Err(crate::errors::permission_denied_for(AclObject::Type.word(), &shown))
    }

    /// `rel` has row-level security, for the roles it applies to.
    pub fn has_row_security(rel: &crate::model::Relation) -> bool {
        use crate::model::RelKind;
        rel.oid >= pgarbor_common::FIRST_NORMAL_OID
            && rel.row_security
            && matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable)
    }

    /// Whether the policies of `rel` apply to role `user`, whatever `row_security` says (PG `check_enable_rls`).
    pub fn row_security_applies(&self, rel: &crate::model::Relation, user: Oid) -> Result<bool> {
        let snap = self.snapshot();
        if !Self::has_row_security(rel) || snap.role(user).is_some_and(|r| r.superuser || r.bypass_rls) {
            return Ok(false);
        }
        let owner = crate::acl::RoleGraph::build(snap, self.database())?.has_privs_of_role(user, rel.owner)?;
        Ok(!owner || rel.force_row_security)
    }

    /// Whether the current user holds `mode` on `rel` (PG `pg_class_aclcheck`).
    pub fn has_relation_privilege(&self, rel: &crate::model::Relation, mode: u32) -> Result<bool> {
        self.has_acl_privilege(rel.owner, rel.acl.as_ref(), mode)
    }

    /// `MAINTAIN` on the table of index `index` for the current user, else 42501 `permission denied for index
    /// <name>` (PG `RangeVarCallbackForReindexIndex`).
    pub fn check_index_maintain(&self, index: Oid) -> Result<()> {
        let snap = self.snapshot();
        // The tables of system indexes have no grants of this privilege.
        let (owner, acl) = match snap.index(index).and_then(|i| snap.relation(i.table)) {
            Some(table) => (table.owner, table.acl.as_ref()),
            None => (builtin::BOOTSTRAP_SUPERUSER, None),
        };
        if self.has_acl_privilege(owner, acl, crate::model::acl_mode::MAINTAIN)? {
            return Ok(());
        }
        let name = snap.class_identity(index).map(|(_, name, _)| name.to_string());
        Err(crate::errors::permission_denied_for("index", &name.unwrap_or_else(|| index.to_string())))
    }

    fn has_acl_privilege(&self, owner: Oid, acl: Option<&crate::model::Acl>, mode: u32) -> Result<bool> {
        let cur = self.current_user();
        let snap = self.snapshot();
        if cur == builtin::BOOTSTRAP_SUPERUSER || snap.role(cur).is_some_and(|r| r.superuser) {
            return Ok(true);
        }
        let eff = crate::acl::effective_acl(crate::acl::AclObject::Table, owner, acl)?;
        let graph = crate::acl::RoleGraph::build(snap, self.database())?;
        crate::acl::has_privilege(&graph, cur, owner, &eff, mode)
    }

    /// Type OID by catalog typname (builtin or user), honoring the search path (module docs).
    // CONTRACT
    pub fn lookup_type(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        match schema {
            Some(s) => {
                let ns = self.namespace_for_use(s)?;
                Ok(self.type_in_ns(ns, typname))
            }
            None => {
                if let Some(t) = self.stored_type(typname)? {
                    return Ok(Some(t));
                }
                // PG `TypenameGetTypidExtended` walks the active path, which holds the temp schema first
                // when it exists: a temp table's row type is named by its table name.
                for ns in &self.path().effective_for_relations {
                    if let Some(t) = self.type_in_ns(*ns, typname) {
                        return Ok(Some(t));
                    }
                }
                Ok(None)
            }
        }
    }

    /// The type a function-style cast `name(x)` names (PG `LookupTypeNameExtended` without `temp_ok`):
    /// like functions, an unqualified one is never looked up in the temporary schema.
    pub fn lookup_cast_type(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        if schema.is_some() {
            return self.lookup_type(schema, typname);
        }
        if let Some(t) = self.stored_type(typname)? {
            return Ok(Some(t));
        }
        Ok(self.path().routine_path().find_map(|ns| self.type_in_ns(ns, typname)))
    }

    // ------------------------------------------------------------------ private helpers

    /// Schema named in a reference to an object inside it or as a creation target (PG
    /// `LookupNamespaceNoError`): `pg_temp` means the session's temporary namespace.
    pub fn explicit_namespace(&self, name: &str) -> Option<Oid> {
        if name == "pg_temp"
            && let Some(t) = self.path().temp_namespace {
                return Some(t);
            }
        self.lookup_namespace(name)
    }

    /// pg_class lookup in one schema, falling back to the compiled-in system relations.
    fn class_in_ns(&self, ns: Oid, name: &str) -> Option<ClassRef> {
        if let Some(c) = self.snapshot().class_in_namespace(ns, name) {
            return Some(c);
        }
        if ns == builtin::PG_CATALOG_NAMESPACE || ns == builtin::INFORMATION_SCHEMA_NAMESPACE {
            return builtin::system_rel_by_name(ns, name).map(|r| {
                if r.kind == b'i' {
                    ClassRef::SystemIndex(r.oid)
                } else {
                    ClassRef::Relation(r.oid)
                }
            });
        }
        None
    }

    /// pg_type lookup in one schema (builtin types for pg_catalog / information_schema).
    fn type_in_ns(&self, ns: Oid, typname: &str) -> Option<Oid> {
        if ns == builtin::PG_CATALOG_NAMESPACE {
            let builtin = registry::type_by_name(typname).map(|t| t.oid);
            return builtin.or_else(|| self.snapshot().user_type_in_namespace(ns, typname));
        }
        if ns == builtin::INFORMATION_SCHEMA_NAMESPACE {
            // The schema also accepts user types, next to its built-in domains.
            let builtin_type = catalog_data::TYPES.iter().find(|t| t.namespace == ns && t.name == typname);
            if let Some(t) = builtin_type {
                return Some(t.oid);
            }
        }
        self.snapshot().user_type_in_namespace(ns, typname)
    }

    /// (namespace, typname) of any builtin or user type OID.
    pub(crate) fn type_identity(&self, oid: Oid) -> Option<(Oid, String)> {
        if let Some(t) = registry::lookup_type(oid) {
            return Some((t.namespace, t.name.to_string()));
        }
        let snap = self.snapshot();
        match snap.user_type(oid)? {
            UserTypeRef::Type(o) => snap.type_obj(o).map(|t| (t.namespace, t.name.clone())),
            UserTypeRef::TypeArray(o) => snap.type_obj(o).map(|t| {
                let n = t.array_type_name.clone().unwrap_or_else(|| crate::naming::array_type_name(&t.name));
                (t.namespace, n)
            }),
            UserTypeRef::RowType(r) => snap.relation(r).map(|r| (r.namespace, r.name.clone())),
            UserTypeRef::RowTypeArray(r) => snap.relation(r).map(|r| {
                let n = r.array_type_name.clone().unwrap_or_else(|| crate::naming::array_type_name(&r.name));
                (r.namespace, n)
            }),
        }
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
