//! Privileges: default ACLs, ACL algebra, role membership and privilege checks. Lease CAT-22
//! (sonnet: the grant-option and cascade rules are subtle). PG sources: `utils/adt/acl.c`
//! (`acldefault`, `aclupdate`, `aclmerge`, `aclmask`, `has_privs_of_role`, `is_member_of_role`,
//! `roles_is_member_of`, `select_best_grantor`, `check_can_set_role`), `catalog/aclchk.c`
//! (`ExecGrant_*`, `restrict_and_check_grant`, `merge_acl_with_grant`), `include/utils/acl.h`.
//!
//! Data model (see `model::common`): [`Acl`] = `Vec<AclItem>`; `None` in an object's `acl` field
//! means "default privileges" ([`acldefault`]). From the first GRANT or REVOKE on the ACL is written
//! out, even where it equals the default (PG `ExecGrant_common`). Two kinds go back to `None`: a column
//! whose ACL is empty, and a parameter whose ACL is the default (PG deletes its row).
//!
//! ## Defaults (`acldefault(objtype, owner)`; oracle `select acldefault('r', 10)` prints
//! `{postgres=arwdDxtm/postgres}`, 's' sequence `{postgres=rwU/postgres}`, 'd' database
//! `{=Tc/postgres,postgres=CTc/postgres}`, 'f' `{=X/postgres,postgres=X/postgres}`, 'l'
//! `{=U/postgres,postgres=U/postgres}`, 'n' schema `{postgres=UC/postgres}`, 'T' type
//! `{=U/postgres,postgres=U/postgres}`, 'c' column `{}`; note PUBLIC items come FIRST)
//! | kind | owner gets | PUBLIC gets |
//! |---|---|---|
//! | Table/View/Matview | `arwdDxtm` | - |
//! | Sequence | `rwU` | - |
//! | Column | (none: column ACL starts empty) | - |
//! | Database | `CTc` | `Tc` |
//! | Function/Procedure | `X` | `X` |
//! | Language | `U` | `U` (trusted) |
//! | Schema | `UC` | - |
//! | Type/Domain | `U` | `U` |
//! | Tablespace | `C` | - |
//! Owner items have grantor = owner and carry NO grant-option bits (ownership implies the right to
//! grant); follow `acldefault` exactly: items without `*`, PUBLIC items before the owner item.
//!
//! ## Semantics to implement
//! - [`grant_privileges`] / [`revoke_privileges`]: PG `ExecGrant` core for ONE object. Start from
//!   the object's ACL or the default; for each grantee: GRANT merges privilege bits (and grant
//!   options when `grant_option`); REVOKE clears bits (or only the grant-option bits for
//!   `GRANT OPTION FOR`); REVOKE ... CASCADE also revokes privileges those grantees granted onward
//!   (`recursive_revoke`); RESTRICT with dependent grants -> 2BP01 `dependent privileges exist`
//!   HINT `Use CASCADE to revoke them too.`. Grantor selection (`select_best_grantor`): the
//!   requested grantor must be the owner or hold grant options; a non-owner without grant option ->
//!   42501 `permission denied for table t`; if the caller holds only SOME of the requested privileges
//!   PG grants those and emits WARNING 01007 `not all privileges were granted for "t"` (all missing:
//!   WARNING `no privileges were granted for "t"`; REVOKE: `no privileges could be revoked for "t"` /
//!   `not all privileges could be revoked for "t"`).
//! - [`aclnewowner`]: ownership transfer rewrites items whose grantee/grantor was the old owner to the
//!   new owner (PG `aclnewowner`), merging duplicates.
//! - Role membership: [`RoleGraph`] precomputes memberships from the snapshot.
//!   `has_privs_of_role(member, role)`: member == role, or member is superuser, or reachable through
//!   `RoleMembership` edges where `inherit_option` is true on EVERY hop (PG 16+); the
//!   `pg_database_owner` pseudo-role is implicitly held by the owner of the current database.
//!   `is_member_of_role(member, role)`: reachability through any edges regardless of inherit.
//!   `member_can_set_role`: reachability through edges with `set_option` on every hop.
//! - [`privilege_mask`] / [`has_privilege`]: PG `aclmask` - the union of privileges granted to
//!   PUBLIC, to `role`, and to every role `role` inherits from (`has_privs_of_role`), plus
//!   ownership (owner and members-with-privs-of-owner get ALL applicable privileges) and superuser
//!   (all). `has_grant_option` variant for `has_*_privilege(..., 'SELECT WITH GRANT OPTION')`.
//! - [`SchemaRights`]: the same for schemas, where `pg_read_all_data` and `pg_write_all_data` also
//!   give USAGE. Name lookup asks it, for the search path and for schemas named explicitly.
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// Object kind for ACL defaults and applicable-privilege masks (PG `ObjectType` subset).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AclObject {
    Table,
    Sequence,
    Column,
    Database,
    Function,
    Language,
    Schema,
    Type,
    Tablespace,
    LargeObject,
    ForeignDataWrapper,
    ForeignServer,
    /// A configuration parameter (`pg_parameter_acl`).
    Parameter,
}

