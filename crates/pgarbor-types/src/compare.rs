//! SQL ordering, equality and hashing of Datums (TYPE-04, TYPE-11). Lease TYP-49.
//!
//! These are the semantics of each type's DEFAULT btree / hash opclass in PG18, used by ORDER BY,
//! DISTINCT, GROUP BY, UNION, joins, min/max, array/record comparison, unique checks and indexes
//! (`keycodec` must order bytes exactly like `cmp_datums`). Both operands have type `ty`
//! (cross-type comparisons are resolved to operator procs by the binder, not here).
//!
//! Per type (`ty.oid`, following domains to the base type):
//! - bool: false < true. ints: numeric. oid/reg*/xid/cid: UNSIGNED u32. "char": unsigned byte.
//! - float4/float8: total order with `-0 = 0`, NaN = NaN, NaN greater than everything (PG `float8_cmp_internal`).
//! - numeric: `Numeric::pg_cmp`.
//! - text/varchar/name/unknown: the text order of `env`, which is code point (= UTF-8 byte) order unless
//!   `text::collate::with_collation` set another one. bpchar: compare with trailing spaces removed.
//! - bytea: memcmp then length. uuid: memcmp of the 16 bytes.
//! - date/time/timestamp(tz): integer order (infinities are MIN/MAX). timetz: by (time + zone*1e6) then
//!   zone (PG `timetz_cmp_internal`). interval: `Interval::cmp_span` (`'1 mon' = '30 days'`).
//! - jsonb: `json::ops::compare_jsonb`. json: no ordering → 42883 `could not identify an ordering
//!   operator for type json` (equality too: `could not identify an equality operator for type json`).
//! - arrays: element-wise via the element type (`array::funcs` docs), NULL elements last.
//! - enums: `enum_type::cmp_labels`. records/composites: field-wise with field types from
//!   `env.composite_fields` (NULL fields last).
//! - ranges/multiranges: see `crate::range`.
//! - unsupported types → 0A000 via `PgError::unimplemented("TYP-49", ...)`.
//!
//! NULL handling: `cmp_datums` orders NULL after every non-NULL value (NULLS LAST) and NULL = NULL;
//! `sql_eq` implements three-valued `=` (NULL operand → None); `not_distinct` implements
//! `IS NOT DISTINCT FROM` (NULLs equal).
//!
//! Hashing (`hash_datum`) must be consistent with equality (`1.0 = 1.00` hash the same; `-0.0` and `0.0`
//! hash the same; all NaNs hash the same; bpchar ignores trailing spaces; intervals hash by span). It
//! does NOT need to equal PG's hash values. PG-compatible hash values (`hashint4(1)` etc., needed by
//! the SQL-callable `hash*` functions and hash partitioning) come from `pg_hash_*` below, which port
//! `src/common/hashfn.c` (`hash_bytes`, `hash_bytes_uint32`, extended 64-bit variants) exactly.
//! Oracle fixtures: `hashint4(1)` = -1905060026, `hashint8(1)` = -1905060026, `hashtext('abc')` =
//! -785388649, `hashint4extended(1, 0)` = -3670598878359251130, `hashfloat8(0.0)` = `hashfloat8(-0.0)` = 0.
use crate::array::Array;
use crate::anon_record;
use crate::context::TypeEnv;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::enum_type;
use crate::json::ops::compare_jsonb;
use crate::oids;
use crate::range;
use crate::registry;
use crate::text::collate::with_collation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;

#[path = "compare_hash.rs"]
mod hash;
#[cfg(test)]
#[path = "compare_tests.rs"]
mod tests;

pub use self::hash::{
    check_record_hash, has_default_comparison, has_equality, has_equality_key, hash_datum,
    is_hash_only, is_hashable, is_orderable, pg_hash_bytes, pg_hash_bytes_extended,
    pg_hash_uint32, pg_hash_uint32_extended, require_comparable, try_sort_by,
};
pub(crate) use self::hash::{hash_bytes_u32, hash_bytes_u64, hash_u32_ext_raw, hash_u32_raw};
// ---------------------------------------------------------------------------------------------
// Type classification
// ---------------------------------------------------------------------------------------------

