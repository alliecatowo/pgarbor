//! OID-like types: oid, xid, cid, xid8, pg_lsn, reg* aliases, int2vector, oidvector
//! (TYPE-01, TYPE-02, TYPE-15). Lease TYP-08.
//!
//! PG18 reference: `utils/adt/oid.c`, `xid.c`, `regproc.c`, `int.c` (int2vector), `pg_lsn.c`, `numutils.c`
//! (`uint32in_subr`, `uint64in_subr`).
//!
//! Datum mapping: oid/xid/cid/reg* → `Datum::Oid(u32)`; xid8 and pg_lsn → `Datum::Int8` (u64 bits);
//! int2vector → 1-D `Array{elem: INT2, lbound 0}`; oidvector → 1-D `Array{elem: OID, lbound 0}`.
//!
//! Text I/O:
//! - `oid`: unsigned 32-bit decimal; input also accepts a NEGATIVE value >= -2147483648 and wraps it
//!   (`'-1'::oid` = 4294967295) like `strtoul`; trailing junk → 22P02 `invalid input syntax for type oid: "x"`;
//!   out of range → 22003 `value "4294967296" is out of range for type oid`. Output: unsigned decimal.
//! - `xid`, `cid`: like oid (messages say `xid`/`cid`). `xid8`: unsigned 64-bit decimal.
//! - `pg_lsn`: `XXXXXXXX/XXXXXXXX` uppercase hex halves (`0/16B6C50`); invalid → 22P02
//!   `invalid input syntax for type pg_lsn: "x"`.
//! - `regclass`, `regtype`, `regproc`, `regprocedure`, `regoper`, `regoperator`, `regnamespace`,
//!   `regrole`, `regcollation`, `regconfig`, `regdictionary`:
//!   input: all-digits string → that OID (no lookup); `-` → 0; otherwise name lookup via
//!   `ctx.env.reg_lookup(kind, text)` (for `regtype`, first try `names::parse_type_string`);
//!   not found → regclass 42P01 `relation "x" does not exist`, regtype 42704 `type "x" does not exist`,
//!   regproc 42883 `function "x" does not exist`, regnamespace 3F000 `schema "x" does not exist`,
//!   regrole 42704 `role "x" does not exist`, regoper 42883 `operator does not exist: x`.
//!   output: 0 → `-`; else `ctx.env.reg_name(kind, oid)`; for regtype fall back to
//!   `names::format_type(env, oid, -1)`; if the object does not exist print the bare number.
//! - `int2vector` / `oidvector`: space-separated decimal list (`"1 2 3"`), output same; empty → `""`.
//!
//! Binary: oid/xid/cid/reg* = u32 big-endian (4 bytes); xid8/pg_lsn = u64 big-endian;
//! int2vector/oidvector = the PG array binary format (delegate to `array::io` with lbound 0).
//!
//! Functions owned (ImplModule::OidTypes): `oideq oidne oidlt oidle oidgt oidge btoidcmp oidlarger oidsmaller
//! hashoid(+extended) oidtoi8 i8tooid` (i8tooid: out of [0, 2^32) → 22003 `OID out of range`),
//! `oidvector*` comparisons (element-wise then length), `xideq xidneq cideq xid8eq/ne/lt/gt/le/ge xid8cmp
//! xid8_larger xid8_smaller xid8toxid hashxid hashxid8 hashcid (+extended)`.
use crate::array::Array;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, IoCtx, RegKind, TypeEnv};
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::func::{FuncImpl, ScalarFn};
use crate::io::invalid_input_syntax;
use crate::names;
use crate::oids;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// The reg* kind for a reg type OID (regclass → `RegKind::Class`, ...), or None for plain oid/xid/cid.
pub fn reg_kind_of(type_oid: Oid) -> Option<RegKind> {
    match type_oid {
        oids::REGCLASS => Some(RegKind::Class),
        oids::REGTYPE => Some(RegKind::Type),
        oids::REGPROC => Some(RegKind::Proc),
        oids::REGPROCEDURE => Some(RegKind::Procedure),
        oids::REGOPER => Some(RegKind::Oper),
        oids::REGOPERATOR => Some(RegKind::Operator),
        oids::REGNAMESPACE => Some(RegKind::Namespace),
        oids::REGROLE => Some(RegKind::Role),
        oids::REGCOLLATION => Some(RegKind::Collation),
        oids::REGCONFIG => Some(RegKind::Config),
        oids::REGDICTIONARY => Some(RegKind::Dictionary),
        _ => None,
    }
}

