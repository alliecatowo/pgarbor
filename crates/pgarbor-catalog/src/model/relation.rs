//! Relations (`pg_class` rows of kind table / partitioned table / view / materialized view /
//! composite type / foreign table) and their columns (`pg_attribute` + `pg_attrdef`).
//!
//! Indexes and sequences are also `pg_class` rows but have their own structs
//! (`model::index::Index`, `model::sequence::Sequence`); they share the relation NAME namespace
//! (relname + relnamespace unique across all of them, PG's pg_class_relname_nsp_index).
//!
//! Plain data, frozen (v1).
use super::common::{Acl, StoredExpr};
use super::index::{Index, IndexKey, IndexMethod};
use crate::builtin::PG_TOAST_NAMESPACE;
use pgarbor_common::Oid;
use pgarbor_types::TypeId;
use serde::{Deserialize, Serialize};

/// `relkind`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RelKind {
    /// 'r' ordinary table.
    Table,
    /// 'i' index (only used for `Index` objects / system indexes).
    Index,
    /// 'S' sequence (only used for `Sequence` objects).
    Sequence,
    /// 'v' view.
    View,
    /// 'm' materialized view.
    MatView,
    /// 'c' composite type (`CREATE TYPE c AS (...)`).
    CompositeType,
    /// 'f' foreign table.
    ForeignTable,
    /// 'p' partitioned table.
    PartitionedTable,
    /// 'I' partitioned index.
    PartitionedIndex,
    /// 't' TOAST table (never created by PGArbor; reserved).
    Toast,
}

impl RelKind {
    /// The pg_class.relkind character.
    pub fn as_char(self) -> u8 {
        match self {
            RelKind::Table => b'r',
            RelKind::Index => b'i',
            RelKind::Sequence => b'S',
            RelKind::View => b'v',
            RelKind::MatView => b'm',
            RelKind::CompositeType => b'c',
            RelKind::ForeignTable => b'f',
            RelKind::PartitionedTable => b'p',
            RelKind::PartitionedIndex => b'I',
            RelKind::Toast => b't',
        }
    }
    pub fn from_char(c: u8) -> Option<RelKind> {
        Some(match c {
            b'r' => RelKind::Table,
            b'i' => RelKind::Index,
            b'S' => RelKind::Sequence,
            b'v' => RelKind::View,
            b'm' => RelKind::MatView,
            b'c' => RelKind::CompositeType,
            b'f' => RelKind::ForeignTable,
            b'p' => RelKind::PartitionedTable,
            b'I' => RelKind::PartitionedIndex,
            b't' => RelKind::Toast,
            _ => return None,
        })
    }
    /// The word PG uses in object descriptions and most messages: `table`, `index`, `sequence`,
    /// `view`, `materialized view`, `composite type`, `foreign table`, `table` (partitioned),
    /// `index` (partitioned), `toast table`.
    pub fn description_word(self) -> &'static str {
        match self {
            RelKind::Table | RelKind::PartitionedTable => "table",
            RelKind::Index | RelKind::PartitionedIndex => "index",
            RelKind::Sequence => "sequence",
            RelKind::View => "view",
            RelKind::MatView => "materialized view",
            RelKind::CompositeType => "composite type",
            RelKind::ForeignTable => "foreign table",
            RelKind::Toast => "toast table",
        }
    }
    /// The object type word of a privilege error (PG `get_relkind_objtype`): a toast table is
    /// reported as `table`, everything else as `description_word` does.
    pub fn privilege_word(self) -> &'static str {
        match self {
            RelKind::Toast => "table",
            other => other.description_word(),
        }
    }
    /// Kinds that hold rows in relation data space (`[relid][rowid]`): table, matview.
    pub fn has_storage(self) -> bool {
        matches!(self, RelKind::Table | RelKind::MatView | RelKind::Sequence | RelKind::Index | RelKind::Toast)
    }
    /// Kinds that have a rowtype (pg_type composite) and an array type: table, view, matview,
    /// composite type, foreign table, partitioned table.
    pub fn has_rowtype(self) -> bool {
        matches!(
            self,
            RelKind::Table
                | RelKind::View
                | RelKind::MatView
                | RelKind::CompositeType
                | RelKind::ForeignTable
                | RelKind::PartitionedTable
        )
    }
    /// Kinds that get the six system columns (-1 ctid .. -6 tableoid) in pg_attribute:
    /// table, matview, sequence, toast, foreign table, partitioned table (not views, indexes,
    /// composite types). Verified against PG 18.6 for tables.
    pub fn has_system_columns(self) -> bool {
        matches!(
            self,
            RelKind::Table
                | RelKind::MatView
                | RelKind::Sequence
                | RelKind::Toast
                | RelKind::ForeignTable
                | RelKind::PartitionedTable
        )
    }
}