/// How values of a SQL type compare/hash (domains already resolved to their base type).
pub(super) enum Kind {
    Bool,
    /// int2/int4/int8/money: signed integers.
    Int,
    /// xid8, pg_lsn, tid: `Datum::Int8` bits compared as u64.
    UInt64,
    Float4,
    Float8,
    Numeric,
    Text,
    Bpchar,
    Bytea,
    Bits,
    TsVector,
    TsQuery,
    Uuid,
    Inet,
    MacAddr,
    MacAddr8,
    Date,
    Time,
    TimeTz,
    Timestamp,
    Interval,
    Json,
    Jsonb,
    /// Has `=` and a hash function but no ordering.
    AclItem,
    /// oid, reg*, xid, cid (unsigned 32-bit).
    Oid,
    Char,
    Enum(Oid),
    Array(Box<Kind>),
    Composite(Oid),
    /// Range and multirange types: values name their own type.
    Range,
    /// Anonymous `record`: field types are inferred from the runtime values.
    Record,
    /// Anonymous `record` whose field types are known from binding.
    Row(Vec<Kind>),
    /// An `unknown` field of an anonymous record: PG has no comparison or hash function for it.
    Unknown,
    /// An extension's base type, compared by the extension.
    Extension(crate::contrib::Order),
    Unsupported(String),
}

impl Kind {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Kind::Bool => "Bool",
            Kind::Int => "Int",
            Kind::UInt64 => "Int8",
            Kind::Float4 => "Float4",
            Kind::Float8 => "Float8",
            Kind::Numeric => "Numeric",
            Kind::Text | Kind::Bpchar | Kind::Enum(_) => "Text",
            Kind::Bytea => "Bytea",
            Kind::Bits => "Bits",
            Kind::TsVector => "TsVector",
            Kind::TsQuery => "TsQuery",
            Kind::Uuid => "Uuid",
            Kind::Inet => "Inet",
            Kind::MacAddr => "MacAddr",
            Kind::MacAddr8 => "MacAddr8",
            Kind::Date => "Date",
            Kind::Time => "Time",
            Kind::TimeTz => "TimeTz",
            Kind::Timestamp => "Timestamp",
            Kind::Interval => "Interval",
            Kind::Json => "Json",
            Kind::Jsonb => "Jsonb",
            Kind::Oid => "Oid",
            Kind::AclItem => "aclitem",
            Kind::Char => "Char",
            Kind::Array(_) => "Array",
            Kind::Composite(_) | Kind::Record | Kind::Row(_) => "Record",
            Kind::Unknown => "unknown",
            Kind::Range => "Range",
            Kind::Extension(_) => "Text",
            Kind::Unsupported(_) => "unsupported",
        }
    }
}

/// The kind of a value of type `ty`. A text datum does not say whether it is an enum label or a
/// blank-padded string, so an anonymous record takes its field kinds from its registered shape.
pub(super) fn kind_of(env: &dyn TypeEnv, ty: TypeId) -> Result<Kind> {
    // An array of anonymous records carries the shape of its elements in its typmod.
    if ty.oid == oids::RECORD_ARRAY && ty.typmod >= 0 {
        return Ok(Kind::Array(Box::new(kind_of(env, TypeId::new(oids::RECORD, ty.typmod))?)));
    }
    Ok(match anon_record::field_types(env, ty) {
        Some(fields) => Kind::Row(fields.iter().map(|f| field_kind(env, *f)).collect::<Result<_>>()?),
        None => classify(env, ty.oid)?,
    })
}

/// Two values of a polymorphic `anyarray` are compared only when their element types agree (PG `array_cmp`
/// and `array_eq`: 42804 `cannot compare arrays of different element types`).
fn check_anyarray_pair(ty: TypeId, a: &Datum, b: &Datum) -> Result<()> {
    if let (ty_oid, Datum::Array(x), Datum::Array(y)) = (ty.oid, a, b)
        && ty_oid == oids::ANYARRAY && x.elem != y.elem {
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot compare arrays of different element types"));
        }
    Ok(())
}

