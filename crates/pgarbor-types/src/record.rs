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
use crate::compare;
use crate::context::{FuncCtx, IoCtx, TypeEnv};
use crate::datum::{type_mismatch, Datum, Record, TypeId};
use crate::func::{FuncImpl, ScalarFn};
use crate::io;
use crate::names;
use crate::oids;
use crate::record_version;
use crate::tuple;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;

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

// ---------------------------------------------------------------------------------------------
// Comparison (record_eq / record_cmp)
// ---------------------------------------------------------------------------------------------

/// PG `record_cmp` / `record_eq` over two anonymous records whose column types are both known.
/// Each column in turn must have the same type on both sides and a comparison for that type, NULL or
/// not; the column counts are compared only once every shared column is equal. NULL sorts last.
/// `None` when a side does not name its column types.
/// PG's check that two matching columns have the same type before they are compared.
fn check_column_types(env: &dyn TypeEnv, l: TypeId, r: TypeId, column: usize) -> Result<()> {
    if l.oid == r.oid {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::DATATYPE_MISMATCH,
        format!(
            "cannot compare dissimilar column types {} and {} at record column {}",
            names::display_name(env, l.oid),
            names::display_name(env, r.oid),
            column + 1
        ),
    ))
}

fn typed_record_cmp(ctx: &FuncCtx, x: &Record, y: &Record, eq: bool) -> Result<Option<Ordering>> {
    let env = ctx.env;
    let (Some(x), Some(y)) = (typed_columns(ctx, 0, x), typed_columns(ctx, 1, y)) else { return Ok(None) };
    for (column, ((l, a), (r, b))) in x.iter().zip(&y).enumerate() {
        check_column_types(env, *l, *r, column)?;
        compare::require_comparable(env, l.oid, eq)?;
        let order = match (a.is_null(), b.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) if eq => match compare::sql_eq(env, *l, a, b)? {
                Some(true) => Ordering::Equal,
                _ => Ordering::Less,
            },
            (false, false) => compare::cmp_datums(env, *l, a, b)?,
        };
        if order != Ordering::Equal {
            return Ok(Some(order));
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(Some(Ordering::Equal))
}

/// `record_eq` semantics. Named composites use the column equality operators via `compare::sql_eq`.
/// Anonymous records without declared column types: columns are compared in order up to the first NULL; a
/// NULL column has no known type, so reaching one gives 42883 (PG's lookup of the unknown column's
/// equality operator).
/// Values of different widths. PG `record_cmp` and `record_eq` compare column by column and report the widths
/// only when every shared column is equal. `None` when the widths agree.
fn compare_uneven(ctx: &FuncCtx, a: &Datum, b: &Datum, eq: bool) -> Result<Option<Ordering>> {
    match (a, b) {
        (Datum::Record(x), Datum::Record(y)) if x.len() != y.len() => {
            typed_record_cmp(ctx, x, y, eq)?.map(Some).ok_or_else(column_count_error)
        }
        _ => Ok(None),
    }
}

fn record_eq_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<bool> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (a, b) = (&*a, &*b);
    if let Some(order) = compare_uneven(ctx, a, b, true)? {
        return Ok(order == Ordering::Equal);
    }
    let ty = rec_type(ctx);
    if ty.oid != oids::RECORD && !either_has_unknown(ctx) && !differing_types(ctx) {
        return Ok(compare::sql_eq(ctx.env, ty, a, b)?.unwrap_or(false));
    }
    let (x, y) = record_pair(a, b)?;
    if let Some(order) = typed_record_cmp(ctx, x, y, true)? {
        return Ok(order == Ordering::Equal);
    }
    if ty.oid != oids::RECORD {
        return Ok(compare::sql_eq(ctx.env, ty, a, b)?.unwrap_or(false));
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    let k = first_null_column(x, y);
    if k > 0 {
        let eq = compare::sql_eq(
            ctx.env,
            ty,
            &Datum::record(x[..k].to_vec()),
            &Datum::record(y[..k].to_vec()),
        )?;
        if eq != Some(true) {
            return Ok(false);
        }
    }
    if k == x.len() {
        Ok(true)
    } else {
        Err(PgError::new(SqlState::UNDEFINED_FUNCTION, "could not identify an equality operator for type unknown"))
    }
}

/// The two arguments name different types. Each column is then checked against its own side's type, which
/// PG does before it looks at NULLs, so the column types of both sides are used rather than the first's.
fn differing_types(ctx: &FuncCtx) -> bool {
    ctx.arg_type(0).oid != ctx.arg_type(1).oid
}

/// `record_cmp` semantics (NULL sorts after non-NULL; NULL = NULL).
fn record_ord_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<Ordering> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (a, b) = (&*a, &*b);
    if let Some(order) = compare_uneven(ctx, a, b, false)? {
        return Ok(order);
    }
    if !a.is_null() && !b.is_null() && (rec_type(ctx).oid == oids::RECORD || either_has_unknown(ctx) || differing_types(ctx)) {
        let (x, y) = record_pair(a, b)?;
        if let Some(order) = typed_record_cmp(ctx, x, y, false)? {
            return Ok(order);
        }
    }
    compare::cmp_datums(ctx.env, rec_type(ctx), a, b)
}

