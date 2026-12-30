//! Input specifications for DDL (`CatalogTxn` operations). The BINDER (pgarbor-sql) turns parse
//! trees into these structs: it resolves every name to an OID, evaluates nothing, and deparses
//! every expression into a [`StoredExpr`] (canonical text + dependency list). The catalog never
//! parses SQL. Plain data, fully implemented, frozen (v1).
//!
//! ## Conventions shared by all specs
//! - **Self placeholder** [`SELF_REL`] (`0`): inside a spec for a relation that does not exist yet
//!   (CREATE TABLE / CREATE VIEW), `ObjectAddress::column(SELF_REL, attnum)` /
//!   `ObjectAddress::relation(SELF_REL)` in a `StoredExpr::depends_on` (and `ForeignKey` targets)
//!   mean "the relation being created". The catalog rewrites them to the allocated OID before
//!   storing. For ALTER on an existing relation the binder uses the real OID.
//! - Column attnums inside specs for a NEW table are positional: `attnum = index + 1` in
//!   `CreateTableSpec::columns`.
//! - Names are exact (case-folded, unquoted), at most 63 bytes (longer: 42622 raised by the lexer).
//! - `if_not_exists` / `if_exists` flags make the catalog emit PG's `..., skipping` NOTICE (see
//!   `crate::errors`) instead of the error, and return `Ok(None)`/`Ok(false)`.

use crate::model::*;
use pgarbor_common::Oid;
use pgarbor_types::TypeId;

/// "The relation being created" placeholder OID (module docs).
pub const SELF_REL: Oid = 0;

/// One bound of a sequence (`MINVALUE n` / `NO MINVALUE`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqBound {
    /// `NO MINVALUE` / `NO MAXVALUE`: reset to the default for the type and direction.
    Default,
    Value(i64),
}

/// Sequence options as written (`None` = clause absent). Used by CREATE SEQUENCE, identity columns
/// (`GENERATED ... AS IDENTITY (START WITH 10 ...)`), serial, and ALTER SEQUENCE.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceOptions {
    /// `AS smallint|integer|bigint` (type OID 21/23/20).
    pub type_oid: Option<Oid>,
    pub increment: Option<i64>,
    pub minvalue: Option<SeqBound>,
    pub maxvalue: Option<SeqBound>,
    pub start: Option<i64>,
    /// `RESTART [WITH n]`: `Some(None)` = restart at the start value (ALTER only).
    pub restart: Option<Option<i64>>,
    pub cache: Option<i64>,
    pub cycle: Option<bool>,
    /// `LOGGED` / `UNLOGGED` of an identity column's sequence; `None` = the table's persistence.
    pub logged: Option<bool>,
}

/// `serial` pseudo-types.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialKind {
    /// smallserial -> smallint
    Small,
    /// serial / serial4 -> integer
    Int,
    /// bigserial / serial8 -> bigint
    Big,
}

impl SerialKind {
    /// Column type OID (21 / 23 / 20).
    pub fn type_oid(self) -> Oid {
        match self {
            SerialKind::Small => 21,
            SerialKind::Int => 23,
            SerialKind::Big => 20,
        }
    }
}

/// Identity column request.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentitySpec {
    pub kind: IdentityKind,
    pub options: SequenceOptions,
    /// `SEQUENCE NAME n`: the identity sequence's name (unqualified, in the table's schema).
    /// `None` = the PG-chosen `<table>_<column>_seq`.
    pub sequence_name: Option<String>,
}

/// Generated column request (`GENERATED ALWAYS AS (expr) [STORED|VIRTUAL]`; PG 18 default is VIRTUAL).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedSpec {
    pub kind: GeneratedKind,
    pub expr: StoredExpr,
}