/// `relpersistence`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Persistence {
    /// 'p'
    #[default]
    Permanent,
    /// 'u' (UNLOGGED: accepted and stored; PGArbor treats it like permanent).
    Unlogged,
    /// 't' (TEMP: session-local schema `pg_temp_N`; later work).
    Temp,
}

impl Persistence {
    pub fn as_char(self) -> u8 {
        match self {
            Persistence::Permanent => b'p',
            Persistence::Unlogged => b'u',
            Persistence::Temp => b't',
        }
    }
}

/// `relreplident`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplicaIdentity {
    /// 'd' (the default for tables; views/indexes/sequences show 'n').
    #[default]
    Default,
    /// 'n'
    Nothing,
    /// 'f'
    Full,
    /// 'i' (index named by `Index::is_replident`).
    Index,
}

impl ReplicaIdentity {
    pub fn as_char(self) -> u8 {
        match self {
            ReplicaIdentity::Default => b'd',
            ReplicaIdentity::Nothing => b'n',
            ReplicaIdentity::Full => b'f',
            ReplicaIdentity::Index => b'i',
        }
    }
}

/// `attidentity`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IdentityKind {
    /// 'a' GENERATED ALWAYS AS IDENTITY
    Always,
    /// 'd' GENERATED BY DEFAULT AS IDENTITY
    ByDefault,
}

impl IdentityKind {
    pub fn as_char(self) -> u8 {
        match self {
            IdentityKind::Always => b'a',
            IdentityKind::ByDefault => b'd',
        }
    }
}

/// An identity column's sequence link (PG: internal pg_depend from the sequence to the column).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub kind: IdentityKind,
    /// The identity sequence (named `<table>_<column>_seq` like serial; OWNED BY the column).
    pub sequence: Oid,
}

/// `attgenerated`. PG 18: `GENERATED ALWAYS AS (expr)` without a keyword is VIRTUAL
/// (attgenerated 'v'); `... STORED` is 's'. The expression is stored in the column's
/// `default` slot (pg_attrdef row, `atthasdef = true`), exactly like PG.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GeneratedKind {
    Stored,
    Virtual,
}

impl GeneratedKind {
    pub fn as_char(self) -> u8 {
        match self {
            GeneratedKind::Stored => b's',
            GeneratedKind::Virtual => b'v',
        }
    }
}

/// A column default (or generation expression): one `pg_attrdef` row.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDefault {
    /// pg_attrdef OID (allocated from the branch OID counter).
    pub oid: Oid,
    /// `pg_get_expr(adbin, adrelid)` text, e.g. `nextval('t_id_seq'::regclass)`, `'x'::text`, `(a * 2)`.
    pub expr: StoredExpr,
}

/// The name in `attoptions` that is reserved for the attribute version (PG `ATTRIBUTE_VERSION_ATTOPTION`).
pub const ATTRIBUTE_VERSION_OPTION: &str = "pg_attver";