fn record_eq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_eq_value(ctx, a, b)?))
}

fn record_ne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(!record_eq_value(ctx, a, b)?))
}

fn record_lt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? == Ordering::Less))
}

fn record_le(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? != Ordering::Greater))
}

fn record_gt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? == Ordering::Greater))
}

fn record_ge(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(record_ord_value(ctx, a, b)? != Ordering::Less))
}

fn btrecordcmp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let v = match record_ord_value(ctx, a, b)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(v))
}

/// Argument `i` as the `record` result: it keeps the name of its type.
fn given_back(ctx: &FuncCtx, i: usize, value: &Datum) -> Result<Datum> {
    match value {
        Datum::Record(record) if record.stamp().is_none() && ctx.arg_type(i).oid != crate::oids::RECORD => {
            let type_oid = crate::registry::base_type(ctx.env, ctx.arg_type(i).oid);
            record_version::named(ctx.env, ctx.io.composite_mismatch, type_oid, record.clone()).map(Datum::Record)
        }
        _ => Ok(value.clone()),
    }
}

fn record_larger(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let i = if record_ord_value(ctx, a, b)? == Ordering::Greater { 0 } else { 1 };
    given_back(ctx, i, if i == 0 { a } else { b })
}

fn record_smaller(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let i = if record_ord_value(ctx, a, b)? == Ordering::Less { 0 } else { 1 };
    given_back(ctx, i, if i == 0 { a } else { b })
}

// ---------------------------------------------------------------------------------------------
// Binary image comparison (record_image_*): column-wise over `tuple::encode_value` bytes
// ---------------------------------------------------------------------------------------------

fn image_bytes(d: &Datum) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    tuple::encode_value(d, &mut v)?;
    Ok(v)
}

/// The live columns of both sides, with their types when both name them (PG `record_image_cmp` and
/// `record_image_eq` check these column by column before each comparison).
type ImageColumns<'a> = Vec<(Option<TypeId>, &'a Datum)>;

fn image_columns<'a>(ctx: &FuncCtx, x: &'a Record, y: &'a Record) -> (ImageColumns<'a>, ImageColumns<'a>) {
    match (typed_columns(ctx, 0, x), typed_columns(ctx, 1, y)) {
        (Some(x), Some(y)) => {
            let known = |columns: Vec<(TypeId, &'a Datum)>| columns.into_iter().map(|(t, v)| (Some(t), v)).collect();
            (known(x), known(y))
        }
        _ => (x.iter().map(|v| (None, v)).collect(), y.iter().map(|v| (None, v)).collect()),
    }
}

fn check_image_column(ctx: &FuncCtx, l: Option<TypeId>, r: Option<TypeId>, column: usize) -> Result<()> {
    match (l, r) {
        (Some(l), Some(r)) => check_column_types(ctx.env, l, r, column),
        _ => Ok(()),
    }
}