/// A column definition (CREATE TABLE, ADD COLUMN, CREATE TYPE ... AS (composite attributes use only
/// `name`, `type_id`, `collation`)).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    /// Declared type and typmod. For `serial` columns the binder passes `TypeId::of(serial.type_oid())`.
    pub type_id: TypeId,
    /// `COLLATE x`; None = the type's default collation (`TypeInfo::collation`).
    pub collation: Option<Oid>,
    /// Declared array dimensions (`attndims`).
    pub ndims: i32,
    /// Column-level `NOT NULL [name]` (the optional constraint name from `CONSTRAINT n NOT NULL`).
    pub not_null: Option<Option<String>>,
    /// The column-level `NOT NULL` was written `NO INHERIT`.
    pub not_null_no_inherit: bool,
    /// `DEFAULT expr`.
    pub default: Option<StoredExpr>,
    pub serial: Option<SerialKind>,
    pub identity: Option<IdentitySpec>,
    pub generated: Option<GeneratedSpec>,
    /// `STORAGE x` (b'p','e','m','x') / `COMPRESSION x` (b'p','l').
    pub storage: Option<u8>,
    pub compression: Option<u8>,
    /// ADD COLUMN only: text output of the evaluated default when it is a non-volatile constant
    /// expression (stored as `Column::missing_value`; existing rows read it without a rewrite).
    /// `None` + a default present => the catalog reports `FollowUp::RewriteTable` instead when the
    /// default is volatile (`default_is_volatile`).
    pub fast_default: Option<String>,
    /// ADD COLUMN only: the default contains a volatile function (e.g. `random()`, `nextval()`) so
    /// every existing row needs its own value.
    pub default_is_volatile: bool,
    /// The default is not volatile but only the executor can evaluate it, once, to the missing value.
    pub default_is_stable: bool,
    /// ADD COLUMN only: `OPTIONS (..)`, which only a column of a foreign table takes.
    pub fdw_options: Vec<crate::ddl::foreign::OptionChange>,
}

impl ColumnSpec {
    /// A plain nullable column; `collation` None.
    pub fn new(name: impl Into<String>, type_id: TypeId) -> ColumnSpec {
        ColumnSpec {
            name: name.into(),
            type_id,
            collation: None,
            ndims: 0,
            not_null: None,
            not_null_no_inherit: false,
            default: None,
            serial: None,
            identity: None,
            generated: None,
            storage: None,
            compression: None,
            fast_default: None,
            default_is_volatile: false,
            default_is_stable: false,
            fdw_options: Vec::new(),
        }
    }
}

/// What kind of table constraint.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ConstraintSpecKind {
    /// `ALTER TABLE ... ADD [CONSTRAINT n] {PRIMARY KEY | UNIQUE} USING INDEX index`.
    UsingIndex {
        index: String,
        primary: bool,
    },
    PrimaryKey {
        columns: Vec<String>,
        /// `INCLUDE (...)` columns of the backing index.
        include: Vec<String>,
    },
    Unique {
        columns: Vec<String>,
        include: Vec<String>,
        nulls_not_distinct: bool,
    },
    Check {
        expr: StoredExpr,
        /// Names of the columns the expression references, in order of first reference (drives
        /// `conkey` and the automatic name `<table>_<first column>_check`).
        columns: Vec<String>,
        no_inherit: bool,
    },
    ForeignKey {
        columns: Vec<String>,
        /// Referenced table; `SELF_REL` = the table being created / altered.
        ref_table: Oid,
        /// Empty = the referenced table's primary key.
        ref_columns: Vec<String>,
        on_update: FkAction,
        on_delete: FkAction,
        match_type: FkMatch,
        /// `ON DELETE SET NULL (a, b)` / `SET DEFAULT (a, b)` column list.
        delete_set_columns: Vec<String>,
    },
    NotNull {
        column: String,
        no_inherit: bool,
    },
    /// `EXCLUDE [USING method] (key WITH op, ...)`.
    Exclusion {
        method: IndexMethod,
        /// `IndexSpec::user_am`.
        user_am: Oid,
        keys: Vec<IndexKeySpec>,
        /// Operator OIDs, parallel to `keys`.
        operators: Vec<Oid>,
        include: Vec<String>,
        predicate: Option<StoredExpr>,
    },
}

