//! Record / composite values: I/O and row comparison (TYPE-01, TYPE-15). Lease TYP-40.
//!
//! PG18 reference: `src/backend/utils/adt/rowtypes.c` (`record_in`, `record_out`, `record_recv`,
//! `record_send`, `record_cmp`, `record_eq`, `record_image_*`, `hash_record`).
//! Field types: for a named composite type `ty.oid` → `ctx.env.composite_fields(ty.oid)` (dropped
//! fields are stored as `Datum::Null` and skipped by I/O); for anonymous `record` (2249) the field types
//! cannot be known from the Datum: `output_record` takes them explicitly (the executor knows them),
//! and `input` of plain `record` → 0A000 `input of anonymous composite types is not implemented` (PG text).
//!
//! Text output: `(1,"a b",)` — fields separated by `,`, NULL = nothing, a field is double-quoted if it is
//! empty or contains `"` `\` `(` `)` `,` or whitespace; inside quotes `"` → `""` and `\` → `\\`.
//! Oracle: `row(1,'a b',null)` → `(1,"a b",)`.
//! Text input: `(f1,f2,...)`; unquoted field text is passed VERBATIM (whitespace included) to the field
//! type's input function (`'( 1 , x y )'` → a = 1 (int4in trims), b = `' x y '`); an empty unquoted
//! field is NULL, `""` is the empty string; inside quotes `""` is a quote and backslash escapes the next
//! char. Errors 22P02 `malformed record literal: "<input>"` with DETAIL `Too few columns.` /
//! `Too many columns.` / `Missing left parenthesis.` / `Junk after right parenthesis.` /
//! `Unexpected end of input.` (all oracle-verified).
//! Binary: `nfields: i32`, per non-dropped field `type_oid: u32, len: i32 (-1 NULL), bytes`.
//!
//! Owned procs (ImplModule::Record): `record_eq record_ne record_lt record_le record_gt record_ge
//! btrecordcmp record_larger record_smaller` (column-wise with the column types' default btree
//! ordering; NULLs sort after non-NULLs, NULL = NULL for ordering purposes; comparing records with
//! different column counts → 42804 `cannot compare record types with different numbers of columns`),
//! `record_image_*`/`btrecordimagecmp` (binary image comparison: compare `tuple::encode_value` bytes),
//! `hash_record(_extended)`. Field types come from `ctx.arg_types` (composite) — for anonymous records
//! the binder must supply a resolvable type; otherwise 42883 `could not identify an equality operator
//! for type unknown` (oracle text for `(1,null)::record = (1,null)::record`).
use crate::anon_record;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, IoCtx};
use crate::datum::{type_mismatch, Datum, Record, TypeId};
use crate::func::{FuncImpl, ScalarFn};
use crate::io;
use crate::names;
use crate::oids;
use crate::record_version;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::borrow::Cow;

/// PG `FirstGenbkiObjectId`: type OIDs below this are built-in.
const FIRST_GENBKI_OBJECT_ID: Oid = 10000;

/// `record_out` with explicit field types (works for anonymous records).
// CONTRACT
#[allow(unused_variables)]
pub fn output_record(ctx: &IoCtx, field_types: &[TypeId], values: &[Datum]) -> Result<String> {
    if field_types.len() != values.len() {
        return Err(PgError::internal(format!(
            "record has {} values but {} field types",
            values.len(),
            field_types.len()
        )));
    }
    let mut parts = Vec::with_capacity(values.len());
    for (ty, v) in field_types.iter().zip(values.iter()) {
        parts.push(io::output_opt(ctx, *ty, v)?);
    }
    Ok(format_record(&parts))
}

