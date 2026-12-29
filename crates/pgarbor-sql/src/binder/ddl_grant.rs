//! GRANT / REVOKE of privileges and role membership (SQL-39). PG references: `aclchk.c`
//! (`ExecuteGrantStmt`, `objectNamesToOids`, `expand_all_col_privileges`), `user.c`
//! (`GrantRole`, `AddRoleMems`), `gram.y` (`GrantStmt`, `RevokeStmt`, `GrantRoleStmt`,
//! `privilege_target`, `grantee`).
//!
//! `bind_grant(b, stmt)` handles `Statement::Grant(Grant { privileges, objects, grantees,
//! with_grant_option, as_grantor, granted_by, current_grants })` and `Statement::Revoke(Revoke {
//! grant_option_for, privileges, objects, grantees, granted_by, cascade })`:
//! * Privileges: `ALL [PRIVILEGES]` -> `PrivilegeSet::All`; else the union of `Action`s as ACL bits via
//!   `pgarbor_catalog::model::acl_mode`. A privilege invalid for the object kind: 0LP01 `invalid
//!   privilege type TRUNCATE for sequence`/`... for schema` etc. (`ExecuteGrantStmt`). Column lists
//!   `SELECT (a, b)` -> `GrantSpec.columns` (attnums; table targets only: 0LP01 `column privileges are
//!   only valid for relations` otherwise).
//! * Objects (`GrantObjects`): `Tables(names)` (no `TABLE` keyword = tables, views, sequences allowed
//!   by name), `Sequences`, `Schemas`, `Databases`, `Function`/`Procedure` (with argument types),
//!   `AllTablesInSchema`/`AllSequencesInSchema`/`AllFunctionsInSchema`. Kinds that PostgreSQL rejects
//!   as syntax (`VIEW`, `ALL VIEWS IN SCHEMA`, Snowflake kinds) -> 42601.
//!   One `GrantSpec` per named object (`GrantTarget::Object(ObjectAddress)`) or per `ALL ... IN SCHEMA`
//!   target; every spec lists ALL grantees.
//! * Grantees: role names, `PUBLIC` (OID 0), `CURRENT_USER`/`CURRENT_ROLE`/`SESSION_USER`; unknown role
//!   42704 `role "x" does not exist`. `WITH GRANT OPTION` -> `grant_option`; `GRANTED BY r` -> `grantor`
//!   (must be the current user, else 0A000 `grantor must be current user`; default current user).
//!   REVOKE: `GRANT OPTION FOR` -> `grant_option = true`, `CASCADE` -> `cascade`.
//! * Order of checks follows `ExecuteGrantStmt`: grantor, objects, grantees, then privilege validity.
//!
//! `ALTER DEFAULT PRIVILEGES` is `ExtraStatement::AlterDefaultPrivileges`: `bind_alter_default_privileges`
//! validates it like PG and yields `BoundStatement::AlterDefaultPrivileges`.
//!
//! `bind_grant_role_extra` / `bind_revoke_role_extra`: `GRANT r1, r2 TO m1, m2 [WITH ADMIN OPTION | ...] [GRANTED BY g]` ->
//! `GrantRole(Vec<MembershipSpec>)`, `REVOKE [ADMIN | INHERIT | SET OPTION FOR] r FROM m [CASCADE]` -> `RevokeRole`
//! (parsed via `ExtraStatement::{GrantRole, RevokeRole}`).
//! Self-membership and other membership rules are enforced by the catalog (`ddl::spec::MembershipSpec`).
use std::collections::BTreeMap;

use pgarbor_catalog::acl::AclObject;
use pgarbor_catalog::ddl::seclabel::SEQUENCE_COLUMNS;
use pgarbor_catalog::ddl::spec::{DefaultPrivilegesSpec, GrantSpec, GrantTarget, MembershipOption, MembershipSpec, PrivilegeSet};
use pgarbor_catalog::model::{acl_mode, FuncKind, Function, SYSTEM_COLUMNS};
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::{errors as cat_errors, CatalogEnv, ObjClass, ObjectAddress, RelKind};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    Action, CascadeOption, DataType, Grant, GrantObjects, Grantee, GranteeName, GranteesType, Ident, ObjectName,
    ObjectNamePart, Privileges, Statement,
};

use crate::parser::Parsed;

use super::context::Binder;
use super::dispatch::{GRANT_FURTHER_ROUTINES_KEY, GRANT_ROUTINE_KEY};
use super::types;
use crate::diag;
use crate::extra_stmt::{AlterDefaultPrivileges, DefaultAclObject, GrantedRole, ParameterGrant};
use crate::ir::{BoundParameterGrant, BoundStatement};
use crate::names::QualName;

/// SQLSTATE 0LP01 `invalid_grant_operation` (also the SQLSTATE of the privilege WARNINGs).
const INVALID_GRANT_OPERATION: SqlState = SqlState(*b"0LP01");

/// Routine kinds a `ON FUNCTION|PROCEDURE|ROUTINE` object names: `Function` (not procedures),
/// `Procedure` (procedures only), `Any` (`ROUTINE`, PG `OBJECT_ROUTINE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoutineWant {
    Function,
    Procedure,
    Any,
}

/// The statement's `objtype` (PG `GrantStmt.objtype`): decides the top-level privilege check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjType {
    /// `TABLE` / no keyword: relations and sequences (`ALL_RELATION | ALL_SEQUENCE`).
    Table,
    Sequence,
    Database,
    Schema,
    Function,
    Procedure,
    Language,
    Type,
    Domain,
    LargeObject,
    ForeignDataWrapper,
    ForeignServer,
    Tablespace,
}

impl ObjType {
    /// Privileges valid for the statement kind (`ExecuteGrantStmt` `all_privileges`).
    fn all_privileges(self) -> u32 {
        match self {
            ObjType::Table => acl_mode::ALL_RELATION | acl_mode::ALL_SEQUENCE,
            ObjType::Sequence => acl_mode::ALL_SEQUENCE,
            ObjType::Database => acl_mode::ALL_DATABASE,
            ObjType::Schema => acl_mode::ALL_SCHEMA,
            ObjType::Function | ObjType::Procedure => acl_mode::ALL_FUNCTION,
            ObjType::Language => acl_mode::ALL_LANGUAGE,
            ObjType::ForeignDataWrapper | ObjType::ForeignServer => acl_mode::USAGE,
            ObjType::Tablespace => acl_mode::CREATE,
            ObjType::Type | ObjType::Domain => acl_mode::ALL_TYPE,
            ObjType::LargeObject => acl_mode::SELECT | acl_mode::UPDATE,
        }
    }

    /// The word in `invalid privilege type X for <word>` (PG `errormsg` of `ExecuteGrantStmt`).
    fn word(self) -> &'static str {
        match self {
            ObjType::Table => "relation",
            ObjType::Sequence => "sequence",
            ObjType::Database => "database",
            ObjType::Schema => "schema",
            ObjType::Function => "function",
            ObjType::Procedure => "procedure",
            ObjType::Language => "language",
            ObjType::ForeignDataWrapper => "foreign-data wrapper",
            ObjType::ForeignServer => "foreign server",
            ObjType::Tablespace => "tablespace",
            ObjType::Type => "type",
            ObjType::Domain => "domain",
            ObjType::LargeObject => "large object",
        }
    }
}