/// A table constraint as written.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ConstraintSpec {
    /// `CONSTRAINT name`; None = automatic name (`crate::naming`).
    pub name: Option<String>,
    pub kind: ConstraintSpecKind,
    pub deferrable: bool,
    pub initially_deferred: bool,
    /// The last column of a key is `WITHOUT OVERLAPS`, or of a foreign key is a `PERIOD`.
    pub period: bool,
    /// `NOT VALID` (CHECK / FOREIGN KEY / NOT NULL only).
    pub not_valid: bool,
    /// PG 18 `NOT ENFORCED` is `enforced = false`.
    pub enforced: bool,
    /// `WITH (fillfactor=..)` for the backing index.
    pub index_options: Vec<String>,
    /// `USING INDEX TABLESPACE name`.
    pub index_tablespace: Option<String>,
    /// For a CHECK that reads the whole row: the expression as written, bound again in each descendant of the
    /// table (oid, stored expression and referenced columns, or why it does not bind there).
    pub child_checks: Vec<ChildCheck>,
    /// Cursor position of the constraint as written (its `CONSTRAINT` keyword or its key keyword), for errors
    /// that PG reports at the constraint's location (`USING INDEX` checks).
    pub position: Option<u32>,
    /// A CHECK also reads a system column or the whole row. PG counts that as another Var when it names an
    /// unnamed CHECK, so the name is `table_check` rather than `table_column_check`.
    pub check_system_vars: bool,
}

/// One entry of `ConstraintSpec::child_checks`.
pub type ChildCheck = (Oid, Result<(StoredExpr, Vec<String>), pgarbor_common::PgError>);

impl ConstraintSpec {
    /// An unnamed, immediate, validated, enforced constraint.
    pub fn new(kind: ConstraintSpecKind) -> ConstraintSpec {
        ConstraintSpec {
            name: None,
            kind,
            deferrable: false,
            initially_deferred: false,
            period: false,
            not_valid: false,
            enforced: true,
            index_options: Vec::new(),
            index_tablespace: None,
            child_checks: Vec::new(),
            position: None,
            check_system_vars: false,
        }
    }
}

/// CREATE TABLE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTableSpec {
    pub namespace: Oid,
    pub name: String,
    pub owner: Oid,
    /// `Table` (or `PartitionedTable`: 0A000 in v1).
    pub kind: RelKind,
    pub persistence: Persistence,
    pub columns: Vec<ColumnSpec>,
    pub constraints: Vec<ConstraintSpec>,
    /// `WITH (fillfactor=70)` as `name=value`.
    pub options: Vec<String>,
    pub if_not_exists: bool,
    /// Parent tables (`INHERITS`), in written order.
    pub inherits: Vec<Oid>,
    /// Partitioning and temporary-table clauses (amendment pgarbor-catalog-09).
    pub extra: CreateTableExtra,
}

/// `ON COMMIT` action of a temporary table (PG `OnCommitAction`).
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum OnCommitAction {
    /// No ON COMMIT clause.
    #[default]
    Noop,
    PreserveRows,
    DeleteRows,
    Drop,
}

/// One item of `PARTITION BY strategy (item, ...)`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionKeyItemSpec {
    /// Plain column key (folded name).
    pub column: Option<String>,
    /// Expression key (canonical text + dependencies) and its type.
    pub expr: Option<StoredExpr>,
    pub expr_type: Option<TypeId>,
    /// Collation of the expression itself (0 when its type is not collatable).
    pub expr_collation: Oid,
    /// Explicit `COLLATE`; `None` = the collation of the column or expression.
    pub collation: Option<Oid>,
    /// Explicit operator class; `None` = the default class of the key type.
    pub opclass: Option<Oid>,
    /// The whole row of the table being created. Its type is that table's row type once it exists (PG
    /// `transformPartitionSpec` names the new relation), not the anonymous record its columns make here.
    pub self_row: bool,
}