/// `record_in` for a named composite type.
#[allow(unused_variables)]
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    if ty.oid == oids::RECORD {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "input of anonymous composite types is not implemented",
        ));
    }
    let fields = ctx
        .env
        .composite_fields(ty.oid)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for composite type {}", ty.oid)))?;
    let b = s.as_bytes();
    // C-string view: past the end (or a NUL byte) reads as 0.
    let at = |i: usize| -> u8 { b.get(i).copied().unwrap_or(0) };
    let mut p = 0usize;
    while at(p) != 0 && is_c_space(at(p)) {
        p += 1;
    }
    if at(p) != b'(' {
        return Err(malformed(s, "Missing left parenthesis."));
    }
    p += 1;
    let mut values = vec![Datum::Null; fields.len()];
    let mut need_comma = false;
    for (i, f) in fields.iter().enumerate() {
        if f.dropped {
            continue;
        }
        if need_comma {
            if at(p) == b',' {
                p += 1;
            } else {
                return Err(malformed(s, "Too few columns."));
            }
        }
        need_comma = true;
        if at(p) == b',' || at(p) == b')' {
            // empty unquoted field: NULL
            continue;
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut inquote = false;
        while inquote || !(at(p) == b',' || at(p) == b')') {
            let ch = at(p);
            p += 1;
            if ch == 0 {
                return Err(malformed(s, "Unexpected end of input."));
            }
            if ch == b'\\' {
                let next = at(p);
                if next == 0 {
                    return Err(malformed(s, "Unexpected end of input."));
                }
                buf.push(next);
                p += 1;
            } else if ch == b'"' {
                if !inquote {
                    inquote = true;
                } else if at(p) == b'"' {
                    buf.push(b'"');
                    p += 1;
                } else {
                    inquote = false;
                }
            } else {
                buf.push(ch);
            }
        }
        let text = String::from_utf8(buf).map_err(|_| PgError::internal("record field is not valid UTF-8"))?;
        values[i] = io::input(ctx, f.type_id, &text)?;
    }
    if at(p) != b')' {
        return Err(malformed(s, "Too many columns."));
    }
    p += 1;
    while at(p) != 0 && is_c_space(at(p)) {
        p += 1;
    }
    if at(p) != 0 {
        return Err(malformed(s, "Junk after right parenthesis."));
    }
    Ok(Datum::Record(record_version::stamped(ctx.env, ty.oid, values)))
}

/// `record_out` for a named composite type (fields from `ctx.env`).
#[allow(unused_variables)]
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    let vals = record_values(d)?;
    let ty = own_type(ty, vals);
    if ty.oid == oids::RECORD {
        // Anonymous record (`ROW(1, 'x')`): each field prints as its type in the registered shape, else
        // as its datum's natural type; fields with neither stay unsupported.
        let shape = crate::anon_record::field_types(ctx.env, ty).filter(|fields| fields.len() == vals.len());
        // What the value was made as comes first: a function's `record` result need not be what it declares.
        let made = vals
            .shape()
            .and_then(|typmod| crate::anon_record::field_types(ctx.env, TypeId::new(oids::RECORD, typmod)))
            .filter(|fields| fields.len() == vals.len());
        let mut parts = Vec::with_capacity(vals.len());
        for (i, v) in vals.iter().enumerate() {
            if v.is_null() {
                parts.push(None);
                continue;
            }
            let known = |fields: &Option<std::sync::Arc<[TypeId]>>| {
                fields.as_ref().map(|fields| fields[i]).filter(|t| t.oid != oids::UNKNOWN)
            };
            let declared = known(&made).or_else(|| known(&shape));
            let tid = declared
                .or_else(|| natural_type(v))
                .or_else(|| match v {
                    Datum::Array(a) => crate::registry::array_type_of(ctx.env, a.elem).map(TypeId::of),
                    _ => None,
                })
                .ok_or_else(|| {
                PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "output of anonymous composite types requires field types")
            })?;
            parts.push(Some(io::output(ctx, tid, v)?));
        }
        return Ok(format_record(&parts));
    }
    // Attributes added since the value was made read as NULL.
    let vals = record_version::readable(ctx.env, ctx.config.composite_mismatch, ty.oid, vals)?;
    let mut parts = Vec::with_capacity(vals.len());
    for (field, v) in record_version::attributes(ctx.env, ty.oid, &vals)? {
        parts.push(io::output_opt(ctx, field.type_id, v)?);
    }
    Ok(format_record(&parts))
}

