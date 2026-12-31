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
use pgarbor_catalog::ddl::spec::{DefaultPrivilegesSpec, GrantSpec, GrantTarget, MembershipOption, MembershipSpec, PrivilegeSet};
use pgarbor_catalog::model::acl_mode;
#[cfg(test)]
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogEnv;
#[cfg(test)]
use pgarbor_catalog::ObjectAddress;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{CascadeOption, GrantObjects, Grantee, Ident, Privileges, Statement};

use super::context::Binder;
use super::dispatch::GRANT_ROUTINE_KEY;
use crate::diag;
use crate::extra_stmt::{AlterDefaultPrivileges, DefaultAclObject, GrantedRole, ParameterGrant};
use crate::ir::{BoundParameterGrant, BoundStatement};

#[path = "ddl_grant_resolve.rs"]
mod ddl_grant_resolve;
use ddl_grant_resolve::{
    column_attnums, grantee_oid, grantor_oid, privilege_bits, privilege_name, resolve_objects, role_from_ident,
    warning,
};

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
                v.push(privilege_bits(b, action)?);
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


#[cfg(test)]
#[path = "ddl_grant_tests.rs"]
mod tests;