impl AclObject {
    /// Whether the predefined data roles (`pg_read_all_data`, `pg_write_all_data`, `pg_maintain`)
    /// hold this kind's privileges: relations and their columns (PG `pg_class_aclmask_ext`).
    pub fn has_data_roles(self) -> bool {
        matches!(self, AclObject::Table | AclObject::Sequence | AclObject::Column)
    }

    /// Privileges applicable to the kind (`ACL_ALL_RIGHTS_*`): `acl_mode::ALL_RELATION` for tables,
    /// `ALL_SEQUENCE`, `ALL_COLUMN`, `ALL_DATABASE`, `ALL_FUNCTION`, `ALL_LANGUAGE`, `ALL_SCHEMA`,
    /// `ALL_TYPE`, tablespace `CREATE`.
    pub fn all_privileges(self) -> u32 {
        use acl_mode::*;
        match self {
            AclObject::Table => ALL_RELATION,
            AclObject::Sequence => ALL_SEQUENCE,
            AclObject::Column => ALL_COLUMN,
            AclObject::Database => ALL_DATABASE,
            AclObject::Function => ALL_FUNCTION,
            AclObject::Language => ALL_LANGUAGE,
            AclObject::Schema => ALL_SCHEMA,
            AclObject::Type => ALL_TYPE,
            AclObject::Tablespace => CREATE,
            AclObject::LargeObject => SELECT | UPDATE,
            AclObject::ForeignDataWrapper | AclObject::ForeignServer => USAGE,
            AclObject::Parameter => SET | ALTER_SYSTEM,
        }
    }
    /// Words for error messages (`permission denied for table t`): `table`, `sequence`, `column`,
    /// `database`, `function`, `language`, `schema`, `type`, `tablespace`.
    pub fn word(self) -> &'static str {
        match self {
            AclObject::Table => "table",
            AclObject::Sequence => "sequence",
            AclObject::Column => "column",
            AclObject::Database => "database",
            AclObject::Function => "function",
            AclObject::Language => "language",
            AclObject::Schema => "schema",
            AclObject::Type => "type",
            AclObject::Tablespace => "tablespace",
            AclObject::LargeObject => "large object",
            AclObject::ForeignDataWrapper => "foreign-data wrapper",
            AclObject::ForeignServer => "foreign server",
            AclObject::Parameter => "parameter",
        }
    }
}

/// The `pg_catalog` relations PUBLIC may not read (PG revokes it in `system_views.sql`), with the word
/// their 42501 uses and whether `pg_read_all_stats` is granted SELECT. `pg_subscription` is absent:
/// PUBLIC may read every column of it but `subconninfo`.
pub(crate) const RESTRICTED_CATALOGS: &[(&str, &str, bool)] = &[
    ("pg_authid", "table", false),
    ("pg_largeobject", "table", false),
    ("pg_statistic", "table", false),
    ("pg_statistic_ext_data", "table", false),
    ("pg_user_mapping", "table", false),
    ("pg_aios", "view", true),
    ("pg_backend_memory_contexts", "view", true),
    ("pg_config", "view", false),
    ("pg_file_settings", "view", false),
    ("pg_hba_file_rules", "view", false),
    ("pg_ident_file_mappings", "view", false),
    ("pg_replication_origin_status", "view", false),
    ("pg_shadow", "view", false),
    ("pg_shmem_allocations", "view", true),
    ("pg_shmem_allocations_numa", "view", true),
];

/// The object word of a 42501 on the built-in relation `name`.
pub fn catalog_object_word(name: &str) -> &'static str {
    RESTRICTED_CATALOGS.iter().find(|(n, ..)| *n == name).map_or("table", |(_, word, _)| word)
}

/// The privileges PG `pg_class_aclmask` withholds on system catalogs from everyone but superusers.
pub const CATALOG_WRITE: u32 = acl_mode::INSERT | acl_mode::UPDATE | acl_mode::DELETE | acl_mode::TRUNCATE | acl_mode::USAGE;

pub fn is_catalog_table(rel: &crate::model::Relation) -> bool {
    rel.oid < pgarbor_common::FIRST_NORMAL_OID && rel.kind == crate::model::RelKind::Table
}

/// The name `pg_parameter_acl` keeps for a parameter (PG `convert_GUC_name_for_parameter_acl`): old spellings
/// become the current name, and ASCII letters are folded to lower case.
pub fn parameter_acl_name(name: &str) -> String {
    const OLD_NAMES: [(&str, &str); 3] =
        [("sort_mem", "work_mem"), ("vacuum_mem", "maintenance_work_mem"), ("ssl_ecdh_curve", "ssl_groups")];
    match OLD_NAMES.iter().find(|(old, _)| name.eq_ignore_ascii_case(old)) {
        Some((_, new)) => new.to_string(),
        None => name.to_ascii_lowercase(),
    }
}

