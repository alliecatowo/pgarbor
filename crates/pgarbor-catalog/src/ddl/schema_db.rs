//! Database DDL methods on `CatalogTxn` (CREATE/DROP/ALTER DATABASE, config, tablespace move).
use super::{
    apply_guc, check_can_set_role, check_database_owner, check_template_version, have_createdb, DatabaseLocale,
    NewDatabase,
};
use crate::acl::{aclnewowner, RoleGraph};
use crate::data::CatalogData;
use crate::ddl::locale;
use crate::ddl::tablespace::holds_relations_in;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

impl<'a> CatalogTxn<'a> {
    /// ALTER DATABASE `name` RENAME TO `new_name`: unknown -> 3D000 `database "x" does not exist`;
    /// the CURRENT database -> 55006 `current database cannot be renamed`; builtin templates ->
    /// 42501 refusal `permission denied to rename database`; duplicate -> 42P04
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
        if matches!(db.oid, 1 | 4) {
            // builtin template databases cannot be renamed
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
        if let Some(s) = new.strategy
            && !s.eq_ignore_ascii_case("wal_log") && !s.eq_ignore_ascii_case("file_copy") {
                let e = PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid create database strategy \"{s}\""),
                );
                return Err(e.with_hint("Valid strategies are \"wal_log\" and \"file_copy\"."));
            }
        let pristine = matches!(template.oid, 1 | 4);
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
        if matches!(oid, 1 | 4) {
            return Err(PgError::unimplemented("CAT-09", "DROP DATABASE of a builtin template database"));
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
    /// 3D000, not owner 42501. Returns the database oid.
    pub fn database_config_target(&mut self, name: &str, _what: &str) -> Result<Oid> {
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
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
        if matches!(db.oid, 1 | 4) {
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
        if self.snapshot()?.database(oid).is_none() {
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
        if let Some(limit) = conn_limit
            && limit < -1 {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid connection limit: {limit}"),
                ));
            }
        let snap = self.snapshot()?;
        let current = self.current_user();
        let session_db = self.session_database()?;

        let db = snap.database_by_name(name).ok_or_else(|| crate::errors::database_does_not_exist(name))?;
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
}
