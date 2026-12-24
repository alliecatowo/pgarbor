//! User-defined types (`pg_type` + `pg_enum` + `pg_range`): enums, domains, ranges, base and shell
//! types.
//!
//! Composite types are NOT here: `CREATE TYPE c AS (...)` creates a `Relation` of kind
//! `CompositeType` whose `rowtype`/`array_type` are the pg_type rows, exactly like a table's rowtype.
//! Array types of user types are implicit (`TypeObj::array_type`, named `_<name>`; derived rows).
//!
//! Plain data, frozen (v1).
use super::common::{Acl, StoredExpr};
use pgarbor_common::Oid;
use pgarbor_types::TypeId;
use serde::{Deserialize, Serialize};

/// One enum label (`pg_enum` row).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnumLabelDef {
    /// pg_enum OID (allocated from the branch OID counter; PG uses even OIDs when it can, which
    /// PGArbor does not emulate).
    pub oid: Oid,
    /// Max 63 bytes (42602 `invalid enum label "..."` + DETAIL `Labels must be 63 bytes or less.`).
    pub label: String,
    /// `enumsortorder`. CREATE assigns 1, 2, 3...; `ADD VALUE` appends max+1, or for
    /// `BEFORE/AFTER x` the midpoint between neighbours (PG `AddEnumLabel`, f32 arithmetic;
    /// when the midpoint is not representable PG renumbers: `RenumberEnumType`).
    pub sort_order: f32,
}

/// What kind of user type.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum TypeDef {
    /// `CREATE TYPE t AS ENUM (...)`. Labels kept sorted by `sort_order`.
    Enum { labels: Vec<EnumLabelDef> },
    /// `CREATE DOMAIN d AS base [COLLATE c] [DEFAULT e] [constraints]`.
    /// Domain CHECK / NOT NULL constraints are `Constraint` objects with `domain = type oid`
    /// (PG 18 names them `<domain>_check`, `<domain>_not_null`).
    Domain {
        /// Base type + typmod (`typbasetype`, `typtypmod`).
        base: TypeId,
        /// `typnotnull` (some NOT NULL constraint exists).
        not_null: bool,
        /// `typdefault` / `typdefaultbin` (text as `pg_get_expr` prints it).
        default: Option<StoredExpr>,
        /// `typcollation` (base type's collation unless COLLATE given).
        collation: Oid,
        /// `typndims` (dimensions when the base is an array).
        ndims: i32,
    },
    /// `CREATE TYPE t`: a name to declare I/O functions with (`typisdefined` false, no array type)
    /// until a full CREATE TYPE replaces it.
    Shell,
    /// `CREATE TYPE t (INPUT = f, OUTPUT = g, ...)`.
    Base(Box<BaseTypeDef>),
    /// `CREATE TYPE t AS RANGE (...)`.
    Range(RangeTypeDef),
    /// The multirange type PostgreSQL creates with a range type.
    Multirange {
        range: Oid,
        /// Constructor functions; they live and die with the type.
        constructors: Vec<Oid>,
    },
}

/// `pg_range` row of a user range type.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RangeTypeDef {
    pub subtype: Oid,
    pub multirange: Oid,
    /// `rngcollation` (0 = the subtype is not collatable).
    pub collation: Oid,
    pub opclass: Oid,
    /// Procedures, 0 = none.
    pub canonical: Oid,
    pub subdiff: Oid,
    /// Constructor functions; they live and die with the type.
    pub constructors: Vec<Oid>,
}

fn is_zero(oid: &Oid) -> bool {
    *oid == 0
}

/// A user base type. Its I/O functions are `LANGUAGE internal`, so its values are those of the
/// builtin type that `input_symbol` belongs to.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaseTypeDef {
    pub input: Oid,
    pub output: Oid,
    /// 0 = none (also `send`, `typmod_in`, `typmod_out`, `analyze`).
    pub receive: Oid,
    pub send: Oid,
    /// C symbols of the I/O functions; empty = none.
    pub input_symbol: String,
    pub output_symbol: String,
    pub receive_symbol: String,
    pub send_symbol: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub typmod_in: Oid,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub typmod_out: Oid,
    /// `typanalyze` and `typsubscript` (amendment pgarbor-catalog-base-type-support).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub analyze: Oid,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subscript: Oid,
    pub len: i16,
    pub byval: bool,
    pub category: u8,
    pub preferred: bool,
    pub delim: u8,
    pub elem: Oid,
    pub align: u8,
    pub storage: u8,
    pub collation: Oid,
    /// `typdefault`: text for the input function.
    pub default: Option<String>,
}

/// A user type.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypeObj {
    pub oid: Oid,
    /// Max 63 bytes. Shares the pg_type name space with table rowtypes and array types
    /// (42710 `type "x" already exists`).
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// The array type OID (`_<name>`, truncated per PG `makeArrayTypeName`); 0 for a shell type.
    pub array_type: Oid,
    /// Array typname when not canonical (see `Relation::array_type_name`). None = canonical.
    #[serde(default)]
    pub array_type_name: Option<String>,
    pub def: TypeDef,
    #[serde(default)]
    pub acl: Option<Acl>,
}

impl TypeObj {
    pub fn is_enum(&self) -> bool {
        matches!(self.def, TypeDef::Enum { .. })
    }
    pub fn is_domain(&self) -> bool {
        matches!(self.def, TypeDef::Domain { .. })
    }
    pub fn is_shell(&self) -> bool {
        matches!(self.def, TypeDef::Shell)
    }
    /// `typtype`.
    pub fn typtype(&self) -> u8 {
        match self.def {
            TypeDef::Enum { .. } => b'e',
            TypeDef::Domain { .. } => b'd',
            TypeDef::Shell => b'p',
            TypeDef::Base(_) => b'b',
            TypeDef::Range(_) => b'r',
            TypeDef::Multirange { .. } => b'm',
        }
    }
}