/// Kind of a non-NULL value of declared type `ty`. A polymorphic `anyarray` (a column of
/// `pg_stats.histogram_bounds`, say) has no element type of its own: the value's array carries it.
pub(super) fn kind_for_value(env: &dyn TypeEnv, ty: TypeId, value: &Datum) -> Result<Kind> {
    if ty.oid == oids::ANYARRAY
        && let Datum::Array(a) = value {
            let elem = if a.elem == 0 { Kind::Text } else { classify(env, a.elem)? };
            return Ok(Kind::Array(Box::new(elem)));
        }
    kind_of(env, ty)
}

/// Kind of one field of an anonymous record. An `unknown` field stays [`Kind::Unknown`] so that
/// comparing it fails the way PG's `record_cmp` does, rather than comparing it as text.
fn field_kind(env: &dyn TypeEnv, ty: TypeId) -> Result<Kind> {
    if ty.oid == oids::UNKNOWN {
        return Ok(Kind::Unknown);
    }
    kind_of(env, ty)
}

/// PG `record_cmp` and `record_eq` look up the column's comparison function, which `unknown` lacks.
fn unknown_err(eq: bool) -> PgError {
    let what = if eq { "an equality operator" } else { "a comparison function" };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify {what} for type unknown"))
}

pub(super) fn unknown_hash_err() -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, "could not identify a hash function for type unknown")
}

pub(super) fn classify(env: &dyn TypeEnv, oid: Oid) -> Result<Kind> {
    Ok(match oid {
        oids::BOOL => Kind::Bool,
        oids::INT2 | oids::INT4 | oids::INT8 | oids::MONEY => Kind::Int,
        oids::XID8 | oids::PG_LSN | oids::TID => Kind::UInt64,
        oids::FLOAT4 => Kind::Float4,
        oids::FLOAT8 => Kind::Float8,
        oids::NUMERIC => Kind::Numeric,
        oids::TEXT | oids::VARCHAR | oids::NAME | oids::UNKNOWN => Kind::Text,
        oids::BPCHAR => Kind::Bpchar,
        oids::BYTEA => Kind::Bytea,
        oids::BIT | oids::VARBIT => Kind::Bits,
        oids::TSVECTOR => Kind::TsVector,
        oids::TSQUERY => Kind::TsQuery,
        oids::UUID => Kind::Uuid,
        oids::INET | oids::CIDR => Kind::Inet,
        oids::MACADDR => Kind::MacAddr,
        oids::MACADDR8 => Kind::MacAddr8,
        oids::DATE => Kind::Date,
        oids::TIME => Kind::Time,
        oids::TIMETZ => Kind::TimeTz,
        oids::TIMESTAMP | oids::TIMESTAMPTZ => Kind::Timestamp,
        oids::INTERVAL => Kind::Interval,
        oids::JSON => Kind::Json,
        oids::JSONB => Kind::Jsonb,
        oids::ACLITEM => Kind::AclItem,
        oids::OID
        | oids::REGPROC
        | oids::REGPROCEDURE
        | oids::REGOPER
        | oids::REGOPERATOR
        | oids::REGCLASS
        | oids::REGTYPE
        | oids::REGROLE
        | oids::REGNAMESPACE
        | oids::REGCOLLATION
        | oids::REGCONFIG
        | oids::REGDICTIONARY
        | oids::XID
        | oids::CID => Kind::Oid,
        oids::CHAR => Kind::Char,
        oids::RECORD => Kind::Record,
        _ => {
            let info = registry::type_info(env, oid)?;
            if info.is_domain() {
                if info.basetype == 0 || info.basetype == oid {
                    return Err(PgError::internal(format!("domain {oid} has no base type")));
                }
                classify(env, info.basetype)?
            } else if info.is_enum() {
                Kind::Enum(oid)
            } else if info.is_array() {
                Kind::Array(Box::new(classify(env, info.elem)?))
            } else if info.is_composite() {
                Kind::Composite(oid)
            } else if info.is_range() || info.is_multirange() {
                Kind::Range
            } else if let Some(order) = env.type_order(oid) {
                Kind::Extension(order)
            } else {
                Kind::Unsupported(info.name.into_owned())
            }
        }
    })
}