#[path = "oid_parse.rs"]
mod oid_parse;
pub use oid_parse::parse_oid;
use oid_parse::{
    format_lsn, is_c_space, out_of_range, parse_lsn, parse_uint64, scan_long_base10, uint32_token,
};

// ---------------------------------------------------------------------------
// Vectors (int2vector / oidvector) text form
// ---------------------------------------------------------------------------

fn vector_elem(oid: Oid) -> Oid {
    if oid == oids::INT2VECTOR {
        oids::INT2
    } else {
        oids::OID
    }
}

fn vector_name(oid: Oid) -> &'static str {
    if oid == oids::INT2VECTOR {
        "int2vector"
    } else {
        "oidvector"
    }
}

/// Element size on the wire and in PG's array header for the vector's element type.
fn vector_elem_size(oid: Oid) -> usize {
    if oid == oids::INT2VECTOR {
        2
    } else {
        4
    }
}

fn vector_datum(elem: Oid, items: Vec<Datum>) -> Datum {
    let n = items.len() as i32;
    Datum::array(Array { elem, dims: vec![(n, 0)], items })
}

/// `int2vectorin`: `strtol` base 10 per token; the separator after a token must be exactly one space
/// or the end of the string.
fn parse_int2vector(s: &str) -> Result<Vec<Datum>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < b.len() && is_c_space(b[i]) {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let rest = &s[i..];
        let (value, end, erange) = scan_long_base10(rest.as_bytes());
        if end == 0 {
            return Err(invalid_input_syntax("smallint", rest));
        }
        if erange || value < i64::from(i16::MIN) || value > i64::from(i16::MAX) {
            return Err(out_of_range(rest, "smallint"));
        }
        if end < rest.len() && rest.as_bytes()[end] != b' ' {
            return Err(invalid_input_syntax("smallint", rest));
        }
        out.push(Datum::Int2(value as i16));
        i += end;
    }
    Ok(out)
}

/// `oidvectorin`: `uint32in_subr` with `endloc` per token; no separator check after a token.
fn parse_oidvector(s: &str) -> Result<Vec<Datum>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < b.len() && is_c_space(b[i]) {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let rest = &s[i..];
        let (value, end) = uint32_token(rest, "oid")?;
        out.push(Datum::Oid(value));
        i += end;
    }
    Ok(out)
}

fn array_of(d: &Datum) -> Result<&Array> {
    match d {
        Datum::Array(a) => Ok(&**a),
        other => Err(type_mismatch("Array", other)),
    }
}

/// PG `check_valid_int2vector` / `check_valid_oidvector`: `array_agg` over vectors, and other array
/// functions that resolve to the vector type, can build a value that is not one.
fn check_vector(ty: TypeId, arr: &Array) -> Result<()> {
    if arr.dims.len() > 1 || arr.items.iter().any(Datum::is_null) {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("array is not a valid {}", vector_name(ty.oid)),
        ));
    }
    Ok(())
}

fn vector_output(ty: TypeId, d: &Datum) -> Result<String> {
    let arr = array_of(d)?;
    check_vector(ty, arr)?;
    let parts: Result<Vec<String>> = arr
        .items
        .iter()
        .map(|item| match item {
            Datum::Int2(v) => Ok(v.to_string()),
            Datum::Oid(v) => Ok(v.to_string()),
            other => Err(type_mismatch("Int2 or Oid", other)),
        })
        .collect();
    Ok(parts?.join(" "))
}

// ---------------------------------------------------------------------------
// reg* names
// ---------------------------------------------------------------------------

/// The spellings reg* input reads without a lookup, `-` and a number: `None` for a name.
pub fn reg_numeric_input(kind: RegKind, s: &str) -> Option<Result<Oid>> {
    // regoper/regoperator accept only numeric OIDs (parseNumericOid), not "-".
    if s == "-" && !matches!(kind, RegKind::Oper | RegKind::Operator) {
        return Some(Ok(0));
    }
    is_numeric_oid_text(s).then(|| parse_oid(s, "oid"))
}

fn is_numeric_oid_text(s: &str) -> bool {
    s.as_bytes().first().is_some_and(|c| c.is_ascii_digit()) && s.bytes().all(|c| c.is_ascii_digit())
}

