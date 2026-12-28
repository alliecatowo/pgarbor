//! Type input/output dispatch (TYPE-01, TYPE-15): text and binary I/O for any type OID.
//!
//! ```ignore
//! let cfg = IoConfig::default();
//! let ctx = IoCtx::new(registry::builtin_env(), &cfg);
//! let d = io::input(&ctx, TypeId::INT4, "42")?;           // Datum::Int4(42)
//! assert_eq!(io::output(&ctx, TypeId::INT4, &d)?, "42");
//! let bytes = io::send(&ctx, TypeId::INT4, &d)?;          // [0,0,0,42]
//! ```
//!
//! Contract for every family module (`scalar::bool`, `scalar::int`, `scalar::float`,
//! `scalar::oid_types`, `numeric::io`, `text::io`, `bytea`, `uuid`, `datetime::{date,time,timestamp,interval}`,
//! `json::io`, `array::io`, `record`, `enum_type`, `extra_types`), each exporting:
//! ```ignore
//! pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum>;     // PG typinput; applies ty.typmod
//! pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String>; // PG typoutput
//! pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum>;  // PG typreceive; applies ty.typmod
//! pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>>; // PG typsend
//! ```
//! `ty.oid` tells a family which member type is meant (e.g. int2 vs int4). NULL never reaches
//! these functions: callers handle SQL NULL (the wire sends length -1); passing `Datum::Null` to
//! `output`/`send` is an internal error. Binary formats are PostgreSQL's network byte order formats
//! (`*send`/`*recv` in PG source); `recv` must consume the WHOLE buffer, otherwise 22P03
//! `incorrect binary data format` (use `invalid_binary("")`; the wire layer reports PG's
//! "incorrect binary data format in bind parameter N", also 22P03).
//!
//! CONTRACT: the public functions of this file are frozen (v1). This file is fully implemented
//! (routing only); behavior lives in the family modules.
use crate::context::IoCtx;
use crate::datum::{Datum, TypeId};
use crate::registry::{self, TypeInfo};
use crate::{array, bytea, datetime, enum_type, extra_types, json, numeric, range, record, scalar, text, uuid, xml};
use crate::catalog_data::{BuiltinType, TYPES};
use pgarbor_common::{PgError, Result, FIRST_NORMAL_OID};

/// Implementation family of a type, decided by its `typinput` routine name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoFamily {
    Bool,
    Int,
    Float,
    Numeric,
    OidLike,
    Text,
    Bytea,
    Uuid,
    Date,
    Time,
    Timestamp,
    Interval,
    Json,
    Xml,
    Array,
    Record,
    Enum,
    Domain,
    Range,
    Multirange,
    Void,
    Other,
}

/// Family for a type's `typinput` routine name.
pub fn family_of(info: &TypeInfo) -> IoFamily {
    match info.input {
        "boolin" => IoFamily::Bool,
        "int2in" | "int4in" | "int8in" => IoFamily::Int,
        "float4in" | "float8in" => IoFamily::Float,
        "numeric_in" => IoFamily::Numeric,
        "oidin" | "xidin" | "cidin" | "xid8in" | "regprocin" | "regprocedurein" | "regoperin"
        | "regoperatorin" | "regclassin" | "regtypein" | "regrolein" | "regnamespacein"
        | "regcollationin" | "regconfigin" | "regdictionaryin" | "int2vectorin" | "oidvectorin"
        | "pg_lsn_in" => IoFamily::OidLike,
        "hstore_in" | "textin" | "varcharin" | "bpcharin" | "namein" | "charin" | "unknownin" | "cstring_in"
        | "pg_node_tree_in" => IoFamily::Text,
        "byteain" => IoFamily::Bytea,
        "uuid_in" => IoFamily::Uuid,
        "date_in" => IoFamily::Date,
        "time_in" | "timetz_in" => IoFamily::Time,
        "timestamp_in" | "timestamptz_in" => IoFamily::Timestamp,
        "interval_in" => IoFamily::Interval,
        "json_in" | "jsonb_in" => IoFamily::Json,
        "xml_in" => IoFamily::Xml,
        "array_in" => IoFamily::Array,
        "record_in" => IoFamily::Record,
        "enum_in" => IoFamily::Enum,
        "domain_in" => IoFamily::Domain,
        "range_in" => IoFamily::Range,
        "multirange_in" => IoFamily::Multirange,
        "void_in" => IoFamily::Void,
        _ => IoFamily::Other,
    }
}

