//! CREATE SCHEMA, ALTER SCHEMA (RENAME / OWNER), ALTER DATABASE / `ALTER DATABASE ... SET`.
//! Lease CAT-09. PG sources: `commands/schemacmds.c` (`CreateSchemaCommand`, `RenameSchema`,
//! `AlterSchemaOwner`), `commands/dbcommands.c` (`RenameDatabase`, `AlterDatabaseOwner`,
//! `AlterDatabaseSet`).
//!
//! DROP SCHEMA is `drop_stmt` + `drop` (dependency-driven). `CREATE SCHEMA s CREATE TABLE ...`
//! sub-commands are executed by the binder/executor as separate statements after this call.
//!
//! Oracle-verified messages (PG 18.6):
//! - `create schema pg_x` -> 42939 `unacceptable schema name "pg_x"` DETAIL `The prefix "pg_" is
//!   reserved for system schemas.` (`errors::reserved_schema_name`)
//! - duplicate -> 42P06 `schema "s" already exists`; `IF NOT EXISTS` -> NOTICE `schema "s" already
//!   exists, skipping`
//! - `alter schema nosuch rename to x` -> 3F000 `schema "nosuch" does not exist`
//! - rename onto an existing name -> 42P06 `schema "x" already exists`
//! - rename to `pg_x` -> 42939 as above. Renaming/altering `pg_catalog`, `pg_toast`,
//!   `information_schema`: they are builtin (not in the persisted data): 42501
//!   `permission denied: "pg_catalog" is a system catalog` (`errors::system_catalog_permission`).
use crate::acl::{aclnewowner, effective_acl, has_privilege, AclObject, RoleGraph};
use crate::builtin;
use crate::data::CatalogData;
use crate::ddl::locale;
use crate::ddl::spec::{ExprRewriter, NameChange};
use crate::ddl::tablespace::holds_relations_in;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::text::collate::TextCollation;
use pgarbor_types::Datum;
use pgarbor_types::text::encoding::is_supported_server_encoding;
use pgarbor_types::text::icu_rules::{self, RuleCheck};

/// PG `IsReservedName`: names with the `pg_` prefix belong to the system.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    name.starts_with("pg_")
}

/// PG `check_can_set_role` (miscinit.c) over `member_can_set_role` (acl.c): `member` may act as
/// `role` when they are the same role, `member` is a superuser, or `member` reaches `role` through
/// SET-ROLE-capable memberships. Otherwise 42501 `must be able to SET ROLE "role"`.
pub(crate) fn check_can_set_role(snap: &CatalogSnapshot, graph: &RoleGraph, member: Oid, role: Oid) -> Result<()> {
    if member == role || graph.is_superuser(member) || graph.can_set_role(member, role)? {
        return Ok(());
    }
    let name = snap.role_name(role).map(str::to_string).unwrap_or_else(|| role.to_string());
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be able to SET ROLE \"{name}\"")))
}

/// The CREATE privilege on the session database for `role` (PG
/// `object_aclcheck(DatabaseRelationId, MyDatabaseId, role, ACL_CREATE)`), using the database's
/// effective ACL. Failure: 42501 `permission denied for database <name>`.
/// The checks `CREATE SCHEMA` makes before it looks at the name: CREATE on the database, the right to
/// act as `owner`, and the reserved `pg_` prefix.
pub fn check_new_schema(snap: &CatalogSnapshot, database: Oid, current: Oid, owner: Oid, name: &str) -> Result<()> {
    let graph = RoleGraph::build(snap, database)?;
    check_database_create(snap, &graph, database, current)?;
    check_can_set_role(snap, &graph, current, owner)?;
    if is_reserved_name(name) {
        return Err(crate::errors::reserved_schema_name(name));
    }
    Ok(())
}

/// `pg_database_size` (PG `calculate_database_size`): CONNECT on the database or the privileges of
/// `pg_read_all_stats`. Failure: 42501 `permission denied for database <name>`.
pub fn check_database_size_access(snap: &CatalogSnapshot, database: Oid, role: Oid) -> Result<()> {
    const PG_READ_ALL_STATS: Oid = 3375;
    let graph = RoleGraph::build(snap, database)?;
    let db = snap.database(database).ok_or_else(|| crate::errors::cache_lookup_failed("database", database))?;
    let acl = effective_acl(AclObject::Database, db.owner, db.acl.as_ref())?;
    if has_privilege(&graph, role, db.owner, &acl, acl_mode::CONNECT)?
        || graph.has_privs_of_role(role, PG_READ_ALL_STATS)?
    {
        Ok(())
    } else {
        Err(crate::errors::permission_denied_for("database", &db.name))
    }
}

/// The CONNECT privilege on `database` for `role` (PG `InitPostgres`:
/// `object_aclcheck(DatabaseRelationId, MyDatabaseId, GetUserId(), ACL_CONNECT)`, skipped for
/// superusers). Failure: 42501 `permission denied for database "<name>"` + DETAIL
/// `User does not have CONNECT privilege.`
pub fn check_database_connect(snap: &CatalogSnapshot, database: Oid, role: Oid) -> Result<()> {
    let graph = RoleGraph::build(snap, database)?;
    let db = snap.database(database).ok_or_else(|| crate::errors::cache_lookup_failed("database", database))?;
    let acl = effective_acl(AclObject::Database, db.owner, db.acl.as_ref())?;
    if has_privilege(&graph, role, db.owner, &acl, acl_mode::CONNECT)? {
        Ok(())
    } else {
        // Unlike the other checks (`aclcheck_error`), this one quotes the name.
        let message = format!("permission denied for database \"{}\"", db.name);
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message).with_detail("User does not have CONNECT privilege."))
    }
}