/// Identifier components of a possibly qualified, possibly quoted name (the lexing of
/// `stringToQualifiedNameList`, simplified): unquoted parts fold to ASCII lower case, quoted parts keep
/// their case and `""` unescapes to `"`.
pub fn name_components(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut part_quoted = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && !part_quoted && cur.trim().is_empty() {
            // Only a quote that opens a component quotes it; inside one it is an ordinary character.
            cur.clear();
            in_quotes = true;
            part_quoted = true;
        } else if c == '.' {
            out.push(finish_component(std::mem::take(&mut cur), part_quoted));
            part_quoted = false;
        } else {
            cur.push(c.to_ascii_lowercase());
        }
    }
    out.push(finish_component(cur, part_quoted));
    out
}

fn finish_component(text: String, quoted: bool) -> String {
    if quoted {
        text
    } else {
        text.trim().to_string()
    }
}

/// Not-found error. Like PG, names quote the parsed identifier (`NameListToString`) for regclass,
/// regconfig, regdictionary and regcollation, the first identifier for regrole and regnamespace, and the
/// raw text for regproc, regprocedure, regoper and regoperator.
fn reg_not_found(kind: RegKind, s: &str, encoding: i32) -> PgError {
    let parsed = name_components(s);
    let joined = parsed.join(".");
    let first = parsed.first().cloned().unwrap_or_default();
    match kind {
        RegKind::Class => PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{joined}\" does not exist")),
        RegKind::Type => PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{joined}\" does not exist")),
        RegKind::Proc | RegKind::Procedure => {
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function \"{s}\" does not exist"))
        }
        RegKind::Oper | RegKind::Operator => {
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("operator does not exist: {s}"))
        }
        RegKind::Namespace => PgError::new(SqlState::INVALID_SCHEMA_NAME, format!("schema \"{first}\" does not exist")),
        RegKind::Role => PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{first}\" does not exist")),
        RegKind::Collation => PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("collation \"{joined}\" for encoding \"{}\" does not exist", crate::text::encoding::name_of(encoding)),
        ),
        RegKind::Config => {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("text search configuration \"{joined}\" does not exist"))
        }
        RegKind::Dictionary => {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("text search dictionary \"{joined}\" does not exist"))
        }
    }
}

/// reg* text input (`regclassin` and friends).
fn reg_input(env: &dyn TypeEnv, kind: RegKind, s: &str) -> Result<Datum> {
    if let Some(oid) = reg_numeric_input(kind, s) {
        return Ok(Datum::Oid(oid?));
    }
    if kind == RegKind::Type {
        match names::parse_type_string(env, s) {
            Ok(t) => return Ok(Datum::Oid(t.oid)),
            Err(e) if e.is_unimplemented() => {}
            Err(e) => return Err(e),
        }
    }
    match env.reg_lookup(kind, s)? {
        Some(oid) => Ok(Datum::Oid(oid)),
        None => Err(reg_not_found(kind, s, env.database_text().encoding)),
    }
}

/// reg* text output (`regclassout` and friends).
fn reg_output(env: &dyn TypeEnv, kind: RegKind, oid: Oid) -> Result<String> {
    if oid == 0 {
        // regoperout and regoperatorout print "0" for InvalidOid; the others print "-".
        return Ok(match kind {
            RegKind::Oper | RegKind::Operator => "0".to_string(),
            _ => "-".to_string(),
        });
    }
    if env.reg_as_oid() {
        return Ok(oid.to_string());
    }
    if let Some(name) = env.reg_name(kind, oid) {
        return Ok(name);
    }
    if kind == RegKind::Type && env.type_info(oid).is_some() {
        return names::format_type(env, oid, -1);
    }
    Ok(oid.to_string())
}

// ---------------------------------------------------------------------------
// Datum accessors
// ---------------------------------------------------------------------------

fn oid_of(d: &Datum) -> Result<u32> {
    match d {
        Datum::Oid(v) => Ok(*v),
        other => Err(type_mismatch("Oid", other)),
    }
}

fn int8_of(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("Int8", other)),
    }
}

fn missing_arg(i: usize) -> PgError {
    PgError::internal(format!("oid-type function is missing argument {i}"))
}

