//! Relation kind flags and column metadata (`pg_attribute` / `pg_attrdef`) for `model::relation`.

use super::super::common::{Acl, StoredExpr};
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

pub(super) fn default_true() -> bool {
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