/// Kind implied by a runtime value (anonymous record fields).
pub(super) fn infer_kind(env: &dyn TypeEnv, d: &Datum) -> Result<Kind> {
    Ok(match d {
        Datum::Null => Kind::Text,
        Datum::Bool(_) => Kind::Bool,
        Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) => Kind::Int,
        Datum::Float4(_) => Kind::Float4,
        Datum::Float8(_) => Kind::Float8,
        Datum::Numeric(_) => Kind::Numeric,
        Datum::Text(_) => Kind::Text,
        Datum::Bytea(_) => Kind::Bytea,
        Datum::Bits(_) => Kind::Bits,
        Datum::TsVector(_) => Kind::TsVector,
        Datum::TsQuery(_) => Kind::TsQuery,
        Datum::Geo(geo) => Kind::Unsupported(geo.type_name().to_string()),
        Datum::Uuid(_) => Kind::Uuid,
        Datum::Inet(_) => Kind::Inet,
        Datum::MacAddr(_) => Kind::MacAddr,
        Datum::MacAddr8(_) => Kind::MacAddr8,
        Datum::Date(_) => Kind::Date,
        Datum::Time(_) => Kind::Time,
        Datum::TimeTz(..) => Kind::TimeTz,
        Datum::Timestamp(_) | Datum::TimestampTz(_) => Kind::Timestamp,
        Datum::Interval(_) => Kind::Interval,
        Datum::Json(_) => Kind::Json,
        Datum::Jsonb(_) => Kind::Jsonb,
        Datum::Array(a) => {
            if a.elem == 0 {
                Kind::Array(Box::new(Kind::Text))
            } else {
                Kind::Array(Box::new(classify(env, a.elem)?))
            }
        }
        Datum::Oid(_) => Kind::Oid,
        Datum::Char(_) => Kind::Char,
        Datum::Record(_) => Kind::Record,
        Datum::Range(_) | Datum::Multirange(_) => Kind::Range,
    })
}

pub(super) fn json_err(eq: bool) -> PgError {
    let what = if eq { "an equality" } else { "an ordering" };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify {what} operator for type json"))
}

pub(super) fn unsupported_err(name: &str) -> PgError {
    PgError::unimplemented("TYP-49", format!("comparison of type {name}"))
}

// ---------------------------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------------------------

fn f64_cmp(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            if a < b {
                Ordering::Less
            } else if a > b {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}

pub(super) fn trim_pad(s: &str) -> &str {
    s.trim_end_matches(' ')
}

/// NULL-aware comparison: NULL = NULL, NULL after everything else.
fn cmp_nullable(env: &dyn TypeEnv, kind: &Kind, a: &Datum, b: &Datum, eq: bool) -> Result<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ok(Ordering::Equal),
        (true, false) => Ok(Ordering::Greater),
        (false, true) => Ok(Ordering::Less),
        (false, false) => cmp_kind(env, kind, a, b, eq),
    }
}