pub(crate) fn check_database_create(snap: &CatalogSnapshot, graph: &RoleGraph, database: Oid, role: Oid) -> Result<()> {
    let db = snap.database(database).ok_or_else(|| crate::errors::cache_lookup_failed("database", database))?;
    let acl = effective_acl(AclObject::Database, db.owner, db.acl.as_ref())?;
    if has_privilege(graph, role, db.owner, &acl, acl_mode::CREATE)? {
        Ok(())
    } else {
        Err(crate::errors::permission_denied_for("database", &db.name))
    }
}

/// Ownership of a database (PG `object_ownercheck`): the role has the privileges of the owner or
/// is a superuser. Failure: 42501 `must be owner of database <name>`. Works for builtin databases
/// too, since it only reads the snapshot row.
fn check_database_owner(graph: &RoleGraph, db: &Database, role: Oid) -> Result<()> {
    if graph.is_superuser(role) || graph.has_privs_of_role(role, db.owner)? {
        Ok(())
    } else {
        Err(crate::errors::must_be_owner("database", &db.name))
    }
}

/// PG `have_createdb_privilege` for `role`: superuser or `rolcreatedb`.
fn have_createdb(snap: &CatalogSnapshot, role: Oid) -> bool {
    snap.role(role).is_some_and(|r| r.superuser || r.create_db)
}

/// The options of CREATE DATABASE that the catalog needs.
// CONTRACT
pub struct NewDatabase<'a> {
    pub name: &'a str,
    pub owner: Option<&'a str>,
    pub template: Option<&'a str>,
    /// `pg_enc` number of a server encoding.
    pub encoding: Option<i32>,
    pub lc_collate: Option<&'a str>,
    pub lc_ctype: Option<&'a str>,
    /// Locale of the builtin or ICU provider.
    pub locale: Option<&'a str>,
    /// `BUILTIN_LOCALE` was given.
    pub is_builtin_locale: bool,
    /// `ICU_LOCALE` was given.
    pub is_icu_locale: bool,
    pub icu_rules: Option<&'a str>,
    /// `pg_database.datlocprovider`.
    pub locale_provider: Option<u8>,
    pub collation_version: Option<&'a str>,
    pub connection_limit: i32,
    pub is_template: bool,
    pub allow_connections: bool,
    pub tablespace: Option<&'a str>,
    pub strategy: Option<&'a str>,
    pub oid: Option<Oid>,
}

/// Encoding and default collation of a database.
#[derive(Clone, PartialEq)]
struct DatabaseLocale {
    encoding: i32,
    provider: u8,
    collate: String,
    ctype: String,
    locale: Option<String>,
    icu_rules: Option<String>,
}

impl DatabaseLocale {
    fn of(db: &Database) -> DatabaseLocale {
        DatabaseLocale {
            encoding: db.encoding,
            provider: db.locale_provider,
            collate: db.collate.clone(),
            ctype: db.ctype.clone(),
            locale: db.locale.clone(),
            icu_rules: db.icu_rules.clone(),
        }
    }

    fn actual_version(&self) -> Option<String> {
        locale::actual_collation_version(self.provider, Some(&self.collate), self.locale.as_deref())
    }

    /// Only `template0` holds nothing that depends on its encoding or its locale, so a copy of another
    /// template keeps them.
    fn check_same_as_template(&self, template: &DatabaseLocale) -> Result<()> {
        let provider = |p: u8| match p {
            b'b' => "builtin",
            b'i' => "icu",
            _ => "libc",
        };
        let encoding = crate::ext::encoding_name;
        let differs = |what: &str, verb: &str, new: &str, old: &str| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("new {what} ({new}) {verb} incompatible with the {what} of the template database ({old})"),
            )
            .with_hint(format!("Use the same {what} as in the template database, or use template0 as template."))
        };
        if self.encoding != template.encoding {
            return Err(differs("encoding", "is", encoding(self.encoding), encoding(template.encoding)));
        }
        if self.collate != template.collate {
            return Err(differs("collation", "is", &self.collate, &template.collate));
        }
        if self.ctype != template.ctype {
            return Err(differs("LC_CTYPE", "is", &self.ctype, &template.ctype));
        }
        if self.provider != template.provider {
            let (new, old) = (provider(self.provider), provider(template.provider));
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("new locale provider ({new}) does not match locale provider of the template database ({old})"),
            )
            .with_hint("Use the same locale provider as in the template database, or use template0 as template."));
        }
        if self.provider == b'i' {
            let (new, old) = (self.locale.as_deref().unwrap_or_default(), template.locale.as_deref().unwrap_or_default());
            if new != old {
                return Err(differs("ICU locale", "is", new, old));
            }
            let (new, old) =
                (self.icu_rules.as_deref().unwrap_or_default(), template.icu_rules.as_deref().unwrap_or_default());
            if new != old {
                return Err(differs("ICU collation rules", "are", new, old));
            }
        }
        Ok(())
    }

    /// 0A000 for the databases PostgreSQL creates and PGArbor cannot run.
    fn check_supported(&self) -> Result<()> {
        if !is_supported_server_encoding(self.encoding) {
            let encoding = crate::ext::encoding_name(self.encoding);
            return Err(PgError::unimplemented("BS-6", format!("CREATE DATABASE with encoding \"{encoding}\"")));
        }
        match self.provider {
            b'c' if self.collate != "C" && !self.collate.starts_with("C.") => {
                Err(PgError::unimplemented("BS-6", format!("CREATE DATABASE with the libc collation \"{}\"", self.collate)))
            }
            // Refuses the locales and rules that comparisons could not follow.
            b'i' => {
                let locale = self.locale.as_deref().unwrap_or_default();
                let rules = self.icu_rules.as_deref();
                let root = matches!(locale, "" | "und" | "root");
                let tailored = rules.filter(|r| matches!(icu_rules::check(r, root), RuleCheck::Tailoring));
                TextCollation::open(locale, tailored, true).map(drop)
            }
            _ => Ok(()),
        }
    }
}

