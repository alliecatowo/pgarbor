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
use crate::keycodec;
use crate::names;
use crate::context::TypeEnv;
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::anon_record;
use crate::enum_type;
use crate::json::ops::compare_jsonb;
use crate::json::Jsonb;
use crate::numeric::Numeric;
use crate::oids;
use crate::range;
use crate::registry;
use crate::text::collate::{indeterminate, with_collation, TextOrder};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::Hasher;

// ---------------------------------------------------------------------------------------------
// Type classification
// ---------------------------------------------------------------------------------------------

/// How values of a SQL type compare/hash (domains already resolved to their base type).
enum Kind {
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
    fn name(&self) -> &'static str {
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
fn kind_of(env: &dyn TypeEnv, ty: TypeId) -> Result<Kind> {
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
    if let (ty_oid, Datum::Array(x), Datum::Array(y)) = (ty.oid, a, b) {
        if ty_oid == oids::ANYARRAY && x.elem != y.elem {
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot compare arrays of different element types"));
        }
    }
    Ok(())
}

/// Kind of a non-NULL value of declared type `ty`. A polymorphic `anyarray` (a column of
/// `pg_stats.histogram_bounds`, say) has no element type of its own: the value's array carries it.
fn kind_for_value(env: &dyn TypeEnv, ty: TypeId, value: &Datum) -> Result<Kind> {
    if ty.oid == oids::ANYARRAY {
        if let Datum::Array(a) = value {
            let elem = if a.elem == 0 { Kind::Text } else { classify(env, a.elem)? };
            return Ok(Kind::Array(Box::new(elem)));
        }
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

fn unknown_hash_err() -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, "could not identify a hash function for type unknown")
}

fn classify(env: &dyn TypeEnv, oid: Oid) -> Result<Kind> {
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
fn infer_kind(env: &dyn TypeEnv, d: &Datum) -> Result<Kind> {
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

fn json_err(eq: bool) -> PgError {
    let what = if eq { "an equality" } else { "an ordering" };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify {what} operator for type json"))
}

fn unsupported_err(name: &str) -> PgError {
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

fn trim_pad(s: &str) -> &str {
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
fn composite_pairs<'a>(env: &dyn TypeEnv, oid: Oid, vals: &'a crate::datum::Record) -> Result<Vec<((Oid, Oid), &'a Datum)>> {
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

// ---------------------------------------------------------------------------------------------
// Hashing (consistent with equality, not PG-valued)
// ---------------------------------------------------------------------------------------------

fn hash_f64(v: f64, state: &mut dyn Hasher) {
    let bits = if v.is_nan() {
        0x7ff8_0000_0000_0000u64
    } else if v == 0.0 {
        0u64
    } else {
        v.to_bits()
    };
    state.write_u64(bits);
}

fn hash_numeric(n: &Numeric, state: &mut dyn Hasher) {
    match n {
        Numeric::NaN => state.write_u8(1),
        Numeric::PosInf => state.write_u8(2),
        Numeric::NegInf => state.write_u8(3),
        Numeric::Finite(d) => {
            state.write_u8(0);
            if bigdecimal::Zero::is_zero(d) {
                state.write_u8(0);
            } else {
                let norm = d.normalized();
                let (bi, exp) = norm.as_bigint_and_exponent();
                state.write_u8(1);
                state.write(&bi.to_signed_bytes_le());
                state.write_i64(exp);
            }
        }
    }
}

fn hash_str(s: &str, state: &mut dyn Hasher) {
    state.write(s.as_bytes());
    state.write_u8(0xff);
}

/// Strings that are equal in the text order of `env` hash the same.
fn hash_collated(env: &dyn TypeEnv, s: &str, state: &mut dyn Hasher) -> Result<()> {
    match env.text_order() {
        TextOrder::Icu(c) if !c.deterministic => state.write(&c.sort_key(s)),
        TextOrder::Icu(_) | TextOrder::CodePoint | TextOrder::Bytes(_) => hash_str(s, state),
        TextOrder::Indeterminate => return Err(indeterminate("hashing")),
    }
    Ok(())
}

fn hash_jsonb(j: &Jsonb, state: &mut dyn Hasher) {
    match j {
        Jsonb::Null => state.write_u8(0),
        Jsonb::Bool(b) => {
            state.write_u8(1);
            state.write_u8(*b as u8);
        }
        Jsonb::Number(n) => {
            state.write_u8(2);
            hash_numeric(n, state);
        }
        Jsonb::String(s) => {
            state.write_u8(3);
            hash_str(s, state);
        }
        Jsonb::Array(v) => {
            state.write_u8(4);
            state.write_usize(v.len());
            for e in v {
                hash_jsonb(e, state);
            }
        }
        Jsonb::Object(kv) => {
            state.write_u8(5);
            state.write_usize(kv.len());
            for (k, v) in kv {
                hash_str(k, state);
                hash_jsonb(v, state);
            }
        }
    }
}

fn hash_nullable(env: &dyn TypeEnv, kind: &Kind, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    if d.is_null() {
        state.write_u8(0);
        return Ok(());
    }
    state.write_u8(1);
    hash_kind(env, kind, d, state)
}

fn hash_kind(env: &dyn TypeEnv, kind: &Kind, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    match kind {
        Kind::Json => return Err(json_err(true)),
        Kind::Extension(order) => {
            let Datum::Text(value) = d else {
                return Err(PgError::internal("value of an extension type is not text"));
            };
            state.write(&order.key(env.database_text().ctype, value)?);
            return Ok(());
        }
        Kind::Unsupported(name) => return Err(unsupported_err(name)),
        Kind::Unknown => return Err(unknown_hash_err()),
        _ => {}
    }
    match d {
        Datum::Null => state.write_u8(0),
        Datum::Bool(v) => state.write_u8(*v as u8),
        Datum::Int2(v) => state.write_i64(*v as i64),
        Datum::Int4(v) => state.write_i64(*v as i64),
        Datum::Int8(v) => state.write_i64(*v),
        Datum::Float4(v) => hash_f64(*v as f64, state),
        Datum::Float8(v) => hash_f64(*v, state),
        Datum::Numeric(n) => hash_numeric(n, state),
        Datum::Text(s) => match kind {
            Kind::Bpchar => hash_collated(env, trim_pad(s), state)?,
            Kind::Enum(_) => hash_str(s, state),
            _ => hash_collated(env, s, state)?,
        },
        Datum::Bytea(b) => {
            state.write(b);
            state.write_u8(0xff);
        }
        Datum::Bits(bits) => {
            state.write_u32(bits.len());
            state.write(bits.bytes());
        }
        Datum::TsVector(v) => state.write(&v.send()),
        Datum::TsQuery(q) => state.write(&q.send()),
        // No geometric type has a default equality operator, so no hash lookup can depend on this.
        Datum::Geo(_) => {}
        Datum::Uuid(u) => state.write(u),
        Datum::Inet(v) => state.write(&crate::network::inet_hash_bytes(v)),
        Datum::MacAddr(v) => state.write(v),
        Datum::MacAddr8(v) => state.write(v),
        Datum::Date(v) => state.write_i32(*v),
        Datum::Time(v) => state.write_i64(*v),
        Datum::TimeTz(t, z) => {
            state.write_i64(*t);
            state.write_i32(*z);
        }
        Datum::Timestamp(v) | Datum::TimestampTz(v) => state.write_i64(*v),
        Datum::Interval(i) => state.write_i128(i.cmp_span()),
        Datum::Json(_) => return Err(json_err(true)),
        Datum::Jsonb(j) => hash_jsonb(j, state),
        Datum::Array(a) => {
            let elem = match kind {
                Kind::Array(k) => k.as_ref(),
                _ => return Err(type_mismatch(kind.name(), d)),
            };
            if matches!(elem, Kind::Json) {
                return Err(json_err(true));
            }
            state.write_usize(a.items.len());
            state.write_usize(a.dims.len());
            for (len, lb) in &a.dims {
                state.write_i32(*len);
                state.write_i32(*lb);
            }
            for it in &a.items {
                hash_nullable(env, elem, it, state)?;
            }
        }
        Datum::Oid(v) => state.write_u32(*v),
        Datum::Char(v) => state.write_u8(*v),
        Datum::Record(vals) => match kind {
            Kind::Composite(oid) => {
                let pairs = composite_pairs(env, *oid, vals)?;
                state.write_usize(pairs.len());
                for ((toid, collation), v) in pairs {
                    let k = classify(env, toid)?;
                    with_collation(env, collation, |env| hash_nullable(env, &k, v, state))?;
                }
            }
            Kind::Row(kinds) if kinds.len() == vals.len() => {
                state.write_usize(vals.len());
                for (k, v) in kinds.iter().zip(vals) {
                    hash_nullable(env, k, v, state)?;
                }
            }
            Kind::Record | Kind::Row(_) => {
                state.write_usize(vals.len());
                for v in vals {
                    if v.is_null() {
                        state.write_u8(0);
                    } else {
                        let k = infer_kind(env, v)?;
                        hash_nullable(env, &k, v, state)?;
                    }
                }
            }
            _ => return Err(type_mismatch(kind.name(), d)),
        },
        Datum::Range(r) => hash_range(env, r, state)?,
        Datum::Multirange(m) => {
            state.write_usize(m.ranges.len());
            for r in &m.ranges {
                hash_range(env, r, state)?;
            }
        }
    }
    Ok(())
}

fn hash_range(env: &dyn TypeEnv, r: &range::Range, state: &mut dyn Hasher) -> Result<()> {
    let Some((lower, upper)) = &r.bounds else {
        state.write_u8(0);
        return Ok(());
    };
    let kind = classify(env, range::range_info(env, r.type_oid)?.subtype)?;
    for bound in [lower, upper] {
        state.write_u8(1 + u8::from(bound.inclusive));
        hash_nullable(env, &kind, bound.value.as_ref().unwrap_or(&Datum::Null), state)?;
    }
    Ok(())
}

/// Feed a hash of `d` (type `ty`) consistent with `not_distinct` equality into `state`.
// CONTRACT
pub fn hash_datum(env: &dyn TypeEnv, ty: TypeId, d: &Datum, state: &mut dyn Hasher) -> Result<()> {
    if d.is_null() {
        state.write_u8(0);
        return Ok(());
    }
    let kind = kind_for_value(env, ty, d)?;
    state.write_u8(1);
    hash_kind(env, &kind, d, state)
}

fn kind_orderable(env: &dyn TypeEnv, kind: &Kind) -> Result<bool> {
    Ok(match kind {
        Kind::Json | Kind::AclItem | Kind::Unsupported(_) => false,
        Kind::Array(k) => kind_orderable(env, k)?,
        Kind::Composite(oid) => {
            let fields = env
                .composite_fields(*oid)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for composite type {oid}")))?;
            for f in fields.iter().filter(|f| !f.dropped) {
                let k = classify(env, f.type_id.oid)?;
                if !kind_orderable(env, &k)? {
                    return Ok(false);
                }
            }
            true
        }
        _ => true,
    })
}

/// Whether PG finds a default equality operator for type `oid` (the type cache's `eq_opr`).
pub fn has_equality(env: &dyn TypeEnv, oid: Oid) -> bool {
    keycodec::has_comparison(env, oid, true, &mut HashSet::new())
}

/// Whether PG finds a default btree comparison for type `oid` (the type cache's `cmp_proc`).
pub fn has_default_comparison(env: &dyn TypeEnv, oid: Oid) -> bool {
    keycodec::has_comparison(env, oid, false, &mut HashSet::new())
}

/// The 42883 that `array_eq` and `record_eq` (`eq`), or `array_cmp` and `record_cmp`, raise before
/// they look at any value of an element or column of type `oid`. A type cache lookup: `xid` passes an
/// ordering here only through the key order of the engine's own grouping.
pub fn require_comparable(env: &dyn TypeEnv, oid: Oid, eq: bool) -> Result<()> {
    if has_equality(env, oid) {
        return Ok(());
    }
    let what = if eq { "an equality operator" } else { "a comparison function" };
    Err(PgError::new(
        SqlState::UNDEFINED_FUNCTION,
        format!("could not identify {what} for type {}", names::display_name(env, oid)),
    ))
}

/// True if values of `ty` can be ordered (default btree opclass exists: false for json, xml, point...).
// CONTRACT
pub fn is_orderable(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    // PG has no default btree operator class for xid or cid (only equality and hashing), although
    // they are compared as unsigned integers here.
    if matches!(ty.oid, oids::XID | oids::CID) {
        return Ok(false);
    }
    let kind = kind_of(env, ty)?;
    kind_orderable(env, &kind)
}

/// Whether equal values of `ty` have equal keys, so that they can be matched by hashing. Not so for cube,
/// for which PostgreSQL has no hash operator class: a NaN coordinate equals every number.
pub fn has_equality_key(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    kind_has_keys(env, &kind_of(env, ty)?, &mut HashSet::new())
}

/// Whether PostgreSQL finds a hash function for `ty` (the type cache's `hash_proc`), so that a plan can
/// match its values by hashing. Several types that can be sorted have none. An anonymous record is not
/// known to have one before its fields are seen.
pub fn is_hashable(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    hash_function(env, ty.oid)
}

fn hash_function(env: &dyn TypeEnv, oid: Oid) -> Result<bool> {
    if oid == oids::RECORD || crate::array::funcs::lacks_hash_opclass(oid) {
        return Ok(false);
    }
    Ok(match classify(env, oid)? {
        Kind::Unsupported(_) | Kind::Unknown => false,
        Kind::Extension(order) => order.has_sort_key(),
        kind => {
            let info = registry::type_info(env, oid)?;
            if info.is_domain() {
                return hash_function(env, info.basetype);
            }
            match kind {
                Kind::Array(_) => hash_function(env, info.elem)?,
                Kind::Composite(_) => {
                    for f in env.composite_fields(oid).unwrap_or_default().iter().filter(|f| !f.dropped) {
                        if !hash_function(env, f.type_id.oid)? {
                            return Ok(false);
                        }
                    }
                    true
                }
                Kind::Range => range::range_subtype_of(env, oid).map_or(Ok(true), |subtype| hash_function(env, subtype))?,
                _ => true,
            }
        }
    })
}

/// The 42883 of `hash_record` for an anonymous record, or an array of them, with a field that has no hash
/// function.
pub fn check_record_hash(env: &dyn TypeEnv, ty: TypeId) -> Result<()> {
    if ty.oid == oids::RECORD_ARRAY {
        return check_record_hash(env, anon_record::element_type(ty, oids::RECORD));
    }
    for field in anon_record::field_types(env, ty).iter().flat_map(|fields| fields.iter()) {
        if matches!(field.oid, oids::RECORD | oids::RECORD_ARRAY) {
            check_record_hash(env, *field)?;
        } else if !is_hashable(env, *field)? {
            let message = crate::array::funcs::missing_hash_function(&names::display_name(env, field.oid), false);
            return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, message));
        }
    }
    Ok(())
}

/// Whether `ty` has equality and hashing but no ordering (`aclitem` and arrays of it), so that it
/// can only be grouped by hashing.
pub fn is_hash_only(env: &dyn TypeEnv, ty: TypeId) -> Result<bool> {
    // As in `is_orderable`: these are compared as integers here, but PostgreSQL can only hash them.
    if matches!(ty.oid, oids::XID | oids::CID) {
        return Ok(true);
    }
    let mut kind = kind_of(env, ty)?;
    while let Kind::Array(elem) = kind {
        kind = *elem;
    }
    Ok(matches!(kind, Kind::AclItem))
}

/// `seen` holds the composite types already walked: nested types can share their members along exponentially many paths.
fn kind_has_keys(env: &dyn TypeEnv, kind: &Kind, seen: &mut HashSet<Oid>) -> Result<bool> {
    Ok(match kind {
        Kind::Extension(order) => order.has_sort_key(),
        Kind::Array(k) => kind_has_keys(env, k, seen)?,
        Kind::Row(fields) => {
            for field in fields {
                if !kind_has_keys(env, field, seen)? {
                    return Ok(false);
                }
            }
            true
        }
        // The first type without a key ends the whole walk, so one seen before has keys.
        Kind::Composite(oid) if !seen.insert(*oid) => true,
        Kind::Composite(oid) => {
            for f in env.composite_fields(*oid).unwrap_or_default().iter().filter(|f| !f.dropped) {
                if !kind_has_keys(env, &classify(env, f.type_id.oid)?, seen)? {
                    return Ok(false);
                }
            }
            true
        }
        // Ranges and records name the types of their values themselves, so nothing is known of them here.
        _ => true,
    })
}

/// Stable sort that ends at the first comparison error and, unlike `sort_by`, never panics when `cmp`
/// contradicts itself, as a user's comparison function may.
pub fn try_sort_by<T>(items: &mut [T], mut cmp: impl FnMut(&T, &T) -> Result<Ordering>) -> Result<()> {
    let n = items.len();
    // `order[i]` is where the item for position `i` is now.
    let mut order: Vec<usize> = (0..n).collect();
    let mut merged = order.clone();
    let mut width = 1;
    while width < n {
        for start in (0..n).step_by(2 * width) {
            let middle = (start + width).min(n);
            let end = (middle + width).min(n);
            let (mut left, mut right) = (start, middle);
            for slot in &mut merged[start..end] {
                let from_left = right == end
                    || (left < middle && cmp(&items[order[left]], &items[order[right]])? != Ordering::Greater);
                let from = if from_left { &mut left } else { &mut right };
                *slot = order[*from];
                *from += 1;
            }
        }
        std::mem::swap(&mut order, &mut merged);
        width *= 2;
    }
    for first in 0..n {
        let mut at = first;
        while order[at] != first {
            let from = order[at];
            items.swap(at, from);
            order[at] = at;
            at = from;
        }
        order[at] = at;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// PostgreSQL hash functions (src/common/hashfn.c, Bob Jenkins lookup3)
// ---------------------------------------------------------------------------------------------

#[inline]
fn jmix(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    a = a.wrapping_sub(c);
    a ^= c.rotate_left(4);
    c = c.wrapping_add(b);
    b = b.wrapping_sub(a);
    b ^= a.rotate_left(6);
    a = a.wrapping_add(c);
    c = c.wrapping_sub(b);
    c ^= b.rotate_left(8);
    b = b.wrapping_add(a);
    a = a.wrapping_sub(c);
    a ^= c.rotate_left(16);
    c = c.wrapping_add(b);
    b = b.wrapping_sub(a);
    b ^= a.rotate_left(19);
    a = a.wrapping_add(c);
    c = c.wrapping_sub(b);
    c ^= b.rotate_left(4);
    b = b.wrapping_add(a);
    (a, b, c)
}

#[inline]
fn jfinal(mut a: u32, mut b: u32, mut c: u32) -> (u32, u32, u32) {
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(14));
    a ^= c;
    a = a.wrapping_sub(c.rotate_left(11));
    b ^= a;
    b = b.wrapping_sub(a.rotate_left(25));
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(16));
    a ^= c;
    a = a.wrapping_sub(c.rotate_left(4));
    b ^= a;
    b = b.wrapping_sub(a.rotate_left(14));
    c ^= b;
    c = c.wrapping_sub(b.rotate_left(24));
    (a, b, c)
}

/// Shared body of `hash_bytes` / `hash_bytes_extended`; returns the final (b, c). Seed 0 = no seed.
fn hash_bytes_core(k: &[u8], seed: u64) -> (u32, u32) {
    let len = k.len() as u32;
    let init = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    let mut chunks = k.chunks_exact(12);
    for ch in &mut chunks {
        a = a.wrapping_add(u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]));
        b = b.wrapping_add(u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]));
        c = c.wrapping_add(u32::from_le_bytes([ch[8], ch[9], ch[10], ch[11]]));
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    // Tail: the lowest byte of c is reserved for the length.
    for (i, &byte) in chunks.remainder().iter().enumerate() {
        let v = byte as u32;
        if i < 4 {
            a = a.wrapping_add(v << (8 * i));
        } else if i < 8 {
            b = b.wrapping_add(v << (8 * (i - 4)));
        } else {
            c = c.wrapping_add(v << (8 * (i - 8) + 8));
        }
    }
    let f = jfinal(a, b, c);
    (f.1, f.2)
}

