//! Schemas (`pg_namespace`), roles (`pg_authid` / `pg_auth_members`) and databases (`pg_database`).
//!
//! Plain data, frozen (v1). Persisted as versioned JSON (see `crate::persist`).
use super::common::Acl;
use pgarbor_common::Oid;
use serde::{Deserialize, Serialize};

/// A schema. Builtin `pg_catalog` (11), `pg_toast` (99) and `information_schema` (13293) are
/// compiled in and immutable; `public` (2200, owner `pg_database_owner` 6171, acl
/// `{pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}`) is written at bootstrap and is an
/// ordinary mutable/droppable schema like any user schema.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Namespace {
    pub oid: Oid,
    /// Max 63 bytes (NAMEDATALEN-1); names starting with `pg_` are reserved for user creation
    /// (42939 `unacceptable schema name "pg_x"` + DETAIL `The prefix "pg_" is reserved for system schemas.`).
    pub name: String,
    pub owner: Oid,
    #[serde(default)]
    pub acl: Option<Acl>,
}

/// A role (`pg_authid`). Builtin predefined roles (`pg_monitor`, ...) are compiled in; the bootstrap
/// superuser `postgres` (10) is written at bootstrap so it can be altered (password, attributes).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    pub oid: Oid,
    pub name: String,
    pub superuser: bool,
    pub inherit: bool,
    pub create_role: bool,
    pub create_db: bool,
    pub can_login: bool,
    pub replication: bool,
    pub bypass_rls: bool,
    /// -1 = unlimited.
    pub conn_limit: i32,
    /// SCRAM-SHA-256 verifier (`SCRAM-SHA-256$4096:<salt>$<StoredKey>:<ServerKey>`) or an md5 hash;
    /// never plaintext. `pg_authid.rolpassword`; `pg_roles.rolpassword` always shows `********`.
    #[serde(default)]
    pub password: Option<String>,
    /// `rolvaliduntil` as TimestampTz µs since 2000-01-01, None = forever.
    #[serde(default)]
    pub valid_until: Option<i64>,
    /// Per-role GUC settings (`ALTER ROLE r SET x = y`), as `name=value` strings (pg_db_role_setting).
    #[serde(default)]
    pub config: Vec<String>,
    /// Exact configuration entries whose setter was a superuser or held SET on the parameter, written
    /// after setter validation was introduced.
    /// Older persisted rows have no provenance and cannot grant elevated settings at startup.
    #[serde(default)]
    pub superuser_config: Vec<String>,
}

/// A role membership (`pg_auth_members`, `GRANT role TO member`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleMembership {
    pub oid: Oid,
    pub role: Oid,
    pub member: Oid,
    pub grantor: Oid,
    pub admin_option: bool,
    pub inherit_option: bool,
    pub set_option: bool,
    /// Tombstone suppressing a revoked built-in `pg_auth_members` row across all databases.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dropped: bool,
}

/// A tablespace (`pg_tablespace`). `pg_default` (1663) and `pg_global` (1664) are compiled in and stored
/// only once a statement changes them. All data lives in the one database file, so a tablespace is a name
/// that relations and databases point to, always an in-place one (amendment pgarbor-catalog-tablespaces).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tablespace {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    #[serde(default)]
    pub acl: Option<Acl>,
    /// `spcoptions`, `name=value` strings.
    #[serde(default)]
    pub options: Vec<String>,
}

/// A database (`pg_database`). `template1` (1) and `template0` (4) start from compiled-in defaults
/// and are materialized on first metadata update; `postgres` (5) and user databases are stored rows.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    /// `pg_enc` number (`pgarbor_types::text::encoding`): 6 = UTF8.
    pub encoding: i32,
    /// b'b' builtin (pinned oracle: `--locale-provider=builtin --locale=C.UTF-8`).
    pub locale_provider: u8,
    pub is_template: bool,
    pub allow_conn: bool,
    pub conn_limit: i32,
    pub collate: String,
    pub ctype: String,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub acl: Option<Acl>,
    /// Per-database GUC settings (`ALTER DATABASE d SET x = y`).
    #[serde(default)]
    pub config: Vec<String>,
    /// Exact configuration entries whose setter was a superuser or held SET on the parameter, written
    /// after setter validation was introduced.
    /// Older persisted rows have no provenance and cannot grant elevated settings at startup.
    #[serde(default)]
    pub superuser_config: Vec<String>,
    /// Tailoring rules of an ICU default collation.
    #[serde(default)]
    pub icu_rules: Option<String>,
    /// Version of the default collation when the database was created. Rows written before it was kept
    /// have none.
    #[serde(default)]
    pub coll_version: Option<String>,
    /// `datfrozenxid` as VACUUM left it; 0 before one, which stands for the file's oldest id.
    #[serde(default)]
    pub frozen_xid: u64,
    /// `relfrozenxid` of the database's system catalogs, likewise.
    #[serde(default)]
    pub catalog_frozen_xid: u64,
    /// `dattablespace`: where relations that name no tablespace are.
    #[serde(default = "default_tablespace")]
    pub tablespace: Oid,
}

fn default_tablespace() -> Oid {
    crate::builtin::DEFAULT_TABLESPACE
}