impl Database {
    /// What a new session is told when the collation library's version of the database's default collation is
    /// not the one the database was created with (PG `CheckMyDatabase`).
    pub fn collation_version_warning(&self) -> Result<Option<PgError>> {
        let Some(recorded) = self.coll_version.as_deref() else { return Ok(None) };
        let actual = locale::actual_collation_version(self.locale_provider, Some(&self.collate), self.locale.as_deref());
        let Some(actual) = actual else {
            let e = format!("database \"{}\" has a collation version, but no actual collation version could be determined", self.name);
            return Err(PgError::new(SqlState::INTERNAL_ERROR, e));
        };
        if actual == recorded {
            return Ok(None);
        }
        let quoted = pgarbor_types::text::format::quote_identifier(&self.name)?;
        let e = format!("database \"{}\" has a collation version mismatch", self.name);
        let warning = PgError::new(SqlState::WARNING, e)
            .with_severity(Severity::Warning)
            .with_detail(format!(
                "The database was created using collation version {recorded}, but the operating system provides version {actual}."
            ))
            .with_hint(format!(
                "Rebuild all objects in this database that use the default collation and run ALTER DATABASE {quoted} REFRESH COLLATION VERSION, or build PostgreSQL with the right library version."
            ));
        Ok(Some(warning))
    }
}

/// A template whose default collation has changed since it was made may hold indexes in the old order.
fn check_template_version(name: &str, recorded: &str, actual: Option<String>) -> Result<()> {
    let Some(actual) = actual else {
        let e = format!("template database \"{name}\" has a collation version, but no actual collation version could be determined");
        return Err(PgError::new(SqlState::INTERNAL_ERROR, e));
    };
    if actual == recorded {
        return Ok(());
    }
    let quoted = pgarbor_types::text::format::quote_identifier(name)?;
    let e = format!("template database \"{name}\" has a collation version mismatch");
    Err(PgError::new(SqlState::INTERNAL_ERROR, e)
        .with_detail(format!(
            "The template database was created using collation version {recorded}, but the operating system provides version {actual}."
        ))
        .with_hint(format!(
            "Rebuild all objects in the template database that use the default collation and run ALTER DATABASE {quoted} REFRESH COLLATION VERSION, or build PostgreSQL with the right library version."
        )))
}

/// Apply `name=value` / removal to a per-database settings list (PG `AlterSetting`): an existing
/// entry for `guc` is replaced in place, otherwise the entry is appended; `None` removes it.
fn apply_guc(config: &mut Vec<String>, guc: &str, value: Option<&str>) {
    let same = |entry: &str| entry.split_once('=').map_or(entry, |(n, _)| n).eq_ignore_ascii_case(guc);
    match value {
        Some(v) => {
            let entry = format!("{guc}={v}");
            match config.iter().position(|e| same(e.as_str())) {
                Some(i) => config[i] = entry,
                None => config.push(entry),
            }
        }
        None => config.retain(|e| !same(e.as_str())),
    }
}

impl<'a> CatalogTxn<'a> {
    /// The session database OID from the statement's naming context.
    pub(crate) fn session_database(&mut self) -> Result<Oid> {
        Ok(self.env()?.database())
    }

    /// CREATE SCHEMA `name` AUTHORIZATION `owner` (owner = current user when not given).
    ///
    /// Order of checks (PG `CreateSchemaCommand`): the current user needs CREATE on the database
    /// (`has_privs`: superuser, database owner, or an ACL grant `C`; PUBLIC has none by default) else
    /// 42501 `permission denied for database postgres`; when `owner` differs from the current user
    /// the current user must be a member of `owner` (42501 `must be able to SET ROLE "owner"`);
    /// reserved prefix `pg_` -> 42939; existing name -> 42P06 (or NOTICE + `Ok(None)` when
    /// `if_not_exists`). Stores `Namespace{oid: new_oid, name, owner, acl: None}`.
    /// Returns the new OID.
    // CONTRACT
    pub fn create_schema(&mut self, name: &str, owner: Oid, if_not_exists: bool) -> Result<Option<Oid>> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let database = self.session_database()?;
        check_new_schema(&snap, database, current, owner, name)?;
        if snap.namespace_by_name(name).is_some() {
            if if_not_exists {
                self.notice(crate::errors::schema_already_exists_skipping(name));
                return Ok(None);
            }
            return Err(crate::errors::schema_already_exists(name));
        }