/// One target of the statement resolved to OIDs (a single object, or an `ALL ... IN SCHEMA` group).
struct Resolved {
    target: GrantTarget,
    /// Unqualified name used in WARNING / ERROR texts (`NameStr(relname)` in PG).
    name: String,
    /// A sequence (`relkind = 'S'`) addressed through a table-kind target.
    is_sequence: bool,
    /// Relation OID for column privileges (`None` for sequences, schemas, databases, routines).
    relation: Option<Oid>,
}

/// Grant parameters shared by every spec of one statement.
struct SpecBase {
    grantees: Vec<Oid>,
    grant_option: bool,
    grantor: Oid,
    cascade: bool,
}

impl SpecBase {
    fn spec(&self, target: &GrantTarget, privileges: PrivilegeSet, columns: Vec<i16>) -> GrantSpec {
        GrantSpec {
            target: target.clone(),
            privileges,
            grantees: self.grantees.clone(),
            grant_option: self.grant_option,
            grantor: self.grantor,
            columns,
            cascade: self.cascade,
        }
    }
}

/// The GRANT or REVOKE fields the shared implementation needs.
struct GrantInput<'s> {
    revoke: bool,
    privileges: &'s Privileges,
    objects: Option<&'s GrantObjects>,
    grantees: &'s [Grantee],
    /// GRANT: `WITH GRANT OPTION`; REVOKE: `GRANT OPTION FOR`.
    grant_option: bool,
    granted_by: Option<&'s Ident>,
    cascade: bool,
}

/// `GRANT`/`REVOKE` on objects.
pub fn bind_grant(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    match stmt {
        Statement::Grant(g) => {
            if g.as_grantor.is_some() {
                // PostgreSQL has no `GRANT ... AS grantor`.
                return Err(diag::syntax_error_near("AS", None));
            }
            if let Some(kind) = &g.current_grants {
                let token = match kind {
                    sqlparser::ast::CurrentGrantsKind::CopyCurrentGrants => "COPY",
                    sqlparser::ast::CurrentGrantsKind::RevokeCurrentGrants => "REVOKE",
                };
                return Err(diag::syntax_error_near(token, None));
            }
            bind_grant_input(
                b,
                GrantInput {
                    revoke: false,
                    privileges: &g.privileges,
                    objects: g.objects.as_ref(),
                    grantees: &g.grantees,
                    grant_option: g.with_grant_option,
                    granted_by: g.granted_by.as_ref(),
                    cascade: false,
                },
            )
        }
        Statement::Revoke(r) => bind_grant_input(
            b,
            GrantInput {
                revoke: true,
                privileges: &r.privileges,
                objects: r.objects.as_ref(),
                grantees: &r.grantees,
                grant_option: r.grant_option_for,
                granted_by: r.granted_by.as_ref(),
                cascade: matches!(r.cascade, Some(CascadeOption::Cascade)),
            },
        ),
        _ => Err(PgError::internal("binder: bind_grant called with a statement that is not GRANT or REVOKE")),
    }
}

/// `ALTER DEFAULT PRIVILEGES` (PG `ExecAlterDefaultPrivilegesStmt` and `SetDefaultACL`). Checks run in
/// PG's order: privilege names (42601 `unrecognized privilege type`), `FOR ROLE` roles and grantees
/// (42704), column lists and privileges that the object kind lacks (0LP01), `IN SCHEMA` schemas
/// (3F000), `IN SCHEMA` with `SCHEMAS` or `LARGE OBJECTS` (0LP01), and grant options for PUBLIC (0LP01).
/// Large object defaults are reported as 0A000: large objects store no ACL.
pub fn bind_alter_default_privileges(b: &mut Binder, s: &AlterDefaultPrivileges) -> Result<BoundStatement> {
    let mut named = Vec::new();
    if let Some(names) = &s.privileges {
        for name in names {
            named.push(default_acl_privilege(name)?);
        }
    }
    let mut roles = Vec::new();
    for id in &s.for_roles {
        roles.push(role_from_ident(b, id)?);
    }
    let mut grantees = Vec::new();
    for id in &s.grantees {
        grantees.push(default_acl_grantee(b, id)?);
    }
    if s.has_column_list {
        return Err(PgError::new(INVALID_GRANT_OPERATION, "default privileges cannot be set for columns"));
    }
    let (valid, word) = match s.object {
        DefaultAclObject::Tables => (acl_mode::ALL_RELATION, "relation"),
        DefaultAclObject::Sequences => (acl_mode::ALL_SEQUENCE, "sequence"),
        DefaultAclObject::Functions => (acl_mode::ALL_FUNCTION, "function"),
        DefaultAclObject::Types => (acl_mode::ALL_TYPE, "type"),
        DefaultAclObject::Schemas => (acl_mode::ALL_SCHEMA, "schema"),
        DefaultAclObject::LargeObjects => (acl_mode::SELECT | acl_mode::UPDATE, "large object"),
    };
    if let Some((display, _)) = named.iter().find(|(_, bit)| bit & !valid != 0) {
        return Err(PgError::new(
            INVALID_GRANT_OPERATION,
            format!("invalid privilege type {display} for {word}"),
        ));
    }
    let mut schemas = Vec::new();
    for id in &s.schemas {
        let name = b.ident(id);
        schemas.push(b.env.namespace_oid(&name)?);
        let kind = match s.object {
            DefaultAclObject::Schemas => Some("SCHEMAS"),
            DefaultAclObject::LargeObjects => Some("LARGE OBJECTS"),
            _ => None,
        };
        if let Some(kind) = kind {
            return Err(PgError::new(
                INVALID_GRANT_OPERATION,
                format!("cannot use IN SCHEMA clause when using GRANT/REVOKE ON {kind}"),
            ));
        }
    }
    if s.is_grant && s.with_grant_option && grantees.contains(&0) {
        return Err(PgError::new(INVALID_GRANT_OPERATION, "grant options can only be granted to roles"));
    }
    let kind = match s.object {
        DefaultAclObject::Tables => AclObject::Table,
        DefaultAclObject::Sequences => AclObject::Sequence,
        DefaultAclObject::Functions => AclObject::Function,
        DefaultAclObject::Types => AclObject::Type,
        DefaultAclObject::LargeObjects => AclObject::LargeObject,
        DefaultAclObject::Schemas => AclObject::Schema,
    };
    let privileges = s.privileges.as_ref().map(|_| named.iter().fold(0, |mask, (_, bit)| mask | bit));
    Ok(BoundStatement::AlterDefaultPrivileges(Box::new(DefaultPrivilegesSpec {
        roles,
        schemas,
        kind,
        is_grant: s.is_grant,
        grant_option: if s.is_grant { s.with_grant_option } else { s.grant_option_for },
        privileges,
        grantees,
        cascade: s.cascade,
    })))
}

/// `GRANT` / `REVOKE .. ON PARAMETER ..`. PostgreSQL looks the parameters up right after `GRANTED BY`, before
/// the grantees and the privileges, and only the session knows which parameters exist: what is wrong with the
/// rest of the statement is carried in `spec` until the names are checked.
pub fn bind_parameter_grant(b: &mut Binder, s: &ParameterGrant) -> Result<BoundStatement> {
    let grantor = grantor_oid(b, s.granted_by.as_ref())?;
    Ok(BoundStatement::ParameterGrant(Box::new(BoundParameterGrant {
        parameters: s.parameters.clone(),
        revoke: !s.is_grant,
        spec: parameter_grant_spec(b, s, grantor),
    })))
}