/// Compare two non-NULL values of `kind`.
fn cmp_kind(env: &dyn TypeEnv, kind: &Kind, a: &Datum, b: &Datum, eq: bool) -> Result<Ordering> {
    match kind {
        Kind::Json => return Err(json_err(eq)),
        Kind::Unsupported(name) => return Err(unsupported_err(name)),
        Kind::Unknown => return Err(unknown_err(eq)),
        Kind::AclItem if !eq => {
            let msg = "could not identify a comparison function for type aclitem";
            return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, msg));
        }
        Kind::Extension(order) => {
            return match (a, b) {
                (Datum::Text(x), Datum::Text(y)) if eq => order.compare_equality(env, x, y),
                (Datum::Text(x), Datum::Text(y)) => order.compare(env, x, y),
                _ => Err(PgError::internal("value of an extension type is not text")),
            };
        }
        _ => {}
    }
    match (a, b) {
        (Datum::Bool(x), Datum::Bool(y)) => Ok(x.cmp(y)),
        (Datum::Int2(x), Datum::Int2(y)) => Ok(x.cmp(y)),
        (Datum::Int4(x), Datum::Int4(y)) => Ok(x.cmp(y)),
        (Datum::Int8(x), Datum::Int8(y)) => {
            if matches!(kind, Kind::UInt64) {
                Ok((*x as u64).cmp(&(*y as u64)))
            } else {
                Ok(x.cmp(y))
            }
        }
        (Datum::Float4(x), Datum::Float4(y)) => Ok(f64_cmp(*x as f64, *y as f64)),
        (Datum::Float8(x), Datum::Float8(y)) => Ok(f64_cmp(*x, *y)),
        (Datum::Numeric(x), Datum::Numeric(y)) => Ok(x.pg_cmp(y)),
        (Datum::Text(x), Datum::Text(y)) => match kind {
            Kind::Enum(oid) => enum_type::cmp_labels(env, *oid, x, y),
            Kind::Bpchar => env.text_order().compare(trim_pad(x), trim_pad(y)),
            _ => env.text_order().compare(x, y),
        },
        (Datum::Bytea(x), Datum::Bytea(y)) => Ok(x.as_slice().cmp(y.as_slice())),
        (Datum::Bits(x), Datum::Bits(y)) => Ok(x.compare(y)),
        (Datum::TsVector(x), Datum::TsVector(y)) => Ok(x.pg_cmp(y)),
        (Datum::TsQuery(x), Datum::TsQuery(y)) => Ok(x.pg_cmp(y)),
        (Datum::Uuid(x), Datum::Uuid(y)) => Ok(x.cmp(y)),
        (Datum::Inet(x), Datum::Inet(y)) => Ok(x.pg_cmp(y)),
        (Datum::MacAddr(x), Datum::MacAddr(y)) => Ok(x.cmp(y)),
        (Datum::MacAddr8(x), Datum::MacAddr8(y)) => Ok(x.cmp(y)),
        (Datum::Date(x), Datum::Date(y)) => Ok(x.cmp(y)),
        (Datum::Time(x), Datum::Time(y)) => Ok(x.cmp(y)),
        (Datum::TimeTz(t1, z1), Datum::TimeTz(t2, z2)) => {
            let u1 = *t1 as i128 + *z1 as i128 * 1_000_000;
            let u2 = *t2 as i128 + *z2 as i128 * 1_000_000;
            Ok(u1.cmp(&u2).then_with(|| z1.cmp(z2)))
        }
        (Datum::Timestamp(x), Datum::Timestamp(y)) => Ok(x.cmp(y)),
        (Datum::TimestampTz(x), Datum::TimestampTz(y)) => Ok(x.cmp(y)),
        (Datum::Interval(x), Datum::Interval(y)) => Ok(x.cmp_span().cmp(&y.cmp_span())),
        (Datum::Json(_), Datum::Json(_)) => Err(json_err(eq)),
        (Datum::Jsonb(x), Datum::Jsonb(y)) => compare_jsonb(x, y),
        (Datum::Array(x), Datum::Array(y)) => {
            let elem = match kind {
                Kind::Array(k) => k.as_ref(),
                _ => return Err(type_mismatch(kind.name(), a)),
            };
            array_cmp(env, elem, x, y, eq)
        }
        (Datum::Oid(x), Datum::Oid(y)) => Ok(x.cmp(y)),
        (Datum::Char(x), Datum::Char(y)) => Ok(x.cmp(y)),
        (Datum::Record(x), Datum::Record(y)) => record_cmp(env, kind, x, y, eq),
        (Datum::Range(x), Datum::Range(y)) => range::cmp_range(env, x, y),
        (Datum::Multirange(x), Datum::Multirange(y)) => range::cmp_multirange(env, x, y),
        _ => Err(type_mismatch(kind.name(), a)),
    }
}

/// PG `array_cmp`: elements first (NULLs last, equal to each other), then item count, ndims, dims, lbounds.
fn array_cmp(env: &dyn TypeEnv, elem: &Kind, x: &Array, y: &Array, eq: bool) -> Result<Ordering> {
    require_comparable(env, x.elem, eq)?;
    let n = x.items.len().min(y.items.len());
    for i in 0..n {
        let o = cmp_nullable(env, elem, &x.items[i], &y.items[i], eq)?;
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    if x.items.len() != y.items.len() {
        return Ok(x.items.len().cmp(&y.items.len()));
    }
    if x.dims.len() != y.dims.len() {
        return Ok(x.dims.len().cmp(&y.dims.len()));
    }
    for (dx, dy) in x.dims.iter().zip(y.dims.iter()) {
        if dx.0 != dy.0 {
            return Ok(dx.0.cmp(&dy.0));
        }
    }
    for (dx, dy) in x.dims.iter().zip(y.dims.iter()) {
        if dx.1 != dy.1 {
            return Ok(dx.1.cmp(&dy.1));
        }
    }
    Ok(Ordering::Equal)
}

/// The type and declared collation of each live (non-dropped) field of composite `oid`, paired with the
/// matching values.
pub(super) fn composite_pairs<'a>(env: &dyn TypeEnv, oid: Oid, vals: &'a crate::datum::Record) -> Result<Vec<((Oid, Oid), &'a Datum)>> {
    crate::record_version::attributes_as(env, oid, vals, |f| (f.type_id.oid, f.collation))
}