fn hash_u32_core(v: u32, seed: u64) -> (u32, u32) {
    let init = 0x9e37_79b9u32.wrapping_add(4).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        let m = jmix(a, b, c);
        a = m.0;
        b = m.1;
        c = m.2;
    }
    a = a.wrapping_add(v);
    let f = jfinal(a, b, c);
    (f.1, f.2)
}

pub(crate) fn hash_bytes_u32(k: &[u8]) -> u32 {
    hash_bytes_core(k, 0).1
}

pub(crate) fn hash_bytes_u64(k: &[u8], seed: u64) -> u64 {
    let (b, c) = hash_bytes_core(k, seed);
    ((b as u64) << 32) | c as u64
}

pub(crate) fn hash_u32_raw(v: u32) -> u32 {
    hash_u32_core(v, 0).1
}

pub(crate) fn hash_u32_ext_raw(v: u32, seed: u64) -> u64 {
    let (b, c) = hash_u32_core(v, seed);
    ((b as u64) << 32) | c as u64
}

/// PG `hash_bytes_uint32(v)` (Bob Jenkins lookup3 as in `src/common/hashfn.c`) as i32 bits.
// CONTRACT
pub fn pg_hash_uint32(v: u32) -> Result<u32> {
    Ok(hash_u32_raw(v))
}