/// One column (`pg_attribute` row with attnum > 0).
///
/// Invariants:
/// - `Relation.columns[i].attnum == i + 1` always; attnums are never reused or renumbered.
/// - A dropped column keeps its slot with `dropped = true`, `name = "........pg.dropped.N........"`
///   (N = attnum, exactly 8 dots each side, as PG), `type_id.oid = 0`, `not_null = false`,
///   `default = None`; it is invisible to name lookup and `SELECT *`, but its slot stays so stored
///   row tuples (positional) keep decoding.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub attnum: i16,
    pub name: String,
    /// Declared type + typmod (`atttypid`, `atttypmod`).
    pub type_id: TypeId,
    /// `attnotnull`. PG 18 also records every NOT NULL as a `pg_constraint` row of kind 'n'
    /// (`<table>_<col>_not_null`); this flag mirrors "some valid NOT NULL constraint exists".
    pub not_null: bool,
    /// Default value or generation expression (`atthasdef` = `default.is_some()`).
    #[serde(default)]
    pub default: Option<ColumnDefault>,
    #[serde(default)]
    pub identity: Option<Identity>,
    #[serde(default)]
    pub generated: Option<GeneratedKind>,
    /// `attcollation`: 100 (default) for collatable types unless COLLATE given, 950 for `name`
    /// columns, 0 for non-collatable types. Equal to the type's `typcollation` by default.
    pub collation: Oid,
    /// `attndims` (declared array dimensions: `int[]` → 1, `int[][]` → 2; informational only).
    #[serde(default)]
    pub ndims: i32,
    #[serde(default)]
    pub dropped: bool,
    /// `atthasmissing`/`attmissingval`: value for rows stored before `ADD COLUMN ... DEFAULT <const>`,
    /// as the type's text output (`io::output`) of the evaluated default, None = NULL. Readers of
    /// a stored tuple with fewer columns than `attnum` use this value (else NULL).
    #[serde(default)]
    pub missing_value: Option<String>,
    /// `attislocal` (false only for inherited columns; later).
    #[serde(default = "default_true")]
    pub is_local: bool,
    /// `attinhcount`.
    #[serde(default)]
    pub inh_count: i16,
    /// Column privileges (`attacl`).
    #[serde(default)]
    pub acl: Option<Acl>,
    /// `attoptions` (`ALTER COLUMN SET (n_distinct = ...)`), `name=value` strings.
    #[serde(default)]
    pub options: Vec<String>,
    /// `attstattarget` (None = default -1 / NULL in PG 18).
    #[serde(default)]
    pub stat_target: Option<i16>,
    /// `attstorage` override (`ALTER COLUMN SET STORAGE`), None = the type's `typstorage`.
    #[serde(default)]
    pub storage: Option<u8>,
    /// `attcompression` (b'p' pglz / b'l' lz4), None = '\0'.
    #[serde(default)]
    pub compression: Option<u8>,
    /// What a dropped column keeps of its type: `attlen`, `attbyval`, `attalign`, `attstorage`.
    #[serde(default)]
    pub dropped_layout: Option<(i16, bool, u8, u8)>,
    /// The attribute version (PG `pg_attver` in `attoptions`): when the type of this attribute, or of one
    /// before it, last changed. 0 for attributes older than attribute versions.
    #[serde(default)]
    pub version: u64,
}

fn default_true() -> bool {
    true
}

impl Column {
    /// A plain nullable column with the type's default collation (`collation` must be supplied by
    /// the caller from `TypeInfo::collation`).
    pub fn new(attnum: i16, name: impl Into<String>, type_id: TypeId, collation: Oid) -> Column {
        Column {
            attnum,
            name: name.into(),
            type_id,
            not_null: false,
            default: None,
            identity: None,
            generated: None,
            collation,
            ndims: 0,
            dropped: false,
            missing_value: None,
            is_local: true,
            inh_count: 0,
            acl: None,
            options: Vec::new(),
            stat_target: None,
            storage: None,
            compression: None,
            dropped_layout: None,
            version: 0,
        }
    }
    /// PG's name for a dropped column: `........pg.dropped.<attnum>........`.
    pub fn dropped_name(attnum: i16) -> String {
        format!("........pg.dropped.{attnum}........")
    }
    /// Visible to name lookup / `*` expansion.
    pub fn is_visible(&self) -> bool {
        !self.dropped
    }
    pub fn has_default(&self) -> bool {
        self.default.is_some()
    }
}

/// View metadata (`relkind` 'v' / 'm').
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDef {
    /// The defining query in `pg_get_viewdef(oid)` format (leading space, 4-space indented clauses,
    /// trailing `;`), with `depends_on` listing every referenced relation/column/function/type.
    /// For views, column-level dependencies are recorded on the `_RETURN` rule in PG; PGArbor records
    /// them on the view (`describe` still prints `view v depends on column b of table t`).
    pub query: StoredExpr,
    /// `WITH [CASCADED|LOCAL] CHECK OPTION`: None, Some("local"), Some("cascaded").
    #[serde(default)]
    pub check_option: Option<String>,
    /// Materialized view populated flag (`relispopulated`; `WITH NO DATA` → false). Views: true.
    #[serde(default = "default_true")]
    pub populated: bool,
}