/// The grant of [`bind_parameter_grant`], with the first parameter as its target.
fn parameter_grant_spec(b: &mut Binder, s: &ParameterGrant, grantor: Oid) -> Result<GrantSpec> {
    let mut grantees = Vec::new();
    for id in &s.grantees {
        grantees.push(default_acl_grantee(b, id)?);
    }
    if s.has_column_list {
        return Err(PgError::new(INVALID_GRANT_OPERATION, "column privileges are only valid for relations"));
    }
    let privileges = match &s.privileges {
        None => PrivilegeSet::All,
        Some(names) => {
            let mut bits = 0;
            for name in names {
                let (display, bit) = default_acl_privilege(name)?;
                if bit & !(acl_mode::SET | acl_mode::ALTER_SYSTEM) != 0 {
                    return Err(PgError::new(
                        INVALID_GRANT_OPERATION,
                        format!("invalid privilege type {display} for parameter"),
                    ));
                }
                bits |= bit;
            }
            PrivilegeSet::Bits(bits)
        }
    };
    if s.is_grant && s.grant_option && grantees.contains(&0) {
        return Err(PgError::new(INVALID_GRANT_OPERATION, "grant options can only be granted to roles"));
    }
    Ok(GrantSpec {
        target: GrantTarget::Parameter(s.parameters.first().cloned().unwrap_or_default()),
        privileges,
        grantees,
        grant_option: s.grant_option,
        grantor,
        columns: Vec::new(),
        cascade: s.cascade,
    })
}

/// One privilege name of `ALTER DEFAULT PRIVILEGES`: the PG display word and its acl bit. Unknown names
/// are 42601 `unrecognized privilege type "x"` (unquoted names are shown lowercased, as PG does).
fn default_acl_privilege(name: &Ident) -> Result<(&'static str, u32)> {
    let upper = name.value.to_ascii_uppercase();
    let known = match upper.as_str() {
        "SELECT" => ("SELECT", acl_mode::SELECT),
        "INSERT" => ("INSERT", acl_mode::INSERT),
        "UPDATE" => ("UPDATE", acl_mode::UPDATE),
        "DELETE" => ("DELETE", acl_mode::DELETE),
        "TRUNCATE" => ("TRUNCATE", acl_mode::TRUNCATE),
        "REFERENCES" => ("REFERENCES", acl_mode::REFERENCES),
        "TRIGGER" => ("TRIGGER", acl_mode::TRIGGER),
        "CREATE" => ("CREATE", acl_mode::CREATE),
        "CONNECT" => ("CONNECT", acl_mode::CONNECT),
        "TEMP" | "TEMPORARY" => ("TEMP", acl_mode::CREATE_TEMP),
        "EXECUTE" => ("EXECUTE", acl_mode::EXECUTE),
        "USAGE" => ("USAGE", acl_mode::USAGE),
        "SET" => ("SET", acl_mode::SET),
        "ALTER SYSTEM" => ("ALTER SYSTEM", acl_mode::ALTER_SYSTEM),
        "MAINTAIN" => ("MAINTAIN", acl_mode::MAINTAIN),
        _ => {
            let shown = if name.quote_style.is_none() { name.value.to_ascii_lowercase() } else { name.value.clone() };
            return Err(PgError::new(SqlState(*b"42601"), format!("unrecognized privilege type \"{shown}\"")));
        }
    };
    Ok(known)
}

/// A grantee of `ALTER DEFAULT PRIVILEGES`: unquoted `PUBLIC` is OID 0, other names go through
/// [`role_from_ident`] (42704 for unknown roles).
fn default_acl_grantee(b: &mut Binder, id: &Ident) -> Result<Oid> {
    if id.value == "public" || (id.quote_style.is_none() && id.value.eq_ignore_ascii_case("public")) {
        return Ok(0);
    }
    role_from_ident(b, id)
}

/// `ExtraStatement::GrantRole`: `GRANT r1, r2 TO m1, m2 [WITH ADMIN|INHERIT|SET ..] [GRANTED BY g]`, one
/// [`MembershipSpec`] per (role, member) pair. Order of checks follows `GrantRole` in user.c: option
/// names, grantor, grantees, then the granted roles.
pub fn bind_grant_role_extra(
    b: &mut Binder,
    roles: &[GrantedRole],
    grantees: &[Ident],
    options: &[(Ident, bool)],
    grantor: Option<&Ident>,
) -> Result<BoundStatement> {
    let (mut admin_option, mut inherit_option, mut set_option) = (None, None, None);
    for (name, value) in options {
        match name.value.to_ascii_lowercase().as_str() {
            "admin" => admin_option = Some(*value),
            "inherit" => inherit_option = Some(*value),
            "set" => set_option = Some(*value),
            _ => return Err(unrecognized_role_option(b, name)),
        }
    }
    let grantor = match grantor {
        Some(id) => role_from_ident(b, id)?,
        None => 0,
    };
    let mut members: Vec<Oid> = Vec::with_capacity(grantees.len());
    for g in grantees {
        members.push(role_from_ident(b, g)?);
    }
    let mut specs = Vec::with_capacity(roles.len() * members.len());
    for r in roles {
        let role = granted_role_oid(b, r)?;
        for &member in &members {
            specs.push(MembershipSpec { role, member, grantor, admin_option, inherit_option, set_option });
        }
    }
    Ok(BoundStatement::GrantRole(specs))
}

/// `ExtraStatement::RevokeRole`: `REVOKE [ADMIN OPTION FOR] r FROM m [GRANTED BY g] [CASCADE]`. The
/// `INHERIT` / `SET OPTION FOR` forms clear that option the same way.
pub fn bind_revoke_role_extra(
    b: &mut Binder,
    option_for: Option<&Ident>,
    roles: &[GrantedRole],
    grantees: &[Ident],
    grantor: Option<&Ident>,
    cascade: bool,
) -> Result<BoundStatement> {
    let option = match option_for {
        None => None,
        Some(name) => Some(match name.value.to_ascii_lowercase().as_str() {
            "admin" => MembershipOption::Admin,
            "inherit" => MembershipOption::Inherit,
            "set" => MembershipOption::Set,
            _ => return Err(unrecognized_role_option(b, name)),
        }),
    };
    let grantor = match grantor {
        Some(id) => role_from_ident(b, id)?,
        None => 0,
    };
    let mut members: Vec<Oid> = Vec::with_capacity(grantees.len());
    for g in grantees {
        members.push(role_from_ident(b, g)?);
    }
    let mut specs = Vec::with_capacity(roles.len() * members.len());
    for r in roles {
        let role = granted_role_oid(b, r)?;
        for &member in &members {
            specs.push(MembershipSpec { role, member, grantor, admin_option: None, inherit_option: None, set_option: None });
        }
    }
    Ok(BoundStatement::RevokeRole { specs, option, cascade })
}

/// A role that GRANT gives or REVOKE takes away. It is always a name: the keywords for the running role are not
/// in this position (PG `GrantRole`).
fn granted_role_oid(b: &mut Binder, role: &GrantedRole) -> Result<Oid> {
    if role.columns {
        return Err(PgError::new(INVALID_GRANT_OPERATION, "column names cannot be included in GRANT/REVOKE ROLE"));
    }
    let name = b.ident(&role.name);
    b.env.role_oid(&name)
}

/// 42601 `unrecognized role option "x"` at the option name.
fn unrecognized_role_option(b: &Binder, name: &Ident) -> PgError {
    // Unquoted names are folded to lower case by the lexer, as PG's defname is.
    let shown = if name.quote_style.is_some() { name.value.clone() } else { name.value.to_ascii_lowercase() };
    let mut e = PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized role option \"{shown}\""));
    if let Some(p) = b.pos_span(name.span) {
        e = e.with_position(p);
    }
    e
}

