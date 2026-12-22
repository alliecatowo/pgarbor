//! FOREIGN DATA WRAPPER, SERVER and USER MAPPING statements (PG `commands/foreigncmds.c`).
//!
//! The objects are `ExtObject`s, so they are transactional, copied by branches and dropped through the
//! dependency graph: a server depends on its wrapper, a user mapping on its server.
//!
//! OPTIONS lists are checked by the validator of the wrapper. `postgresql_fdw_validator` is builtin and
//! runs here. A validator made with CREATE FUNCTION can only run in the executor, so the executor asks for
//! it first ([`CatalogTxn::foreign_option_check`], which makes every check PostgreSQL makes before the call)
//! and then runs the statement.
use crate::acl::{self, aclnewowner, AclObject, RoleGraph};
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact};
use crate::ddl::ext_spec::{AlterExt, QName};
use crate::ddl::schema::check_can_set_role;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::oids;

/// What an element of `OPTIONS (...)` does. Without a keyword it adds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionAction {
    Add,
    Set,
    Drop,
}

/// One element of `OPTIONS ([ADD | SET | DROP] name ['value'], ...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionChange {
    pub action: OptionAction,
    pub name: String,
    /// Empty for DROP.
    pub value: String,
}

/// The role a user mapping is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappingUser {
    Public,
    Role(Oid),
    /// Only for `DROP USER MAPPING IF EXISTS`, which skips an unknown role.
    Missing(String),
}

/// The two classes that share RENAME, OWNER TO and DROP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForeignKind {
    Wrapper,
    Server,
}

/// One statement on a foreign data object. In the ALTER forms the outer `None` keeps the current value and
/// the inner `None` is `NO HANDLER`, `NO VALIDATOR` or `VERSION NULL`.
#[derive(Clone, Debug, PartialEq)]
pub enum ForeignDdl {
    CreateWrapper { name: String, handler: Option<QName>, validator: Option<QName>, options: Vec<OptionChange> },
    AlterWrapper { name: String, handler: Option<Option<QName>>, validator: Option<Option<QName>>, options: Vec<OptionChange> },
    CreateServer {
        if_not_exists: bool,
        name: String,
        server_type: Option<String>,
        version: Option<String>,
        wrapper: String,
        options: Vec<OptionChange>,
    },
    AlterServer { name: String, version: Option<Option<String>>, options: Vec<OptionChange> },
    CreateMapping { if_not_exists: bool, user: MappingUser, server: String, options: Vec<OptionChange> },
    AlterMapping { user: MappingUser, server: String, options: Vec<OptionChange> },
    DropMapping { if_exists: bool, user: MappingUser, server: String },
    Alter { kind: ForeignKind, name: String, action: AlterExt },
    Drop { kind: ForeignKind, if_exists: bool, names: Vec<String>, cascade: bool },
}

impl ForeignDdl {
    /// The command tag.
    pub fn tag(&self) -> &'static str {
        match self {
            ForeignDdl::CreateWrapper { .. } => "CREATE FOREIGN DATA WRAPPER",
            ForeignDdl::AlterWrapper { .. } | ForeignDdl::Alter { kind: ForeignKind::Wrapper, .. } => {
                "ALTER FOREIGN DATA WRAPPER"
            }
            ForeignDdl::CreateServer { .. } => "CREATE SERVER",
            ForeignDdl::AlterServer { .. } | ForeignDdl::Alter { kind: ForeignKind::Server, .. } => "ALTER SERVER",
            ForeignDdl::CreateMapping { .. } => "CREATE USER MAPPING",
            ForeignDdl::AlterMapping { .. } => "ALTER USER MAPPING",
            ForeignDdl::DropMapping { .. } => "DROP USER MAPPING",
            ForeignDdl::Drop { kind: ForeignKind::Wrapper, .. } => "DROP FOREIGN DATA WRAPPER",
            ForeignDdl::Drop { kind: ForeignKind::Server, .. } => "DROP SERVER",
        }
    }
}

/// A call of a user-defined validator that must succeed before the statement may run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionCheck {
    pub validator: Oid,
    /// The options as `text[]` elements, `name=value`.
    pub options: Vec<String>,
    /// OID of the catalog the options belong to.
    pub catalog: Oid,
}

/// The row a CREATE or ALTER would store, with everything checked but a user-defined validator.
struct Prepared {
    object: ExtObject,
    created: bool,
    check: Option<OptionCheck>,
    warnings: Vec<PgError>,
}