/// PG `hash_bytes(k, len)`.
// CONTRACT
pub fn pg_hash_bytes(k: &[u8]) -> Result<u32> {
    Ok(hash_bytes_u32(k))
}

/// PG `hash_bytes_uint32_extended(v, seed)`.
// CONTRACT
pub fn pg_hash_uint32_extended(v: u32, seed: u64) -> Result<u64> {
    Ok(hash_u32_ext_raw(v, seed))
}

/// PG `hash_bytes_extended(k, len, seed)`.
// CONTRACT
pub fn pg_hash_bytes_extended(k: &[u8], seed: u64) -> Result<u64> {
    Ok(hash_bytes_u64(k, seed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datum::Interval;
    use crate::numeric::bigdecimal::BigDecimal;
    use std::collections::hash_map::DefaultHasher;
    use std::str::FromStr;

    fn env() -> &'static dyn TypeEnv {
        registry::builtin_env()
    }
    fn num(s: &str) -> Datum {
        Datum::Numeric(Numeric::from_decimal(BigDecimal::from_str(s).unwrap()))
    }
    fn h(ty: TypeId, d: &Datum) -> u64 {
        let mut s = DefaultHasher::new();
        hash_datum(env(), ty, d, &mut s).unwrap();
        s.finish()
    }

    #[test]
    fn containers_have_equality_only_when_their_elements_do() {
        assert!(has_equality(env(), TypeId::INT4.oid));
        assert!(has_equality(env(), oids::XID));
        assert!(!has_default_comparison(env(), oids::XID));
        assert!(!has_equality(env(), oids::POINT));
        assert!(!has_equality(env(), TypeId::JSON.oid));
        let e = require_comparable(env(), oids::BOX, true).unwrap_err();
        assert_eq!(e.message, "could not identify an equality operator for type box");
    }

    #[test]
    fn fallible_sort_is_stable_and_survives_contradictions() {
        let mut items: Vec<(i32, usize)> = [5, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5].into_iter().zip(0..).collect();
        let mut wanted = items.clone();
        wanted.sort_by_key(|x| x.0);
        try_sort_by(&mut items, |a, b| Ok(a.0.cmp(&b.0))).unwrap();
        assert_eq!(items, wanted);
        // Rock, paper, scissors.
        let mut cyclic: Vec<i32> = (0..200).map(|i| i * 7 % 3).collect();
        try_sort_by(&mut cyclic, |a, b| Ok([Ordering::Equal, Ordering::Less, Ordering::Greater][(b - a).rem_euclid(3) as usize]))
            .unwrap();
        assert_eq!(cyclic.iter().filter(|x| **x == 0).count(), 67);
        assert!(try_sort_by(&mut [2, 1], |_, _| Err(PgError::internal("no order"))).is_err());
    }

    #[test]
    fn unknown_record_column_fails_only_when_reached() {
        // PG record_cmp: columns before the unknown one decide first; equal columns reach it and fail.
        let ty = crate::anon_record::record_type(env(), [TypeId::INT4, TypeId::of(oids::UNKNOWN)]).unwrap();
        let row = |n: i32| Datum::record(vec![Datum::Int4(n), Datum::text("a")]);
        assert_eq!(cmp_datums(env(), ty, &row(1), &row(2)).unwrap(), Ordering::Less);
        let e = cmp_datums(env(), ty, &row(1), &row(1)).unwrap_err();
        assert_eq!(e.message, "could not identify a comparison function for type unknown");
        let e = sql_eq(env(), ty, &row(1), &row(1)).unwrap_err();
        assert_eq!(e.message, "could not identify an equality operator for type unknown");
    }

    #[test]
    fn float_order() {
        let t = TypeId::FLOAT8;
        let nan = Datum::Float8(f64::NAN);
        let inf = Datum::Float8(f64::INFINITY);
        assert_eq!(cmp_datums(env(), t, &nan, &inf).unwrap(), Ordering::Greater);
        assert_eq!(cmp_datums(env(), t, &nan, &nan).unwrap(), Ordering::Equal);
        assert_eq!(cmp_datums(env(), t, &Datum::Float8(-0.0), &Datum::Float8(0.0)).unwrap(), Ordering::Equal);
        assert_eq!(h(t, &Datum::Float8(-0.0)), h(t, &Datum::Float8(0.0)));
        assert_eq!(h(t, &nan), h(t, &Datum::Float8(-f64::NAN)));
    }

    #[test]
    fn numeric_eq_and_hash() {
        let t = TypeId::NUMERIC;
        assert_eq!(sql_eq(env(), t, &num("1.0"), &num("1.00")).unwrap(), Some(true));
        assert_eq!(h(t, &num("1.0")), h(t, &num("1.00")));
        assert_eq!(h(t, &num("0.0")), h(t, &num("0")));
        assert_ne!(h(t, &num("1.0")), h(t, &num("1.1")));
    }

    #[test]
    fn bpchar_and_interval() {
        let b = TypeId::BPCHAR;
        assert!(not_distinct(env(), b, &Datum::text("a "), &Datum::text("a")).unwrap());
        assert_eq!(h(b, &Datum::text("a ")), h(b, &Datum::text("a")));
        let t = TypeId::TEXT;
        assert!(!not_distinct(env(), t, &Datum::text("a "), &Datum::text("a")).unwrap());
        let i = TypeId::INTERVAL;
        let m = Datum::Interval(Interval::new(1, 0, 0));
        let d = Datum::Interval(Interval::new(0, 30, 0));
        assert!(not_distinct(env(), i, &m, &d).unwrap());
        assert_eq!(h(i, &m), h(i, &d));
    }

    #[test]
    fn oid_unsigned_and_nulls() {
        assert_eq!(
            cmp_datums(env(), TypeId::OID, &Datum::Oid(4_294_967_295), &Datum::Oid(1)).unwrap(),
            Ordering::Greater
        );
        let t = TypeId::INT4;
        let n = Datum::Null;
        let one = Datum::Int4(1);
        assert_eq!(cmp_datums(env(), t, &n, &one).unwrap(), Ordering::Greater);
        assert_eq!(cmp_datums(env(), t, &n, &n).unwrap(), Ordering::Equal);
        assert_eq!(sql_eq(env(), t, &n, &one).unwrap(), None);
        assert!(not_distinct(env(), t, &n, &n).unwrap());
        assert_eq!(cmp_sort(env(), t, &n, &one, false, true).unwrap(), Ordering::Less);
        assert_eq!(cmp_sort(env(), t, &n, &one, true, true).unwrap(), Ordering::Less);
        assert_eq!(cmp_sort(env(), t, &n, &one, true, false).unwrap(), Ordering::Greater);
        assert_eq!(cmp_sort(env(), t, &Datum::Int4(2), &one, true, false).unwrap(), Ordering::Less);
    }

    #[test]
    fn json_has_no_ordering() {
        let j = Datum::Json("1".into());
        let e = cmp_datums(env(), TypeId::JSON, &j, &j).unwrap_err();
        assert_eq!(e.sqlstate.code(), "42883");
        assert_eq!(e.message, "could not identify an ordering operator for type json");
        let e = sql_eq(env(), TypeId::JSON, &j, &j).unwrap_err();
        assert_eq!(e.message, "could not identify an equality operator for type json");
        assert!(!is_orderable(env(), TypeId::JSON).unwrap());
        // PG: xid has equality but no default btree operator class.
        assert!(!is_orderable(env(), TypeId::of(oids::XID)).unwrap());
        assert!(is_orderable(env(), TypeId::INT4).unwrap());
        assert!(is_orderable(env(), TypeId::TEXT_ARRAY).unwrap());
    }

    #[test]
    fn arrays() {
        let t = TypeId::INT4_ARRAY;
        let a = |v: Vec<Datum>| Datum::array(Array::from_vec(23, v));
        let i = |v: i32| Datum::Int4(v);
        assert_eq!(cmp_datums(env(), t, &a(vec![i(1), i(2)]), &a(vec![i(1), i(2), i(0)])).unwrap(), Ordering::Less);
        assert_eq!(
            cmp_datums(env(), t, &a(vec![i(1), Datum::Null]), &a(vec![i(1), i(2)])).unwrap(),
            Ordering::Greater
        );
        assert!(not_distinct(env(), t, &a(vec![i(1), Datum::Null]), &a(vec![i(1), Datum::Null])).unwrap());
        assert_eq!(h(t, &a(vec![i(1), i(2)])), h(t, &a(vec![i(1), i(2)])));
    }

    #[test]
    fn anonymous_records() {
        let t = TypeId::RECORD;
        let r = |v: Vec<Datum>| Datum::record(v);
        assert_eq!(
            cmp_datums(
                env(),
                t,
                &r(vec![Datum::Int4(1), Datum::Null]),
                &r(vec![Datum::Int4(1), Datum::Text("x".into())])
            )
            .unwrap(),
            Ordering::Greater
        );
        assert!(not_distinct(env(), t, &r(vec![Datum::Int4(1)]), &r(vec![Datum::Int4(1)])).unwrap());
    }

    #[test]
    fn timetz_and_u64() {
        let t = TypeId::TIMETZ;
        // same instant: ordered by zone
        let a = Datum::TimeTz(0, -3600);
        let b = Datum::TimeTz(-3_600_000_000, 0);
        assert_eq!(cmp_datums(env(), t, &a, &b).unwrap(), Ordering::Less);
        let x = TypeId::of(oids::XID8);
        assert_eq!(cmp_datums(env(), x, &Datum::Int8(-1), &Datum::Int8(1)).unwrap(), Ordering::Greater);
    }

    #[test]
    fn jsonb_order() {
        let a = Datum::Jsonb(Jsonb::Null);
        let b = Datum::Jsonb(Jsonb::Bool(false));
        assert_eq!(cmp_datums(env(), TypeId::JSONB, &a, &b).unwrap(), Ordering::Less);
    }

    #[test]
    fn anonymous_records_compare_by_their_shape() {
        let env = crate::registry::builtin_env();
        let ty = anon_record::record_type(env, [TypeId::of(oids::BPCHAR)]).unwrap();
        let row = |s: &str| Datum::record(vec![Datum::Text(s.into())]);
        assert_eq!(cmp_datums(env, ty, &row("a "), &row("a")).unwrap(), Ordering::Equal);
    }

    #[test]
    fn enum_order_needs_labels() {
        // BuiltinTypeEnv has no user enums; exercised centrally with a catalog-backed env.
        assert!(is_orderable(env(), TypeId::BOOL).unwrap());
    }

    #[test]
    fn pg_hash_fixtures() {
        assert_eq!(pg_hash_uint32(1).unwrap() as i32, -1905060026);
        assert_eq!(pg_hash_bytes(b"abc").unwrap() as i32, -785388649);
        assert_eq!(pg_hash_uint32_extended(1, 0).unwrap() as i64, -3670598878359251130);
        let _ = pg_hash_bytes(b"hello world, this is longer than twelve").unwrap();
        assert_ne!(pg_hash_bytes_extended(b"abc", 7).unwrap(), pg_hash_bytes_extended(b"abc", 0).unwrap());
        assert_eq!(pg_hash_bytes_extended(b"abc", 0).unwrap() as u32, pg_hash_bytes(b"abc").unwrap());
    }
}