/// The type's `pg_type` shape, and the type whose I/O module does the conversion: a user base type
/// (`CREATE TYPE x (INPUT = ..)`) stores the values of the builtin type its input function belongs to.
fn info_for(ctx: &IoCtx, ty: TypeId) -> Result<(TypeInfo, TypeId)> {
    let info = registry::type_info(ctx.env, ty.oid)?;
    if ty.oid < FIRST_NORMAL_OID || info.typtype != b'b' || info.input == "array_in" {
        return Ok((info, ty));
    }
    // An extension type's values are held as text.
    if crate::contrib::io_name(info.input).is_some() {
        return Ok((info, TypeId::of(crate::oids::TEXT)));
    }
    if let Some(native) = crate::native_io::by_input(info.input) {
        return Ok((info, TypeId::of(native.physical)));
    }
    let physical = builtin_with_input(info.input)
        .ok_or_else(|| PgError::internal(format!("type {} has unknown input function {}", ty.oid, info.input)))?;
    if (info.len, info.byval) != (physical.len, physical.byval) {
        return Err(PgError::unimplemented(
            "CAT-18",
            format!("values of a base type whose layout differs from the values of its input function \"{}\"", info.input),
        ));
    }
    // The input function reads the modifier when the type takes it from that function's own type.
    let typmod = if ctx.env.typmod_like(ty.oid) == physical.oid { ty.typmod } else { -1 };
    Ok((info, TypeId::new(physical.oid, typmod)))
}

/// The builtin base type, not an array, whose `typinput` is `input`.
pub fn builtin_with_input(input: &str) -> Option<&'static BuiltinType> {
    if input == "array_in" {
        return None;
    }
    TYPES.iter().find(|t| t.typtype == b'b' && t.input == input)
}

/// Domain → (base type with the domain's typmod unless the caller supplied one).
fn domain_base(ctx: &IoCtx, ty: TypeId) -> TypeId {
    let (base, tm) = registry::base_type_and_typmod(ctx.env, ty.oid, ty.typmod);
    TypeId::new(base, if ty.typmod >= 0 { ty.typmod } else { tm })
}

fn null_error(what: &str) -> PgError {
    PgError::internal(format!("{what} called with a NULL datum"))
}

/// Text input (PG `typinput`, e.g. `int4in`), applying `ty.typmod` (varchar length, numeric scale, ...).
/// Domain constraints (NOT NULL / CHECK) are NOT checked here: the executor checks them.
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    let orig_typmod = ty.typmod;
    let (info, ty) = info_for(ctx, ty)?;
    // PG `pg_node_tree_in`: only the server makes these values.
    if info.input == "pg_node_tree_in" {
        return Err(PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "cannot accept a value of type pg_node_tree"));
    }
    if let Some(native) = crate::native_io::by_input(info.input) {
        return (native.parse)(s);
    }
    if crate::contrib::io_name(info.input).is_some() {
        let datum = crate::contrib::input(info.input, &info.name, s)?;
        if orig_typmod >= 0 && crate::contrib::vector::is_vector_input(info.input) {
            if let Datum::Text(ref t) = datum {
                crate::contrib::vector::check_vector_typmod_text(info.input, t, orig_typmod)?;
            }
        }
        return Ok(datum);
    }
    match family_of(&info) {
        IoFamily::Bool => scalar::bool::input(ctx, ty, s),
        IoFamily::Int => scalar::int::input(ctx, ty, s),
        IoFamily::Float => scalar::float::input(ctx, ty, s),
        IoFamily::Numeric => numeric::io::input(ctx, ty, s),
        IoFamily::OidLike => scalar::oid_types::input(ctx, ty, s),
        IoFamily::Text => text::io::input(ctx, ty, s),
        IoFamily::Bytea => bytea::input(ctx, ty, s),
        IoFamily::Uuid => uuid::input(ctx, ty, s),
        IoFamily::Date => datetime::date::input(ctx, ty, s),
        IoFamily::Time => datetime::time::input(ctx, ty, s),
        IoFamily::Timestamp => datetime::timestamp::input(ctx, ty, s),
        IoFamily::Interval => datetime::interval::input(ctx, ty, s),
        IoFamily::Json => json::io::input(ctx, ty, s),
        IoFamily::Xml => xml::input(ctx, ty, s),
        IoFamily::Array => array::io::input(ctx, ty, s),
        IoFamily::Record => record::input(ctx, ty, s),
        IoFamily::Enum => enum_type::input(ctx, ty, s),
        IoFamily::Domain => input(ctx, domain_base(ctx, ty), s),
        IoFamily::Range => range::io::range_input(ctx, ty, s),
        IoFamily::Multirange => range::io::multirange_input(ctx, ty, s),
        IoFamily::Void => Ok(Datum::Null),
        IoFamily::Other => extra_types::input(ctx, ty, s),
    }
}