/// The type name of a column of an anonymous record, which carries no descriptor: the usual type of the
/// value's representation (`text` stands for every string type).
fn anonymous_column_type(value: &Datum) -> &'static str {
    match value {
        Datum::Null => "unknown",
        Datum::Bool(_) => "boolean",
        Datum::Int2(_) => "smallint",
        Datum::Int4(_) => "integer",
        Datum::Int8(_) => "bigint",
        Datum::Float4(_) => "real",
        Datum::Float8(_) => "double precision",
        Datum::Numeric(_) => "numeric",
        Datum::Text(_) => "text",
        Datum::Bytea(_) => "bytea",
        Datum::Bits(_) => "bit",
        Datum::Uuid(_) => "uuid",
        Datum::Date(_) => "date",
        Datum::Time(_) => "time without time zone",
        Datum::TimeTz(..) => "time with time zone",
        Datum::Timestamp(_) => "timestamp without time zone",
        Datum::TimestampTz(_) => "timestamp with time zone",
        Datum::Interval(_) => "interval",
        Datum::Json(_) => "json",
        Datum::Jsonb(_) => "jsonb",
        Datum::Array(_) => "anyarray",
        Datum::Oid(_) => "oid",
        Datum::Char(_) => "\"char\"",
        Datum::Record(_) => "record",
        Datum::Range(_) => "anyrange",
        Datum::Multirange(_) => "anymultirange",
        Datum::Geo(_) => "point",
        Datum::TsVector(_) => "tsvector",
        Datum::TsQuery(_) => "tsquery",
        Datum::Inet(_) => "inet",
        Datum::MacAddr(_) => "macaddr",
        Datum::MacAddr8(_) => "macaddr8",
    }
}

/// PG `record_cmp` / `record_eq`: the two values of a column must have the same type.
fn check_similar_columns(a: &Datum, b: &Datum, column: usize) -> Result<()> {
    if a.is_null() || b.is_null() || std::mem::discriminant(a) == std::mem::discriminant(b) {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "cannot compare dissimilar column types {} and {} at record column {}",
            anonymous_column_type(a),
            anonymous_column_type(b),
            column + 1
        ),
    ))
}

fn record_cmp(env: &dyn TypeEnv, kind: &Kind, x: &crate::datum::Record, y: &crate::datum::Record, eq: bool) -> Result<Ordering> {
    if let Kind::Composite(oid) = kind {
        let px = composite_pairs(env, *oid, x)?;
        let py = composite_pairs(env, *oid, y)?;
        for (column, (((toid, collation), a), (_, b))) in px.iter().zip(py.iter()).enumerate() {
            // The other side can be an anonymous row kept as it is, with its own column types.
            check_similar_columns(a, b, column)?;
            require_comparable(env, *toid, eq)?;
            if a.is_null() && b.is_null() {
                continue;
            }
            let k = classify(env, *toid)?;
            let o = with_collation(env, *collation, |env| cmp_nullable(env, &k, a, b, eq))?;
            if o != Ordering::Equal {
                return Ok(o);
            }
        }
        // PG `record_cmp`: report column count mismatch when all shared columns agree.
        if px.len() != py.len() {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                "cannot compare record types with different numbers of columns",
            ));
        }
        return Ok(Ordering::Equal);
    }
    for (column, (a, b)) in x.iter().zip(y.iter()).enumerate() {
        // PG looks the column type's function up before it looks at the values.
        if matches!(kind, Kind::Row(kinds) if matches!(kinds.get(column), Some(Kind::Unknown))) {
            return Err(unknown_err(eq));
        }
        if a.is_null() && b.is_null() {
            continue;
        }
        check_similar_columns(a, b, column)?;
        if !eq {
            check_comparison_function(if a.is_null() { b } else { a })?;
        }
        let o = match kind {
            Kind::Row(kinds) if kinds.len() == x.len() => cmp_nullable(env, &kinds[column], a, b, eq)?,
            _ => cmp_nullable(env, &infer_kind(env, if a.is_null() { b } else { a })?, a, b, eq)?,
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    // Only rows that agree on every column they share are told that their widths differ.
    if x.len() != y.len() {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            "cannot compare record types with different numbers of columns",
        ));
    }
    Ok(Ordering::Equal)
}