enum Outcome {
    Store(Box<Prepared>),
    /// IF NOT EXISTS found the object.
    Skip(PgError),
}

fn undefined(message: String) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, message)
}

fn duplicate(message: String) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, message)
}

/// 42704 `foreign-data wrapper "x" does not exist`.
pub fn wrapper_does_not_exist(name: &str) -> PgError {
    undefined(format!("foreign-data wrapper \"{name}\" does not exist"))
}

/// 42704 `server "x" does not exist`.
pub fn server_does_not_exist(name: &str) -> PgError {
    undefined(format!("server \"{name}\" does not exist"))
}

/// A notice with the SQLSTATE of the error it stands for.
fn skipping(error: PgError) -> PgError {
    let mut notice = PgError::notice(format!("{}, skipping", error.message));
    notice.sqlstate = error.sqlstate;
    notice
}

fn warning(message: &str) -> PgError {
    let mut warning = PgError::new(SqlState::WARNING, message);
    warning.severity = Severity::Warning;
    warning
}

/// `text[]` elements of an option list, as `fdwoptions` and its siblings store them.
pub fn option_texts(options: &[(String, String)]) -> Vec<String> {
    options.iter().map(|(name, value)| format!("{name}={value}")).collect()
}

/// PG `transformGenericOptions` without the validator call: `old` after `changes`.
pub fn apply_option_changes(old: &[(String, String)], changes: &[OptionChange]) -> Result<Vec<(String, String)>> {
    let mut out = old.to_vec();
    for change in changes {
        let at = out.iter().position(|(name, _)| *name == change.name);
        match (change.action, at) {
            (OptionAction::Add, None) => out.push((change.name.clone(), change.value.clone())),
            (OptionAction::Add, Some(_)) => {
                return Err(duplicate(format!("option \"{}\" provided more than once", change.name)));
            }
            (OptionAction::Set, Some(i)) => out[i].1 = change.value.clone(),
            (OptionAction::Drop, Some(i)) => {
                out.remove(i);
            }
            (_, None) => return Err(undefined(format!("option \"{}\" not found", change.name))),
        }
    }
    if let Some((name, _)) = out.iter().find(|(name, _)| name.contains('=')) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid option name \"{name}\": must not contain \"=\""),
        ));
    }
    Ok(out)
}

/// The connection options `postgresql_fdw_validator` accepts, with the catalog each belongs to.
const LIBPQ_OPTIONS: &[(&str, Oid)] = &[
    ("authtype", class_oid::PG_FOREIGN_SERVER),
    ("service", class_oid::PG_FOREIGN_SERVER),
    ("user", class_oid::PG_USER_MAPPING),
    ("password", class_oid::PG_USER_MAPPING),
    ("connect_timeout", class_oid::PG_FOREIGN_SERVER),
    ("dbname", class_oid::PG_FOREIGN_SERVER),
    ("host", class_oid::PG_FOREIGN_SERVER),
    ("hostaddr", class_oid::PG_FOREIGN_SERVER),
    ("port", class_oid::PG_FOREIGN_SERVER),
    ("tty", class_oid::PG_FOREIGN_SERVER),
    ("options", class_oid::PG_FOREIGN_SERVER),
    ("requiressl", class_oid::PG_FOREIGN_SERVER),
    ("sslmode", class_oid::PG_FOREIGN_SERVER),
    ("gsslib", class_oid::PG_FOREIGN_SERVER),
    ("gssdelegation", class_oid::PG_FOREIGN_SERVER),
];

/// `postgresql_fdw_validator(text[], oid)`: 42601 for the first option `catalog` does not take.
pub fn postgresql_fdw_validator(options: &[String], catalog: Oid) -> Result<()> {
    let valid: Vec<&str> = LIBPQ_OPTIONS.iter().filter(|(_, c)| *c == catalog).map(|(name, _)| *name).collect();
    for option in options {
        let name = option.split_once('=').map_or(option.as_str(), |(name, _)| name);
        if valid.contains(&name) {
            continue;
        }
        let error = PgError::new(SqlState::SYNTAX_ERROR, format!("invalid option \"{name}\""));
        return Err(if valid.is_empty() {
            error.with_hint("There are no valid options in this context.")
        } else if let Some(near) = closest(name, &valid) {
            error.with_hint(format!("Perhaps you meant the option \"{near}\"."))
        } else {
            error
        });
    }
    Ok(())
}