/// Text output (PG `typoutput`) under `ctx.config` (DateStyle, IntervalStyle, extra_float_digits, ...).
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    if d.is_null() {
        return Err(null_error("type output"));
    }
    let (info, ty) = info_for(ctx, ty)?;
    if let Some(native) = crate::native_io::by_input(info.input) {
        return (native.print)(d);
    }
    if let (Some(symbol), Datum::Text(value)) = (crate::contrib::io_name(info.input), d) {
        return crate::contrib::output(symbol, value, ctx.config);
    }
    match family_of(&info) {
        IoFamily::Bool => scalar::bool::output(ctx, ty, d),
        IoFamily::Int => scalar::int::output(ctx, ty, d),
        IoFamily::Float => scalar::float::output(ctx, ty, d),
        IoFamily::Numeric => numeric::io::output(ctx, ty, d),
        IoFamily::OidLike => scalar::oid_types::output(ctx, ty, d),
        IoFamily::Text => text::io::output(ctx, ty, d),
        IoFamily::Bytea => bytea::output(ctx, ty, d),
        IoFamily::Uuid => uuid::output(ctx, ty, d),
        IoFamily::Date => datetime::date::output(ctx, ty, d),
        IoFamily::Time => datetime::time::output(ctx, ty, d),
        IoFamily::Timestamp => datetime::timestamp::output(ctx, ty, d),
        IoFamily::Interval => datetime::interval::output(ctx, ty, d),
        IoFamily::Json => json::io::output(ctx, ty, d),
        IoFamily::Xml => xml::text_output(ctx, ty, d),
        IoFamily::Array => array::io::output(ctx, ty, d),
        IoFamily::Record => record::output(ctx, ty, d),
        IoFamily::Enum => enum_type::output(ctx, ty, d),
        IoFamily::Domain => output(ctx, domain_base(ctx, ty), d),
        IoFamily::Range => range::io::range_output(ctx, d),
        IoFamily::Multirange => range::io::multirange_output(ctx, d),
        IoFamily::Void => Ok(String::new()),
        IoFamily::Other => extra_types::output(ctx, ty, d),
    }
}