/// The type a datum prints as inside an anonymous record (`None` when the variant alone does not
/// determine one).
pub(crate) fn natural_type(d: &Datum) -> Option<TypeId> {
    Some(match d {
        Datum::Bool(_) => TypeId::BOOL,
        Datum::Int2(_) => TypeId::INT2,
        Datum::Int4(_) => TypeId::INT4,
        Datum::Int8(_) => TypeId::INT8,
        Datum::Float4(_) => TypeId::FLOAT4,
        Datum::Float8(_) => TypeId::FLOAT8,
        Datum::Numeric(_) => TypeId::NUMERIC,
        // The role OIDs mark an `aclitem`, which must be written with its own output function.
        Datum::Text(s) if crate::extra_types::is_acl_value(s) => TypeId::of(crate::oids::ACLITEM),
        Datum::Text(_) => TypeId::TEXT,
        Datum::Bytea(_) => TypeId::BYTEA,
        Datum::Bits(_) => TypeId::of(crate::oids::BIT),
        Datum::TsVector(_) => TypeId::of(crate::oids::TSVECTOR),
        Datum::TsQuery(_) => TypeId::of(crate::oids::TSQUERY),
        Datum::Uuid(_) => TypeId::UUID,
        Datum::Date(_) => TypeId::DATE,
        Datum::Time(_) => TypeId::TIME,
        Datum::TimeTz(..) => TypeId::TIMETZ,
        Datum::Timestamp(_) => TypeId::TIMESTAMP,
        Datum::TimestampTz(_) => TypeId::TIMESTAMPTZ,
        Datum::Interval(_) => TypeId::INTERVAL,
        Datum::Json(_) => TypeId::JSON,
        Datum::Jsonb(_) => TypeId::JSONB,
        Datum::Oid(_) => TypeId::OID,
        Datum::Char(_) => TypeId::CHAR,
        Datum::Record(_) => TypeId::RECORD,
        Datum::Range(r) => TypeId::of(r.type_oid),
        Datum::Multirange(m) => TypeId::of(m.type_oid),
        Datum::Geo(geo) => TypeId::of(geo.type_oid()),
        Datum::Inet(_) => TypeId::of(crate::oids::INET),
        Datum::MacAddr(_) => TypeId::of(crate::oids::MACADDR),
        Datum::MacAddr8(_) => TypeId::of(crate::oids::MACADDR8),
        Datum::Null | Datum::Array(_) => return None,
    })
}

/// `record_recv`.
#[allow(unused_variables)]
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    if ty.oid == oids::RECORD {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "input of anonymous composite types is not implemented",
        ));
    }
    let fields = ctx
        .env
        .composite_fields(ty.oid)
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for composite type {}", ty.oid)))?;
    let mut r = Reader { buf, pos: 0 };
    let usercols = r.i32()?;
    let validcols = fields.iter().filter(|f| !f.dropped).count();
    if i64::from(usercols) != validcols as i64 {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("wrong number of columns: {usercols}, expected {validcols}"),
        ));
    }
    let mut values = vec![Datum::Null; fields.len()];
    for (i, f) in fields.iter().enumerate() {
        if f.dropped {
            continue;
        }
        let coltype = r.u32()?;
        if coltype != f.type_id.oid && coltype < FIRST_GENBKI_OBJECT_ID && f.type_id.oid < FIRST_GENBKI_OBJECT_ID {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!(
                    "binary data has type {coltype} ({}) instead of expected {} ({}) in record column {}",
                    names::display_name(ctx.env, coltype),
                    f.type_id.oid,
                    names::display_name(ctx.env, f.type_id.oid),
                    i + 1
                ),
            ));
        }
        let itemlen = r.i32()?;
        if itemlen < -1 || i64::from(itemlen) > r.remaining() as i64 {
            return Err(PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, "insufficient data left in message"));
        }
        if itemlen == -1 {
            continue;
        }
        let bytes = r.take(itemlen as usize)?;
        values[i] = io::recv(ctx, f.type_id, bytes).map_err(|e| {
            if !io::is_unread_binary(&e) {
                return e;
            }
            let message = format!("improper binary format in record column {}", i + 1);
            PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, message)
        })?;
    }
    if r.remaining() > 0 {
        return Err(io::invalid_binary(""));
    }
    Ok(Datum::Record(record_version::stamped(ctx.env, ty.oid, values)))
}

