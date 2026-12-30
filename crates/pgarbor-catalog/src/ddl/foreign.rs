//! FOREIGN DATA WRAPPER, SERVER and USER MAPPING statements (PG `commands/foreigncmds.c`).
//!
//! The objects are `ExtObject`s, so they are transactional, copied by branches and dropped through the
//! dependency graph: a server depends on its wrapper, a user mapping on its server.
//!
//! OPTIONS lists are checked by the validator of the wrapper. `postgresql_fdw_validator` is builtin and
//! runs here. A validator made with CREATE FUNCTION can only run in the executor, so [`CatalogTxn::run_foreign`]
//! stops after the checks PostgreSQL makes before the call and returns the finished row. The executor makes the
//! call and stores that row with [`CatalogTxn::store_foreign`]; nothing is looked up again.
use crate::acl::{self, aclnewowner, AclObject, RoleGraph};
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact};
use crate::ddl::ext_spec::{AlterExt, QName};
use crate::ddl::schema::check_can_set_role;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::ddl::spec::ForeignTableSpec;
use crate::snapshot::{CatalogSnapshot, ClassRef};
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
    /// `ALTER [FOREIGN] TABLE` with OPTIONS actions: on the table (`None`) or on a column.
    TableOptions { foreign: bool, if_exists: bool, table: QName, changes: Vec<(Option<String>, Vec<OptionChange>)> },
    /// `IMPORT FOREIGN SCHEMA` from `server` into `local_schema`: the checks that come before the wrapper's
    /// handler is called. The handler (a C function) is what lists the tables, and PGArbor has none.
    ImportSchema { server: String, local_schema: String, options: Vec<OptionChange> },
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
            ForeignDdl::ImportSchema { .. } => "IMPORT FOREIGN SCHEMA",
            ForeignDdl::AlterMapping { .. } => "ALTER USER MAPPING",
            ForeignDdl::DropMapping { .. } => "DROP USER MAPPING",
            ForeignDdl::Drop { kind: ForeignKind::Wrapper, .. } => "DROP FOREIGN DATA WRAPPER",
            ForeignDdl::Drop { kind: ForeignKind::Server, .. } => "DROP SERVER",
            ForeignDdl::TableOptions { foreign: true, .. } => "ALTER FOREIGN TABLE",
            ForeignDdl::TableOptions { foreign: false, .. } => "ALTER TABLE",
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

/// The row a CREATE or ALTER stores, with everything checked but a user-defined validator.
#[derive(Clone, Debug)]
pub struct ForeignChange {
    object: ExtObject,
    created: bool,
    /// The call that must succeed before the row is stored.
    pub check: Option<OptionCheck>,
}

impl ForeignChange {
    /// The catalog key of the row an ALTER replaces.
    pub fn replaced_key(&self) -> Option<Vec<u8>> {
        (!self.created).then(|| crate::persist::keys::object_key(ObjKind::Ext, self.object.oid()))
    }

    /// 23505 if the object to create has been created since its name was looked up.
    fn check_still_free(&self, snap: &CatalogSnapshot) -> Result<()> {
        let (table, index, key) = match &self.object {
            ExtObject::ForeignDataWrapper(w) if snap.foreign_wrapper_by_name(&w.name).is_some() => {
                ("pg_foreign_data_wrapper", "pg_foreign_data_wrapper_name_index", format!("(fdwname)=({})", w.name))
            }
            ExtObject::ForeignServer(s) if snap.foreign_server_by_name(&s.name).is_some() => {
                ("pg_foreign_server", "pg_foreign_server_name_index", format!("(srvname)=({})", s.name))
            }
            ExtObject::UserMapping(m) if snap.user_mapping(m.user, m.server).is_some() => (
                "pg_user_mapping",
                "pg_user_mapping_user_server_index",
                format!("(umuser, umserver)=({}, {})", m.user, m.server),
            ),
            _ => return Ok(()),
        };
        Err(errors::catalog_key_exists(table, index, format!("Key {key} already exists.")))
    }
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
pub fn closest<'c>(name: &str, candidates: &[&'c str]) -> Option<&'c str> {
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

/// The wrappers PGArbor has the handler of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    File,
    Postgres,
}

/// What the handler function `oid` of a wrapper is, if PGArbor has it.
pub fn handler(snap: &CatalogSnapshot, oid: Oid) -> Option<Handler> {
    match c_symbol(snap, oid)? {
        "file_fdw_handler" => Some(Handler::File),
        "postgres_fdw_handler" => Some(Handler::Postgres),
        _ => None,
    }
}

/// The symbol of the `LANGUAGE C` function `oid`.
pub fn c_symbol(snap: &CatalogSnapshot, oid: Oid) -> Option<&str> {
    let f = snap.function(oid)?;
    (f.language == crate::builtin::LANG_C).then_some(f.body.as_str())
}

/// The wrapper's handler of foreign table `table`; `None` when its rows cannot be reached.
pub fn table_handler(snap: &CatalogSnapshot, table: Oid) -> Option<Handler> {
    let server = snap.foreign_server(snap.relation(table)?.foreign.as_ref()?.server)?;
    handler(snap, snap.foreign_wrapper(server.wrapper)?.handler)
}