/// Binary input (PG `typreceive`), applying `ty.typmod`.
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let orig_typmod = ty.typmod;
    let (info, ty) = info_for(ctx, ty)?;
    if crate::contrib::io_name(info.input).is_some() {
        let datum = crate::contrib::recv(info.input, &info.name, buf)?;
        if orig_typmod >= 0 && crate::contrib::vector::is_vector_input(info.input) {
            if let Datum::Text(ref t) = datum {
                crate::contrib::vector::check_vector_typmod_text(info.input, t, orig_typmod)?;
            }
        }
        return Ok(datum);
    }
    // A fixed-size receive function reads its fields, then the caller finds what is left over.
    if let Some(size) = fixed_receive_size(&info.receive, buf.len()) {
        if buf.len() < size {
            // These read byte by byte, so running out is reported as the byte reader does.
            let bytewise = matches!(&*info.receive, "boolrecv" | "macaddr_recv" | "macaddr8_recv");
            let message = if bytewise { "no data left in message" } else { "insufficient data left in message" };
            return Err(PgError::new(pgarbor_common::SqlState::PROTOCOL_VIOLATION, message));
        }
        if buf.len() > size {
            recv(ctx, ty, &buf[..size])?;
            return Err(invalid_binary(""));
        }
    }
    match family_of(&info) {
        IoFamily::Bool => scalar::bool::recv(ctx, ty, buf),
        IoFamily::Int => scalar::int::recv(ctx, ty, buf),
        IoFamily::Float => scalar::float::recv(ctx, ty, buf),
        IoFamily::Numeric => numeric::io::recv(ctx, ty, buf),
        IoFamily::OidLike => scalar::oid_types::recv(ctx, ty, buf),
        IoFamily::Text => text::io::recv(ctx, ty, buf),
        IoFamily::Bytea => bytea::recv(ctx, ty, buf),
        IoFamily::Uuid => uuid::recv(ctx, ty, buf),
        IoFamily::Date => datetime::date::recv(ctx, ty, buf),
        IoFamily::Time => datetime::time::recv(ctx, ty, buf),
        IoFamily::Timestamp => datetime::timestamp::recv(ctx, ty, buf),
        IoFamily::Interval => datetime::interval::recv(ctx, ty, buf),
        IoFamily::Json => json::io::recv(ctx, ty, buf),
        IoFamily::Xml => xml::recv(ctx, ty, buf),
        IoFamily::Array => array::io::recv(ctx, ty, buf),
        IoFamily::Record => record::recv(ctx, ty, buf),
        IoFamily::Enum => enum_type::recv(ctx, ty, buf),
        IoFamily::Domain => recv(ctx, domain_base(ctx, ty), buf),
        IoFamily::Range => range::io::range_recv(ctx, ty, buf),
        IoFamily::Multirange => range::io::multirange_recv(ctx, ty, buf),
        IoFamily::Void => Ok(Datum::Null),
        IoFamily::Other => extra_types::recv(ctx, ty, buf),
    }
}

/// Bytes read by the receive function `symbol`, when that does not depend on the value.
fn fixed_receive_size(symbol: &str, len: usize) -> Option<usize> {
    Some(match symbol {
        "boolrecv" => 1,
        "int2recv" => 2,
        "int4recv" | "float4recv" | "oidrecv" | "xidrecv" | "cidrecv" | "date_recv" | "regprocrecv"
        | "regprocedurerecv" | "regoperrecv" | "regoperatorrecv" | "regclassrecv" | "regtyperecv"
        | "regconfigrecv" | "regdictionaryrecv" | "regrolerecv" | "regnamespacerecv" | "regcollationrecv" => 4,
        "tidrecv" | "macaddr_recv" => 6,
        // Six bytes only when the whole message is six bytes (PG `macaddr8_recv`: `buf->len == 6`).
        "macaddr8_recv" => if len == 6 { 6 } else { 8 },
        "int8recv" | "float8recv" | "xid8recv" | "time_recv" | "timestamp_recv" | "timestamptz_recv"
        | "cash_recv" | "pg_lsn_recv" => 8,
        "timetz_recv" => 12,
        "interval_recv" | "uuid_recv" | "point_recv" => 16,
        "line_recv" | "circle_recv" => 24,
        "lseg_recv" | "box_recv" => 32,
        _ => return None,
    })
}

/// [`recv`] for a range bound, where PG does not mind bytes a fixed-size receive function leaves.
pub(crate) fn recv_leading(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let (info, _) = info_for(ctx, ty)?;
    let size = fixed_receive_size(&info.receive, buf.len()).filter(|size| *size < buf.len());
    recv(ctx, ty, &buf[..size.unwrap_or(buf.len())])
}

/// Whether `error` says a receive function left bytes unread. Whoever handed it the bytes reports
/// that in its own words.
pub fn is_unread_binary(error: &PgError) -> bool {
    error.sqlstate == pgarbor_common::SqlState::INVALID_BINARY_REPRESENTATION
        && error.message == "incorrect binary data format"
}