/// Order two non-NULL column values the way PostgreSQL's `record_image_cmp` does. A pass-by-value
/// type compares its Datum word as unsigned (so a negative int4 sorts above 1, and float bits sort
/// by their pattern), and a fixed or variable length type compares its stored bytes with memcmp.
/// The stored image of a numeric is its header and base-10000 digits (`Numeric::stored_payload`).
/// Types without a stored image here keep the encoded-bytes order (open: see PARITY).
fn image_order_value(p: &Datum, q: &Datum) -> Result<Ordering> {
    fn word(d: &Datum) -> Option<u64> {
        Some(match d {
            Datum::Bool(v) => *v as u64,
            Datum::Int2(v) => *v as i64 as u64,
            Datum::Int4(v) | Datum::Date(v) => *v as i64 as u64,
            Datum::Int8(v) | Datum::Time(v) | Datum::Timestamp(v) | Datum::TimestampTz(v) => *v as u64,
            Datum::Float4(v) => v.to_bits() as u64,
            Datum::Float8(v) => v.to_bits(),
            Datum::Oid(v) => *v as u64,
            _ => return None,
        })
    }
    fn bytes(d: &Datum) -> Option<Vec<u8>> {
        Some(match d {
            Datum::Uuid(v) => v.to_vec(),
            Datum::TimeTz(t, zone) => [t.to_le_bytes().as_slice(), zone.to_le_bytes().as_slice()].concat(),
            Datum::Interval(i) => [
                i.micros.to_le_bytes().as_slice(),
                i.days.to_le_bytes().as_slice(),
                i.months.to_le_bytes().as_slice(),
            ]
            .concat(),
            Datum::Numeric(n) => n.stored_payload(),
            Datum::Text(t) | Datum::Json(t) => t.as_bytes().to_vec(),
            Datum::Bytea(v) => v.clone(),
            _ => return None,
        })
    }
    if let (Some(x), Some(y)) = (word(p), word(q)) {
        return Ok(x.cmp(&y));
    }
    if let (Some(x), Some(y)) = (bytes(p), bytes(q)) {
        return Ok(x.cmp(&y));
    }
    Ok(image_bytes(p)?.cmp(&image_bytes(q)?))
}

/// `record_image_cmp`: columns compare in order and stop at the first difference. A column-count
/// mismatch is an error only when every shared column is equal.
fn image_ord_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<Ordering> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (x, y) = record_pair(&a, &b)?;
    let (x, y) = image_columns(ctx, x, y);
    for (column, (&(l, p), &(r, q))) in x.iter().zip(&y).enumerate() {
        check_image_column(ctx, l, r, column)?;
        let o = match (p.is_null(), q.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => image_order_value(p, q)?,
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(Ordering::Equal)
}

/// `record_image_eq`: as `record_image_cmp`, a column-count mismatch is an error only when the
/// shared columns are all equal.
fn image_eq_value(ctx: &FuncCtx, a: &Datum, b: &Datum) -> Result<bool> {
    let (a, b) = (readable(ctx, 0, a)?, readable(ctx, 1, b)?);
    let (x, y) = record_pair(&a, &b)?;
    let (x, y) = image_columns(ctx, x, y);
    for (column, (&(l, p), &(r, q))) in x.iter().zip(&y).enumerate() {
        check_image_column(ctx, l, r, column)?;
        match (p.is_null(), q.is_null()) {
            (true, true) => continue,
            (true, false) | (false, true) => return Ok(false),
            (false, false) => {}
        }
        if image_bytes(p)? != image_bytes(q)? {
            return Ok(false);
        }
    }
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    Ok(true)
}

/// Bitwise comparison of two lists of column values (`record_image_eq`): NULL matches only NULL,
/// and non-NULL values must encode to identical bytes. Shared with the executor's builtin
/// `suppress_redundant_updates_trigger`.
pub fn values_image_eq(x: &[Datum], y: &[Datum]) -> Result<bool> {
    if x.len() != y.len() {
        return Err(column_count_error());
    }
    for (p, q) in x.iter().zip(y.iter()) {
        match (p.is_null(), q.is_null()) {
            (true, true) => continue,
            (true, false) | (false, true) => return Ok(false),
            (false, false) => {}
        }
        if image_bytes(p)? != image_bytes(q)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn record_image_eq(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_eq_value(ctx, a, b)?))
}

fn record_image_ne(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(!image_eq_value(ctx, a, b)?))
}

fn record_image_lt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? == Ordering::Less))
}

fn record_image_gt(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? == Ordering::Greater))
}

fn record_image_le(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? != Ordering::Greater))
}