        let oid = self.new_oid()?;
        self.put(CatalogObject::Namespace(Namespace { oid, name: name.to_string(), owner, acl: None }))?;
        self.record_created(ObjectAddress::new(ObjClass::Namespace, oid));
        Ok(Some(oid))
    }

    /// ALTER SCHEMA `old_name` RENAME TO `new_name` (checks in the PG order shown in the module
    /// docs: existence 3F000, new name free 42P06, ownership `must be owner of schema old`, CREATE on
    /// database, reserved prefix 42939). Objects in the schema keep their OIDs; `Constraint::namespace`
    /// etc. are OID-based so nothing else changes. Descriptions are unaffected.
    // CONTRACT
    pub fn rename_schema(&mut self, old_name: &str, new_name: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let before = self.env()?;
        self.rename_schema_entry(old_name, new_name, rewriter)?;
        self.rewrite_statement_texts(&before, old_name, rewriter)
    }

    fn rename_schema_entry(&mut self, old_name: &str, new_name: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let database = self.session_database()?;

        let oid = match snap.namespace_by_name(old_name) {
            Some(ns) => ns.oid,
            None => return Err(crate::errors::schema_does_not_exist(old_name)),
        };
        if !self.data.namespaces.contains_key(&oid) {
            // builtin pg_catalog / pg_toast / information_schema
            return Err(crate::errors::system_catalog_permission(old_name));
        }
        if snap.namespace_by_name(new_name).is_some() {
            return Err(crate::errors::schema_already_exists(new_name));
        }
        self.require_owner(&ObjectAddress::new(ObjClass::Namespace, oid))?;
        let graph = RoleGraph::build(&snap, database)?;
        check_database_create(&snap, &graph, database, current)?;
        if is_reserved_name(new_name) {
            return Err(crate::errors::reserved_schema_name(new_name));
        }
        self.update_namespace(oid, |ns| {
            ns.name = new_name.to_string();
            Ok(())
        })?;
        // Stored expressions are text that may spell the schema name: re-deparse every one that
        // depends on an object of the schema (PG stores OIDs and gets this for free).
        let targets = self.schema_members(oid)?;
        let change = NameChange::Schema { oid, old: old_name.to_string(), new: new_name.to_string() };
        self.rewrite_dependents(&targets, &change, rewriter)
    }

    fn schema_members(&mut self, schema: Oid) -> Result<Vec<ObjectAddress>> {
        let snap = self.snapshot()?;
        let data = &self.data;
        let relations = data.relations.values().filter(|r| r.namespace == schema).map(|r| ObjectAddress::relation(r.oid));
        let sequences =
            data.sequences.values().filter(|s| s.namespace == schema).map(|s| ObjectAddress::relation(s.oid));
        let types = data.types.values().filter(|t| t.namespace == schema).map(|t| ObjectAddress::type_(t.oid));
        let rowtypes = data
            .relations
            .values()
            .filter(|r| r.namespace == schema && r.rowtype != 0 && snap.relation(r.oid).is_some())
            .map(|r| ObjectAddress::type_(r.rowtype));
        let functions = data
            .functions
            .values()
            .filter(|f| f.namespace == schema)
            .map(|f| ObjectAddress::new(ObjClass::Proc, f.oid));
        Ok(relations.chain(sequences).chain(types).chain(rowtypes).chain(functions).collect())
    }

    /// ALTER SCHEMA `name` OWNER TO `new_owner`: must be owner (or superuser) AND member of
    /// `new_owner` (42501 `must be able to SET ROLE "new_owner"`) AND `new_owner` needs CREATE on the
    /// database. No-op when unchanged. The schema's ACL entries referencing the old owner are
    /// rewritten (`acl::aclnewowner`) when an explicit ACL exists. Contained objects keep their
    /// owners (PG does not cascade).
    // CONTRACT
    pub fn alter_schema_owner(&mut self, name: &str, new_owner: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let database = self.session_database()?;

        let (oid, owner) = match snap.namespace_by_name(name) {
            Some(ns) => (ns.oid, ns.owner),
            None => return Err(crate::errors::schema_does_not_exist(name)),
        };
        if !self.data.namespaces.contains_key(&oid) {
            return Err(crate::errors::system_catalog_permission(name));
        }
        if owner == new_owner {
            // PG treats an unchanged owner as success (dump restoration).
            return Ok(());
        }
        self.require_owner(&ObjectAddress::new(ObjClass::Namespace, oid))?;
        let graph = RoleGraph::build(&snap, database)?;
        check_can_set_role(&snap, &graph, current, new_owner)?;
        check_database_create(&snap, &graph, database, current)?;
        self.update_namespace(oid, |ns| {
            ns.acl = match ns.acl.take() {
                Some(acl) => Some(aclnewowner(&acl, owner, new_owner)?),
                None => None,
            };
            ns.owner = new_owner;
            Ok(())
        })
    }

    /// ALTER DATABASE `name` RENAME TO `new_name`: unknown -> 3D000 `database "x" does not exist`;
    /// the CURRENT database -> 55006 `current database cannot be renamed`; builtin templates ->
    /// 0A000-class refusal `permission denied to rename database`; duplicate -> 42P04
    /// `database "x" already exists`; must be owner + CREATEDB (42501).
    // CONTRACT
    pub fn rename_database(&mut self, name: &str, new_name: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        if !have_createdb(&snap, current) {
            return Err(crate::errors::permission_denied_to("rename database"));
        }
        if snap.database_by_name(new_name).is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_DATABASE, format!("database \"{new_name}\" already exists")));
        }
        if db.oid == session_db {
            return Err(PgError::new(SqlState(*b"55006"), "current database cannot be renamed"));
        }
        if !self.data.databases.contains_key(&db.oid) {
            // builtin template databases are compiled in and cannot be renamed
            return Err(crate::errors::permission_denied_to("rename database"));
        }
        let oid = db.oid;
        self.update_database(oid, |d| {
            d.name = new_name.to_string();
            Ok(())
        })
    }

    /// CREATE DATABASE: privilege, template and option checks in PG `createdb` order, then the
    /// `pg_database` row. Returns the new OID and the template's OID, `None` when the template is
    /// one of the compiled-in pristine databases. `template_data` is the catalog of a template that has one.
    // CONTRACT
    pub fn create_database(
        &mut self,
        new: &NewDatabase<'_>,
        template_data: Option<&CatalogData>,
    ) -> Result<(Oid, Option<Oid>)> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let owner = match new.owner {
            Some(name) => {
                snap.role_by_name(name)
                    .ok_or_else(|| {
                        PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))
                    })?
                    .oid
            }
            None => current,
        };
        if !have_createdb(&snap, current) {
            return Err(crate::errors::permission_denied_to("create database"));
        }
        let graph = RoleGraph::build(&snap, session_db)?;
        check_can_set_role(&snap, &graph, current, owner)?;

        let template_name = new.template.unwrap_or("template1");
        let template = snap.database_by_name(template_name).ok_or_else(|| {
            PgError::new(
                SqlState::INVALID_CATALOG_NAME,
                format!("template database \"{template_name}\" does not exist"),
            )
        })?;
        if !template.is_template && check_database_owner(&graph, template, current).is_err() {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to copy database \"{template_name}\""),
            ));
        }
        if let Some(s) = new.strategy {
            if !s.eq_ignore_ascii_case("wal_log") && !s.eq_ignore_ascii_case("file_copy") {
                let e = PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid create database strategy \"{s}\""),
                );
                return Err(e.with_hint("Valid strategies are \"wal_log\" and \"file_copy\"."));
            }
        }
        let pristine = !self.data.databases.contains_key(&template.oid);
        let template_oid = template.oid;
        let superuser = graph.is_superuser(current);
        let inherited = DatabaseLocale::of(template);
        let settings = self.new_database_locale(new, &inherited, superuser)?;
        if template_name != "template0" {
            settings.check_same_as_template(&inherited)?;
        }
        if let (Some(recorded), None) = (&template.coll_version, new.collation_version) {
            check_template_version(template_name, recorded, inherited.actual_version())?;
        }
        let version = new.collation_version.map(str::to_string).or_else(|| template.coll_version.clone());
        let coll_version = version.or_else(|| settings.actual_version());
        let tablespace = match new.tablespace {
            Some(t) => self.database_tablespace(&graph, t)?,
            None => template.tablespace,
        };
        if tablespace != template.tablespace && template_data.is_some_and(|d| holds_relations_in(d, tablespace)) {
            let shown = new.tablespace.unwrap_or_default();
            let e = format!("cannot assign new default tablespace \"{shown}\"");
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e).with_detail(format!(
                "There is a conflict because database \"{template_name}\" already has some tables in this tablespace."
            )));
        }
        if snap.database_by_name(new.name).is_some() {
            return Err(PgError::new(
                SqlState::DUPLICATE_DATABASE,
                format!("database \"{}\" already exists", new.name),
            ));
        }
        settings.check_supported()?;
        let oid = match new.oid {
            Some(oid) => {
                if let Some(other) = snap.database(oid) {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("database OID {oid} is already in use by database \"{}\"", other.name),
                    ));
                }
                oid
            }
            None => self.new_oid()?,
        };
        self.put(CatalogObject::Database(Database {
            oid,
            name: new.name.to_string(),
            owner,
            encoding: settings.encoding,
            locale_provider: settings.provider,
            is_template: new.is_template,
            allow_conn: new.allow_connections,
            conn_limit: new.connection_limit,
            collate: settings.collate,
            ctype: settings.ctype,
            locale: settings.locale,
            acl: None,
            config: Vec::new(),
            superuser_config: Vec::new(),
            icu_rules: settings.icu_rules,
            coll_version,
            frozen_xid: 0,
            catalog_frozen_xid: 0,
            tablespace,
        }))?;
        Ok((oid, (!pristine).then_some(template_oid)))
    }

    /// The encoding and locale of a new database, with what its options leave out taken from the template
    /// (PG `createdb`).
    fn new_database_locale(
        &mut self,
        new: &NewDatabase<'_>,
        template: &DatabaseLocale,
        superuser: bool,
    ) -> Result<DatabaseLocale> {
        let encoding = new.encoding.unwrap_or(template.encoding);
        let provider = new.locale_provider.unwrap_or(template.provider);
        let inherited = new.locale.is_none();
        let mut locale = match new.locale {
            Some(l) => Some(l.to_string()),
            None if provider == template.provider => template.locale.clone(),
            None => None,
        };
        let hint = match provider {
            b'b' => Some("If the locale name is specific to the builtin provider, use BUILTIN_LOCALE."),
            b'i' => Some("If the locale name is specific to the ICU provider, use ICU_LOCALE."),
            _ => None,
        };
        let libc = |parameter: &str, name: &str| {
            locale::libc_locale(name).map(str::to_string).ok_or_else(|| {
                let e = PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("invalid {parameter} locale name: \"{name}\""));
                match hint {
                    Some(hint) => e.with_hint(hint),
                    None => e,
                }
            })
        };
        let collate = libc("LC_COLLATE", new.lc_collate.unwrap_or(&template.collate))?;
        let ctype = libc("LC_CTYPE", new.lc_ctype.unwrap_or(&template.ctype))?;
        locale::check_libc_encoding(encoding, &collate, &ctype, superuser)?;

        let misplaced = |what: &str, provider: &str| {
            let e = format!("{what} cannot be specified unless locale provider is {provider}");
            PgError::new(SqlState::INVALID_OBJECT_DEFINITION, e)
        };
        if provider != b'b' && new.is_builtin_locale {
            return Err(misplaced("BUILTIN_LOCALE", "builtin"));
        }
        if provider != b'i' && new.is_icu_locale {
            return Err(misplaced("ICU locale", "ICU"));
        }
        if provider != b'i' && new.icu_rules.is_some() {
            return Err(misplaced("ICU rules", "ICU"));
        }
        let missing = |options: &str| PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("{options} must be specified"));
        match provider {
            b'b' => {
                let name = locale.ok_or_else(|| missing("LOCALE or BUILTIN_LOCALE"))?;
                locale = Some(locale::builtin_locale(encoding, &name)?.to_string());
            }
            b'i' => {
                if !locale::icu_supports_encoding(encoding) {
                    let encoding = crate::ext::encoding_name(encoding);
                    let e = format!("encoding \"{encoding}\" is not supported with ICU provider");
                    return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e));
                }
                let name = locale.ok_or_else(|| missing("LOCALE or ICU_LOCALE"))?;
                let name = if inherited { name } else { self.icu_standard_form(name)? };
                self.check_icu_language(&name)?;
                locale = Some(name);
            }
            // The libc locale is that of `collate` and `ctype`.
            _ => locale = None,
        }
        let icu_rules = new.icu_rules.map(str::to_string).or_else(|| template.icu_rules.clone());
        Ok(DatabaseLocale { encoding, provider, collate, ctype, locale, icu_rules })
    }

    /// DROP DATABASE: ownership, template and current-database checks, then the row and its
    /// comment. `None` when the database does not exist.
    // CONTRACT
    pub fn drop_database(&mut self, name: &str) -> Result<Option<Oid>> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let Some(db) = snap.database_by_name(name) else { return Ok(None) };
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        if db.is_template {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot drop a template database"));
        }
        let oid = db.oid;
        if oid == session_db {
            return Err(PgError::new(SqlState(*b"55006"), "cannot drop the currently open database"));
        }
        if oid == 5 {
            return Err(PgError::unimplemented("BS-6", "DROP DATABASE of the branch's primary database"));
        }
        let subscriptions = snap.subscriptions().into_iter().filter(|s| s.database == oid).count();
        if subscriptions > 0 {
            let detail = if subscriptions == 1 {
                "There is 1 subscription.".to_string()
            } else {
                format!("There are {subscriptions} subscriptions.")
            };
            return Err(PgError::new(
                SqlState(*b"55006"),
                format!("database \"{name}\" is being used by logical replication subscription"),
            )
            .with_detail(detail));
        }
        let comments: Vec<DescriptionKey> =
            self.data.descriptions.keys().filter(|k| k.classoid == 1262 && k.objoid == oid).copied().collect();
        for key in comments {
            self.set_description(key, None)?;
        }
        self.remove(ObjKind::Database, oid)?;
        Ok(Some(oid))
    }

    /// ALTER DATABASE `name` OWNER TO `new_owner` (owner or superuser, member of the new owner,
    /// new owner needs CREATEDB).
    // CONTRACT
    pub fn alter_database_owner(&mut self, name: &str, new_owner: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
        if !self.data.databases.contains_key(&db.oid) {
            return Err(PgError::unimplemented("CAT-09", "ALTER DATABASE OWNER on a builtin template database"));
        }
        if db.owner == new_owner {
            return Ok(());
        }
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        check_can_set_role(&snap, &graph, current, new_owner)?;
        if !have_createdb(&snap, current) {
            return Err(crate::errors::permission_denied_to("change owner of database"));
        }
        let oid = db.oid;
        let old_owner = db.owner;
        self.update_database(oid, |d| {
            d.acl = match d.acl.take() {
                Some(acl) => Some(aclnewowner(&acl, old_owner, new_owner)?),
                None => None,
            };
            d.owner = new_owner;
            Ok(())
        })
    }

    /// `ALTER DATABASE db SET name = value` / `RESET name` (`value = None` removes the entry):
    /// updates `Database::config` (`name=value` strings, replacing an existing `name=`). The
    /// executor validates the GUC name/value before calling (this function only stores). Owner or
    /// superuser required.
    // CONTRACT
    pub fn set_database_config(&mut self, name: &str, guc: &str, value: Option<&str>) -> Result<()> {
        let oid = self.database_config_target(name, "ALTER DATABASE SET")?;
        let trusted = self.may_set_parameter(guc)?;
        self.update_database(oid, |d| {
            apply_guc(&mut d.config, guc, value);
            apply_guc(&mut d.superuser_config, guc, if trusted { value } else { None });
            Ok(())
        })
    }

    /// `ALTER DATABASE db RESET ALL` (owner or superuser). A superuser removes every database-level
    /// setting; anyone else only those `may_reset` allows, the rest stay (PG `GUCArrayReset`).
    pub fn reset_database_config_all(&mut self, name: &str, may_reset: impl Fn(&str) -> bool) -> Result<()> {
        let oid = self.database_config_target(name, "ALTER DATABASE RESET ALL")?;
        let superuser = self.snapshot()?.role(self.current_user()).is_some_and(|r| r.superuser);
        self.update_database(oid, |d| {
            let kept = |e: &String| !superuser && !e.split_once('=').is_some_and(|(guc, _)| may_reset(guc));
            d.config.retain(kept);
            d.superuser_config.retain(kept);
            Ok(())
        })
    }

    /// `ALTER DATABASE name REFRESH COLLATION VERSION`.
    // CONTRACT
    pub fn refresh_database_collation(&mut self, name: &str) -> Result<()> {
        let oid = self.database_config_target(name, "ALTER DATABASE REFRESH COLLATION VERSION")?;
        let snap = self.snapshot()?;
        let db = snap.database(oid).ok_or_else(|| crate::errors::cache_lookup_failed("database", oid))?;
        let actual = DatabaseLocale::of(db).actual_version();
        // Rows older than the column have no version; they were created with the current one.
        let recorded = db.coll_version.clone().or_else(|| actual.clone());
        match (recorded, actual) {
            (Some(old), Some(new)) if old != new => {
                self.notice(PgError::notice(format!("changing version from {old} to {new}")));
                self.update_database(oid, |d| {
                    d.coll_version = Some(new);
                    Ok(())
                })
            }
            (Some(_), None) => Err(PgError::new(SqlState::INTERNAL_ERROR, "invalid collation version change")),
            _ => {
                self.notice(PgError::notice("version has not changed"));
                Ok(())
            }
        }
    }

    /// Lookup and privilege check shared by the database-level `SET` / `RESET` forms: unknown database
    /// 3D000, builtin template 0A000, not owner 42501. Returns the database oid.
    pub fn database_config_target(&mut self, name: &str, what: &str) -> Result<Oid> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
        if !self.data.databases.contains_key(&db.oid) {
            return Err(PgError::unimplemented("CAT-09", format!("{what} on a builtin template database")));
        }
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        Ok(db.oid)
    }

    /// `ALTER DATABASE db SET TABLESPACE t` in PG `movedb` order: the database (3D000), its
    /// ownership, not the open one (55006), the tablespace (42704), CREATE on it (42501) and not
    /// `pg_global` (22023). Returns the database when it has to move; the caller then checks that nobody
    /// uses it and calls [`CatalogTxn::move_database`].
    pub fn check_move_database(&mut self, name: &str, tablespace: &str) -> Result<Option<(Oid, Oid)>> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;
        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        if db.oid == session_db {
            return Err(PgError::new(SqlState::OBJECT_IN_USE, "cannot change the tablespace of the currently open database"));
        }
        let target = self.database_tablespace(&graph, tablespace)?;
        if target == db.tablespace {
            return Ok(None);
        }
        if !self.data.databases.contains_key(&db.oid) {
            let what = "ALTER DATABASE SET TABLESPACE on a builtin template database";
            return Err(PgError::unimplemented("CAT-09", what));
        }
        Ok(Some((db.oid, target)))
    }

    /// Make `tablespace` the default tablespace of `database`, whose catalog is `data`. Relations in the old
    /// default move along, since they name none.
    pub fn move_database(&mut self, database: Oid, tablespace: Oid, data: Option<&CatalogData>) -> Result<()> {
        if data.is_some_and(|d| holds_relations_in(d, tablespace)) {
            let snap = self.snapshot()?;
            let database = snap.database(database).map_or("", |d| &d.name);
            let tablespace = snap.tablespace(tablespace).map_or("", |t| &t.name);
            let e = format!("some relations of database \"{database}\" are already in tablespace \"{tablespace}\"");
            return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, e)
                .with_hint("You must move them back to the database's default tablespace before using this command."));
        }
        self.update_database(database, |d| {
            d.tablespace = tablespace;
            Ok(())
        })
    }

    /// A superuser's `UPDATE pg_database SET datacl`. `false` when the database is gone.
    pub fn set_database_acl(&mut self, oid: Oid, value: &Datum) -> Result<bool> {
        let acl = crate::sysfuncs::introspect::acl_from_datum(&self.env()?, value)?;
        if !self.data.databases.contains_key(&oid) {
            if self.snapshot()?.database(oid).is_some() {
                return Err(PgError::unimplemented("CAT-09", "updating a built-in template database"));
            }
            return Ok(false);
        }
        self.update_database(oid, |d| {
            d.acl = acl;
            Ok(())
        })?;
        Ok(true)
    }

    /// ALTER DATABASE ... ALLOW_CONNECTIONS / CONNECTION LIMIT / IS_TEMPLATE.
    // CONTRACT
    pub fn alter_database_options(
        &mut self,
        name: &str,
        allow_conn: Option<bool>,
        conn_limit: Option<i32>,
        is_template: Option<bool>,
    ) -> Result<()> {
        // PG AlterDatabase: the connection limit is validated before the catalog lookup.
        if let Some(limit) = conn_limit {
            if limit < -1 {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid connection limit: {limit}"),
                ));
            }
        }
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
        if !self.data.databases.contains_key(&db.oid) {
            return Err(PgError::unimplemented("CAT-09", "ALTER DATABASE options on a builtin template database"));
        }
        let graph = RoleGraph::build(&snap, session_db)?;
        check_database_owner(&graph, db, current)?;
        if allow_conn == Some(false) && db.oid == session_db {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "cannot disallow connections for current database",
            ));
        }
        let oid = db.oid;
        self.update_database(oid, |d| {
            if let Some(v) = allow_conn {
                d.allow_conn = v;
            }
            if let Some(v) = conn_limit {
                d.conn_limit = v;
            }
            if let Some(v) = is_template {
                d.is_template = v;
            }
            Ok(())
        })
    }

    /// Used by `drop` and tests: the schema row by OID (persisted schemas only).
    pub fn schema_row(&self, oid: Oid) -> Option<&Namespace> {
        self.data.namespaces.get(&oid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddl::spec::NoRewrite;
    use crate::testing;

    #[test]
    fn guc_entries_are_replaced_appended_and_removed() {
        let mut cfg: Vec<String> = Vec::new();
        apply_guc(&mut cfg, "work_mem", Some("1MB"));
        apply_guc(&mut cfg, "timezone", Some("UTC"));
        assert_eq!(cfg, vec!["work_mem=1MB".to_string(), "timezone=UTC".to_string()]);
        apply_guc(&mut cfg, "work_mem", Some("2MB"));
        assert_eq!(cfg, vec!["work_mem=2MB".to_string(), "timezone=UTC".to_string()]);
        apply_guc(&mut cfg, "work", None);
        assert_eq!(cfg.len(), 2, "removing a name that is only a prefix must not remove anything");
        apply_guc(&mut cfg, "work_mem", None);
        assert_eq!(cfg, vec!["timezone=UTC".to_string()]);
        apply_guc(&mut cfg, "timezone", None);
        assert!(cfg.is_empty());
    }

    #[test]
    fn create_schema_allocates_user_oid() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (res, _env) = testing::run(&mut kv, &env, |t| {
            let oid = t.create_schema("s", 10, false)?.expect("schema created");
            assert!(oid >= pgarbor_common::FIRST_NORMAL_OID);
            Ok(())
        })?;
        let ns = res.snapshot.namespace_by_name("s").expect("schema s exists");
        assert_eq!(ns.owner, 10);
        assert!(ns.acl.is_none());
        Ok(())
    }

    #[test]
    fn create_schema_reserved_prefix_is_42939() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let err = testing::run(&mut kv, &env, |t| t.create_schema("pg_x", 10, false).map(|_| ()))
            .expect_err("pg_ prefix must be rejected");
        assert_eq!(err.sqlstate.code(), "42939");
        assert_eq!(err.message, "unacceptable schema name \"pg_x\"");
        assert_eq!(err.detail.as_deref(), Some("The prefix \"pg_\" is reserved for system schemas."));
        Ok(())
    }

    #[test]
    fn create_schema_duplicate_and_if_not_exists() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_res, env) = testing::run(&mut kv, &env, |t| t.create_schema("s", 10, false).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |t| t.create_schema("s", 10, false).map(|_| ()))
            .expect_err("duplicate schema");
        assert_eq!(err.sqlstate.code(), "42P06");
        assert_eq!(err.message, "schema \"s\" already exists");

        let mut got: Option<Option<Oid>> = None;
        let (res, _env) = testing::run(&mut kv, &env, |t| {
            got = Some(t.create_schema("s", 10, true)?);
            Ok(())
        })?;
        assert_eq!(got, Some(None));
        assert_eq!(res.outcome.notices.len(), 1);
        assert_eq!(res.outcome.notices[0].message, "schema \"s\" already exists, skipping");
        Ok(())
    }

    #[test]
    fn rename_schema_errors_and_success() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let err = testing::run(&mut kv, &env, |t| t.rename_schema("nosuch", "x", &NoRewrite))
            .expect_err("unknown schema");
        assert_eq!(err.sqlstate.code(), "3F000");
        assert_eq!(err.message, "schema \"nosuch\" does not exist");

        let (_r, env) = testing::run(&mut kv, &env, |t| {
            t.create_schema("a", 10, false)?;
            t.create_schema("b", 10, false)?;
            Ok(())
        })?;
        let err = testing::run(&mut kv, &env, |t| t.rename_schema("a", "b", &NoRewrite)).expect_err("name taken");
        assert_eq!(err.sqlstate.code(), "42P06");
        assert_eq!(err.message, "schema \"b\" already exists");

        let err = testing::run(&mut kv, &env, |t| t.rename_schema("a", "pg_a", &NoRewrite)).expect_err("reserved");
        assert_eq!(err.sqlstate.code(), "42939");

        let (res, _env) = testing::run(&mut kv, &env, |t| t.rename_schema("a", "c", &NoRewrite))?;
        assert!(res.snapshot.namespace_by_name("a").is_none());
        assert!(res.snapshot.namespace_by_name("c").is_some());
        Ok(())
    }

    #[test]
    fn rename_current_database_is_55006() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let err = testing::run(&mut kv, &env, |t| t.rename_database("postgres", "other"))
            .expect_err("current database");
        assert_eq!(err.sqlstate.code(), "55006");
        assert_eq!(err.message, "current database cannot be renamed");

        let err = testing::run(&mut kv, &env, |t| t.rename_database("nosuchdb", "other"))
            .expect_err("unknown database");
        assert_eq!(err.sqlstate.code(), "3D000");
        assert_eq!(err.message, "database \"nosuchdb\" does not exist");
        Ok(())
    }

    #[test]
    fn set_database_config_adds_replaces_removes() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (res, env) = testing::run(&mut kv, &env, |t| t.set_database_config("postgres", "work_mem", Some("1MB")))?;
        assert_eq!(res.snapshot.database_by_name("postgres").map(|d| d.config.clone()), Some(vec!["work_mem=1MB".to_string()]));
        let (res, env) = testing::run(&mut kv, &env, |t| t.set_database_config("postgres", "work_mem", Some("2MB")))?;
        assert_eq!(res.snapshot.database_by_name("postgres").map(|d| d.config.clone()), Some(vec!["work_mem=2MB".to_string()]));
        let (res, _env) = testing::run(&mut kv, &env, |t| t.set_database_config("postgres", "work_mem", None))?;
        assert_eq!(res.snapshot.database_by_name("postgres").map(|d| d.config.clone()), Some(Vec::new()));
        Ok(())
    }

    #[test]
    fn alter_database_options_rejects_bad_limit_and_current_db_disconnect() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let err = testing::run(&mut kv, &env, |t| t.alter_database_options("postgres", None, Some(-2), None))
            .expect_err("bad limit");
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "invalid connection limit: -2");

        let err = testing::run(&mut kv, &env, |t| t.alter_database_options("postgres", Some(false), None, None))
            .expect_err("current database");
        assert_eq!(err.sqlstate.code(), "22023");
        assert_eq!(err.message, "cannot disallow connections for current database");

        let (res, _env) = testing::run(&mut kv, &env, |t| t.alter_database_options("postgres", None, Some(7), Some(true)))?;
        let db = res.snapshot.database_by_name("postgres").expect("postgres database");
        assert_eq!(db.conn_limit, 7);
        assert!(db.is_template);
        Ok(())
    }
}