/// Binary output (PG `typsend`).
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    if d.is_null() {
        return Err(null_error("type send"));
    }
    let (info, ty) = info_for(ctx, ty)?;
    if let (Some(symbol), Datum::Text(value)) = (crate::contrib::io_name(info.input), d) {
        return crate::contrib::send(symbol, &info.name, value);
    }
    match family_of(&info) {
        IoFamily::Bool => scalar::bool::send(ctx, ty, d),
        IoFamily::Int => scalar::int::send(ctx, ty, d),
        IoFamily::Float => scalar::float::send(ctx, ty, d),
        IoFamily::Numeric => numeric::io::send(ctx, ty, d),
        IoFamily::OidLike => scalar::oid_types::send(ctx, ty, d),
        IoFamily::Text => text::io::send(ctx, ty, d),
        IoFamily::Bytea => bytea::send(ctx, ty, d),
        IoFamily::Uuid => uuid::send(ctx, ty, d),
        IoFamily::Date => datetime::date::send(ctx, ty, d),
        IoFamily::Time => datetime::time::send(ctx, ty, d),
        IoFamily::Timestamp => datetime::timestamp::send(ctx, ty, d),
        IoFamily::Interval => datetime::interval::send(ctx, ty, d),
        IoFamily::Json => json::io::send(ctx, ty, d),
        IoFamily::Xml => xml::send(ctx, ty, d),
        IoFamily::Array => array::io::send(ctx, ty, d),
        IoFamily::Record => record::send(ctx, ty, d),
        IoFamily::Enum => enum_type::send(ctx, ty, d),
        IoFamily::Domain => send(ctx, domain_base(ctx, ty), d),
        IoFamily::Range => range::io::range_send(ctx, d),
        IoFamily::Multirange => range::io::multirange_send(ctx, d),
        IoFamily::Void => Ok(Vec::new()),
        IoFamily::Other => extra_types::send(ctx, ty, d),
    }
}

/// Output for possibly-NULL values: `None` for SQL NULL.
pub fn output_opt(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Option<String>> {
    if d.is_null() { Ok(None) } else { output(ctx, ty, d).map(Some) }
}

/// Standard 22P02 error: `invalid input syntax for type <typname>: "<input>"`.
/// `type_display` is the SQL display name used by PG (e.g. "integer", "double precision", "boolean").
pub fn invalid_input_syntax(type_display: &str, input: &str) -> PgError {
    PgError::new(
        pgarbor_common::SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for type {type_display}: \"{input}\""),
    )
}

/// A fixed-width binary value, read the way PostgreSQL's receive functions and Bind do it: too few
/// bytes is 08P01 `insufficient data left in message`, and bytes left over are 22P03.
pub fn fixed<const N: usize>(buf: &[u8]) -> Result<[u8; N]> {
    if buf.len() < N {
        return Err(pgarbor_common::PgError::new(
            pgarbor_common::SqlState::PROTOCOL_VIOLATION,
            "insufficient data left in message",
        ));
    }
    <[u8; N]>::try_from(buf).map_err(|_| invalid_binary(""))
}

/// The single bytes of a binary value that PostgreSQL reads one `pq_getmsgbyte` at a time: a short
/// message is `no data left in message`.
pub fn bytes<const N: usize>(buf: &[u8]) -> Result<[u8; N]> {
    if buf.len() < N {
        return Err(no_data_left());
    }
    fixed(buf)
}

/// 08P01 of `pq_getmsgbyte` at the end of a message.
pub fn no_data_left() -> PgError {
    PgError::new(pgarbor_common::SqlState::PROTOCOL_VIOLATION, "no data left in message")
}

/// Standard 22P03 error for malformed binary input (`incorrect binary data format`).
pub fn invalid_binary(what: &str) -> PgError {
    PgError::new(pgarbor_common::SqlState::INVALID_BINARY_REPRESENTATION, format!("incorrect binary data format{what}"))
}

#[cfg(test)]
mod binary_length_tests {
    #[test]
    fn short_and_long_values_differ() {
        assert_eq!(super::fixed::<2>(&[1]).unwrap_err().message, "insufficient data left in message");
        assert_eq!(super::fixed::<2>(&[1, 2, 3]).unwrap_err().message, "incorrect binary data format");
        assert_eq!(super::bytes::<1>(&[]).unwrap_err().message, "no data left in message");
    }

    #[test]
    fn macaddr8_width_is_six_only_for_a_six_byte_message() {
        // PG macaddr8_recv reads 6 bytes when the message is 6 long, otherwise 8: 7 bytes runs out.
        let width = |len: usize| super::fixed_receive_size("macaddr8_recv", len);
        assert_eq!(width(6), Some(6));
        assert_eq!(width(7), Some(8));
        assert_eq!(width(8), Some(8));
        assert_eq!(width(9), Some(8));
    }
}