/// Oid-style function argument: `Datum::Oid`, or an `Int4` whose bits are the value
/// (`xideqint4` shares `xideq`'s C function and receives an int4 second argument).
fn arg_u32(args: &[Datum], i: usize) -> Result<u32> {
    match args.get(i) {
        Some(Datum::Oid(v)) => Ok(*v),
        Some(Datum::Int4(v)) => Ok(*v as u32),
        Some(other) => Err(type_mismatch("Oid", other)),
        None => Err(missing_arg(i)),
    }
}

/// xid8-style function argument (`Int8` bits, read unsigned).
fn arg_u64(args: &[Datum], i: usize) -> Result<u64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v as u64),
        Some(other) => Err(type_mismatch("Int8", other)),
        None => Err(missing_arg(i)),
    }
}

fn arg_vec(args: &[Datum], i: usize) -> Result<&Array> {
    match args.get(i) {
        Some(d) => array_of(d),
        None => Err(missing_arg(i)),
    }
}

// ---------------------------------------------------------------------------
// Hashing: delegates to crate::compare's PG common/hashfn.c (Jenkins lookup3)
// ---------------------------------------------------------------------------

/// PG `hash_bytes`.
pub(crate) fn hash_bytes(k: &[u8]) -> u32 {
    crate::compare::hash_bytes_u32(k)
}

/// PG `hash_bytes_extended`.
pub(crate) fn hash_bytes_ext(k: &[u8], seed: u64) -> u64 {
    crate::compare::hash_bytes_u64(k, seed)
}

/// PG `hash_bytes_uint32` (same as `hash_bytes` of the 4 little-endian bytes).
fn hash_uint32(k: u32) -> u32 {
    crate::compare::hash_u32_raw(k)
}

/// PG `hash_bytes_uint32_extended`.
fn hash_uint32_ext(k: u32, seed: u64) -> u64 {
    crate::compare::hash_u32_ext_raw(k, seed)
}

/// PG `hashint8`: fold the two halves so that equal values hash like int4/int2.
pub(crate) fn hash_int8(v: i64) -> u32 {
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let fold = if v >= 0 { hi } else { !hi };
    hash_uint32(lo ^ fold)
}

/// PG `hashint8extended`.
pub(crate) fn hash_int8_ext(v: i64, seed: u64) -> u64 {
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    let fold = if v >= 0 { hi } else { !hi };
    hash_uint32_ext(lo ^ fold, seed)
}

/// Bytes of an oidvector's values as they sit in memory (little-endian, 4 bytes each).
pub(crate) fn oidvector_bytes(a: &Array) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(a.items.len() * 4);
    for d in &a.items {
        out.extend_from_slice(&oid_of(d)?.to_le_bytes());
    }
    Ok(out)
}

/// `btoidvectorcmp`: length difference first, then the first differing element.
fn vector_cmp(a: &Array, b: &Array) -> Result<i32> {
    if a.items.len() != b.items.len() {
        return Ok((a.items.len() as i64 - b.items.len() as i64) as i32);
    }
    for (x, y) in a.items.iter().zip(b.items.iter()) {
        let (x, y) = (oid_of(x)?, oid_of(y)?);
        if x != y {
            return Ok(if x > y { 1 } else { -1 });
        }
    }
    Ok(0)
}

fn ord_i32<T: PartialOrd>(a: T, b: T) -> i32 {
    if a > b {
        1
    } else if a == b {
        0
    } else {
        -1
    }
}

// ---------------------------------------------------------------------------
// Public I/O entry points
// ---------------------------------------------------------------------------

/// Text input for every type in this family (see module docs).
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    match ty.oid {
        oids::OID => Ok(Datum::Oid(parse_oid(s, "oid")?)),
        oids::XID => Ok(Datum::Oid(parse_oid(s, "xid")?)),
        oids::CID => Ok(Datum::Oid(parse_oid(s, "cid")?)),
        oids::XID8 => Ok(Datum::Int8(parse_uint64(s, "xid8")? as i64)),
        oids::PG_LSN => match parse_lsn(s) {
            Some(v) => Ok(Datum::Int8(v as i64)),
            None => Err(invalid_input_syntax("pg_lsn", s)),
        },
        oids::INT2VECTOR => Ok(vector_datum(oids::INT2, parse_int2vector(s)?)),
        oids::OIDVECTOR => Ok(vector_datum(oids::OID, parse_oidvector(s)?)),
        other => match reg_kind_of(other) {
            Some(kind) => reg_input(ctx.env, kind, s),
            None => Err(PgError::internal(format!("type {other} is not an oid-like type"))),
        },
    }
}