impl PartitionKeyItemSpec {
    /// A plain column key with its own collation and default operator class.
    pub fn column(name: String) -> Self {
        PartitionKeyItemSpec {
            column: Some(name),
            expr: None,
            expr_type: None,
            expr_collation: 0,
            collation: None,
            opclass: None,
            self_row: false,
        }
    }
}

/// `PARTITION BY RANGE|LIST|HASH (...)`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionKeySpec {
    /// b'r' range, b'l' list, b'h' hash.
    pub strategy: u8,
    pub items: Vec<PartitionKeyItemSpec>,
}

/// `PARTITION OF parent FOR VALUES ...` / `DEFAULT`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionOfSpec {
    pub parent: Oid,
    /// Bound with values already validated and normalized to the parent key types' text output.
    pub bound: crate::partition::PartitionBound,
    /// Error cursor positions of the written bound (`FOR`/`DEFAULT` keyword, each list value, each
    /// range value); used by overlap errors like PG's `parser_errposition`.
    pub positions: crate::partition::BoundPositions,
}

/// Partitioning / temporary-table extras of CREATE TABLE (amendment pgarbor-catalog-09).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreateTableExtra {
    pub partition_key: Option<PartitionKeySpec>,
    pub partition_of: Option<PartitionOfSpec>,
    pub on_commit: OnCommitAction,
    /// `OF type`: OID of the composite type (`Relation::of_type`).
    pub of_type: Option<Oid>,
    /// `USING name` (or `default_table_access_method`) naming a user-defined table access method.
    pub access_method: Option<String>,
    /// `TABLESPACE name`.
    pub tablespace: Option<String>,
    /// CHECK constraints and indexes copied by `LIKE ... INCLUDING CONSTRAINTS | INDEXES`, created after the
    /// table's own indexes and before its foreign keys.
    pub like_objects: Vec<LikeObject>,
    /// The LIKE clauses in written order; the catalog does not read them, event triggers do.
    pub like_clauses: Vec<LikeClauseParts>,
    /// Comments copied by `LIKE ... INCLUDING COMMENTS`.
    pub comments: Vec<LikeComment>,
    /// `SERVER` and `OPTIONS` of CREATE FOREIGN TABLE.
    pub foreign: Option<ForeignTableSpec>,
}

/// The clauses only CREATE FOREIGN TABLE has.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignTableSpec {
    pub server: String,
    pub options: Vec<crate::ddl::foreign::OptionChange>,
    pub columns: Vec<(String, Vec<crate::ddl::foreign::OptionChange>)>,
}

/// A CHECK constraint or index copied by a LIKE clause (amendment pgarbor-catalog-10-like-and-typed-tables).
/// Names of indexes and key constraints are chosen as for an unnamed index.
#[derive(Clone, Debug, PartialEq)]
pub struct LikeObject {
    pub source: LikeObjectSource,
    /// Comment of the source constraint (CHECK) or index (`INCLUDING COMMENTS`).
    pub comment: Option<String>,
}

/// What one LIKE clause brought into the statement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LikeClauseParts {
    /// The source relation; the executor locks it.
    pub source: Oid,
    /// The number of columns up to and including those of the clause.
    pub columns_end: usize,
    /// Its share of `like_objects`.
    pub objects: usize,
    /// Whether it copied a default or generation expression.
    pub expressions: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LikeObjectSource {
    /// `IndexSpec::table` is `SELF_REL`.
    Index(IndexSpec),
    /// CHECK, PRIMARY KEY, UNIQUE or EXCLUDE.
    Constraint(ConstraintSpec),
    /// An extended statistics object: its kinds as stored, its columns by name and its expressions.
    Statistics { kinds: Vec<u8>, columns: Vec<String>, exprs: Vec<StoredExpr>, expr_types: Vec<TypeId> },
}