/// `record_send`.
#[allow(unused_variables)]
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let vals = record_values(d)?;
    let ty = own_type(ty, vals);
    if ty.oid == oids::RECORD {
        // An anonymous row carries its field types in its registered shape (`ROW(1, 'x')`), an unknown
        // field included: PG sends it with unknown's own send routine.
        let shape = crate::anon_record::field_types(ctx.env, ty).filter(|fields| fields.len() == vals.len());
        let Some(fields) = shape else {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "output of anonymous composite types requires field types",
            ));
        };
        let pairs: Vec<(TypeId, &Datum)> = fields.iter().copied().zip(vals).collect();
        return send_fields(ctx, &pairs);
    }
    let vals = record_version::readable(ctx.env, ctx.config.composite_mismatch, ty.oid, vals)?;
    let fields = record_version::attributes(ctx.env, ty.oid, &vals)?;
    let pairs: Vec<(TypeId, &Datum)> = fields.iter().map(|(f, v)| (f.type_id, *v)).collect();
    send_fields(ctx, &pairs)
}

/// The binary body of `record_send`: the field count, then per field its type OID and its bytes
/// (length -1 for NULL).
fn send_fields(ctx: &IoCtx, pairs: &[(TypeId, &Datum)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(&(pairs.len() as i32).to_be_bytes());
    for &(tid, v) in pairs {
        out.extend_from_slice(&tid.oid.to_be_bytes());
        if v.is_null() {
            out.extend_from_slice(&(-1i32).to_be_bytes());
            continue;
        }
        let bytes = io::send(ctx, tid, v)?;
        out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

/// Function registry hook (see `crate::func`).
#[allow(unused_variables)]
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "record_eq" => record_eq,
        "record_ne" => record_ne,
        "record_lt" => record_lt,
        "record_le" => record_le,
        "record_gt" => record_gt,
        "record_ge" => record_ge,
        "btrecordcmp" => btrecordcmp,
        "record_larger" => record_larger,
        "record_smaller" => record_smaller,
        "record_image_eq" => record_image_eq,
        "record_image_ne" => record_image_ne,
        "record_image_lt" => record_image_lt,
        "record_image_gt" => record_image_gt,
        "record_image_le" => record_image_le,
        "record_image_ge" => record_image_ge,
        "btrecordimagecmp" => btrecordimagecmp,
        "hash_record" => hash_record,
        "hash_record_extended" => hash_record_extended,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a Record-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-40", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Helpers: text format, field typing, errors
// ---------------------------------------------------------------------------------------------

/// C-locale `isspace`.
fn is_c_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// 22P02 `malformed record literal: "<input>"` with a DETAIL line.
fn malformed(s: &str, detail: &str) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("malformed record literal: \"{s}\"")).with_detail(detail)
}

/// Assemble `record_out` text from per-field text (`None` = SQL NULL).
fn format_record(parts: &[Option<String>]) -> String {
    let mut out = String::from("(");
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if let Some(v) = part {
            let quote = v.is_empty()
                || v.bytes().any(|c| matches!(c, b'"' | b'\\' | b'(' | b')' | b',') || is_c_space(c));
            if quote {
                out.push('"');
            }
            for ch in v.chars() {
                if ch == '"' || ch == '\\' {
                    out.push(ch);
                }
                out.push(ch);
            }
            if quote {
                out.push('"');
            }
        }
    }
    out.push(')');
    out
}

fn record_values(d: &Datum) -> Result<&Record> {
    match d {
        Datum::Record(v) => Ok(v),
        other => Err(type_mismatch("Record", other)),
    }
}

fn record_pair<'a>(a: &'a Datum, b: &'a Datum) -> Result<(&'a Record, &'a Record)> {
    Ok((record_values(a)?, record_values(b)?))
}