/// Shared GRANT / REVOKE implementation over the sqlparser fields (PG `ExecuteGrantStmt`).
fn bind_grant_input(b: &mut Binder, input: GrantInput<'_>) -> Result<BoundStatement> {
    // Syntax stage: privilege names become acl bits (unknown names are parse errors in PG).
    type GrantItem<'a> = (u32, Option<&'a [Ident]>);
    let items: Option<Vec<GrantItem<'_>>> = match input.privileges {
        Privileges::All { .. } => None,
        Privileges::Actions(actions) => {
            let mut v = Vec::with_capacity(actions.len());
            for action in actions {
                v.push(privilege_bits(action)?);
            }
            Some(v)
        }
    };
    let objects = match input.objects {
        Some(objects) => objects,
        None => return Err(diag::syntax_error_near(if input.revoke { "FROM" } else { "TO" }, None)),
    };

    // 1. GRANTED BY (`ExecuteGrantStmt`: grantor must be the current user).
    let grantor = grantor_oid(b, input.granted_by)?;
    // 2. Objects.
    let (stmt_kind, resolved) = resolve_objects(b, objects)?;
    // 3. Grantees (PUBLIC = 0).
    let mut grantees: Vec<Oid> = Vec::with_capacity(input.grantees.len());
    for grantee in input.grantees {
        grantees.push(grantee_oid(b, grantee)?);
    }
    let base = SpecBase { grantees, grant_option: input.grant_option, grantor, cascade: input.cascade };

    // 4. Privilege validity for the statement kind. Column entries are checked per object below.
    let mut plain: u32 = 0;
    let mut col_items: Vec<(u32, Vec<String>)> = Vec::new();
    if let Some(list) = &items {
        for &(bits, columns) in list {
            match columns {
                Some(cols) => {
                    if stmt_kind != ObjType::Table {
                        return Err(PgError::new(
                            INVALID_GRANT_OPERATION,
                            "column privileges are only valid for relations",
                        ));
                    }
                    let mut names = Vec::with_capacity(cols.len());
                    for col in cols {
                        names.push(b.ident(col));
                    }
                    col_items.push((bits, names));
                }
                None => {
                    if bits & !stmt_kind.all_privileges() != 0 {
                        return Err(PgError::new(
                            INVALID_GRANT_OPERATION,
                            format!(
                                "invalid privilege type {} for {}",
                                privilege_name(bits),
                                stmt_kind.word()
                            ),
                        ));
                    }
                    plain |= bits;
                }
            }
        }
    }

    // 5. Per-object checks (`ExecGrant_Relation`) and spec emission.
    let env: &CatalogEnv = b.env;
    let mut specs: Vec<GrantSpec> = Vec::new();
    for obj in &resolved {
        if items.is_none() {
            specs.push(base.spec(&obj.target, PrivilegeSet::All, Vec::new()));
            continue;
        }
        let mut whole = plain;
        let mut cols_here = col_items.clone();
        if stmt_kind == ObjType::Table && obj.is_sequence {
            if whole & !acl_mode::ALL_SEQUENCE != 0 {
                b.notice(warning(format!(
                    "sequence \"{}\" only supports USAGE, SELECT, and UPDATE privileges",
                    obj.name
                )));
                whole &= acl_mode::ALL_SEQUENCE;
            }
            for item in cols_here.iter_mut() {
                if item.0 & !acl_mode::SELECT != 0 {
                    b.notice(warning(format!(
                        "sequence \"{}\" only supports SELECT column privileges",
                        obj.name
                    )));
                    item.0 &= acl_mode::SELECT;
                }
            }
        }
        if stmt_kind == ObjType::Table && !obj.is_sequence && whole & !acl_mode::ALL_RELATION != 0 {
            // USAGE is the only sequence privilege that a table does not have.
            return Err(PgError::new(INVALID_GRANT_OPERATION, "invalid privilege type USAGE for table"));
        }
        // PG `expand_col_privileges` collects the privileges of each column, then grants column by column.
        let mut by_column: BTreeMap<i16, u32> = BTreeMap::new();
        for (bits, names) in &cols_here {
            if *bits == 0 {
                continue;
            }
            for attnum in column_attnums(env, obj, names)? {
                *by_column.entry(attnum).or_default() |= bits;
            }
        }
        let mut col_specs: Vec<(u32, Vec<i16>)> = Vec::new();
        for (attnum, bits) in by_column {
            match col_specs.last_mut() {
                Some((same, attnums)) if *same == bits => attnums.push(attnum),
                _ => col_specs.push((bits, vec![attnum])),
            }
        }
        if whole != 0 {
            specs.push(base.spec(&obj.target, PrivilegeSet::Bits(whole), Vec::new()));
        }
        for (bits, attnums) in col_specs {
            specs.push(base.spec(&obj.target, PrivilegeSet::Bits(bits), attnums));
        }
    }

    let routine = b.scratch.get(GRANT_ROUTINE_KEY).is_some_and(|k| matches!(k.as_str(), "routine" | "all routines"));
    let objects = match stmt_kind {
        ObjType::Table => "TABLE",
        ObjType::Sequence => "SEQUENCE",
        ObjType::Database => "DATABASE",
        ObjType::Schema => "SCHEMA",
        ObjType::Function if routine => "ROUTINE",
        ObjType::Function => "FUNCTION",
        ObjType::Procedure => "PROCEDURE",
        ObjType::Language => "LANGUAGE",
        ObjType::Type => "TYPE",
        ObjType::Domain => "DOMAIN",
        ObjType::LargeObject => "LARGE OBJECT",
        ObjType::ForeignDataWrapper => "FOREIGN DATA WRAPPER",
        ObjType::ForeignServer => "FOREIGN SERVER",
        ObjType::Tablespace => "TABLESPACE",
    };
    Ok(BoundStatement::Grant { specs, revoke: input.revoke, objects })
}

/// Maps one sqlparser privilege to its acl bit and optional column list. Privileges that PostgreSQL
/// does not have (the Snowflake forms) are syntax errors; those sqlparser 0.63 lacks (`MAINTAIN`, `SET`,
/// `ALTER SYSTEM`) arrive as marker roles.
fn privilege_bits(action: &Action) -> Result<(u32, Option<&[Ident]>)> {
    let item = match action {
        Action::Select { columns } => (acl_mode::SELECT, columns.as_deref()),
        Action::Insert { columns } => (acl_mode::INSERT, columns.as_deref()),
        Action::Update { columns } => (acl_mode::UPDATE, columns.as_deref()),
        Action::References { columns } => (acl_mode::REFERENCES, columns.as_deref()),
        Action::Delete => (acl_mode::DELETE, None),
        Action::Truncate => (acl_mode::TRUNCATE, None),
        Action::Trigger => (acl_mode::TRIGGER, None),
        Action::Usage => (acl_mode::USAGE, None),
        Action::Temporary => (acl_mode::CREATE_TEMP, None),
        Action::Connect => (acl_mode::CONNECT, None),
        Action::Create { obj_type: None } => (acl_mode::CREATE, None),
        Action::Execute { obj_type: None } => (acl_mode::EXECUTE, None),
        Action::Role { role } => match role.0.as_slice() {
            [ObjectNamePart::Identifier(id)] if id.value == crate::parser::MAINTAIN_PRIVILEGE_MARKER => (acl_mode::MAINTAIN, None),
            [ObjectNamePart::Identifier(id)] if id.value == crate::parser::SET_PRIVILEGE_MARKER => (acl_mode::SET, None),
            [ObjectNamePart::Identifier(id)] if id.value == crate::parser::ALTER_SYSTEM_PRIVILEGE_MARKER => {
                (acl_mode::ALTER_SYSTEM, None)
            }
            _ => return Err(diag::syntax_error_near(first_word(&action.to_string()), None)),
        },
        other => return Err(diag::syntax_error_near(first_word(&other.to_string()), None)),
    };
    Ok(item)
}