/// PG `record_cmp` looks up the comparison function of a column and names it when the type has
/// none (`json` and the geometric types).
fn check_comparison_function(d: &Datum) -> Result<()> {
    let name = match d {
        Datum::Json(_) => "json",
        Datum::Geo(geo) => geo.type_name(),
        _ => return Ok(()),
    };
    Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify a comparison function for type {name}")))
}

/// The value `memcmp` returns for the first difference over the common length, which SQL comparison
/// functions expose; 0 when one input is a prefix of the other. The pinned server's libc (glibc on
/// aarch64) compares pairs of bytes and more as big-endian words, giving -1 or 1; only a byte left over
/// at the end of a comparison shorter than four bytes gives the difference of the two bytes.
pub(crate) fn pg_memcmp(a: &[u8], b: &[u8]) -> i32 {
    let n = a.len().min(b.len());
    let Some(i) = a.iter().zip(b).position(|(x, y)| x != y) else { return 0 };
    let difference = i32::from(a[i]) - i32::from(b[i]);
    if n < 4 && n % 2 == 1 && i == n - 1 {
        difference
    } else {
        difference.signum()
    }
}

/// Total order of two values of type `ty` (NULLS LAST, NULL = NULL).
// CONTRACT
pub fn cmp_datums(env: &dyn TypeEnv, ty: TypeId, a: &Datum, b: &Datum) -> Result<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => return Ok(Ordering::Equal),
        (true, false) => return Ok(Ordering::Greater),
        (false, true) => return Ok(Ordering::Less),
        (false, false) => {}
    }
    check_anyarray_pair(ty, a, b)?;
    let kind = kind_for_value(env, ty, a)?;
    cmp_kind(env, &kind, a, b, false)
}

/// Ordering for ORDER BY with explicit direction and NULLS placement.
/// `desc` reverses the non-NULL order; `nulls_first` places NULLs first (independently of `desc`).
// CONTRACT
pub fn cmp_sort(env: &dyn TypeEnv, ty: TypeId, a: &Datum, b: &Datum, desc: bool, nulls_first: bool) -> Result<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ok(Ordering::Equal),
        (true, false) => Ok(if nulls_first { Ordering::Less } else { Ordering::Greater }),
        (false, true) => Ok(if nulls_first { Ordering::Greater } else { Ordering::Less }),
        (false, false) => {
            let o = cmp_datums(env, ty, a, b)?;
            Ok(if desc { o.reverse() } else { o })
        }
    }
}

/// SQL `=` with three-valued logic: `None` when either side is NULL.
// CONTRACT
pub fn sql_eq(env: &dyn TypeEnv, ty: TypeId, a: &Datum, b: &Datum) -> Result<Option<bool>> {
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    check_anyarray_pair(ty, a, b)?;
    let kind = kind_for_value(env, ty, a)?;
    Ok(Some(cmp_kind(env, &kind, a, b, true)? == Ordering::Equal))
}

/// `a IS NOT DISTINCT FROM b` (NULLs compare equal; never NULL).
// CONTRACT
pub fn not_distinct(env: &dyn TypeEnv, ty: TypeId, a: &Datum, b: &Datum) -> Result<bool> {
    match (a.is_null(), b.is_null()) {
        (true, true) => return Ok(true),
        (true, false) | (false, true) => return Ok(false),
        (false, false) => {}
    }
    check_anyarray_pair(ty, a, b)?;
    let kind = kind_for_value(env, ty, a)?;
    Ok(cmp_kind(env, &kind, a, b, true)? == Ordering::Equal)
}
