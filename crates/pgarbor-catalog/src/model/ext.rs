//! Extensibility catalog objects (amendment `pgarbor-catalog-09-extensibility-objects`):
//! user operators (`pg_operator`), aggregate definitions (`pg_aggregate`), operator families and
//! classes with their members (`pg_opfamily`, `pg_opclass`, `pg_amop`, `pg_amproc`), casts
//! (`pg_cast`), conversions (`pg_conversion`), collations (`pg_collation`), languages
//! (`pg_language`), transforms (`pg_transform`) and extensions (`pg_extension` + extension
//! membership `pg_depend` rows with deptype `e`).
//!
//! All of them are persisted under ONE object kind byte `b'x'` (`ObjKind::Ext`) as an
//! externally-tagged serde enum [`ExtObject`]. OIDs come from the branch OID counter like every
//! other object, so they are unique inside the kind. The one exception to "own OID" is
//! [`AggregateDef`], whose key is the OID of its `pg_proc` row (`aggfnoid`, PG's `pg_aggregate`
//! primary key): the proc row is a normal `Function` with `kind = Aggregate`.
//!
//! Plain data. New fields must be `#[serde(default)]`.
use super::common::{Acl, ObjectAddress, StoredExpr};
use super::relation::Relation;
use pgarbor_common::Oid;
use serde::{Deserialize, Serialize};

/// `pg_operator` row of a user operator. A SHELL operator (created by a forward `COMMUTATOR` /
/// `NEGATOR` reference) has `proc == 0` and `result == 0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operator {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// `oprkind`: b'b' infix, b'l' prefix.
    pub kind: u8,
    pub can_merge: bool,
    pub can_hash: bool,
    /// 0 for prefix operators.
    pub left: Oid,
    pub right: Oid,
    pub result: Oid,
    pub commutator: Oid,
    pub negator: Oid,
    /// `oprcode` (0 = shell).
    pub proc: Oid,
    /// `oprrest` / `oprjoin` (0 = none).
    pub restrict: Oid,
    pub join: Oid,
}

impl Operator {
    pub fn is_shell(&self) -> bool {
        self.proc == 0
    }
}

/// `pg_aggregate` row; `fnoid` is the aggregate's `Function` OID.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregateDef {
    pub fnoid: Oid,
    /// `aggkind`: b'n' normal, b'o' ordered-set, b'h' hypothetical-set.
    pub kind: u8,
    pub num_direct_args: i16,
    pub transfn: Oid,
    pub finalfn: Oid,
    pub combinefn: Oid,
    pub serialfn: Oid,
    pub deserialfn: Oid,
    pub mtransfn: Oid,
    pub minvtransfn: Oid,
    pub mfinalfn: Oid,
    pub finalextra: bool,
    pub mfinalextra: bool,
    /// b'r' read-only, b's' shareable, b'w' read-write.
    pub finalmodify: u8,
    pub mfinalmodify: u8,
    pub sortop: Oid,
    pub transtype: Oid,
    pub transspace: i32,
    pub mtranstype: Oid,
    pub mtransspace: i32,
    pub initval: Option<String>,
    pub minitval: Option<String>,
}

/// One `pg_amop` row (operator family member).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmOpEntry {
    pub oid: Oid,
    pub lefttype: Oid,
    pub righttype: Oid,
    pub strategy: i16,
    /// b's' search, b'o' ordering.
    pub purpose: u8,
    pub operator: Oid,
    pub sortfamily: Oid,
    /// The operator class that created this member (`CREATE OPERATOR CLASS`): an internal
    /// dependency on the class (`pg_depend` deptype `i`); 0 for a loose family member (deptype `a`
    /// on the family).
    #[serde(default)]
    pub opclass: Oid,
}

/// One `pg_amproc` row (support function of an operator family).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmProcEntry {
    pub oid: Oid,
    pub lefttype: Oid,
    pub righttype: Oid,
    pub procnum: i16,
    pub proc: Oid,
    #[serde(default)]
    pub opclass: Oid,
}

/// `pg_opfamily` row plus its members.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpFamily {
    pub oid: Oid,
    /// Access method OID (`pg_am`).
    pub method: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    #[serde(default)]
    pub operators: Vec<AmOpEntry>,
    #[serde(default)]
    pub procs: Vec<AmProcEntry>,
}

/// `pg_opclass` row of a user operator class. `family` may be a builtin family OID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpClass {
    pub oid: Oid,
    pub method: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub family: Oid,
    pub input_type: Oid,
    pub is_default: bool,
    /// `opckeytype` (0 = same as input).
    pub key_type: Oid,
}