fn record_image_ge(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    Ok(Datum::Bool(image_ord_value(ctx, a, b)? != Ordering::Less))
}

fn btrecordimagecmp(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, b) = two(args)?;
    let v = match image_ord_value(ctx, a, b)? {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    };
    Ok(Datum::Int4(v))
}

// ---------------------------------------------------------------------------------------------
// hash_record / hash_record_extended (rowtypes.c: result = (result << 5) - result + element_hash)
// ---------------------------------------------------------------------------------------------

/// Type of an anonymous record's field, read from its value (None = no known type).
fn value_type(d: &Datum) -> Option<TypeId> {
    let oid = match d {
        Datum::Bool(_) => oids::BOOL,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Text(_) => oids::TEXT,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Uuid(_) => oids::UUID,
        Datum::Date(_) => oids::DATE,
        Datum::Time(_) => oids::TIME,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Oid(_) => oids::OID,
        Datum::Char(_) => oids::CHAR,
        Datum::Record(_) => oids::RECORD,
        // `hash_one` takes the element type from the array value itself.
        Datum::Array(_) => oids::ANYARRAY,
        Datum::Range(r) => r.type_oid,
        Datum::Multirange(m) => m.type_oid,
        _ => return None,
    };
    Some(TypeId::of(oid))
}

/// `hash_uint32` (or `hash_uint32_extended` with a seed).
fn hash_u32_s(v: u32, seed: Option<u64>) -> Result<u64> {
    match seed {
        None => Ok(u64::from(compare::pg_hash_uint32(v)?)),
        Some(s) => compare::pg_hash_uint32_extended(v, s),
    }
}

/// `hashint8` / `hashint8extended`.
fn hash_i64_s(v: i64, seed: Option<u64>) -> Result<u64> {
    let hi = (v >> 32) as u32;
    let mut lo = v as u32;
    lo ^= if v >= 0 { hi } else { !hi };
    hash_u32_s(lo, seed)
}

/// `hash_bytes` / `hash_bytes_extended` (`hash_any`).
fn hash_bytes_s(b: &[u8], seed: Option<u64>) -> Result<u64> {
    match seed {
        None => Ok(u64::from(compare::pg_hash_bytes(b)?)),
        Some(s) => compare::pg_hash_bytes_extended(b, s),
    }
}

/// Hash of one non-NULL column value of type `ty` (PG's per-type hash support function).
fn hash_one(ctx: &FuncCtx, ty: TypeId, v: &Datum, seed: Option<u64>) -> Result<u64> {
    if let Datum::Record(vals) = v {
        return hash_record_value(ctx, ty, vals, seed);
    }
    if let Datum::Array(a) = v {
        // PG names the array type when its elements cannot be hashed; anonymous `record[]` cannot.
        let unhashable = || {
            PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                crate::array::funcs::missing_hash_function(
                    &format!("{}[]", names::display_name(ctx.env, a.elem)),
                    seed.is_some(),
                ),
            )
        };
        if a.elem == oids::RECORD {
            return Err(unhashable());
        }
        return crate::array::funcs::hash_array_value(ctx.env, a, seed).map_err(|e| {
            if e.sqlstate == SqlState::UNDEFINED_FUNCTION {
                unhashable()
            } else {
                e
            }
        });
    }
    let oid = ty.oid;
    match (oid, v) {
        (oids::BOOL, Datum::Bool(b)) => hash_u32_s(u32::from(*b), seed),
        (oids::CHAR, Datum::Char(c)) => hash_u32_s((*c as i8) as i32 as u32, seed),
        (oids::INT2, Datum::Int2(x)) => hash_u32_s((*x as i32) as u32, seed),
        (oids::INT4, Datum::Int4(x)) | (oids::DATE, Datum::Date(x)) => hash_u32_s(*x as u32, seed),
        (oids::INT8, Datum::Int8(x)) => hash_i64_s(*x, seed),
        (oids::TIME, Datum::Time(x))
        | (oids::TIMESTAMP, Datum::Timestamp(x))
        | (oids::TIMESTAMPTZ, Datum::TimestampTz(x)) => hash_i64_s(*x, seed),
        (_, Datum::Oid(x)) => hash_u32_s(*x, seed),
        (_, Datum::Text(s)) if ctx.env.enum_labels(oid).is_some() => {
            // hashenum hashes the label's pg_enum OID.
            let labels = ctx.env.enum_labels(oid).ok_or_else(|| PgError::internal("enum labels vanished"))?;
            let label = labels
                .iter()
                .find(|l| l.label == *s)
                .ok_or_else(|| PgError::internal(format!("invalid enum label \"{s}\" for type {oid}")))?;
            hash_u32_s(label.oid, seed)
        }
        (oids::TEXT | oids::VARCHAR | oids::NAME, Datum::Text(s)) => hash_bytes_s(&ctx.server_bytes(s), seed),
        (oids::BPCHAR, Datum::Text(s)) => hash_bytes_s(&ctx.server_bytes(s.trim_end_matches(' ')), seed),
        (oids::BYTEA, Datum::Bytea(b)) => hash_bytes_s(b.as_slice(), seed),
        (oids::UUID, Datum::Uuid(u)) => hash_bytes_s(&u[..], seed),
        (_, _) if crate::array::funcs::lacks_hash_opclass(oid) => Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            crate::array::funcs::missing_hash_function(&names::display_name(ctx.env, oid), seed.is_some()),
        )),
        _ => Err(PgError::unimplemented(
            "TYP-40",
            format!("hash of a {} value in a record column of type {}", v.variant_name(), names::display_name(ctx.env, oid)),
        )),
    }
}