/// PG `pg_parameter_aclcheck`: whether `role` holds one of the `mode` privileges (`SET`, `ALTER SYSTEM`) on the
/// parameter `name`. Without a `pg_parameter_acl` row only superusers do.
pub fn has_parameter_privilege(snap: &CatalogSnapshot, graph: &RoleGraph, role: Oid, name: &str, mode: u32) -> Result<bool> {
    if graph.is_superuser(role) {
        return Ok(true);
    }
    match snap.parameter_acl(&parameter_acl_name(name)) {
        Some(p) => has_privilege(graph, role, crate::builtin::BOOTSTRAP_SUPERUSER, &p.acl, mode),
        None => Ok(false),
    }
}

/// PG `acldefault` (module docs table).
// CONTRACT
pub fn acldefault(kind: AclObject, owner: Oid) -> Result<Acl> {
    Ok(default_acl(kind, owner))
}

fn default_acl(kind: AclObject, owner: Oid) -> Acl {
    use acl_mode::*;
    // (PUBLIC privileges, owner privileges); PUBLIC item first, as PG `acldefault` builds it.
    let (public, owner_privs): (u32, u32) = match kind {
        AclObject::Table => (0, ALL_RELATION),
        AclObject::Sequence => (0, ALL_SEQUENCE),
        AclObject::Column => (0, 0),
        AclObject::Database => (CREATE_TEMP | CONNECT, ALL_DATABASE),
        AclObject::Function => (EXECUTE, ALL_FUNCTION),
        AclObject::Language => (USAGE, ALL_LANGUAGE),
        AclObject::Schema => (0, ALL_SCHEMA),
        AclObject::Type => (USAGE, ALL_TYPE),
        AclObject::Tablespace => (0, CREATE),
        AclObject::LargeObject => (0, SELECT | UPDATE),
        AclObject::ForeignDataWrapper | AclObject::ForeignServer => (0, USAGE),
        AclObject::Parameter => (0, SET | ALTER_SYSTEM),
    };
    let mut acl: Acl = Vec::with_capacity(2);
    if public != 0 {
        acl.push(AclItem { grantee: 0, grantor: owner, privileges: public, grant_options: 0 });
    }
    if owner_privs != 0 {
        acl.push(AclItem { grantee: owner, grantor: owner, privileges: owner_privs, grant_options: 0 });
    }
    acl
}

/// The object's effective ACL: `acl` or its default.
pub fn effective_acl(kind: AclObject, owner: Oid, acl: Option<&Acl>) -> Result<Acl> {
    match acl {
        Some(a) => Ok(a.clone()),
        None => acldefault(kind, owner),
    }
}

/// Outcome of a grant/revoke on one object.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct AclChange {
    /// New ACL to store (`None` = equals default).
    pub acl: Option<Acl>,
    /// WARNINGs to emit (`no privileges were granted for "t"`, ...), SQLSTATE 01007.
    pub warnings: Vec<PgError>,
}

/// Input to [`grant_privileges`] / [`revoke_privileges`] for one object.
// CONTRACT
#[derive(Clone, Debug)]
pub struct AclRequest<'a> {
    pub snapshot: &'a CatalogSnapshot,
    pub kind: AclObject,
    /// Name used in messages/warnings (`t`, `s.t`).
    pub object_name: &'a str,
    pub owner: Oid,
    /// Current stored ACL (None = default).
    pub current: Option<&'a Acl>,
    /// Role running the statement (permission to grant is checked against it).
    pub caller: Oid,
    /// Requested grantor (`GRANTED BY`), usually = caller.
    pub grantor: Oid,
    /// `acl_mode` bits (already expanded from ALL).
    pub privileges: u32,
    /// The statement said ALL: privileges the grantor cannot pass on are left out without a WARNING. PG decides this
    /// for a column by the bits alone.
    pub all: bool,
    /// Grantees; `0` = PUBLIC.
    pub grantees: &'a [Oid],
    /// GRANT: `WITH GRANT OPTION`; REVOKE: `GRANT OPTION FOR`.
    pub grant_option: bool,
    /// REVOKE ... CASCADE.
    pub cascade: bool,
}

/// OID of the single SQL database (`postgres`) whose owner holds `pg_database_owner`.
const DEFAULT_DATABASE_OID: Oid = 5;
/// OID of the `pg_database_owner` pseudo-role.
const PG_DATABASE_OWNER_OID: Oid = 6171;

#[path = "acl_check.rs"]
mod acl_check;
use acl_check::Recurse;
pub use acl_check::{
    RoleGraph, SchemaRights, column_privilege_mask, has_privilege, privilege_mask, privilege_mask_of,
};

#[path = "acl_ops.rs"]
mod acl_ops;
#[cfg(test)]
use acl_ops::{INVALID_GRANT_OPERATION, ModeChg, acl_equal, aclupdate, select_best_grantor};
pub(crate) use acl_ops::{column_privileges, same_items};
pub use acl_ops::{
    DefaultAclChange, aclnewowner, grant_privileges, merge_default_acl, revoke_privileges,
    row_security_applies, user_default_acl,
};
