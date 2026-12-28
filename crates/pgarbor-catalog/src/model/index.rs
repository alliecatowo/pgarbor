//! Indexes (`pg_class` relkind 'i' + `pg_index`).
//!
//! Plain data, frozen (v1). Index DATA lives under the index OID as relation space
//! (`[index relid][memcomparable key][rowid if non-unique]`, ARCHITECTURE §4); maintaining it is
//! pgarbor-exec's job. The catalog only describes the index.
use pgarbor_types::keycodec::keys_split_ties;
use pgarbor_types::text::locale::Ctype;
use pgarbor_types::TypeEnv;
use super::common::StoredExpr;
use crate::CatalogEnv;
use super::relation::Persistence;
use pgarbor_common::Oid;
use pgarbor_types::TypeId;
use serde::{Deserialize, Serialize};

/// Index access method (`pg_am` OIDs). Core built-in variants remain minimal because exhaustive
/// matches exist outside the vector lane (e.g. `pgarbor-plan/src/scan_cost.rs:406`,
/// `pgarbor-plan/src/bitmap.rs:145`, `pgarbor-exec/src/index_method/mod.rs:87`, and
/// `pgarbor-exec/src/analyze/sizes.rs:180`). Extension access methods (`hnsw`, `ivfflat`) carry
/// their `pg_am` OID in [`Index::user_am`] and are distinguished via [`crate::index_am::vector_am_of`].
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexMethod {
    #[default]
    Btree,
    Hash,
    Gist,
    Gin,
    Brin,
    SpGist,
}

impl IndexMethod {
    /// pg_am OID: btree 403, hash 405, gist 783, gin 2742, brin 3580, spgist 4000.
    pub fn am_oid(self) -> Oid {
        match self {
            IndexMethod::Btree => 403,
            IndexMethod::Hash => 405,
            IndexMethod::Gist => 783,
            IndexMethod::Gin => 2742,
            IndexMethod::Brin => 3580,
            IndexMethod::SpGist => 4000,
        }
    }
    /// `amname` (also the `USING <name>` spelling in `pg_get_indexdef`).
    pub fn name(self) -> &'static str {
        match self {
            IndexMethod::Btree => "btree",
            IndexMethod::Hash => "hash",
            IndexMethod::Gist => "gist",
            IndexMethod::Gin => "gin",
            IndexMethod::Brin => "brin",
            IndexMethod::SpGist => "spgist",
        }
    }
    /// Parse a `USING` name (case-insensitive already folded). Unknown → None (caller raises 42704
    /// `access method "foo" does not exist`).
    pub fn from_name(name: &str) -> Option<IndexMethod> {
        Some(match name {
            "btree" => IndexMethod::Btree,
            "hash" => IndexMethod::Hash,
            "gist" => IndexMethod::Gist,
            "gin" => IndexMethod::Gin,
            "brin" => IndexMethod::Brin,
            "spgist" => IndexMethod::SpGist,
            _ => return None,
        })
    }
}

/// One index column (key column or INCLUDE column).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexKey {
    /// Table column attnum, or None for an expression key (`indkey` entry 0).
    pub column: Option<i16>,
    /// Expression for expression keys (`pg_get_indexdef` column text, e.g. `lower(b)`,
    /// `(a + 1)`), with its dependencies. None for plain column keys.
    #[serde(default)]
    pub expr: Option<StoredExpr>,
    /// Name of this index attribute in pg_attribute: the column name for column keys, else
    /// PG's `ChooseIndexColumnNames` result: the function name for a function call (`lower`),
    /// `expr`, `expr1`, `expr2`, ... otherwise (see `crate::naming`).
    pub name: String,
    /// Key type (the column's / expression's type; typmod -1 for expressions).
    pub type_id: TypeId,
    /// `indcollation` entry (0 for non-collatable).
    pub collation: Oid,
    /// The collation the expression of an expression key derives (PG `exprCollation`),
    /// `INDETERMINATE_COLLATION` when implicit collations conflict in it. 0 for column keys, for types that
    /// are not collatable, and in catalogs that did not record it, where the type's collation stands for it.
    #[serde(default)]
    pub expr_collation: Oid,
    /// `indclass` entry: operator class OID (default btree opclass of the type, e.g. int4_ops 1978).
    pub opclass: Oid,
    /// Operator class options of the key (`indclass` options, as `pg_attribute.attoptions` of the index
    /// column); empty for none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opclass_options: Vec<(String, String)>,
    /// DESC.
    #[serde(default)]
    pub descending: bool,
    /// NULLS FIRST (default: true iff DESC, as PG).
    #[serde(default)]
    pub nulls_first: bool,
    /// `attstattarget` of an expression key (None = default).
    #[serde(default)]
    pub stat_target: Option<i16>,
    /// The ICU collation that orders the text in the entries (`ddl::index::entry_collation`). 0 = code point
    /// order, which also holds for the entries of indexes made before this field, whatever their `collation`.
    #[serde(default)]
    pub entry_collation: Oid,
}