/// `hash_record` body. `ty` is the composite type (or anonymous `record`). Without a seed the
/// accumulation is uint32 and the result is returned zero-extended.
fn hash_record_value(ctx: &FuncCtx, ty: TypeId, vals: &Record, seed: Option<u64>) -> Result<u64> {
    let ty = own_type(ty, vals);
    let vals = &*record_version::readable(ctx.env, ctx.io.composite_mismatch, ty.oid, vals)?;
    let anonymous = ty.oid == oids::RECORD;
    let pairs: Vec<(TypeId, &Datum)> = if anonymous {
        if let Some(types) = anon_record::field_types(ctx.env, ty).filter(|ts| ts.len() == vals.len()) {
            types.iter().copied().zip(vals).collect()
        } else {
            let mut out = Vec::with_capacity(vals.len());
            for v in vals {
                match value_type(v) {
                    Some(t) => out.push((t, v)),
                    None if v.is_null() => {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_FUNCTION,
                            crate::array::funcs::missing_hash_function("unknown", seed.is_some()),
                        ))
                    }
                    None => {
                        return Err(PgError::unimplemented(
                            "TYP-40",
                            format!("hash of a {} value in an anonymous record", v.variant_name()),
                        ))
                    }
                }
            }
            out
        }
    } else {
        record_version::attributes(ctx.env, ty.oid, vals)?.into_iter().map(|(f, v)| (f.type_id, v)).collect()
    };
    let mut r32: u32 = 0;
    let mut r64: u64 = 0;
    for (tid, v) in pairs {
        // PG `hash_record`: look up the column's hash function before checking for NULL.
        if tid.oid == oids::UNKNOWN || crate::array::funcs::lacks_hash_opclass(tid.oid) {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                crate::array::funcs::missing_hash_function(&names::display_name(ctx.env, tid.oid), seed.is_some()),
            ));
        }
        let eh: u64 = if v.is_null() { 0 } else { hash_one(ctx, tid, v, seed)? };
        match seed {
            None => {
                let e = eh as u32;
                r32 = r32.wrapping_shl(5).wrapping_sub(r32).wrapping_add(e);
            }
            Some(_) => {
                r64 = r64.wrapping_shl(5).wrapping_sub(r64).wrapping_add(eh);
            }
        }
    }
    Ok(match seed {
        None => u64::from(r32),
        Some(_) => r64,
    })
}

fn hash_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = args.first().ok_or_else(|| PgError::internal("hash_record called without arguments"))?;
    let h = hash_record_value(ctx, rec_type(ctx), record_values(a)?, None)?;
    Ok(Datum::Int4(h as u32 as i32))
}