/// The first of `candidates` nearest to `name`: at most four edits, and at most half of its length.
fn closest<'c>(name: &str, candidates: &[&'c str]) -> Option<&'c str> {
    let limit = (name.len() / 2).min(4);
    let mut best: Option<(usize, &'c str)> = None;
    for candidate in candidates {
        let distance = edit_distance(name, candidate);
        if distance <= limit && best.is_none_or(|(d, _)| distance < d) {
            best = Some((distance, candidate));
        }
    }
    best.map(|(_, candidate)| candidate)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let substituted = diagonal + usize::from(x != *y);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

impl CatalogSnapshot {
    pub fn foreign_wrappers(&self) -> impl Iterator<Item = &ForeignDataWrapper> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::ForeignDataWrapper(w) => Some(w),
            _ => None,
        })
    }
    pub fn foreign_wrapper(&self, oid: Oid) -> Option<&ForeignDataWrapper> {
        self.foreign_wrappers().find(|w| w.oid == oid)
    }
    pub fn foreign_wrapper_by_name(&self, name: &str) -> Option<&ForeignDataWrapper> {
        self.foreign_wrappers().find(|w| w.name == name)
    }
    pub fn foreign_servers(&self) -> impl Iterator<Item = &ForeignServer> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::ForeignServer(s) => Some(s),
            _ => None,
        })
    }
    pub fn foreign_server(&self, oid: Oid) -> Option<&ForeignServer> {
        self.foreign_servers().find(|s| s.oid == oid)
    }
    pub fn foreign_server_by_name(&self, name: &str) -> Option<&ForeignServer> {
        self.foreign_servers().find(|s| s.name == name)
    }
    pub fn user_mappings(&self) -> impl Iterator<Item = &UserMapping> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::UserMapping(m) => Some(m),
            _ => None,
        })
    }
    /// The mapping of exactly `user` (0 = PUBLIC) on `server`.
    pub fn user_mapping(&self, user: Oid, server: Oid) -> Option<&UserMapping> {
        self.user_mappings().find(|m| m.user == user && m.server == server)
    }
    /// The name PG prints for the role of a mapping.
    pub fn mapping_user_name(&self, user: Oid) -> String {
        match user {
            0 => "public".to_string(),
            role => self.role(role).map_or_else(|| role.to_string(), |r| r.name.clone()),
        }
    }
}

fn handler_oid(env: &CatalogEnv, name: &QName) -> Result<Oid> {
    let oid = lookup_func_exact(env, name, &[], false)?.unwrap_or(0);
    if func_rettype(env, oid) != oids::FDW_HANDLER {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("function {} must return type fdw_handler", name.display()),
        ));
    }
    Ok(oid)
}

fn validator_oid(env: &CatalogEnv, name: &QName) -> Result<Oid> {
    Ok(lookup_func_exact(env, name, &[oids::TEXT_ARRAY, oids::OID], false)?.unwrap_or(0))
}

/// Run the builtin validator, or say which user function the executor has to call.
pub(crate) fn check_options(
    env: &CatalogEnv,
    validator: Oid,
    options: &[(String, String)],
    catalog: Oid,
) -> Result<Option<OptionCheck>> {
    if validator == 0 {
        return Ok(None);
    }
    let options = option_texts(options);
    if env.internal_symbol(validator) == Some("postgresql_fdw_validator") {
        postgresql_fdw_validator(&options, catalog)?;
        return Ok(None);
    }
    Ok(Some(OptionCheck { validator, options, catalog }))
}