/// Text output for every type in this family.
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    match ty.oid {
        oids::OID | oids::XID | oids::CID => Ok(oid_of(d)?.to_string()),
        oids::XID8 => Ok((int8_of(d)? as u64).to_string()),
        oids::PG_LSN => Ok(format_lsn(int8_of(d)? as u64)),
        oids::INT2VECTOR | oids::OIDVECTOR => vector_output(ty, d),
        other => match reg_kind_of(other) {
            Some(kind) => reg_output(ctx.env, kind, oid_of(d)?),
            None => Err(PgError::internal(format!("type {other} is not an oid-like type"))),
        },
    }
}

fn read_be_exact<const N: usize>(buf: &[u8]) -> Result<[u8; N]> {
    crate::io::fixed(buf)
}

/// Binary input for int2vector / oidvector: the 1-D array wire format with lower bound 0.
fn vector_recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let elem = vector_elem(ty.oid);
    let bad = || PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, format!("invalid {} data", vector_name(ty.oid)));
    let array_type = if elem == oids::INT2 { oids::INT2_ARRAY } else { oids::OID_ARRAY };
    // As PG: receive an array (its errors come first), then look at its shape.
    let received = crate::array::io::recv(ctx, TypeId::of(array_type), buf).map_err(|e| {
        // PG looks at the shape before anyone looks for unread bytes.
        if crate::io::is_unread_binary(&e) && buf.starts_with(&0i32.to_be_bytes()) { bad() } else { e }
    })?;
    let Datum::Array(array) = received else {
        return Err(bad());
    };
    if array.dims.len() != 1 || array.dims[0].1 != 0 || array.items.iter().any(Datum::is_null) {
        return Err(bad());
    }
    Ok(vector_datum(elem, array.items))
}

/// Binary output for int2vector / oidvector. An empty vector sends PG's `ndim=1, dim=0` header.
fn vector_send(ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let arr = array_of(d)?;
    check_vector(ty, arr)?;
    let esz = vector_elem_size(ty.oid);
    let mut out = Vec::with_capacity(20 + arr.items.len() * (4 + esz));
    out.extend_from_slice(&1i32.to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    out.extend_from_slice(&vector_elem(ty.oid).to_be_bytes());
    out.extend_from_slice(&(arr.items.len() as i32).to_be_bytes());
    out.extend_from_slice(&0i32.to_be_bytes());
    for item in &arr.items {
        match item {
            Datum::Int2(v) => {
                out.extend_from_slice(&2i32.to_be_bytes());
                out.extend_from_slice(&v.to_be_bytes());
            }
            Datum::Oid(v) => {
                out.extend_from_slice(&4i32.to_be_bytes());
                out.extend_from_slice(&v.to_be_bytes());
            }
            other => return Err(type_mismatch("Int2 or Oid", other)),
        }
    }
    Ok(out)
}

/// Binary input (PG `typreceive`), applying `ty.typmod`.
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    match ty.oid {
        oids::XID8 | oids::PG_LSN => Ok(Datum::Int8(u64::from_be_bytes(read_be_exact::<8>(buf)?) as i64)),
        oids::INT2VECTOR | oids::OIDVECTOR => vector_recv(ctx, ty, buf),
        _ => Ok(Datum::Oid(u32::from_be_bytes(read_be_exact::<4>(buf)?))),
    }
}

/// Binary output.
pub fn send(_ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    match ty.oid {
        oids::XID8 | oids::PG_LSN => Ok((int8_of(d)? as u64).to_be_bytes().to_vec()),
        oids::INT2VECTOR | oids::OIDVECTOR => vector_send(ty, d),
        _ => Ok(oid_of(d)?.to_be_bytes().to_vec()),
    }
}

// ---------------------------------------------------------------------------
// Function implementations (ImplModule::OidTypes)
// ---------------------------------------------------------------------------

#[path = "oid_types_funcs.rs"]
mod oid_types_funcs;
pub(crate) use oid_types_funcs::{lookup, unsupported};

#[cfg(test)]
#[path = "oid_types_tests.rs"]
mod tests;