/// Partition key (`pg_partitioned_table`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionKey {
    /// b'h' hash, b'l' list, b'r' range.
    pub strategy: u8,
    /// Key column attnums (0 for an expression, consumed in order from `exprs`).
    pub columns: Vec<i16>,
    pub exprs: Vec<StoredExpr>,
    /// Result types of `exprs`, parallel to it (amendment pgarbor-catalog-policies-rules).
    #[serde(default)]
    pub expr_types: Vec<TypeId>,
    /// Collations of `exprs`, parallel to it; empty means those in `collations`, else the default
    /// collation of each type (amendment pgarbor-catalog-partition-key-classes).
    #[serde(default)]
    pub expr_collations: Vec<Oid>,
    /// `COLLATE` written on each key item, parallel to `columns`; 0 or missing when there is none.
    #[serde(default)]
    pub collations: Vec<Oid>,
    /// Operator class written on each key item, parallel to `columns`; 0 or missing means the default
    /// class of its type.
    #[serde(default)]
    pub opclasses: Vec<Oid>,
    /// Rows are placed in the order of the key's collations (amendment `catalog-partition-collation-order`).
    /// False in keys of older builds, which compared all text in byte order.
    #[serde(default)]
    pub placed_by_collation: bool,
}

/// OIDs of the TOAST table of a relation and of its index. Long values are stored with their row, so these
/// relations exist in the catalogs only: `snapshot::build` derives them from their owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToastTable {
    pub table: Oid,
    pub index: Oid,
    /// `relfilenode` of the table after a VACUUM FULL that rewrote only the TOAST table, otherwise 0: its OID.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub table_filenode: Oid,
    /// `relfilenode` of the index after a rebuild, otherwise 0: its OID.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub index_filenode: Oid,
    /// Names given by `ALTER ... RENAME`; otherwise they follow the OID of the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_name: Option<String>,
    /// Table-level ACL granted directly on the TOAST table (`pg_class.relacl`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Acl>,
    /// Column-level ACLs granted on the TOAST table (`pg_attribute.attacl`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_acls: Vec<(i16, Acl)>,
}

fn is_zero(oid: &Oid) -> bool {
    *oid == 0
}

/// Prefix of the storage parameters of a table that belong to its TOAST table.
pub const TOAST_OPTION: &str = "toast.";