/// PG `privilege_to_string` for one acl bit (`TEMPORARY` for `CREATE TEMP`).
fn privilege_name(bit: u32) -> &'static str {
    // Called with single bits only (each sqlparser action maps to one bit).
    match bit {
        acl_mode::INSERT => "INSERT",
        acl_mode::SELECT => "SELECT",
        acl_mode::UPDATE => "UPDATE",
        acl_mode::DELETE => "DELETE",
        acl_mode::TRUNCATE => "TRUNCATE",
        acl_mode::REFERENCES => "REFERENCES",
        acl_mode::TRIGGER => "TRIGGER",
        acl_mode::EXECUTE => "EXECUTE",
        acl_mode::USAGE => "USAGE",
        acl_mode::CREATE => "CREATE",
        acl_mode::CREATE_TEMP => "TEMP",
        acl_mode::CONNECT => "CONNECT",
        acl_mode::SET => "SET",
        acl_mode::ALTER_SYSTEM => "ALTER SYSTEM",
        acl_mode::MAINTAIN => "MAINTAIN",
        _ => "",
    }
}

/// `GRANTED BY role` (default: the current user). PG `ExecuteGrantStmt`: a grantor other than the
/// current user is 0A000 `grantor must be current user`.
fn grantor_oid(b: &mut Binder, granted_by: Option<&Ident>) -> Result<Oid> {
    let current = b.env.current_user();
    let id = match granted_by {
        Some(id) => id,
        None => return Ok(current),
    };
    let grantor = role_from_ident(b, id)?;
    if grantor != current {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "grantor must be current user"));
    }
    Ok(grantor)
}

/// A grantee (`GranteesType` + name). `PUBLIC` is OID 0.
fn grantee_oid(b: &mut Binder, grantee: &Grantee) -> Result<Oid> {
    match &grantee.grantee_type {
        GranteesType::Public => return Ok(0),
        GranteesType::Role | GranteesType::Group | GranteesType::None => {}
        other => return Err(diag::syntax_error_near(grantee_keyword(other), None)),
    }
    match &grantee.name {
        Some(GranteeName::ObjectName(name)) => match name.0.as_slice() {
            [ObjectNamePart::Identifier(id)] => {
                // PG reads `"public"` as PUBLIC too.
                if id.value == "public" || (id.quote_style.is_none() && id.value.eq_ignore_ascii_case("public")) {
                    return Ok(0);
                }
                role_from_ident(b, id)
            }
            _ => Err(diag::syntax_error_near(".", None)),
        },
        _ => Err(diag::syntax_error_near("@", None)),
    }
}

fn grantee_keyword(kind: &GranteesType) -> &'static str {
    match kind {
        GranteesType::Role => "ROLE",
        GranteesType::Share => "SHARE",
        GranteesType::User => "USER",
        GranteesType::Group => "GROUP",
        GranteesType::Public => "PUBLIC",
        GranteesType::DatabaseRole => "DATABASE",
        GranteesType::Application => "APPLICATION",
        GranteesType::ApplicationRole => "APPLICATION",
        GranteesType::None => "",
    }
}

/// A role written as an identifier. Unquoted `CURRENT_USER`, `CURRENT_ROLE` and `SESSION_USER` are the
/// keyword roles; everything else is looked up by name (42704 `role "x" does not exist`).
fn role_from_ident(b: &mut Binder, id: &Ident) -> Result<Oid> {
    if id.quote_style.is_none() {
        match id.value.to_ascii_lowercase().as_str() {
            "current_user" | "current_role" => return Ok(b.env.current_user()),
            "session_user" => return Ok(b.env.session_user()),
            _ => {}
        }
    }
    let name = b.ident(id);
    b.env.role_oid(&name)
}

/// Resolves the `ON` clause (PG `objectNamesToOids` and `objectsInSchemaToOids`) and returns the
/// statement kind used for the privilege check.
fn resolve_objects(b: &mut Binder, objects: &GrantObjects) -> Result<(ObjType, Vec<Resolved>)> {
    let env: &CatalogEnv = b.env;
    let mut out: Vec<Resolved> = Vec::new();
    // `ROUTINE` / `ALL ROUTINES IN SCHEMA` keyword of the statement text (dispatch::GRANT_ROUTINE_KEY).
    let routine_keyword: Option<String> = b.scratch.get(GRANT_ROUTINE_KEY).cloned();
    let kind = match objects {
        GrantObjects::Tables(names) => {
            for name in names {
                out.push(resolve_relation_target(b, name, false)?);
            }
            ObjType::Table
        }
        GrantObjects::Sequences(names) => {
            for name in names {
                out.push(resolve_relation_target(b, name, true)?);
            }
            ObjType::Sequence
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("language") => {
            for name in names {
                let language = single_name(b, name)?;
                out.push(language_target(env, language)?);
            }
            ObjType::Language
        }
        GrantObjects::Schemas(names)
            if matches!(routine_keyword.as_deref(), Some("foreign-data wrapper" | "foreign server")) =>
        {
            let wrapper = routine_keyword.as_deref() == Some("foreign-data wrapper");
            for name in names {
                let name = single_name(b, name)?;
                let snap = env.snapshot();
                let addr = if wrapper {
                    let w = snap.foreign_wrapper_by_name(&name);
                    let w = w.ok_or_else(|| pgarbor_catalog::ddl::foreign::wrapper_does_not_exist(&name))?;
                    ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid)
                } else {
                    let s = snap.foreign_server_by_name(&name);
                    let s = s.ok_or_else(|| pgarbor_catalog::ddl::foreign::server_does_not_exist(&name))?;
                    ObjectAddress::new(ObjClass::ForeignServer, s.oid)
                };
                out.push(Resolved { target: GrantTarget::Object(addr), name, is_sequence: false, relation: None });
            }
            if wrapper { ObjType::ForeignDataWrapper } else { ObjType::ForeignServer }
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("tablespace") => {
            for name in names {
                let name = single_name(b, name)?;
                let space = env.snapshot().tablespace_by_name(&name).map(|t| t.oid);
                let space = space.ok_or_else(|| cat_errors::tablespace_does_not_exist(&name))?;
                let target = GrantTarget::Object(ObjectAddress::new(ObjClass::Tablespace, space));
                out.push(Resolved { target, name, is_sequence: false, relation: None });
            }
            ObjType::Tablespace
        }
        GrantObjects::Schemas(names) if routine_keyword.as_deref() == Some("large object") => {
            for name in names {
                let text = single_name(b, name)?;
                let oid: Oid = super::ddl_alter_other::parse_oid(&text)?;
                out.push(Resolved {
                    target: GrantTarget::LargeObject(oid),
                    name: format!("large object {oid}"),
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::LargeObject
        }
        GrantObjects::Schemas(names) if matches!(routine_keyword.as_deref(), Some("type" | "domain")) => {
            let domain = routine_keyword.as_deref() == Some("domain");
            for name in names {
                out.push(type_target(b, name, domain)?);
            }
            if domain {
                ObjType::Domain
            } else {
                ObjType::Type
            }
        }
        GrantObjects::Schemas(names) => {
            for name in names {
                let schema = single_name(b, name)?;
                let oid = env.namespace_oid(&schema)?;
                out.push(Resolved {
                    target: GrantTarget::Object(ObjectAddress::namespace(oid)),
                    name: schema,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Schema
        }
        GrantObjects::Databases(names) => {
            for name in names {
                let database = single_name(b, name)?;
                let oid = match env.snapshot().database_by_name(&database) {
                    Some(db) => db.oid,
                    None => return Err(cat_errors::database_does_not_exist(&database)),
                };
                out.push(Resolved {
                    target: GrantTarget::Object(ObjectAddress::new(ObjClass::Database, oid)),
                    name: database,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Database
        }
        GrantObjects::Function { name, arg_types } => {
            let want = if routine_keyword.as_deref() == Some("routine") { RoutineWant::Any } else { RoutineWant::Function };
            out.push(resolve_routine(b, name, arg_types, want)?);
            resolve_further_routines(b, want, &mut out)?;
            ObjType::Function
        }
        GrantObjects::Procedure { name, arg_types } => {
            out.push(resolve_routine(b, name, arg_types, RoutineWant::Procedure)?);
            resolve_further_routines(b, RoutineWant::Procedure, &mut out)?;
            ObjType::Procedure
        }
        GrantObjects::AllTablesInSchema { schemas } => {
            for schema in schemas {
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllTablesInSchema(oid),
                    name,
                    is_sequence: false,
                    relation: None,
                });
            }
            ObjType::Table
        }
        GrantObjects::AllSequencesInSchema { schemas } => {
            for schema in schemas {
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllSequencesInSchema(oid),
                    name,
                    is_sequence: true,
                    relation: None,
                });
            }
            ObjType::Sequence
        }
        GrantObjects::AllFunctionsInSchema { schemas } => {
            for schema in schemas {
                if let Some(keyword @ ("all routines" | "all procedures")) = routine_keyword.as_deref() {
                    all_routines_in_schema(b, env, schema, keyword == "all procedures", &mut out)?;
                    continue;
                }
                let (name, oid) = schema_target(b, env, schema)?;
                out.push(Resolved {
                    target: GrantTarget::AllFunctionsInSchema(oid),
                    name,
                    is_sequence: false,
                    relation: None,
                });
            }
            if routine_keyword.as_deref() == Some("all procedures") { ObjType::Procedure } else { ObjType::Function }
        }
        other => return Err(diag::syntax_error_near(&objects_token(other), None)),
    };
    Ok((kind, out))
}

/// A language named in `ON LANGUAGE` (PG `ExecGrant_Language`: only trusted languages have privileges).
fn language_target(env: &CatalogEnv, name: String) -> Result<Resolved> {
    let Some(language) = env.snapshot().language_by_name(&name) else {
        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("language \"{name}\" does not exist")));
    };
    if !language.trusted {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("language \"{name}\" is not trusted"))
            .with_detail("GRANT and REVOKE are not allowed on untrusted languages, because only superusers can use untrusted languages."));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::new(ObjClass::Language, language.oid)),
        name,
        is_sequence: false,
        relation: None,
    })
}