/// `pg_cast` row of a user cast.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CastDef {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    /// 0 when binary-coercible or I/O.
    pub func: Oid,
    /// b'e' explicit, b'a' assignment, b'i' implicit.
    pub context: u8,
    /// b'f' function, b'b' binary, b'i' inout.
    pub method: u8,
}

/// `pg_event_trigger` row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventTrigger {
    pub oid: Oid,
    pub name: String,
    /// `ddl_command_start`, `ddl_command_end`, `sql_drop`, `table_rewrite`.
    pub event: String,
    pub owner: Oid,
    pub func: Oid,
    /// b'O' origin, b'R' replica, b'A' always, b'D' disabled.
    pub enabled: u8,
    /// Upper-cased command tags; empty fires for every tag.
    pub tags: Vec<String>,
}

/// `pg_default_acl` row (`ALTER DEFAULT PRIVILEGES`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultAcl {
    pub oid: Oid,
    /// The role whose new objects receive the privileges.
    pub role: Oid,
    /// 0 for the global entry.
    pub namespace: Oid,
    /// `defaclobjtype`: b'r' relations, b'S' sequences, b'f' functions, b'T' types, b'n' schemas.
    pub objtype: u8,
    pub acl: super::Acl,
}

/// `pg_conversion` row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversion {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// PG encoding numbers (`pg_enc`).
    pub for_encoding: i32,
    pub to_encoding: i32,
    pub proc: Oid,
    pub is_default: bool,
}

/// `pg_collation` row of a user collation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collation {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// b'c' libc, b'i' icu, b'b' builtin, b'd' default.
    pub provider: u8,
    pub deterministic: bool,
    /// -1 = any encoding.
    pub encoding: i32,
    pub collate: Option<String>,
    pub ctype: Option<String>,
    pub locale: Option<String>,
    pub icu_rules: Option<String>,
    pub version: Option<String>,
}

/// `pg_extension` row plus its member objects (`pg_depend` deptype `e` rows).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extension {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    pub namespace: Oid,
    pub relocatable: bool,
    pub version: String,
    /// Members (objects created by the extension script or added with ALTER EXTENSION ADD).
    #[serde(default)]
    pub members: Vec<ObjectAddress>,
    /// Objects marked `DEPENDS ON EXTENSION` (`pg_depend` deptype `x`).
    #[serde(default)]
    pub auto_dependents: Vec<ObjectAddress>,
    /// Extensions this one requires (`pg_depend` deptype `n` on the other extension).
    #[serde(default)]
    pub requires: Vec<Oid>,
}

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
    pub class: super::ObjClass,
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

/// One persisted extensibility object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExtObject {
    Operator(Operator),
    Aggregate(AggregateDef),
    OpFamily(OpFamily),
    OpClass(OpClass),
    Cast(CastDef),
    Conversion(Conversion),
    Collation(Collation),
    Extension(Extension),
    TsConfig(TsConfig),
    /// CREATE STATISTICS (amendment pgarbor-catalog-statistics); collected data is in `RelationStats`.
    Statistic(super::stats::StatisticExt),
    TsDict(TsDict),
    Language(Language),
    Transform(Transform),
    // Appended last: the persisted encoding numbers the variants.
    EventTrigger(EventTrigger),
    // Appended after EventTrigger (persisted encoding).
    AccessMethod(AccessMethod),
    // Appended after AccessMethod (persisted encoding).
    DefaultAcl(DefaultAcl),
    // Appended after DefaultAcl (persisted encoding).
    RoleSetting(RoleSetting),
    // Appended after RoleSetting (persisted encoding).
    BuiltinRoutineAcl(BuiltinRoutineAcl),
    // Appended after BuiltinRoutineAcl (persisted encoding).
    ForeignDataWrapper(ForeignDataWrapper),
    ForeignServer(ForeignServer),
    UserMapping(UserMapping),
    /// A compiled-in object this database dropped (`DROP EXTENSION plpgsql` and its members).
    DroppedBuiltin(Oid),
    TypeAcl(TypeAcl),
    // Appended after TypeAcl (persisted encoding).
    BuiltinNamed(BuiltinNamed),
    // Appended last (persisted encoding).
    BuiltinRelationAcl(BuiltinRelationAcl),
    BuiltinSchemaAcl(BuiltinSchemaAcl),
    // Appended after BuiltinSchemaAcl (persisted encoding).
    BuiltinObjectAcl(BuiltinObjectAcl),
    // Appended last (persisted encoding).
    Publication(Publication),
    PublicationRel(PublicationRel),
    PublicationSchema(PublicationSchema),
    Subscription(Subscription),
    // Appended after Subscription (persisted encoding).
    TsParser(TsParser),
    TsTemplate(TsTemplate),
    // Appended last (persisted encoding).
    DependEdits(DependEdits),
    // Appended last (persisted encoding).
    BuiltinOperatorLink(BuiltinOperatorLink),
}