impl Relation {
    /// The version of the last attribute, the highest one (PG `TupleDescGetVersion`).
    pub fn last_version(&self) -> u64 {
        self.columns.last().map_or(0, |c| c.version)
    }
    /// The TOAST table and its index as catalog objects (PG `create_toast_table`).
    pub fn toast_objects(&self) -> Option<(Relation, Index)> {
        const OID: Oid = 26;
        const INT4: Oid = 23;
        const BYTEA: Oid = 17;
        const OID_OPS: Oid = 1981;
        const INT4_OPS: Oid = 1978;
        let toast = self.toast.as_ref()?;
        // Those of temporary tables are in the session's own TOAST schema.
        let namespace = match self.persistence {
            Persistence::Temp => crate::temp_schema::toast_namespace_of_temp(self.namespace),
            _ => PG_TOAST_NAMESPACE,
        };
        let column = |attnum, name: &str, ty| Column {
            storage: Some(b'p'),
            ..Column::new(attnum, name, TypeId::of(ty), 0)
        };
        let mut columns = vec![column(1, "chunk_id", OID), column(2, "chunk_seq", INT4), column(3, "chunk_data", BYTEA)];
        let mut system_acls = Vec::new();
        for (attnum, acl) in &toast.column_acls {
            if *attnum < 0 {
                system_acls.push((*attnum, acl.clone()));
            } else if let Some(col) = columns.iter_mut().find(|c| c.attnum == *attnum) {
                col.acl = Some(acl.clone());
            }
        }
        let key = |c: &Column, opclass| IndexKey {
            column: Some(c.attnum),
            expr: None,
            name: c.name.clone(),
            type_id: c.type_id,
            collation: 0,
            expr_collation: 0,
            entry_collation: 0,
            opclass,
            descending: false,
            nulls_first: false,
            stat_target: None,
            opclass_options: Vec::new(),
        };
        let index = Index { checked_with: 0, filenode: toast.index_filenode,
            oid: toast.index,
            name: toast.index_name.clone().unwrap_or_else(|| format!("pg_toast_{}_index", self.oid)),
            namespace,
            table: toast.table,
            owner: self.owner,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: vec![key(&columns[0], OID_OPS), key(&columns[1], INT4_OPS)],
            n_key_columns: 2,
            unique: true,
            nulls_not_distinct: false,
            primary: true,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: Default::default(),
            replident: false,
            predicate: None,
            constraint: None,
            options: Vec::new(),
            persistence: self.persistence,
            parent: 0,
            tablespace: self.tablespace,
            citext_by_ctype: true,
            keys_by_opclass: true,
        };
        let table = Relation { filenode: toast.table_filenode,
            oid: toast.table,
            name: toast.name.clone().unwrap_or_else(|| format!("pg_toast_{}", self.oid)),
            namespace,
            kind: RelKind::Toast,
            owner: self.owner,
            persistence: self.persistence,
            on_commit: Default::default(),
            columns,
            rowtype: 0,
            array_type: 0,
            array_type_name: None,
            options: self.options.iter().filter_map(|o| o.strip_prefix(TOAST_OPTION)).map(str::to_string).collect(),
            acl: toast.acl.clone(),
            replica_identity: ReplicaIdentity::Nothing,
            row_security: false,
            force_row_security: false,
            view: None,
            partition_key: None,
            partition_of: None,
            detach_pending: false,
            had_subclass: false,
            had_index: false,
            had_trigger: false,
            inherits: Vec::new(),
            of_type: None,
            access_method: self.access_method,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            toast: None,
            tablespace: self.tablespace,
            system_acls,
        };
        Some((table, index))
    }
}