/// A type named in `ON TYPE` / `ON DOMAIN` (PG `get_object_address`): `ON DOMAIN` requires a domain,
/// `ON TYPE` takes any type. PostgreSQL reports no cursor position here.
fn type_target(b: &mut Binder, name: &ObjectName, domain: bool) -> Result<Resolved> {
    let ty = types::resolve_type_by_name(b, name).map_err(super::ddl_drop::drop_comment_position)?;
    let shown = b.qual(name)?.display();
    let snap = b.env.snapshot();
    let is_domain = match snap.type_obj(ty.oid) {
        Some(t) => t.is_domain(),
        None => pgarbor_types::catalog_data::builtin_type(ty.oid).is_some_and(|t| t.typtype == b'd'),
    };
    if domain && !is_domain {
        return Err(cat_errors::drop_not_a_domain(&shown));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::new(ObjClass::Type, ty.oid)),
        name: shown,
        is_sequence: false,
        relation: None,
    })
}

/// A table, view, matview or sequence named in `ON [TABLE|SEQUENCE]`. Index and composite type names
/// are rejected like PG's `ExecGrant_Relation`; a non-sequence under `SEQUENCE` is 42809.
fn resolve_relation_target(b: &mut Binder, name: &ObjectName, want_sequence: bool) -> Result<Resolved> {
    let env: &CatalogEnv = b.env;
    let qn = qualify(b, name)?;
    let schema = qn.schema.as_deref();
    let class = env.lookup_class(schema, &qn.name)?;
    let resolved = match class {
        None => return Err(cat_errors::relation_does_not_exist(schema, &qn.name)),
        Some(ClassRef::Index(_)) | Some(ClassRef::SystemIndex(_)) => {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is an index", qn.name)));
        }
        Some(ClassRef::Sequence(oid)) => Resolved {
            target: GrantTarget::Object(ObjectAddress::relation(oid)),
            name: qn.name.clone(),
            is_sequence: true,
            relation: None,
        },
        Some(ClassRef::Relation(oid)) => {
            let rel = env.snapshot().relation(oid).ok_or_else(|| {
                PgError::internal(format!("catalog: relation {oid} missing from the snapshot"))
            })?;
            if matches!(rel.kind, RelKind::CompositeType) {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("\"{}\" is a composite type", qn.name),
                ));
            }
            if want_sequence {
                return Err(cat_errors::not_a(&qn.name, "sequence"));
            }
            Resolved {
                target: GrantTarget::Object(ObjectAddress::relation(oid)),
                name: qn.name.clone(),
                is_sequence: false,
                relation: Some(oid),
            }
        }
    };
    Ok(resolved)
}

/// The routines after the first (dispatch::GRANT_FURTHER_ROUTINES_KEY).
fn resolve_further_routines(b: &mut Binder, want: RoutineWant, out: &mut Vec<Resolved>) -> Result<()> {
    let Some(further) = b.scratch.get(GRANT_FURTHER_ROUTINES_KEY).cloned() else { return Ok(()) };
    for statement in crate::parser::parse(&further)? {
        let Parsed::Ast(ast) = &statement.parsed else { continue };
        if let Statement::Grant(Grant { objects: Some(GrantObjects::Function { name, arg_types }), .. }) = &**ast {
            out.push(resolve_routine(b, name, arg_types, want)?);
        }
    }
    Ok(())
}