fn hash_record_extended(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (a, seed) = two(args)?;
    let seed = seed.as_i64().ok_or_else(|| type_mismatch("Int8", seed))?;
    let h = hash_record_value(ctx, rec_type(ctx), record_values(a)?, Some(seed as u64))?;
    Ok(Datum::Int8(h as i64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CompositeField, IoConfig, TestSession};
    use crate::registry::{builtin_env, BuiltinTypeEnv, TypeInfo};
    use std::sync::Arc;

    const ROW_OID: Oid = 900_001;

    /// Builtin types plus one anonymous-free composite `row(a int4, b text)` with a dropped column.
    struct RowEnv(&'static BuiltinTypeEnv);

    impl TypeEnv for RowEnv {
        fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
            self.0.type_info(oid)
        }
        fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
            self.0.type_by_name(schema, typname)
        }
        fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
            if type_oid != ROW_OID {
                return None;
            }
            Some(Arc::from(vec![
                CompositeField { name: "a".to_string(), type_id: TypeId::of(oids::INT4), dropped: false, collation: 0 },
                CompositeField { name: "gone".to_string(), type_id: TypeId::of(oids::INT4), dropped: true, collation: 0 },
                CompositeField { name: "b".to_string(), type_id: TypeId::of(oids::TEXT), dropped: false, collation: 0 },
            ]))
        }
    }

    fn row_type() -> TypeId {
        TypeId::of(ROW_OID)
    }

    #[test]
    fn output_record_matches_pg_quoting() {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(builtin_env(), &cfg);
        let types = [TypeId::of(oids::INT4), TypeId::of(oids::TEXT), TypeId::of(oids::TEXT)];
        let vals = [Datum::Int4(1), Datum::Text("a b".into()), Datum::Null];
        assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"a b\",)");
        let vals = [Datum::Int4(1), Datum::Text("a\"b".into()), Datum::Null];
        assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"a\"\"b\",)");
        let vals = [Datum::Int4(1), Datum::Text(String::new()), Datum::Null];
        assert_eq!(output_record(&ctx, &types, &vals).unwrap(), "(1,\"\",)");
    }

    #[test]
    fn input_parses_fields_and_reports_pg_errors() {
        let env = RowEnv(builtin_env());
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(&env, &cfg);
        match input(&ctx, row_type(), "(7,\"x y\")") {
            Ok(Datum::Record(v)) => {
                assert_eq!(v.len(), 3);
                assert_eq!(v[0], Datum::Int4(7));
                assert_eq!(v[1], Datum::Null);
                assert_eq!(v[2], Datum::Text("x y".into()));
            }
            Ok(other) => panic!("unexpected {other:?}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(input(&ctx, row_type(), "(1)").is_err());
        assert!(input(&ctx, row_type(), "(1,a,b) x").is_err());
        assert!(input(&ctx, TypeId::of(oids::RECORD), "(1,a)").is_err());
    }

    #[test]
    fn output_skips_dropped_columns() {
        let env = RowEnv(builtin_env());
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(&env, &cfg);
        let v = Datum::record(vec![Datum::Int4(5), Datum::Null, Datum::Text(String::new())]);
        assert_eq!(output(&ctx, row_type(), &v).unwrap(), "(5,\"\")");
    }

    #[test]
    fn anonymous_eq_with_null_is_unknown_type() {
        let sess = TestSession::default();
        let cfg = IoConfig::default();
        let types = [TypeId::of(oids::RECORD)];
        let fctx = FuncCtx {
            env: builtin_env(),
            io: &cfg,
            session: &sess,
            arg_types: &types,
            result_type: TypeId::of(oids::BOOL),
            collation: 0,
        };
        let a = Datum::record(vec![Datum::Int4(1), Datum::Null]);
        assert!(record_eq_value(&fctx, &a, &a).is_err());
        let b = Datum::record(vec![Datum::Int4(2), Datum::Null]);
        assert_eq!(record_eq_value(&fctx, &a, &b).unwrap(), false);
    }

    #[test]
    fn record_image_order_follows_postgres_datum_words_and_stored_bytes() {
        // Oracle (PostgreSQL 18.6): btrecordimagecmp and record_image_lt on these rows.
        let sess = TestSession::default();
        let cfg = IoConfig::default();
        let types = [TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)];
        let fctx = FuncCtx {
            env: builtin_env(),
            io: &cfg,
            session: &sess,
            arg_types: &types,
            result_type: TypeId::of(oids::INT4),
            collation: 0,
        };
        let row = |v: Vec<Datum>| Datum::record(v);
        let cmp = |a: Datum, b: Datum| image_ord_value(&fctx, &a, &b).unwrap();
        assert_eq!(cmp(row(vec![Datum::Int4(256)]), row(vec![Datum::Int4(1)])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Int4(-1)]), row(vec![Datum::Int4(1)])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Int8(1)]), row(vec![Datum::Int8(256)])), Ordering::Less);
        assert_eq!(cmp(row(vec![Datum::Int2(-1)]), row(vec![Datum::Int2(1)])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Float8(1.5)]), row(vec![Datum::Float8(2.5)])), Ordering::Less);
        assert_eq!(cmp(row(vec![Datum::Float8(-1.5)]), row(vec![Datum::Float8(1.5)])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Float4(-1.0)]), row(vec![Datum::Float4(1.0)])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Oid(1)]), row(vec![Datum::Oid(256)])), Ordering::Less);
        assert_eq!(cmp(row(vec![Datum::Date(7305)]), row(vec![Datum::Date(-365)])), Ordering::Less);
        assert_eq!(cmp(row(vec![Datum::Bool(false)]), row(vec![Datum::Bool(true)])), Ordering::Less);
        assert_eq!(cmp(row(vec![Datum::Text("ab".into())]), row(vec![Datum::Text("a".into())])), Ordering::Greater);
        assert_eq!(cmp(row(vec![Datum::Bytea(vec![1])]), row(vec![Datum::Bytea(vec![1, 0])])), Ordering::Less);
        let num = |s: &str| {
            let d: bigdecimal::BigDecimal = s.parse().unwrap();
            Datum::Numeric(crate::numeric::Numeric::from_decimal(d))
        };
        assert_eq!(cmp(row(vec![num("1.0")]), row(vec![num("1.00")])), Ordering::Greater);
        assert_eq!(cmp(row(vec![num("12")]), row(vec![num("2")])), Ordering::Greater);
        assert_eq!(cmp(row(vec![num("1.5")]), row(vec![num("2.5")])), Ordering::Less);
    }

    #[test]
    fn record_image_column_count_is_an_error_only_after_equal_columns() {
        let sess = TestSession::default();
        let cfg = IoConfig::default();
        let types = [TypeId::of(oids::RECORD), TypeId::of(oids::RECORD)];
        let fctx = FuncCtx {
            env: builtin_env(),
            io: &cfg,
            session: &sess,
            arg_types: &types,
            result_type: TypeId::of(oids::BOOL),
            collation: 0,
        };
        let r = |v: Vec<Datum>| Datum::record(v);
        // Oracle: record_image_eq(row(1,2),row(3)) is false, record_image_lt(row(1,2),row(3)) is true,
        // record_image_gt(row(2),row(1,5)) is true, and record_image_eq(row(1),row(1,2)) is 42804.
        assert!(!image_eq_value(&fctx, &r(vec![Datum::Int4(1), Datum::Int4(2)]), &r(vec![Datum::Int4(3)])).unwrap());
        assert_eq!(
            image_ord_value(&fctx, &r(vec![Datum::Int4(1), Datum::Int4(2)]), &r(vec![Datum::Int4(3)])).unwrap(),
            Ordering::Less
        );
        assert_eq!(
            image_ord_value(&fctx, &r(vec![Datum::Int4(2)]), &r(vec![Datum::Int4(1), Datum::Int4(5)])).unwrap(),
            Ordering::Greater
        );
        assert!(image_eq_value(&fctx, &r(vec![Datum::Int4(1)]), &r(vec![Datum::Int4(1), Datum::Int4(2)])).is_err());
    }

    #[test]
    fn values_image_eq_treats_null_as_equal_only_to_null() {
        let zero = Datum::Int4(0);
        assert!(values_image_eq(&[Datum::Null, zero.clone()], &[Datum::Null, Datum::Int4(0)]).unwrap());
        assert!(!values_image_eq(&[Datum::Null], &[zero.clone()]).unwrap());
        assert!(!values_image_eq(&[zero.clone()], &[Datum::Int4(1)]).unwrap());
        assert!(values_image_eq(&[], &[]).unwrap());
    }
}