impl<'a> CatalogTxn<'a> {
    /// Run one statement. The caller has already made the call [`Self::foreign_option_check`] asks for.
    pub fn run_foreign(&mut self, stmt: &ForeignDdl) -> Result<()> {
        match stmt {
            ForeignDdl::DropMapping { if_exists, user, server } => return self.drop_user_mapping(*if_exists, user, server),
            ForeignDdl::Alter { kind, name, action } => return self.alter_foreign(*kind, name, action),
            ForeignDdl::Drop { kind, if_exists, names, cascade } => {
                return self.drop_foreign(*kind, *if_exists, names, *cascade);
            }
            _ => {}
        }
        let prepared = match self.prepare_foreign(stmt)? {
            Some(Outcome::Store(p)) => p,
            Some(Outcome::Skip(notice)) => {
                self.notice(notice);
                return Ok(());
            }
            None => return Err(PgError::internal("unexpected foreign object statement")),
        };
        for warning in prepared.warnings {
            self.notice(warning);
        }
        let mut object = prepared.object;
        if prepared.created {
            let oid = self.new_oid()?;
            let class = match &mut object {
                ExtObject::ForeignDataWrapper(w) => {
                    w.oid = oid;
                    ObjClass::ForeignDataWrapper
                }
                ExtObject::ForeignServer(s) => {
                    s.oid = oid;
                    ObjClass::ForeignServer
                }
                ExtObject::UserMapping(m) => {
                    m.oid = oid;
                    ObjClass::UserMapping
                }
                _ => return Err(PgError::internal("unexpected foreign object")),
            };
            self.put_ext(object)?;
            self.record_created(ObjectAddress::new(class, oid));
            return Ok(());
        }
        self.put_ext(object)
    }

    /// The user-defined validator call `stmt` needs, after every check that comes before it.
    pub fn foreign_option_check(&mut self, stmt: &ForeignDdl) -> Result<Option<OptionCheck>> {
        Ok(match self.prepare_foreign(stmt)? {
            Some(Outcome::Store(p)) => p.check,
            _ => None,
        })
    }

    fn prepare_foreign(&mut self, stmt: &ForeignDdl) -> Result<Option<Outcome>> {
        Ok(Some(match stmt {
            ForeignDdl::CreateWrapper { name, handler, validator, options } => {
                self.prepare_create_wrapper(name, handler.as_ref(), validator.as_ref(), options)?
            }
            ForeignDdl::AlterWrapper { name, handler, validator, options } => {
                self.prepare_alter_wrapper(name, handler.as_ref(), validator.as_ref(), options)?
            }
            ForeignDdl::CreateServer { if_not_exists, name, server_type, version, wrapper, options } => {
                let snap = self.snapshot()?;
                if snap.foreign_server_by_name(name).is_some() {
                    let error = duplicate(format!("server \"{name}\" already exists"));
                    return if *if_not_exists { Ok(Some(Outcome::Skip(skipping(error)))) } else { Err(error) };
                }
                let w = snap.foreign_wrapper_by_name(wrapper).ok_or_else(|| wrapper_does_not_exist(wrapper))?.clone();
                self.require_wrapper_usage(self.current_user(), &w)?;
                let options = apply_option_changes(&[], options)?;
                let check = check_options(&self.env()?, w.validator, &options, class_oid::PG_FOREIGN_SERVER)?;
                let row = ForeignServer {
                    oid: 0,
                    name: name.clone(),
                    owner: self.current_user(),
                    wrapper: w.oid,
                    server_type: server_type.clone(),
                    version: version.clone(),
                    acl: None,
                    options,
                };
                stored(ExtObject::ForeignServer(row), true, check)
            }
            ForeignDdl::AlterServer { name, version, options } => {
                let snap = self.snapshot()?;
                let mut s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
                if let Some(version) = version {
                    s.version = version.clone();
                }
                let mut check = None;
                if !options.is_empty() {
                    s.options = apply_option_changes(&s.options, options)?;
                    check = self.server_check(&s, &s.options, class_oid::PG_FOREIGN_SERVER)?;
                }
                stored(ExtObject::ForeignServer(s), false, check)
            }
            ForeignDdl::CreateMapping { if_not_exists, user, server, options } => {
                let snap = self.snapshot()?;
                let user = mapping_role(user)?;
                let s = snap.foreign_server_by_name(server).ok_or_else(|| server_does_not_exist(server))?.clone();
                self.require_mapping_rights(user, &s)?;
                if snap.user_mapping(user, s.oid).is_some() {
                    let shown = snap.mapping_user_name(user);
                    let error = duplicate(format!("user mapping for \"{shown}\" already exists for server \"{server}\""));
                    return if *if_not_exists { Ok(Some(Outcome::Skip(skipping(error)))) } else { Err(error) };
                }
                let options = apply_option_changes(&[], options)?;
                let check = self.server_check(&s, &options, class_oid::PG_USER_MAPPING)?;
                stored(ExtObject::UserMapping(UserMapping { oid: 0, user, server: s.oid, options }), true, check)
            }
            ForeignDdl::AlterMapping { user, server, options } => {
                let snap = self.snapshot()?;
                let user = mapping_role(user)?;
                let s = snap.foreign_server_by_name(server).ok_or_else(|| server_does_not_exist(server))?.clone();
                let mut m = snap
                    .user_mapping(user, s.oid)
                    .ok_or_else(|| mapping_does_not_exist(&snap.mapping_user_name(user), server))?
                    .clone();
                self.require_mapping_rights(user, &s)?;
                m.options = apply_option_changes(&m.options, options)?;
                let check = self.server_check(&s, &m.options, class_oid::PG_USER_MAPPING)?;
                stored(ExtObject::UserMapping(m), false, check)
            }
            ForeignDdl::DropMapping { .. } | ForeignDdl::Alter { .. } | ForeignDdl::Drop { .. } => return Ok(None),
        }))
    }