/// A function or procedure with optional argument types (PG `LookupFuncWithArgs`).
/// No argument list: the name must be unique (42725). With arguments: an exact match on the IN
/// argument types (42883 when none). sqlparser cannot tell `f()` from `f`, so an empty list means
/// "no argument list".
fn resolve_routine(b: &mut Binder, name: &ObjectName, arg_types: &[DataType], want: RoutineWant) -> Result<Resolved> {
    let env: &CatalogEnv = b.env;
    // PG reports a missing ROUTINE as "function ... does not exist" (parse_func.c).
    let word = if want == RoutineWant::Procedure { "procedure" } else { "function" };
    let qn = qualify(b, name)?;
    let schema = qn.schema.as_deref();
    let candidates = env.function_candidates(schema, &qn.name)?;
    let unspecified = arg_types.is_empty();
    let arg_types = match arg_types {
        [DataType::Custom(name, _)] if name.to_string().trim_matches('"') == crate::parser::NO_ARGUMENTS_TYPE => &[],
        _ => arg_types,
    };
    let (oid, kind, arg_oids): (Oid, ProcKind, Vec<Oid>) = if unspecified {
        match candidates.as_slice() {
            [] => return Err(cat_errors::no_function_named(word, &qn.display())),
            [only] => (only.oid, only.kind, only.arg_types.clone()),
            _ => return Err(cat_errors::function_name_not_unique(&qn.display())),
        }
    } else {
        let mut wanted: Vec<Oid> = Vec::with_capacity(arg_types.len());
        for dt in arg_types {
            wanted.push(types::resolve_data_type(b, dt, None)?.id.oid);
        }
        let found = candidates.iter().find(|c| c.arg_types == wanted).map(|c| (c.oid, c.kind));
        match found {
            Some((oid, kind)) => (oid, kind, wanted),
            None => {
                let sig = routine_signature(b, &qn, &wanted);
                return Err(PgError::new(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("{word} {sig} does not exist"),
                ));
            }
        }
    };
    if want == RoutineWant::Function && kind == ProcKind::Procedure {
        let sig = routine_signature(b, &qn, &arg_oids);
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a function")));
    }
    if want == RoutineWant::Procedure && kind != ProcKind::Procedure {
        let sig = routine_signature(b, &qn, &arg_oids);
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not a procedure")));
    }
    Ok(Resolved {
        target: GrantTarget::Object(ObjectAddress::proc(oid)),
        name: qn.name.clone(),
        is_sequence: false,
        relation: None,
    })
}

/// `name(type, type)` as PG `func_signature_string` prints it.
fn routine_signature(b: &Binder, qn: &QualName, arg_oids: &[Oid]) -> String {
    let names: Vec<String> = arg_oids.iter().map(|oid| b.type_name(TypeId { oid: *oid, typmod: -1 })).collect();
    format!("{}({})", qn.display(), names.join(", "))
}

/// `ALL ROUTINES | PROCEDURES IN SCHEMA s` (PG `objectsInSchemaToOids`): one object target per function,
/// aggregate and procedure of the schema, or only per procedure, in OID order. Listed here because the
/// catalog's schema-wide targets exclude procedures.
fn all_routines_in_schema(
    b: &mut Binder,
    env: &CatalogEnv,
    schema: &ObjectName,
    procedures: bool,
    out: &mut Vec<Resolved>,
) -> Result<()> {
    let (_, oid) = schema_target(b, env, schema)?;
    let builtin = env.snapshot().builtin_routines(oid);
    for p in builtin.filter(|p| !procedures || matches!(p.kind, ProcKind::Procedure)) {
        out.push(Resolved {
            target: GrantTarget::Object(ObjectAddress::proc(p.oid)),
            name: p.name.to_string(),
            is_sequence: false,
            relation: None,
        });
    }
    let data = env.snapshot().data();
    let routine = |f: &&Function| f.namespace == oid && (!procedures || f.kind == FuncKind::Procedure);
    for f in data.functions.values().filter(routine) {
        out.push(Resolved {
            target: GrantTarget::Object(ObjectAddress::proc(f.oid)),
            name: f.name.clone(),
            is_sequence: false,
            relation: None,
        });
    }
    Ok(())
}

/// Schema for an `ALL ... IN SCHEMA` target: (name, OID), 3F000 when missing, 42501 without USAGE.
fn schema_target(b: &mut Binder, env: &CatalogEnv, name: &ObjectName) -> Result<(String, Oid)> {
    let schema = single_name(b, name)?;
    let oid = env.namespace_for_use(&schema)?;
    Ok((schema, oid))
}

/// Column attnums for `GRANT priv (cols) ON obj` (PG `expand_col_privileges`). A sequence is a relation
/// with the columns in [`SEQUENCE_COLUMNS`] and the system columns in [`SYSTEM_COLUMNS`], so its column
/// lists resolve against both.
fn column_attnums(env: &CatalogEnv, obj: &Resolved, names: &[String]) -> Result<Vec<i16>> {
    if matches!(obj.target, GrantTarget::AllTablesInSchema(_)) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "column privileges in GRANT ... ON ALL TABLES IN SCHEMA are not supported",
        ));
    }
    let rel = match obj.relation {
        Some(oid) => env.snapshot().relation(oid),
        None => None,
    };
    let mut out: Vec<i16> = Vec::with_capacity(names.len());
    for name in names {
        let attnum = if obj.is_sequence {
            SEQUENCE_COLUMNS
                .iter()
                .position(|c| *c == name)
                .map(|i| (i + 1) as i16)
                .or_else(|| SYSTEM_COLUMNS.iter().find(|(_, n)| *n == name).map(|(a, _)| *a))
        } else {
            rel.and_then(|r| r.column_by_name(name).map(|c| c.attnum).or_else(|| r.system_column(name)))
        };
        match attnum {
            Some(attnum) => out.push(attnum),
            None => return Err(cat_errors::column_of_relation_does_not_exist(name, &obj.name)),
        }
    }
    Ok(out)
}

/// A possibly qualified name, rejecting another database (0A000 `cross-database references`).
fn qualify(b: &mut Binder, name: &ObjectName) -> Result<QualName> {
    let qn = b.qual(name)?;
    if let Some(catalog) = &qn.catalog
        && *catalog != b.ctx.session.database {
            return Err(diag::cross_database(&format!("{catalog}.{}", qn.display()), qn.pos));
        }
    Ok(qn)
}

/// A single unqualified identifier (databases, schemas); anything dotted is a syntax error.
fn single_name(b: &mut Binder, name: &ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => Ok(b.ident(id)),
        _ => Err(diag::syntax_error_near(".", None)),
    }
}

/// WARNING with the GRANT SQLSTATE (PG `ereport(WARNING, ERRCODE_INVALID_GRANT_OPERATION)`).
fn warning(message: String) -> PgError {
    PgError::new(INVALID_GRANT_OPERATION, message).with_severity(Severity::Warning)
}

/// The first whitespace-separated word of a keyword rendering (syntax error token).
fn first_word(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or(text)
}

