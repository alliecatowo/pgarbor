use super::super::common::Acl;
use super::super::relation::Relation;
use pgarbor_common::Oid;
use serde::{Deserialize, Serialize};

/// A text-search configuration and its ordered dictionary chains, keyed by parser token ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsConfig {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub parser: Oid,
    pub mappings: std::collections::BTreeMap<i32, Vec<Oid>>,
}

/// A text-search dictionary: a template and its `dictinitoption` text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsDict {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub template: Oid,
    pub options: Option<String>,
}

/// `pg_ts_parser` row. PostgreSQL keeps no owner; only superusers may change one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsParser {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub start: Oid,
    pub token: Oid,
    pub end: Oid,
    pub lextype: Oid,
    /// 0 = the parser cannot make headlines.
    pub headline: Oid,
}

/// `pg_ts_template` row; no owner, like a parser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsTemplate {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    /// 0 = the template takes no options.
    pub init: Oid,
    pub lexize: Oid,
}

/// `pg_language` row. Languages made with CREATE LANGUAGE have their own OID; a builtin language
/// that was renamed, re-owned or granted is stored as a full row under its builtin OID and replaces
/// the compiled-in one (amendment `pgarbor-catalog-languages`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Language {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    pub is_pl: bool,
    pub trusted: bool,
    pub call_handler: Oid,
    /// 0 = no DO support.
    pub inline_handler: Oid,
    /// 0 = function bodies are not checked.
    pub validator: Oid,
    #[serde(default)]
    pub acl: Option<Acl>,
}

/// `pg_transform` row; `from_sql` / `to_sql` are 0 for a direction that was not given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transform {
    pub oid: Oid,
    pub type_oid: Oid,
    pub language: Oid,
    pub from_sql: Oid,
    pub to_sql: Oid,
}

/// A user-defined access method (`CREATE ACCESS METHOD`). PostgreSQL keeps no owner for it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessMethod {
    pub oid: Oid,
    pub name: String,
    /// true for an index access method (`TYPE INDEX`), false for a table one (`TYPE TABLE`).
    pub index: bool,
    /// `pg_proc` OID of the handler function.
    pub handler: Oid,
}

/// An `OPTIONS` list in stored order.
pub type GenericOptions = Vec<(String, String)>;

/// A `pg_foreign_data_wrapper` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForeignDataWrapper {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    /// `pg_proc` OID, 0 = NO HANDLER.
    pub handler: Oid,
    /// `pg_proc` OID, 0 = NO VALIDATOR.
    pub validator: Oid,
    pub acl: Option<Acl>,
    pub options: GenericOptions,
}

/// A `pg_foreign_server` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForeignServer {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    pub wrapper: Oid,
    pub server_type: Option<String>,
    pub version: Option<String>,
    pub acl: Option<Acl>,
    pub options: GenericOptions,
}

/// A `pg_user_mapping` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserMapping {
    pub oid: Oid,
    /// 0 = PUBLIC.
    pub user: Oid,
    pub server: Oid,
    pub options: GenericOptions,
}

/// `proacl` of a built-in routine that GRANT or REVOKE changed. The rest of its `pg_proc` row stays compiled in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinRoutineAcl {
    /// The routine's `pg_proc` OID.
    pub oid: Oid,
    /// None = the default (EXECUTE for PUBLIC).
    pub acl: Option<Acl>,
}

/// `relacl` and `attacl` of a built-in relation that GRANT or REVOKE changed. The rest of its rows stays compiled in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinRelationAcl {
    /// The relation's `pg_class` OID.
    pub oid: Oid,
    pub acl: Option<Acl>,
    /// The columns that have an ACL, by attribute number.
    pub columns: Vec<(i16, Acl)>,
    /// `reltablespace` (stored form: 0 = the database's default) when an ALTER ... SET TABLESPACE moved the
    /// built-in table (information_schema tables only); `None` while it is the one from initdb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tablespace: Option<Oid>,
}

impl BuiltinRelationAcl {
    /// Replace the ACLs that `relation` has from initdb, and its tablespace if it was moved.
    pub fn apply_to(&self, relation: &mut Relation) {
        relation.acl = self.acl.clone();
        if let Some(space) = self.tablespace {
            relation.tablespace = space;
        }
        for column in &mut relation.columns {
            column.acl = None;
        }
        for (attnum, acl) in &self.columns {
            relation.set_column_acl(*attnum, Some(acl.clone()));
        }
    }
}

/// `typacl` of a type without a stored `pg_type` row: a built-in type, or the row type of a relation (composite
/// types included). There is no entry while the ACL is the default one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeAcl {
    /// The type's OID.
    pub oid: Oid,
    pub acl: Acl,
}

/// `nspacl` of a built-in schema that GRANT or REVOKE changed. The rest of its `pg_namespace` row stays
/// compiled in. As in PostgreSQL the ACL is written out from then on, even where it is the default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinSchemaAcl {
    /// The schema's `pg_namespace` OID.
    pub oid: Oid,
    pub acl: Acl,
}

/// `lanacl` or `spcacl` of a built-in language or tablespace that GRANT or REVOKE changed. The rest of its
/// row stays compiled in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinObjectAcl {
    /// `Language` or `Tablespace`.
    pub class: super::super::ObjClass,
    pub oid: Oid,
    pub acl: Acl,
}

/// The current name, schema and owner of a built-in operator class or family that ALTER changed,
/// stored under the built-in's OID. Everything else about it stays the compiled-in row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinNamed {
    pub oid: Oid,
    /// An operator family, else an operator class.
    pub family: bool,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
}

/// Commutator and/or negator back-links attached to a built-in operator (`oprcom`/`oprnegate`).
/// `0` keeps the compiled-in default. Removed when both return to `0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltinOperatorLink {
    pub oid: Oid,
    pub commutator: Oid,
    pub negator: Oid,
}