/// Why the rows of foreign table `table` cannot be reached: its wrapper has no handler (55000).
pub fn no_access(snap: &CatalogSnapshot, table: Oid) -> PgError {
    let wrapper = snap
        .relation(table)
        .and_then(|r| r.foreign.as_ref())
        .and_then(|f| snap.foreign_server(f.server))
        .and_then(|s| snap.foreign_wrapper(s.wrapper));
    match wrapper {
        Some(w) if w.handler == 0 => PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("foreign-data wrapper \"{}\" has no handler", w.name),
        ),
        // What still asks here writes rows, which a handler PGArbor has does not.
        Some(w) if handler(snap, w.handler).is_some() => PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cannot insert into foreign table \"{}\"", snap.relation(table).map_or("", |r| r.name.as_str())),
        ),
        // A handler is a C function that returns callbacks.
        Some(_) => PgError::unimplemented("CAT-13", "foreign-data wrapper handlers"),
        None => errors::cache_lookup_failed("foreign table", table),
    }
}

/// The user-defined validator calls for the options of a foreign table and of its columns.
pub fn foreign_table_checks(env: &CatalogEnv, table: Oid) -> Result<Vec<OptionCheck>> {
    let snap = env.snapshot();
    let Some(f) = snap.relation(table).and_then(|r| r.foreign.as_ref()) else { return Ok(Vec::new()) };
    let validator =
        snap.foreign_server(f.server).and_then(|s| snap.foreign_wrapper(s.wrapper)).map_or(0, |w| w.validator);
    let mut out = Vec::new();
    out.extend(check_options(env, validator, &f.options, class_oid::PG_FOREIGN_TABLE)?);
    for options in f.columns.values() {
        out.extend(check_options(env, validator, options, class_oid::PG_ATTRIBUTE)?);
    }
    Ok(out)
}

/// The `OPTIONS` actions of one ALTER TABLE, applied to `row` in order. As PG `ATExecGenericOptions` and
/// `ATExecAlterColumnGenericOptions`, each action validates the one list it produces, even an empty one, and no
/// other. Returns the calls of a user-defined validator for the actions that applied, and the error of the first
/// one that did not; nothing after it is looked at.
pub(super) fn change_table_options(
    env: &CatalogEnv,
    snap: &CatalogSnapshot,
    table: Oid,
    row: &mut ForeignTable,
    changes: &[(Option<String>, Vec<OptionChange>)],
) -> (Vec<OptionCheck>, Result<()>) {
    let validator = snap.foreign_server(row.server).and_then(|s| snap.foreign_wrapper(s.wrapper)).map_or(0, |w| w.validator);
    let mut checks = Vec::new();
    let applied = changes.iter().try_for_each(|(column, changes)| -> Result<()> {
        let check = match column {
            None => {
                row.options = apply_option_changes(&row.options, changes)?;
                check_options(env, validator, &row.options, class_oid::PG_FOREIGN_TABLE)?
            }
            Some(name) => {
                let attnum = foreign_column(snap, table, name)?;
                let old = row.columns.remove(&attnum).unwrap_or_default();
                let new = apply_option_changes(&old, changes)?;
                let check = check_options(env, validator, &new, class_oid::PG_ATTRIBUTE)?;
                if !new.is_empty() {
                    row.columns.insert(attnum, new);
                }
                check
            }
        };
        checks.extend(check);
        Ok(())
    });
    (checks, applied)
}

/// The calls of a user-defined validator that altering the options of `table` makes, and the error of the action
/// that stops it, if one does: PostgreSQL makes the calls of the earlier actions before it raises that error.
/// `env` is the catalog as it was before the statement.
pub fn altered_option_checks(
    env: &CatalogEnv,
    table: &QName,
    changes: &[(Option<String>, Vec<OptionChange>)],
) -> Result<(Vec<OptionCheck>, Option<PgError>)> {
    let Some(ClassRef::Relation(oid)) = env.lookup_class(table.schema.as_deref(), &table.name)? else {
        return Ok((Vec::new(), None));
    };
    let snap = env.snapshot();
    let Some(mut row) = snap.relation(oid).and_then(|r| r.foreign.clone()) else { return Ok((Vec::new(), None)) };
    let (checks, applied) = change_table_options(env, snap, oid, &mut row, changes);
    Ok((checks, applied.err()))
}

fn foreign_column(snap: &CatalogSnapshot, table: Oid, name: &str) -> Result<i16> {
    let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
    // PG `ATExecAlterColumnGenericOptions`: a system attribute is found by name and refused.
    if rel.kind.has_system_columns() && super::common::is_system_column_name(name) {
        return Err(errors::cannot_alter_system_column(name));
    }
    rel.columns.iter().find(|c| !c.dropped && c.name == name).map(|c| c.attnum).ok_or_else(|| {
        PgError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{name}\" of relation \"{}\" does not exist", rel.name),
        )
    })
}

fn stored(object: ExtObject, created: bool, check: Option<OptionCheck>) -> ForeignChange {
    ForeignChange { object, created, check }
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
        let hint = |option: &str, catalog| postgresql_fdw_validator(&[option.to_string()], catalog).unwrap_err().into_inner().hint;
        assert!(postgresql_fdw_validator(&["host=x".into(), "port=1".into()], class_oid::PG_FOREIGN_SERVER).is_ok());
        assert_eq!(hint("hst=x", class_oid::PG_FOREIGN_SERVER).as_deref(), Some("Perhaps you meant the option \"host\"."));
        assert_eq!(hint("hostad=x", class_oid::PG_FOREIGN_SERVER).as_deref(), Some("Perhaps you meant the option \"host\"."));
        assert_eq!(hint("zzzzzzzzzz=x", class_oid::PG_FOREIGN_SERVER), None);
        assert_eq!(hint("passwd=x", class_oid::PG_USER_MAPPING).as_deref(), Some("Perhaps you meant the option \"password\"."));
        let none = "There are no valid options in this context.";
        assert_eq!(hint("host=x", class_oid::PG_FOREIGN_DATA_WRAPPER).as_deref(), Some(none));
    }
}

#[path = "foreign_ddl.rs"]
mod foreign_ddl;