/// The token PostgreSQL reports for an `ON` object kind it does not accept.
fn objects_token(objects: &GrantObjects) -> String {
    let text = objects.to_string();
    let mut words = text.split_whitespace();
    match objects {
        GrantObjects::AllViewsInSchema { .. }
        | GrantObjects::AllMaterializedViewsInSchema { .. }
        | GrantObjects::AllExternalTablesInSchema { .. } => {
            words.next();
            words.next().unwrap_or("").to_string()
        }
        _ => words.next().unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::source::SourceMap;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    /// Parses and binds one GRANT/REVOKE against `env` (the builtin catalog; no DDL needed).
    fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BoundStatement> {
        let parsed = Parser::parse_sql(&PostgreSqlDialect {}, sql)
            .map_err(|e| PgError::syntax(e.to_string(), None))?;
        let stmt = parsed.into_iter().next().ok_or_else(|| PgError::internal("no statement parsed"))?;
        let ctx = BindContext {
            env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        bind_grant(&mut b, &stmt)
    }

    fn specs_of(stmt: BoundStatement) -> Vec<GrantSpec> {
        match stmt {
            BoundStatement::Grant { specs, .. } => specs,
            _ => Vec::new(),
        }
    }

    fn error_of(env: &CatalogEnv, sql: &str) -> PgError {
        match bind_sql(env, sql) {
            Ok(_) => PgError::internal("expected an error"),
            Err(e) => e,
        }
    }

    #[test]
    fn grant_select_insert_on_two_objects_to_role_and_public() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let pg = env.role_oid("postgres")?;
        let stmt = bind_sql(&env, "grant select, insert on pg_class, pg_namespace to postgres, public")?;
        let specs = specs_of(stmt);
        assert_eq!(specs.len(), 2);
        for spec in &specs {
            assert_eq!(spec.grantees, vec![pg, 0]);
            assert_eq!(spec.privileges, PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::INSERT));
            assert!(!spec.grant_option);
            assert_eq!(spec.grantor, pg);
            assert!(spec.columns.is_empty());
        }
        Ok(())
    }

    #[test]
    fn grant_all_on_schema_with_grant_option() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ns = env.namespace_oid("public")?;
        let specs = specs_of(bind_sql(&env, "grant all on schema public to postgres with grant option")?);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].privileges, PrivilegeSet::All);
        assert!(specs[0].grant_option);
        assert_eq!(specs[0].target, GrantTarget::Object(ObjectAddress::namespace(ns)));
        Ok(())
    }

    #[test]
    fn grant_select_column_list_resolves_attnums() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let rel_oid = match env.lookup_class(None, "pg_class")? {
            Some(ClassRef::Relation(oid)) => oid,
            _ => return Err(PgError::internal("pg_class is not a relation")),
        };
        let rel = env.snapshot().relation(rel_oid).ok_or_else(|| PgError::internal("pg_class missing"))?;
        let relname = rel.column_by_name("relname").map(|c| c.attnum);
        let relnamespace = rel.column_by_name("relnamespace").map(|c| c.attnum);
        let (Some(relname), Some(relnamespace)) = (relname, relnamespace) else {
            return Err(PgError::internal("pg_class columns missing"));
        };
        let specs = specs_of(bind_sql(&env, "grant select (relname, relnamespace) on pg_class to postgres")?);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].columns, vec![relname, relnamespace]);
        assert_eq!(specs[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));
        Ok(())
    }

    /// [`error_of`] for statements only PGArbor's own front end parses.
    fn extra_error_of(env: &CatalogEnv, sql: &str) -> PgError {
        let run = || -> Result<()> {
            let raw = crate::parser::parse_one(sql)?;
            let ctx = BindContext {
                env,
                session: BindSession { database: "postgres".to_string() },
                io_config: IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            crate::binder::dispatch::bind_statement(&raw, &ctx)?;
            Ok(())
        };
        run().err().unwrap_or_else(|| PgError::internal("expected an error"))
    }

    #[test]
    fn alter_default_privileges_validation_errors_match_pg() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let error_of = extra_error_of;
        let e = error_of(&env, "alter default privileges grant fooo on tables to postgres");
        assert_eq!(e.sqlstate.code(), "42601");
        assert_eq!(e.message, "unrecognized privilege type \"fooo\"");
        let e = error_of(&env, "alter default privileges grant execute on tables to postgres");
        assert_eq!(e.sqlstate.code(), "0LP01");
        assert_eq!(e.message, "invalid privilege type EXECUTE for relation");
        let e = error_of(&env, "alter default privileges grant select on tables to public with grant option");
        assert_eq!(e.sqlstate.code(), "0LP01");
        assert_eq!(e.message, "grant options can only be granted to roles");
        let e = error_of(&env, "alter default privileges grant select on tables to nobody_here");
        assert_eq!(e.sqlstate.code(), "42704");
        Ok(())
    }

    #[test]
    fn truncate_on_schema_is_invalid_for_schema() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = error_of(&env, "grant truncate on schema public to postgres");
        assert_eq!(e.sqlstate.code(), "0LP01");
        assert_eq!(e.message, "invalid privilege type TRUNCATE for schema");
        Ok(())
    }

    #[test]
    fn temporary_privilege_errors_use_temp_for_relation_and_schema() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        for sql in [
            "grant temporary on pg_class to postgres",
            "grant temporary on schema public to postgres",
        ] {
            let e = error_of(&env, sql);
            assert_eq!(e.sqlstate.code(), "0LP01");
            assert!(e.message.starts_with("invalid privilege type TEMP for "), "{}", e.message);
            assert!(!e.message.contains("TEMPORARY"));
        }
        Ok(())
    }

    #[test]
    fn usage_on_table_is_invalid_for_table() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = error_of(&env, "grant usage on pg_class to postgres");
        assert_eq!(e.sqlstate.code(), "0LP01");
        assert_eq!(e.message, "invalid privilege type USAGE for table");
        Ok(())
    }

    #[test]
    fn revoke_grant_option_for_select_cascade() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let stmt = bind_sql(&env, "revoke grant option for select on pg_class from postgres cascade")?;
        match &stmt {
            BoundStatement::Grant { revoke, .. } => assert!(*revoke),
            _ => return Err(PgError::internal("expected a REVOKE statement")),
        }
        let specs = specs_of(stmt);
        assert_eq!(specs.len(), 1);
        assert!(specs[0].grant_option);
        assert!(specs[0].cascade);
        assert_eq!(specs[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));
        Ok(())
    }

    #[test]
    fn unknown_grantee_is_42704() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = error_of(&env, "grant select on pg_class to no_such_role_for_test");
        assert_eq!(e.sqlstate.code(), "42704");
        assert_eq!(e.message, "role \"no_such_role_for_test\" does not exist");
        Ok(())
    }

    #[test]
    fn unknown_relation_is_42p01() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = error_of(&env, "grant select on no_such_table_for_test to postgres");
        assert_eq!(e.sqlstate.code(), "42P01");
        Ok(())
    }

    #[test]
    fn current_user_keyword_grantee_is_the_current_user() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let specs = specs_of(bind_sql(&env, "grant select on pg_class to current_user")?);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].grantees, vec![env.current_user()]);
        Ok(())
    }

    #[test]
    fn granted_by_unknown_role_is_42704() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = error_of(&env, "grant select on pg_class to postgres granted by no_such_grantor_for_test");
        assert_eq!(e.sqlstate.code(), "42704");
        Ok(())
    }

    #[test]
    fn grant_and_revoke_select_sequence_system_columns() -> Result<()> {
        use pgarbor_catalog::ddl::spec::CreateSequenceSpec;
        let (mut kv, env) = testing::bootstrapped()?;
        let mut seq_oid = None;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            seq_oid = t.create_sequence(&CreateSequenceSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "s".into(),
                owner: 10,
                persistence: pgarbor_catalog::model::Persistence::Permanent,
                options: Default::default(),
                owned_by: None,
                if_not_exists: false,
            })?;
            Ok(())
        })?;
        let seq_oid = seq_oid.ok_or_else(|| PgError::internal("sequence not created"))?;

        let grant = specs_of(bind_sql(&env, "grant select (tableoid) on s to postgres")?);
        assert_eq!(grant.len(), 1);
        assert_eq!(grant[0].target, GrantTarget::Object(ObjectAddress::relation(seq_oid)));
        assert_eq!(grant[0].columns, vec![-6]);
        assert_eq!(grant[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));

        let revoke_stmt = bind_sql(&env, "revoke select (tableoid, cmax, xmax, cmin, xmin, ctid, last_value) on s from postgres")?;
        match &revoke_stmt {
            BoundStatement::Grant { revoke, .. } => assert!(*revoke),
            _ => return Err(PgError::internal("expected a REVOKE statement")),
        }
        let revoke = specs_of(revoke_stmt);
        assert_eq!(revoke.len(), 1);
        assert_eq!(revoke[0].columns, vec![-6, -5, -4, -3, -2, -1, 1]);

        let e = error_of(&env, "grant select (no_such_col) on s to postgres");
        assert_eq!(e.sqlstate.code(), "42703");
        Ok(())
    }
}
