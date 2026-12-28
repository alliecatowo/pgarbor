//! Compiled-in PG 18.6 catalog objects (ARCHITECTURE §9): plain-data descriptor structs and
//! generated static tables. Runtime lookup functions and `Relation` materialization live in
//! `pgarbor_catalog::builtin`, which re-exports everything in this module.
use pgarbor_common::Oid;

pub mod descriptions;
pub mod ext_rows;
pub mod object_descriptions;
pub mod objects;
pub mod system_indexes;
pub mod system_rels;
pub mod system_stats;

pub use descriptions::BUILTIN_DESCRIPTIONS;
pub use ext_rows::{AMOPS, AMPROCS, CONVERSIONS};
pub use object_descriptions::OBJECT_DESCRIPTIONS;
pub use objects::*;
pub use system_indexes::{SystemIndex, SYSTEM_INDEXES, SYSTEM_NOT_NULLS};
pub use system_rels::{relid, SYSTEM_RELS, SYSTEM_REL_COUNT, SYSTEM_VIEW_DEFS};
pub use system_stats::{SystemColumnStats, SystemSlot, SYSTEM_COLUMN_STATS, SYSTEM_SIZES};

/// One column of a system relation (attnum > 0), exactly as PG 18.6's pg_attribute.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SysCol {
    pub attnum: i16,
    pub name: &'static str,
    pub type_oid: Oid,
    pub typmod: i32,
    pub not_null: bool,
}

/// A system relation (pg_catalog / information_schema table, view or index).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRel {
    pub oid: Oid,
    pub name: &'static str,
    /// 11 (pg_catalog) or 13293 (information_schema).
    pub namespace: Oid,
    /// b'r' table, b'v' view, b'i' index.
    pub kind: u8,
    /// `reltype` (0 for indexes).
    pub rowtype: Oid,
    pub columns: &'static [SysCol],
}

/// Builtin `pg_namespace` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinNamespace {
    pub oid: Oid,
    pub name: &'static str,
    pub owner: Oid,
    /// `nspacl` in PG text form (`{postgres=UC/postgres,=U/postgres}`), None = NULL.
    pub acl: Option<&'static str>,
}

/// Builtin `pg_authid` row (password always NULL, valid-until NULL).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinRole {
    pub oid: Oid,
    pub name: &'static str,
    pub superuser: bool,
    pub inherit: bool,
    pub create_role: bool,
    pub create_db: bool,
    pub can_login: bool,
    pub replication: bool,
    pub bypass_rls: bool,
    pub conn_limit: i32,
}

/// Builtin `pg_database` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinDatabase {
    pub oid: Oid,
    pub name: &'static str,
    pub owner: Oid,
    pub encoding: i32,
    pub locale_provider: u8,
    pub is_template: bool,
    pub allow_conn: bool,
    pub has_login_event_trigger: bool,
    pub conn_limit: i32,
    pub frozen_xid: u32,
    pub min_mxid: u32,
    pub tablespace: Oid,
    pub collate: &'static str,
    pub ctype: &'static str,
    pub locale: Option<&'static str>,
    pub icu_rules: Option<&'static str>,
    pub coll_version: Option<&'static str>,
    pub acl: Option<&'static str>,
}

/// Builtin `pg_collation` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinCollation {
    pub oid: Oid,
    pub name: &'static str,
    pub namespace: Oid,
    pub owner: Oid,
    /// b'd' default, b'c' libc, b'b' builtin, b'i' icu.
    pub provider: u8,
    pub deterministic: bool,
    /// -1 = any encoding.
    pub encoding: i32,
    pub collate: Option<&'static str>,
    pub ctype: Option<&'static str>,
    pub locale: Option<&'static str>,
    pub icu_rules: Option<&'static str>,
    pub version: Option<&'static str>,
}

/// Builtin `pg_am` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinAm {
    pub oid: Oid,
    pub name: &'static str,
    /// `amhandler` regproc name.
    pub handler: &'static str,
    /// b't' table AM, b'i' index AM.
    pub amtype: u8,
}

/// Builtin `pg_language` row (lanacl NULL).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinLanguage {
    pub oid: Oid,
    pub name: &'static str,
    pub owner: Oid,
    pub is_pl: bool,
    pub trusted: bool,
    pub call_handler: Oid,
    pub inline_handler: Oid,
    pub validator: Oid,
}

/// Builtin `pg_tablespace` row.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinTablespace {
    pub oid: Oid,
    pub name: &'static str,
    pub owner: Oid,
}

/// Builtin `pg_extension` row (`plpgsql` 1.0; extconfig/extcondition NULL).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinExtension {
    pub oid: Oid,
    pub name: &'static str,
    pub owner: Oid,
    pub namespace: Oid,
    pub relocatable: bool,
    pub version: &'static str,
}

/// Rows of a builtin-only catalog in PG text-output form (NULL = None), columns in catalog order.
/// Producers convert each value with `pgarbor_types::io::input` using the column type from
/// `pgarbor_catalog::builtin::system_rel(rel)`.
// CONTRACT
#[derive(Clone, Copy, Debug)]
pub struct TextRows {
    pub rel: Oid,
    pub rows: &'static [&'static [Option<&'static str>]],
}