impl IndexKey {
    /// The operator class parameters as `name=value` texts.
    pub fn option_texts(&self) -> Vec<String> {
        self.opclass_options.iter().map(|(name, value)| format!("{name}={value}")).collect()
    }

    /// `indoption` bits for this key: 1 = DESC, 2 = NULLS FIRST (PG `INDOPTION_*`).
    pub fn indoption(&self) -> i16 {
        (self.descending as i16) | ((self.nulls_first as i16) << 1)
    }
}

/// An index.
///
/// Invariants: `keys.len() >= n_key_columns >= 1` (INCLUDE columns follow the key columns);
/// `primary ⇒ unique`; a `primary`/`unique`-constraint index has `constraint = Some(oid)` and an
/// INTERNAL dependency on that constraint (dropping the index alone is refused, 2BP01
/// `cannot drop index t_pkey because constraint t_pkey on table t requires it` + HINT
/// `You can drop constraint t_pkey on table t instead.`).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub oid: Oid,
    pub name: String,
    /// Always the table's namespace.
    pub namespace: Oid,
    /// `indrelid`.
    pub table: Oid,
    /// Owner (always equals the table owner).
    pub owner: Oid,
    /// What the index does: for a user access method, the method its handler implements.
    pub method: IndexMethod,
    /// `pg_am` OID of the user access method (`CREATE ACCESS METHOD`) named by USING, else 0.
    #[serde(default)]
    pub user_am: Oid,
    pub keys: Vec<IndexKey>,
    /// `indnkeyatts`.
    pub n_key_columns: u16,
    pub unique: bool,
    /// `indnullsnotdistinct` (UNIQUE NULLS NOT DISTINCT).
    #[serde(default)]
    pub nulls_not_distinct: bool,
    pub primary: bool,
    /// `indisexclusion`.
    #[serde(default)]
    pub exclusion: bool,
    /// `indimmediate`: uniqueness checked immediately (false for DEFERRABLE constraints).
    #[serde(default = "default_true")]
    pub immediate: bool,
    #[serde(default)]
    pub clustered: bool,
    /// `indisvalid`: queries may use it.
    #[serde(default = "default_true")]
    pub valid: bool,
    /// What writers do with it while it is not valid.
    #[serde(default, skip_serializing_if = "IndexState::is_unready")]
    pub state: IndexState,
    #[serde(default)]
    pub replident: bool,
    /// Partial index predicate (`WHERE ...` text as `pg_get_expr(indpred)` prints it, e.g. `(a > 0)`).
    #[serde(default)]
    pub predicate: Option<StoredExpr>,
    /// The PRIMARY KEY / UNIQUE / EXCLUDE constraint that owns this index.
    #[serde(default)]
    pub constraint: Option<Oid>,
    /// `reloptions` of the index (`WITH (fillfactor=..)`).
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub persistence: Persistence,
    /// The index of the partitioned table this one is a partition of (`pg_inherits`); 0 none.
    #[serde(default)]
    pub parent: Oid,
    /// `reltablespace`; 0 = the default tablespace of the database.
    #[serde(default, skip_serializing_if = "super::relation::no_tablespace")]
    pub tablespace: Oid,
    /// `relfilenode` of storage a rewrite has replaced (REINDEX, CLUSTER, VACUUM FULL); 0 while the
    /// first one, which is the OID, remains.
    #[serde(default, skip_serializing_if = "crate::model::no_filenode")]
    pub filenode: Oid,
    /// The entries of citext keys are folded as the database's LC_CTYPE folds (amendment
    /// `catalog-citext-key-fold`). False in indexes of older builds, which folded as `C.UTF-8` does.
    #[serde(default)]
    pub citext_by_ctype: bool,
    /// For a copy made by REINDEX CONCURRENTLY, and for the index such a copy has replaced: the index
    /// whose deferred constraint rechecks this one follows (amendment `catalog-index-checked-with`). 0 in
    /// any other index, and in all indexes of older builds.
    #[serde(default, skip_serializing_if = "super::relation::no_tablespace")]
    pub checked_with: Oid,
    /// Text keys are encoded as the operator class compares them: `bpchar_ops` ignores trailing spaces
    /// also over a text column (amendment `catalog-opclass-key-encoding`). False in indexes of older
    /// builds, which encoded by the type of the column.
    #[serde(default)]
    pub keys_by_opclass: bool,
}