/// A row of `pg_depend` as it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DependRow {
    pub classid: Oid,
    pub objid: Oid,
    pub objsubid: i32,
    pub refclassid: Oid,
    pub refobjid: Oid,
    pub refobjsubid: i32,
    pub deptype: u8,
}

/// A row of `pg_shdepend` as it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SharedDependRow {
    pub dbid: Oid,
    pub classid: Oid,
    pub objid: Oid,
    pub objsubid: i32,
    pub refclassid: Oid,
    pub refobjid: Oid,
    pub deptype: u8,
}

/// What a superuser's writes to `pg_depend` and `pg_shdepend` changed. The rows of both are derived from the
/// objects; these are taken from the derived rows and added to them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependEdits {
    /// The key of the entry: an OID of its own.
    pub oid: Oid,
    pub removed: std::collections::BTreeSet<DependRow>,
    pub added: Vec<DependRow>,
    pub shared_removed: std::collections::BTreeSet<SharedDependRow>,
    pub shared_added: Vec<SharedDependRow>,
}

/// One `pg_publication` row (CREATE PUBLICATION). Membership is in [`PublicationRel`] and
/// [`PublicationSchema`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub oid: Oid,
    pub name: String,
    pub owner: Oid,
    /// `FOR ALL TABLES`.
    pub all_tables: bool,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub truncate: bool,
    pub via_partition_root: bool,
    /// `publish_generated_columns`: true for `stored`, false for `none`.
    pub generated_stored: bool,
}

/// One `pg_publication_rel` row: a table named by `FOR TABLE`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationRel {
    pub oid: Oid,
    pub publication: Oid,
    pub relid: Oid,
    /// `prattrs` in attribute number order; `None` publishes every column.
    pub columns: Option<Vec<i16>>,
    /// `prqual`, the row filter over the table's columns.
    pub qual: Option<StoredExpr>,
}

/// One `pg_publication_namespace` row: a schema named by `FOR TABLES IN SCHEMA`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationSchema {
    pub oid: Oid,
    pub publication: Oid,
    pub schema: Oid,
}

/// One `pg_subscription` row (CREATE SUBSCRIPTION).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    pub oid: Oid,
    pub name: String,
    pub database: Oid,
    pub owner: Oid,
    pub enabled: bool,
    pub binary: bool,
    /// `substream`: `f`, `t` or `p` (parallel).
    pub streaming: u8,
    pub two_phase: bool,
    pub disable_on_error: bool,
    pub password_required: bool,
    pub run_as_owner: bool,
    pub failover: bool,
    pub conninfo: String,
    pub slot_name: Option<String>,
    pub synchronous_commit: String,
    pub publications: Vec<String>,
    pub origin: String,
    pub skip_lsn: u64,
}

/// The `pg_db_role_setting` rows that neither a role nor a database holds: all roles in all
/// databases (`role` and `database` 0), and one role in one database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSetting {
    pub oid: Oid,
    pub role: Oid,
    pub database: Oid,
    pub config: Vec<String>,
    /// As `Role::superuser_config`.
    #[serde(default)]
    pub superuser_config: Vec<String>,
}