impl LikeObject {
    /// Every stored expression of the object.
    pub fn exprs_mut(&mut self) -> Vec<&mut StoredExpr> {
        match &mut self.source {
            LikeObjectSource::Index(ix) => {
                ix.keys.iter_mut().filter_map(|k| k.expr.as_mut()).chain(ix.predicate.as_mut()).collect()
            }
            LikeObjectSource::Constraint(c) => match &mut c.kind {
                ConstraintSpecKind::Check { expr, .. } => vec![expr],
                ConstraintSpecKind::Exclusion { keys, predicate, .. } => {
                    keys.iter_mut().filter_map(|k| k.expr.as_mut()).chain(predicate.as_mut()).collect()
                }
                _ => Vec::new(),
            },
            LikeObjectSource::Statistics { exprs, .. } => exprs.iter_mut().collect(),
        }
    }
}

/// A column or constraint comment copied by `LIKE ... INCLUDING COMMENTS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LikeComment {
    Column { name: String, text: String },
    Constraint { name: String, text: String },
}

/// What CREATE TABLE created.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CreatedTable {
    pub table: Oid,
    /// Serial/identity sequences, in column order.
    pub sequences: Vec<Oid>,
    /// Backing indexes (PK, UNIQUE) in creation order. A new table is empty, so exec does not need
    /// to build them; `FollowUp::BuildIndex` is emitted only for ALTER TABLE ADD ... on existing data.
    pub indexes: Vec<Oid>,
    /// All constraints created (including NOT NULL constraints), in creation order.
    pub constraints: Vec<Oid>,
}

/// One key of CREATE INDEX.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexKeySpec {
    /// Plain column key (name) or None for an expression key.
    pub column: Option<String>,
    pub expr: Option<StoredExpr>,
    /// For expression keys: the name the expression suggests (PG `FigureIndexColname`: a function, a cast
    /// column, a field), which the index attribute takes; else None (`expr`, `expr1`, ...).
    pub expr_func_name: Option<String>,
    /// Type of an expression key (typmod -1); ignored for column keys.
    pub expr_type: Option<TypeId>,
    /// Explicit operator class OID; None = default btree opclass of the key type
    /// (42704 `data type X has no default operator class for access method "btree"`).
    pub opclass: Option<Oid>,
    /// Operator class options of the key (`tsvector_ops (siglen = n)`), as `(name, value)` pairs in the
    /// order written; empty for none. Recorded in the index, printed by `pg_get_indexdef`.
    pub opclass_options: Vec<(String, String)>,
    /// Explicit `COLLATE`; None = column's / expression's collation.
    pub collation: Option<Oid>,
    /// The collation an expression key derives (PG `exprCollation`), 0 for that of its type.
    pub expr_collation: Oid,
    pub descending: bool,
    /// `ASC` or `DESC` was written: an access method without an order refuses even the default.
    pub sort_written: bool,
    /// `NULLS FIRST`/`LAST` explicitly given; None = PG default (NULLS LAST for ASC, FIRST for DESC).
    pub nulls_first: Option<bool>,
}

/// CREATE [UNIQUE] INDEX.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexSpec {
    pub table: Oid,
    /// None = automatic name (`naming::choose_index_name`).
    pub name: Option<String>,
    pub unique: bool,
    pub nulls_not_distinct: bool,
    pub method: IndexMethod,
    /// OID of the user access method named by USING, else 0 (`Index::user_am`).
    pub user_am: Oid,
    pub keys: Vec<IndexKeySpec>,
    /// `INCLUDE (cols)`.
    pub include: Vec<String>,
    /// `WHERE predicate`.
    pub predicate: Option<StoredExpr>,
    pub options: Vec<String>,
    pub if_not_exists: bool,
    /// Refused for partitioned tables; the executor commits the index before it builds it.
    pub concurrently: bool,
    /// `ON ONLY table`: do not create the index on the partitions of a partitioned table.
    pub only: bool,
    /// `TABLESPACE name`.
    pub tablespace: Option<String>,
}

#[path = "spec_objects.rs"]
mod spec_objects;

pub use spec_objects::*;