    fn prepare_create_wrapper(
        &mut self,
        name: &str,
        handler: Option<&QName>,
        validator: Option<&QName>,
        options: &[OptionChange],
    ) -> Result<Outcome> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to create foreign-data wrapper \"{name}\""),
            )
            .with_hint("Must be superuser to create a foreign-data wrapper."));
        }
        let env = self.env()?;
        if env.snapshot().foreign_wrapper_by_name(name).is_some() {
            return Err(duplicate(format!("foreign-data wrapper \"{name}\" already exists")));
        }
        let handler = handler.map_or(Ok(0), |f| handler_oid(&env, f))?;
        let validator = validator.map_or(Ok(0), |f| validator_oid(&env, f))?;
        let options = apply_option_changes(&[], options)?;
        let check = check_options(&env, validator, &options, class_oid::PG_FOREIGN_DATA_WRAPPER)?;
        let owner = self.current_user();
        let row = ForeignDataWrapper { oid: 0, name: name.to_string(), owner, handler, validator, acl: None, options };
        Ok(stored(ExtObject::ForeignDataWrapper(row), true, check))
    }

    fn prepare_alter_wrapper(
        &mut self,
        name: &str,
        handler: Option<&Option<QName>>,
        validator: Option<&Option<QName>>,
        options: &[OptionChange],
    ) -> Result<Outcome> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to alter foreign-data wrapper \"{name}\""),
            )
            .with_hint("Must be superuser to alter a foreign-data wrapper."));
        }
        let env = self.env()?;
        let mut w = env.snapshot().foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
        let mut warnings = Vec::new();
        if let Some(handler) = handler {
            w.handler = handler.as_ref().map_or(Ok(0), |f| handler_oid(&env, f))?;
            warnings.push(warning(
                "changing the foreign-data wrapper handler can change behavior of existing foreign tables",
            ));
        }
        if let Some(validator) = validator {
            w.validator = validator.as_ref().map_or(Ok(0), |f| validator_oid(&env, f))?;
            // Without a validator nothing can become invalid.
            if w.validator != 0 {
                warnings.push(warning(
                    "changing the foreign-data wrapper validator can cause the options for dependent objects to become invalid",
                ));
            }
        }
        let mut check = None;
        if !options.is_empty() {
            w.options = apply_option_changes(&w.options, options)?;
            check = check_options(&env, w.validator, &w.options, class_oid::PG_FOREIGN_DATA_WRAPPER)?;
        }
        Ok(Outcome::Store(Box::new(Prepared {
            object: ExtObject::ForeignDataWrapper(w),
            created: false,
            check,
            warnings,
        })))
    }

    /// The validator call for options of `catalog` that hang off `server`.
    pub(crate) fn server_check(
        &mut self,
        server: &ForeignServer,
        options: &[(String, String)],
        catalog: Oid,
    ) -> Result<Option<OptionCheck>> {
        let env = self.env()?;
        let validator = env.snapshot().foreign_wrapper(server.wrapper).map_or(0, |w| w.validator);
        check_options(&env, validator, options, catalog)
    }

    fn require_wrapper_usage(&mut self, role: Oid, w: &ForeignDataWrapper) -> Result<()> {
        if self.has_usage(role, AclObject::ForeignDataWrapper, w.owner, w.acl.as_ref())? {
            return Ok(());
        }
        Err(errors::permission_denied_for("foreign-data wrapper", &w.name))
    }

    /// 42501 `permission denied for foreign server x` without USAGE for `role`.
    pub(crate) fn require_server_usage(&mut self, role: Oid, s: &ForeignServer) -> Result<()> {
        if self.has_usage(role, AclObject::ForeignServer, s.owner, s.acl.as_ref())? {
            return Ok(());
        }
        Err(errors::permission_denied_for("foreign server", &s.name))
    }

    fn has_usage(&mut self, role: Oid, kind: AclObject, owner: Oid, stored: Option<&Acl>) -> Result<bool> {
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, self.env()?.database())?;
        acl::has_privilege(&graph, role, owner, &acl::effective_acl(kind, owner, stored)?, acl_mode::USAGE)
    }

    /// PG `user_mapping_ddl_aclcheck`: the owner of the server may change every mapping, another role its
    /// own one when it has USAGE on the server.
    fn require_mapping_rights(&mut self, user: Oid, server: &ForeignServer) -> Result<()> {
        let owned = self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, server.oid));
        if owned.is_ok() || user != self.current_user() {
            return owned;
        }
        self.require_server_usage(user, server)
    }

    fn drop_user_mapping(&mut self, if_exists: bool, user: &MappingUser, server: &str) -> Result<()> {
        let missing = |txn: &mut Self, error: PgError| {
            if !if_exists {
                return Err(error);
            }
            txn.notice(PgError::notice(format!("{}, skipping", error.message)));
            Ok(())
        };
        let user = match user {
            MappingUser::Missing(name) => return missing(self, undefined(format!("role \"{name}\" does not exist"))),
            other => mapping_role(other)?,
        };
        let snap = self.snapshot()?;
        let Some(s) = snap.foreign_server_by_name(server).cloned() else {
            return missing(self, server_does_not_exist(server));
        };
        let Some(m) = snap.user_mapping(user, s.oid) else {
            return missing(self, mapping_does_not_exist(&snap.mapping_user_name(user), server));
        };
        self.require_mapping_rights(user, &s)?;
        self.drop_objects(&[ObjectAddress::new(ObjClass::UserMapping, m.oid)], DropBehavior::Cascade)
    }

    fn alter_foreign(&mut self, kind: ForeignKind, name: &str, action: &AlterExt) -> Result<()> {
        let snap = self.snapshot()?;
        match (kind, action) {
            (_, AlterExt::SetSchema(_)) => Err(PgError::internal("foreign objects have no schema")),
            (ForeignKind::Wrapper, AlterExt::Rename(new_name)) => {
                let mut w = snap.foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid))?;
                if snap.foreign_wrapper_by_name(new_name).is_some() {
                    return Err(duplicate(format!("foreign-data wrapper \"{new_name}\" already exists")));
                }
                w.name = new_name.clone();
                self.put_ext(ExtObject::ForeignDataWrapper(w))
            }
            (ForeignKind::Server, AlterExt::Rename(new_name)) => {
                let mut s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
                if snap.foreign_server_by_name(new_name).is_some() {
                    return Err(duplicate(format!("server \"{new_name}\" already exists")));
                }
                s.name = new_name.clone();
                self.put_ext(ExtObject::ForeignServer(s))
            }
            (ForeignKind::Wrapper, AlterExt::Owner(owner)) => {
                let w = snap.foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
                self.set_wrapper_owner(w, *owner)
            }
            (ForeignKind::Server, AlterExt::Owner(owner)) => {
                let s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.set_server_owner(s, *owner)
            }
        }
    }

    /// PG `AlterForeignDataWrapperOwner_internal`.
    pub(crate) fn set_wrapper_owner(&mut self, mut w: ForeignDataWrapper, new_owner: Oid) -> Result<()> {
        let denied = |hint: &str| {
            PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to change owner of foreign-data wrapper \"{}\"", w.name),
            )
            .with_hint(hint)
        };
        if !self.current_is_superuser_ext()? {
            return Err(denied("Must be superuser to change owner of a foreign-data wrapper."));
        }
        if !self.is_superuser(new_owner)? {
            return Err(denied("The owner of a foreign-data wrapper must be a superuser."));
        }
        if w.owner == new_owner {
            return Ok(());
        }
        w.acl = w.acl.as_ref().map(|a| aclnewowner(a, w.owner, new_owner)).transpose()?;
        w.owner = new_owner;
        self.put_ext(ExtObject::ForeignDataWrapper(w))
    }

    /// PG `AlterForeignServerOwner_internal`.
    pub(crate) fn set_server_owner(&mut self, mut s: ForeignServer, new_owner: Oid) -> Result<()> {
        if s.owner == new_owner {
            return Ok(());
        }
        if !self.current_is_superuser_ext()? {
            self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
            let snap = self.snapshot()?;
            let graph = RoleGraph::build(&snap, self.env()?.database())?;
            check_can_set_role(&snap, &graph, self.current_user(), new_owner)?;
            if let Some(w) = snap.foreign_wrapper(s.wrapper) {
                self.require_wrapper_usage(new_owner, w)?;
            }
        }
        s.acl = s.acl.as_ref().map(|a| aclnewowner(a, s.owner, new_owner)).transpose()?;
        s.owner = new_owner;
        self.put_ext(ExtObject::ForeignServer(s))
    }

    fn drop_foreign(&mut self, kind: ForeignKind, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for name in names {
            let snap = self.snapshot()?;
            let (found, error) = match kind {
                ForeignKind::Wrapper => (
                    snap.foreign_wrapper_by_name(name).map(|w| ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid)),
                    wrapper_does_not_exist(name),
                ),
                ForeignKind::Server => (
                    snap.foreign_server_by_name(name).map(|s| ObjectAddress::new(ObjClass::ForeignServer, s.oid)),
                    server_does_not_exist(name),
                ),
            };
            match found {
                Some(addr) => {
                    self.require_owner(&addr)?;
                    targets.push(addr);
                }
                None if if_exists => self.notice(PgError::notice(format!("{}, skipping", error.message))),
                None => return Err(error),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}

fn stored(object: ExtObject, created: bool, check: Option<OptionCheck>) -> Outcome {
    Outcome::Store(Box::new(Prepared { object, created, check, warnings: Vec::new() }))
}

fn mapping_role(user: &MappingUser) -> Result<Oid> {
    match user {
        MappingUser::Public => Ok(0),
        MappingUser::Role(oid) => Ok(*oid),
        MappingUser::Missing(name) => Err(undefined(format!("role \"{name}\" does not exist"))),
    }
}

fn mapping_does_not_exist(user: &str, server: &str) -> PgError {
    undefined(format!("user mapping for \"{user}\" does not exist for server \"{server}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(action: OptionAction, name: &str, value: &str) -> OptionChange {
        OptionChange { action, name: name.into(), value: value.into() }
    }

    #[test]
    fn option_changes_apply_in_order_and_keep_positions() {
        let old = vec![("a".to_string(), "1".to_string()), ("b".to_string(), "2".to_string())];
        let changes =
            [change(OptionAction::Set, "a", "9"), change(OptionAction::Drop, "b", ""), change(OptionAction::Add, "c", "x=y")];
        assert_eq!(option_texts(&apply_option_changes(&old, &changes).unwrap()), ["a=9", "c=x=y"]);
        let code = |c| apply_option_changes(&old, &[c]).unwrap_err().sqlstate;
        assert_eq!(code(change(OptionAction::Add, "a", "")), SqlState::DUPLICATE_OBJECT);
        assert_eq!(code(change(OptionAction::Drop, "z", "")), SqlState::UNDEFINED_OBJECT);
        assert_eq!(code(change(OptionAction::Add, "p=q", "")), SqlState::INVALID_PARAMETER_VALUE);
    }

    #[test]
    fn the_libpq_validator_hints_at_the_nearest_option_of_the_catalog() {
        let hint = |option: &str, catalog| postgresql_fdw_validator(&[option.to_string()], catalog).unwrap_err().hint;
        assert!(postgresql_fdw_validator(&["host=x".into(), "port=1".into()], class_oid::PG_FOREIGN_SERVER).is_ok());
        assert_eq!(hint("hst=x", class_oid::PG_FOREIGN_SERVER).as_deref(), Some("Perhaps you meant the option \"host\"."));
        assert_eq!(hint("hostad=x", class_oid::PG_FOREIGN_SERVER).as_deref(), Some("Perhaps you meant the option \"host\"."));
        assert_eq!(hint("zzzzzzzzzz=x", class_oid::PG_FOREIGN_SERVER), None);
        assert_eq!(hint("passwd=x", class_oid::PG_USER_MAPPING).as_deref(), Some("Perhaps you meant the option \"password\"."));
        let none = "There are no valid options in this context.";
        assert_eq!(hint("host=x", class_oid::PG_FOREIGN_DATA_WRAPPER).as_deref(), Some(none));
    }
}