/// A relation: table, partitioned table, view, materialized view, composite type, foreign table.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Relation {
    pub oid: Oid,
    /// Max 63 bytes.
    pub name: String,
    pub namespace: Oid,
    pub kind: RelKind,
    pub owner: Oid,
    #[serde(default)]
    pub persistence: Persistence,
    /// `ON COMMIT` action of a temporary table (PG keeps it in backend memory; storing it here
    /// makes it follow transaction and savepoint rollback).
    #[serde(default)]
    pub on_commit: crate::ddl::spec::OnCommitAction,
    /// Columns in attnum order (see `Column` invariants). `relnatts` = `columns.len()` (dropped included).
    pub columns: Vec<Column>,
    /// `relfilenode` of storage a rewrite has replaced (REINDEX, CLUSTER, VACUUM FULL); 0 while the
    /// first one, which is the OID, remains.
    #[serde(default, skip_serializing_if = "crate::model::no_filenode")]
    pub filenode: Oid,
    /// `reltype`: the composite rowtype's pg_type OID (kinds with `has_rowtype()`), else 0.
    pub rowtype: Oid,
    /// The rowtype's array type OID (`_<name>`), else 0.
    pub array_type: Oid,
    /// The array type's typname when it is NOT the canonical `naming::array_type_name(name)`
    /// (PG `makeArrayTypeName` prepends extra `_` on collision). None = canonical. Renaming the
    /// relation renames the array type to the new canonical name (and resets this to None).
    #[serde(default)]
    pub array_type_name: Option<String>,
    /// `reloptions` (`WITH (fillfactor=70)`), `name=value` strings in given order.
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub acl: Option<Acl>,
    #[serde(default)]
    pub replica_identity: ReplicaIdentity,
    /// `relrowsecurity` / `relforcerowsecurity` (later).
    #[serde(default)]
    pub row_security: bool,
    #[serde(default)]
    pub force_row_security: bool,
    /// Present for views and materialized views.
    #[serde(default)]
    pub view: Option<ViewDef>,
    /// Present for partitioned tables (later).
    #[serde(default)]
    pub partition_key: Option<PartitionKey>,
    /// `relispartition` + bound text (`FOR VALUES ...`) for partitions (later).
    #[serde(default)]
    pub partition_of: Option<(Oid, String)>,
    /// `pg_inherits.inhdetachpending`: the first transaction of `DETACH PARTITION ... CONCURRENTLY` has
    /// committed. Queries on the partitioned table leave the partition out, but its bound still holds
    /// until the detach is completed (amendment pgarbor-catalog-detach-pending).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detach_pending: bool,
    /// Parents in `pg_inherits` order (later).
    #[serde(default)]
    pub inherits: Vec<Oid>,
    /// `reloftype`: the composite type of a typed table (`CREATE TABLE ... OF type`), amendment
    /// pgarbor-catalog-10-like-and-typed-tables.
    #[serde(default)]
    pub of_type: Option<Oid>,
    /// `relam` of a user-defined table access method; 0 = the built-in `heap`.
    #[serde(default)]
    pub access_method: Oid,
    /// Row-level security policies (`pg_policy` rows), in creation order (amendment pgarbor-catalog-policies-rules).
    #[serde(default)]
    pub policies: Vec<Policy>,
    /// User rewrite rules (`pg_rewrite` rows other than a view's `_RETURN`), in creation order
    /// (amendment pgarbor-catalog-policies-rules).
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// `pg_foreign_table` row and column options of a foreign table (amendment pgarbor-catalog-foreign-data).
    #[serde(default)]
    pub foreign: Option<ForeignTable>,
    /// Tables and materialized views with a column that may be stored out of line.
    #[serde(default)]
    pub toast: Option<ToastTable>,
    /// Lost its last child or index: PG leaves `relhassubclass` / `relhasindex` set until ANALYZE
    /// (amendment pgarbor-catalog-sticky-relation-flags).
    #[serde(default)]
    pub had_subclass: bool,
    #[serde(default)]
    pub had_index: bool,
    /// `reltablespace`, of its TOAST table too; 0 = the default tablespace of the database.
    #[serde(default, skip_serializing_if = "no_tablespace")]
    pub tablespace: Oid,
    /// ACLs of system columns (`pg_attribute.attacl` of their rows), by attribute number.
    #[serde(default)]
    pub system_acls: Vec<(i16, Acl)>,
    /// Likewise `relhastriggers`, after the last trigger or foreign key went.
    #[serde(default)]
    pub had_trigger: bool,
}

pub(crate) fn no_tablespace(oid: &Oid) -> bool {
    *oid == 0
}
/// The system columns of a relation with rows of its own, in the order of their attribute numbers.
pub const SYSTEM_COLUMNS: [(i16, &str); 6] = [(-6, "tableoid"), (-5, "cmax"), (-4, "xmax"), (-3, "cmin"), (-2, "xmin"), (-1, "ctid")];

/// What a foreign table has beyond a table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForeignTable {
    pub server: Oid,
    pub options: super::ext::GenericOptions,
    /// `attfdwoptions` by column number; columns without options are left out.
    pub columns: std::collections::BTreeMap<i16, super::ext::GenericOptions>,
}

/// A row-level security policy (`pg_policy`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub oid: Oid,
    /// `polname` (unique per table).
    pub name: String,
    /// `polcmd`: b'*' ALL, b'r' SELECT, b'a' INSERT, b'w' UPDATE, b'd' DELETE.
    pub cmd: u8,
    /// `polpermissive`.
    pub permissive: bool,
    /// `polroles`; `0` = PUBLIC.
    pub roles: Vec<Oid>,
    /// `polqual` (USING), canonical text over the table's columns.
    #[serde(default)]
    pub using: Option<StoredExpr>,
    /// `polwithcheck` (WITH CHECK).
    #[serde(default)]
    pub with_check: Option<StoredExpr>,
}