impl ExtObject {
    /// The object key OID (`fnoid` for aggregates).
    pub fn oid(&self) -> Oid {
        match self {
            ExtObject::Operator(o) => o.oid,
            ExtObject::Aggregate(a) => a.fnoid,
            ExtObject::OpFamily(f) => f.oid,
            ExtObject::OpClass(c) => c.oid,
            ExtObject::Cast(c) => c.oid,
            ExtObject::Conversion(c) => c.oid,
            ExtObject::Collation(c) => c.oid,
            ExtObject::Extension(e) => e.oid,
            ExtObject::TsConfig(c) => c.oid,
            ExtObject::EventTrigger(t) => t.oid,
            ExtObject::Publication(p) => p.oid,
            ExtObject::PublicationRel(p) => p.oid,
            ExtObject::PublicationSchema(p) => p.oid,
            ExtObject::Subscription(s) => s.oid,
            ExtObject::Statistic(s) => s.oid,
            ExtObject::TsDict(d) => d.oid,
            ExtObject::TsParser(p) => p.oid,
            ExtObject::TsTemplate(t) => t.oid,
            ExtObject::Language(l) => l.oid,
            ExtObject::Transform(t) => t.oid,
            ExtObject::AccessMethod(a) => a.oid,
            ExtObject::DefaultAcl(d) => d.oid,
            ExtObject::RoleSetting(s) => s.oid,
            ExtObject::BuiltinRoutineAcl(a) => a.oid,
            ExtObject::ForeignDataWrapper(w) => w.oid,
            ExtObject::ForeignServer(s) => s.oid,
            ExtObject::UserMapping(m) => m.oid,
            ExtObject::DroppedBuiltin(oid) => *oid,
            ExtObject::TypeAcl(a) => a.oid,
            ExtObject::BuiltinNamed(b) => b.oid,
            ExtObject::BuiltinRelationAcl(a) => a.oid,
            ExtObject::BuiltinSchemaAcl(a) => a.oid,
            ExtObject::BuiltinObjectAcl(a) => a.oid,
            ExtObject::DependEdits(e) => e.oid,
            ExtObject::BuiltinOperatorLink(l) => l.oid,
        }
    }
    /// The object that the value describes; `None` for entries that are not objects of their own.
    pub fn address(&self) -> Option<super::ObjectAddress> {
        use super::ObjClass;
        let class = match self {
            ExtObject::Operator(_) => ObjClass::Operator,
            // Keyed by the OID of its function.
            ExtObject::Aggregate(_) => ObjClass::Proc,
            // Keyed by the OID of the built-in routine whose ACL it replaces.
            ExtObject::BuiltinRoutineAcl(_) => ObjClass::Proc,
            ExtObject::BuiltinSchemaAcl(_) => ObjClass::Namespace,
            ExtObject::BuiltinObjectAcl(a) => a.class,
            ExtObject::TypeAcl(_) => ObjClass::Type,
            ExtObject::OpFamily(_) => ObjClass::OpFamily,
            ExtObject::BuiltinNamed(b) if b.family => ObjClass::OpFamily,
            ExtObject::BuiltinNamed(_) => ObjClass::OpClass,
            ExtObject::OpClass(_) => ObjClass::OpClass,
            ExtObject::Cast(_) => ObjClass::Cast,
            ExtObject::Conversion(_) => ObjClass::Conversion,
            ExtObject::Collation(_) => ObjClass::Collation,
            ExtObject::Extension(_) => ObjClass::Extension,
            ExtObject::TsConfig(_) => ObjClass::TsConfig,
            ExtObject::Statistic(_) => ObjClass::Statistic,
            ExtObject::TsDict(_) => ObjClass::TsDictionary,
            ExtObject::TsParser(_) => ObjClass::TsParser,
            ExtObject::TsTemplate(_) => ObjClass::TsTemplate,
            ExtObject::Language(_) => ObjClass::Language,
            ExtObject::Transform(_) => ObjClass::Transform,
            ExtObject::EventTrigger(_) => ObjClass::EventTrigger,
            ExtObject::Publication(_) => ObjClass::Publication,
            ExtObject::PublicationRel(_) => ObjClass::PublicationRel,
            ExtObject::PublicationSchema(_) => ObjClass::PublicationNamespace,
            ExtObject::Subscription(_) => ObjClass::Subscription,
            ExtObject::AccessMethod(_) => ObjClass::AccessMethod,
            ExtObject::ForeignDataWrapper(_) => ObjClass::ForeignDataWrapper,
            ExtObject::ForeignServer(_) => ObjClass::ForeignServer,
            ExtObject::UserMapping(_) => ObjClass::UserMapping,
            ExtObject::BuiltinRelationAcl(_) => ObjClass::Relation,
            ExtObject::DefaultAcl(_) | ExtObject::RoleSetting(_) | ExtObject::DroppedBuiltin(_) | ExtObject::DependEdits(_) | ExtObject::BuiltinOperatorLink(_) => return None,
        };
        Some(super::ObjectAddress::new(class, self.oid()))
    }
    /// Every OID embedded in the value that came from the OID counter (for `max_oid`).
    pub fn allocated_oids(&self) -> Vec<Oid> {
        match self {
            ExtObject::OpFamily(f) => {
                let mut v = vec![f.oid];
                v.extend(f.operators.iter().map(|o| o.oid));
                v.extend(f.procs.iter().map(|p| p.oid));
                v
            }
            other => vec![other.oid()],
        }
    }
}