/// The stages of an index that queries cannot use: a concurrent build or removal is at work on it, or
/// stopped there. It means nothing for a valid index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexState {
    /// Writers leave it alone.
    #[default]
    Unready,
    /// Writers keep it up to date (`indisready`).
    Ready,
    /// It waits for its removal (not `indislive`).
    Dead,
}

impl IndexState {
    fn is_unready(&self) -> bool {
        *self == IndexState::Unready
    }
}

fn default_true() -> bool {
    true
}

impl Index {
    /// Whether the entries are folded differently than a search of this database folds its value: built by
    /// an older PGArbor, over citext, in a database whose LC_CTYPE is not that of `C.UTF-8`. Such an index
    /// must be rebuilt before it is read or written.
    pub fn stale_citext_fold(&self, env: &dyn TypeEnv) -> bool {
        !self.citext_by_ctype
            && env.database_text().ctype != Ctype::Unicode
            && self.key_columns().iter().any(|k| keys_split_ties(env, k.type_id.oid))
    }

    /// Whether the keys were written by an older PGArbor in an encoding this one does not search by. Such
    /// an index is not read, and not written until it is rebuilt. Says what the stale keys are.
    pub fn stale_keys(&self, env: &CatalogEnv) -> Option<&'static str> {
        if self.stale_citext_fold(env) {
            return Some("citext");
        }
        self.stale_opclass_keys(env).then_some("bpchar or text")
    }

    /// Whether a text column is keyed by the other comparison of `bpchar` and `text` than the one its
    /// operator class asks for. An open for writing rebuilds such an index by itself.
    pub fn stale_opclass_keys(&self, env: &CatalogEnv) -> bool {
        !self.keys_by_opclass
            // The index of a partitioned table has no entries of its own.
            && env.snapshot().relation(self.table).is_none_or(|t| t.partition_key.is_none())
            && self.key_columns().iter().any(|k| crate::index_am::key_encoding_type(env, k.type_id, k.opclass) != k.type_id)
    }

    /// `pg_class.relam`.
    pub fn am_oid(&self) -> Oid {
        if self.user_am != 0 { self.user_am } else { self.method.am_oid() }
    }
    /// `indisready`: writers keep it up to date.
    pub fn is_ready(&self) -> bool {
        self.valid || self.state == IndexState::Ready
    }
    /// `indislive`.
    pub fn is_live(&self) -> bool {
        self.valid || self.state != IndexState::Dead
    }
    /// Key columns (excluding INCLUDE columns).
    pub fn key_columns(&self) -> &[IndexKey] {
        &self.keys[..(self.n_key_columns as usize).min(self.keys.len())]
    }
    /// INCLUDE columns.
    pub fn include_columns(&self) -> &[IndexKey] {
        &self.keys[(self.n_key_columns as usize).min(self.keys.len())..]
    }
    /// `indkey` int2vector: attnums, 0 for expressions.
    pub fn indkey(&self) -> Vec<i16> {
        self.keys.iter().map(|k| k.column.unwrap_or(0)).collect()
    }
    /// Table columns referenced as plain keys (expressions' column deps are in their StoredExpr).
    pub fn referenced_columns(&self) -> Vec<i16> {
        self.keys.iter().filter_map(|k| k.column).collect()
    }
}