/// A user rewrite rule (`pg_rewrite`, `CREATE RULE`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub oid: Oid,
    pub name: String,
    /// `ev_type`: b'1' SELECT, b'2' UPDATE, b'3' INSERT, b'4' DELETE.
    pub event: u8,
    /// `is_instead`.
    pub instead: bool,
    /// `ev_enabled`: b'O' (origin, default), b'D' disabled, b'R' replica, b'A' always.
    #[serde(default = "default_rule_enabled")]
    pub enabled: u8,
    /// `WHERE` condition text as written in the canonical rule definition (over `old`/`new`).
    #[serde(default)]
    pub qual: Option<String>,
    /// The actions as canonical statement texts (empty = `NOTHING`).
    #[serde(default)]
    pub actions: Vec<String>,
    /// The condition deparsed with every name schema-qualified: what the rewriter binds, so the rule keeps
    /// its meaning under any search_path.
    #[serde(default)]
    pub exec_qual: Option<String>,
    /// The actions, qualified like `exec_qual`.
    #[serde(default)]
    pub exec_actions: Vec<String>,
    /// Objects the rule's condition and actions reference (relations, columns, functions, types).
    #[serde(default)]
    pub depends_on: Vec<super::common::ObjectAddress>,
}

fn default_rule_enabled() -> u8 {
    b'O'
}

impl Relation {
    /// Column by attnum (1-based), dropped columns included.
    pub fn column(&self, attnum: i16) -> Option<&Column> {
        if attnum < 1 {
            return None;
        }
        self.columns.get(attnum as usize - 1)
    }
    /// Attribute number of the system column `name`, when the relation has rows of its own.
    pub fn system_column(&self, name: &str) -> Option<i16> {
        let (attnum, _) = SYSTEM_COLUMNS.iter().find(|(_, n)| *n == name && self.kind.has_system_columns())?;
        Some(*attnum)
    }
    /// Name and ACL of the visible column `attnum`, system columns included.
    pub fn column_acl(&self, attnum: i16) -> Option<(&str, Option<&Acl>)> {
        if attnum > 0 {
            return self.column(attnum).filter(|c| !c.dropped).map(|c| (c.name.as_str(), c.acl.as_ref()));
        }
        let (_, name) = SYSTEM_COLUMNS.iter().find(|(n, _)| *n == attnum && self.kind.has_system_columns())?;
        Some((name, self.system_acls.iter().find(|(n, _)| *n == attnum).map(|(_, acl)| acl)))
    }
    /// Store the ACL of a column, system columns included.
    pub fn set_column_acl(&mut self, attnum: i16, acl: Option<Acl>) {
        if attnum < 0 {
            self.system_acls.retain(|(n, _)| *n != attnum);
            self.system_acls.extend(acl.map(|acl| (attnum, acl)));
        } else if let Some(c) = self.columns.iter_mut().find(|c| c.attnum == attnum) {
            c.acl = acl;
        }
    }
    /// Every column with an ACL of its own, system columns included.
    pub fn column_acls(&self) -> impl Iterator<Item = (i16, &Acl)> {
        let user = self.columns.iter().filter(|c| !c.dropped).filter_map(|c| c.acl.as_ref().map(|acl| (c.attnum, acl)));
        self.system_acls.iter().map(|(n, acl)| (*n, acl)).chain(user)
    }
    /// Visible column by exact (already case-folded) name.
    pub fn column_by_name(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| !c.dropped && c.name == name)
    }
    /// Visible columns in attnum order.
    pub fn visible_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|c| !c.dropped)
    }
    /// Next attnum for ADD COLUMN.
    pub fn next_attnum(&self) -> i16 {
        self.columns.len() as i16 + 1
    }
    /// Built-in (virtual) system relation (`oid < FIRST_NORMAL_OID`): no row storage; rows come
    /// from `crate::vrel`.
    pub fn is_virtual(&self) -> bool {
        self.oid < pgarbor_common::FIRST_NORMAL_OID
    }
    pub fn is_view(&self) -> bool {
        matches!(self.kind, RelKind::View)
    }
}

#[cfg(test)]
mod tests {
    use super::RelKind;

    /// PG `get_relkind_objtype`: a permission error names a TOAST table `table`, while object
    /// descriptions keep `toast table` (`REINDEX TABLE pg_toast.pg_toast_1262` by a role without rights).
    #[test]
    fn privilege_word_names_toast_as_table() {
        assert_eq!(RelKind::Toast.privilege_word(), "table");
        assert_eq!(RelKind::Toast.description_word(), "toast table");
        assert_eq!(RelKind::Index.privilege_word(), "index");
        assert_eq!(RelKind::MatView.privilege_word(), "materialized view");
    }
}