/// `ty` of a value, or the type it was made as where it is seen as `record`.
fn own_type(ty: TypeId, value: &Record) -> TypeId {
    match record_version::own_type(ty.oid, value) {
        oids::RECORD if ty.oid == oids::RECORD && ty.typmod < 0 => {
            value.shape().map_or(ty, |typmod| TypeId::new(oids::RECORD, typmod))
        }
        oid if oid == ty.oid => ty,
        oid => TypeId::of(oid),
    }
}

/// Argument `i`, a record, as its type reads it now.
fn readable<'a>(ctx: &FuncCtx, i: usize, d: &'a Datum) -> Result<Cow<'a, Datum>> {
    let Datum::Record(value) = d else { return Ok(Cow::Borrowed(d)) };
    Ok(match record_version::readable(ctx.env, ctx.io.composite_mismatch, ctx.arg_type(i).oid, value)? {
        Cow::Borrowed(_) => Cow::Borrowed(d),
        Cow::Owned(value) => Cow::Owned(Datum::Record(value)),
    })
}

/// The live columns of argument `i` with their types, when it names them (an anonymous record that carries
/// its types, or a composite's declared attributes). `None` otherwise.
fn typed_columns<'a>(ctx: &FuncCtx, i: usize, value: &'a Record) -> Option<Vec<(TypeId, &'a Datum)>> {
    let ty = own_type(ctx.arg_type(i), value);
    if let Some(types) = anon_record::field_types(ctx.env, ty) {
        return (types.len() == value.len()).then(|| types.iter().copied().zip(value).collect());
    }
    record_version::attributes_as(ctx.env, ty.oid, value, |f| f.type_id).ok()
}

/// Type used for comparisons: the binder's argument type, with `unknown` read as anonymous `record`.
fn rec_type(ctx: &FuncCtx) -> TypeId {
    let t = ctx.arg_type(0);
    if t.oid == oids::UNKNOWN {
        TypeId::of(oids::RECORD)
    } else {
        t
    }
}

/// A side holds a column of type unknown, which no other column type matches, so the columns are
/// compared by their types even when the other side names a composite type.
fn either_has_unknown(ctx: &FuncCtx) -> bool {
    anon_record::has_unknown(ctx.env, ctx.arg_type(0)) || anon_record::has_unknown(ctx.env, ctx.arg_type(1))
}

fn column_count_error() -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, "cannot compare record types with different numbers of columns")
}

/// Index of the first column where either side is NULL (or the column count when none is).
fn first_null_column(x: &[Datum], y: &[Datum]) -> usize {
    x.iter().zip(y.iter()).position(|(p, q)| p.is_null() || q.is_null()).unwrap_or(x.len())
}

/// Big-endian cursor over a binary record message (PG `pq_getmsg*`: short reads are 08P01).
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
        }
        let buf: &'a [u8] = self.buf;
        let s = &buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        let arr: [u8; 4] = b
            .try_into()
            .map_err(|_| PgError::internal("record binary length read returned a short slice"))?;
        Ok(u32::from_be_bytes(arr))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(self.u32()? as i32)
    }
}

/// Two-argument view of a strict proc's arguments.
fn two(args: &[Datum]) -> Result<(&Datum, &Datum)> {
    match args {
        [a, b, ..] => Ok((a, b)),
        _ => Err(PgError::internal("record function called with fewer than two arguments")),
    }
}

#[path = "record_cmp.rs"]
mod record_cmp;
pub use self::record_cmp::values_image_eq;
pub(crate) use self::record_cmp::{hash_record_value, value_type};
use self::record_cmp::{
    btrecordcmp, btrecordimagecmp, hash_record, hash_record_extended, record_eq, record_ge,
    record_gt, record_image_eq, record_image_ge, record_image_gt, record_image_le,
    record_image_lt, record_image_ne, record_larger, record_le, record_lt, record_ne,
    record_smaller,
};

#[cfg(test)]
#[path = "record_tests.rs"]
mod tests;
