//! Type families and builtin procs PGArbor does not implement yet (TYPE-01 follow-ups). Lease TYP-42.
//!
//! Covers I/O for every type whose `typinput` is not routed by `crate::io` (geometric types, inet/cidr/
//! macaddr, bit/varbit, ranges/multiranges, tsvector/tsquery, xml, jsonpath, pg_snapshot, tid, and
//! the pseudo types), plus the procs classified `ImplModule::Unsupported` /
//! `Window` / `External` that reach the scalar path.
//!
//! Implemented here (fit the frozen `Datum` without an amendment):
//! - `money` (`cash_in`/`cash_out`/`cash_recv`/`cash_send`): `Datum::Int8` cents, PG's C-locale output
//!   `$1,234.56` / `-$1.00`, and PG's `cash_in` parsing rules.
//! - `aclitem` (`aclitemin`/`aclitemout`): `Datum::Text` in canonical `grantee=privs/grantor` form.
//!   Role existence is not checked (no role catalog reaches this crate), and a missing `/grantor`
//!   is 0A000 because PG would default it to the bootstrap superuser's name, which is unknown here.
//! - Pseudo types: `anyarray_out`/`anycompatiblearray_out`/`anyarray_send`/`anycompatiblearray_send`
//!   delegate to the array I/O (`Datum::Array`); every other pseudo type rejects I/O with PG's
//!   0A000 texts (`cannot accept a value of type X` / `cannot display a value of type X`).
//! - `refcursor` needs no code here: its typinput is `textin`, so `crate::io` routes it to `text::io`.
//!
//! - `bit` and `varbit` share packed bit strings and PostgreSQL text and binary I/O.
//! - `txid_snapshot` text I/O and the `xmin`/`xmax`/`xip`/visibility accessors live in
//!   `crate::txid_snapshot` (values held as canonical `Datum::Text`).
//! - `tid` I/O, comparison and hashing live in `crate::tid`.
//!
//! Everything else is 0A000 via `PgError::unimplemented("TYP-42", ...)` naming the type or function
//! (e.g. `type gtsvector is not supported by PGArbor yet`). Most of these need new `Datum` variants: see
//! amendment request `contracts/amendments/pgarbor-types-03-datum-variants.md`.
use crate::array;
use crate::catalog_data::{BuiltinAggregate, BuiltinProc};
use crate::context::{IoCtx, RegKind};
use crate::datum::{BitString, Datum, TypeId, type_mismatch};
use crate::network;
use crate::func::{FuncImpl, ScalarFn};
use crate::geometry;
use crate::oids;
use crate::io as pg_io;
use crate::registry::{self, TypeInfo};
use crate::tsearch::{TsQuery, TsVector};
use pgarbor_common::{PgError, Result, SqlState};

/// PG `MAXSTRPOS` (ts_type.h): the largest lexeme count a tsvector can hold.
const MAX_STRPOS: i32 = (1 << 20) - 1;

/// Lease ID used in every `unimplemented` error of this module.
const LEASE: &str = "TYP-42";

/// `pg_type.typtype` for pseudo types.
const PSEUDO_TYPTYPE: u8 = b'p';

/// `money`: C-locale `lconv` values as PostgreSQL sees them under `lc_monetary = C`.
/// `frac_digits` is CHAR_MAX there, which PG maps to 2; the currency symbol falls back to `$`.
const MONEY_FRAC_DIGITS: usize = 2;
const MONEY_DSYMBOL: u8 = b'.';
const MONEY_SSYMBOL: &[u8] = b",";
const MONEY_CSYMBOL: &[u8] = b"$";
const MONEY_PSYMBOL: &[u8] = b"+";
const MONEY_NSYMBOL: &[u8] = b"-";
/// `mon_grouping` is empty in C, so PG groups by 3.
const MONEY_GROUP: i64 = 3;

/// `aclitem` privilege letters in bit order (`ACL_ALL_RIGHTS_STR`).
pub(crate) const ACL_ALL_RIGHTS: &[u8] = b"arwdDxtXUCTcsAm";
/// `NAMEDATALEN - 1`: the longest identifier `getid` accepts.
const ACL_NAME_MAX: usize = 63;

fn type_name(ctx: &IoCtx, ty: TypeId) -> String {
    registry::type_info(ctx.env, ty.oid).map(|t| t.name.into_owned()).unwrap_or_else(|_| ty.oid.to_string())
}

fn unsupported_type(ctx: &IoCtx, ty: TypeId) -> PgError {
    PgError::unimplemented(LEASE, format!("type {}", type_name(ctx, ty)))
}

/// Catalog metadata for the type, or the 0A000 error when the OID is unknown.
fn routine_info(ctx: &IoCtx, ty: TypeId) -> std::result::Result<TypeInfo, PgError> {
    registry::type_info(ctx.env, ty.oid).map_err(|_| unsupported_type(ctx, ty))
}

/// PG's `PSEUDOTYPE_DUMMY_*` rejection: `cannot <action> a value of type <name>`, SQLSTATE 0A000.
fn pseudo_error(name: &str, action: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot {action} a value of type {name}"))
}

/// PG's `getTypeBinaryInputInfo` / `getTypeBinaryOutputInfo` error for a type without `typreceive`/`typsend`.
fn no_binary_function(name: &str, input: bool) -> PgError {
    let dir = if input { "input" } else { "output" };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("no binary {dir} function available for type {name}"))
}

/// The C string view of a Rust string: PG strings cannot hold NUL, so input stops at the first one.
fn c_string_bytes(s: &str) -> &[u8] {
    let b = s.as_bytes();
    match b.iter().position(|&c| c == 0) {
        Some(p) => &b[..p],
        None => b,
    }
}

/// C-locale `isspace`.
fn c_isspace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn skip_space(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && c_isspace(b[i]) {
        i += 1;
    }
    i
}

/// `strncmp(s + i, pat, strlen(pat)) == 0`.
fn starts_at(b: &[u8], i: usize, pat: &[u8]) -> bool {
    b.get(i..i + pat.len()) == Some(pat)
}

/// Text input for unsupported types.
pub fn input(ctx: &IoCtx, ty: TypeId, s: &str) -> Result<Datum> {
    let info = routine_info(ctx, ty)?;
    match info.input {
        "jsonpath_in" => crate::jsonpath::canonicalize(s).map(Datum::Text),
        "bit_in" | "varbit_in" => bit_input(ty, s),
        "cash_in" => money_in(s),
        "point_in" | "line_in" | "lseg_in" | "box_in" | "path_in" | "poly_in" | "circle_in" => {
            geometry::input(ty, s)
        }
        "inet_in" => Ok(Datum::Inet(network::parse_inet(s, false)?)),
        "cidr_in" => Ok(Datum::Inet(network::parse_inet(s, true)?)),
        "macaddr_in" => Ok(Datum::MacAddr(network::parse_macaddr(s)?)),
        "macaddr8_in" => Ok(Datum::MacAddr8(network::parse_macaddr8(s)?)),
        "aclitemin" => aclitem_in(ctx, s),
        "tsvectorin" => Ok(Datum::TsVector(Box::new(TsVector::parse(s)?))),
        "tsqueryin" => Ok(Datum::TsQuery(Box::new(TsQuery::parse(s)?))),
        "tidin" => crate::tid::input(s),
        "txid_snapshot_in" | "pg_snapshot_in" => crate::txid_snapshot::input(s),
        // PG `mcv.c`: a multivariate MCV list exists only in `pg_statistic_ext_data`.
        "pg_mcv_list_in" => Err(pseudo_error(&type_name(ctx, ty), "accept")),
        _ if info.typtype == PSEUDO_TYPTYPE => Err(pseudo_error(&type_name(ctx, ty), "accept")),
        _ => Err(unsupported_type(ctx, ty)),
    }
}

/// Text output for unsupported types.
pub fn output(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<String> {
    let info = routine_info(ctx, ty)?;
    match info.output {
        "jsonpath_out" => match d {
            Datum::Text(path) => Ok(path.clone()),
            other => Err(type_mismatch("jsonpath", other)),
        },
        "bit_out" | "varbit_out" => bit_output(d),
        "cash_out" => money_out(d),
        "tidout" => crate::tid::output(d),
        "txid_snapshot_out" | "pg_snapshot_out" => crate::txid_snapshot::output(d),
        "point_out" | "line_out" | "lseg_out" | "box_out" | "path_out" | "poly_out" | "circle_out" => {
            geometry::output(ctx, d)
        }
        "inet_out" => network::inet_out(d, false),
        "cidr_out" => network::inet_out(d, true),
        "macaddr_out" | "macaddr8_out" => match d {
            Datum::MacAddr(v) => Ok(network::mac_text(v)),
            Datum::MacAddr8(v) => Ok(network::mac_text(v)),
            other => Err(type_mismatch("macaddr", other)),
        },
        "aclitemout" => aclitem_out(ctx, d),
        "tsvectorout" => match d {
            Datum::TsVector(v) => Ok(v.output()),
            _ => Err(type_mismatch("tsvector", d)),
        },
        "tsqueryout" => match d {
            Datum::TsQuery(q) => Ok(q.output()),
            _ => Err(type_mismatch("tsquery", d)),
        },
        "anyarray_out" | "anycompatiblearray_out" => array_out(ctx, d),
        // The statistics views build these as their text form.
        "pg_ndistinct_out" | "pg_dependencies_out" => match d {
            Datum::Text(s) => Ok(s.clone()),
            _ => Err(type_mismatch("Text", d)),
        },
        "pg_mcv_list_out" => match d {
            Datum::Bytea(b) => crate::bytea::format_bytea(b, true),
            _ => Err(type_mismatch("Bytea", d)),
        },
        _ if info.typtype == PSEUDO_TYPTYPE => Err(pseudo_error(&type_name(ctx, ty), "display")),
        _ => Err(unsupported_type(ctx, ty)),
    }
}

/// Binary input for unsupported types.
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let info = routine_info(ctx, ty)?;
    match info.receive {
        "pg_snapshot_recv" | "txid_snapshot_recv" => crate::txid_snapshot::recv(buf),
        "jsonpath_recv" => crate::jsonpath::funcs::recv(ctx.codec(), buf),
        "bit_recv" | "varbit_recv" => bit_recv(ty, buf),
        "tidrecv" => crate::tid::recv(buf),
        "cash_recv" => money_recv(buf),
        // Both start with a four-byte count.
        "tsvectorrecv" | "tsqueryrecv" if buf.len() < 4 => {
            Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"))
        }
        "tsvectorrecv" => {
            // PG tsvector_recv: the lexeme count must fit a WordEntry position (MAXSTRPOS); an elog, so XX000.
            let count = i32::from_be_bytes(pg_io::fixed::<4>(buf.get(..4).unwrap_or(buf))?);
            if !(0..=MAX_STRPOS).contains(&count) {
                return Err(PgError::internal("invalid size of tsvector"));
            }
            let vector = TsVector::recv(buf).ok_or_else(|| pg_io::invalid_binary(""))?;
            // No text form has one, so the value could not be read back.
            if vector.lexemes().iter().any(|l| l.word.is_empty()) {
                return Err(PgError::internal("invalid tsvector: empty lexeme"));
            }
            Ok(Datum::TsVector(Box::new(vector)))
        }
        "tsqueryrecv" => TsQuery::recv(buf).map(|q| Datum::TsQuery(Box::new(q))),
        "point_recv" | "line_recv" | "lseg_recv" | "box_recv" | "path_recv" | "poly_recv" | "circle_recv" => {
            geometry::recv(ty, buf)
        }
        "inet_recv" => network::inet_recv(buf, false),
        "cidr_recv" => network::inet_recv(buf, true),
        "macaddr_recv" => {
            pg_io::bytes(buf).map(Datum::MacAddr)
        }
        "macaddr8_recv" => match *buf {
            // Six bytes are accepted and widened, as for text input.
            [a, b, c, d, e, f] => Ok(Datum::MacAddr8([a, b, c, 0xff, 0xfe, d, e, f])),
            _ => pg_io::bytes(buf).map(Datum::MacAddr8),
        },
        "-" => Err(no_binary_function(&type_name(ctx, ty), true)),
        _ if info.typtype == PSEUDO_TYPTYPE => Err(pseudo_error(&type_name(ctx, ty), "accept")),
        _ => Err(unsupported_type(ctx, ty)),
    }
}

/// Binary output for unsupported types.
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let info = routine_info(ctx, ty)?;
    match info.send {
        "jsonpath_send" => crate::jsonpath::funcs::send(ctx.codec(), d),
        "bit_send" | "varbit_send" => bit_send(d),
        "tidsend" => crate::tid::send(d),
        "pg_snapshot_send" | "txid_snapshot_send" => crate::txid_snapshot::send(d),
        "cash_send" => money_send(d),
        "tsvectorsend" => match d {
            Datum::TsVector(v) => Ok(v.send()),
            _ => Err(type_mismatch("tsvector", d)),
        },
        "tsquerysend" => match d {
            Datum::TsQuery(q) => Ok(q.send()),
            _ => Err(type_mismatch("tsquery", d)),
        },
        "point_send" | "line_send" | "lseg_send" | "box_send" | "path_send" | "poly_send" | "circle_send" => {
            geometry::send(d)
        }
        "inet_send" => network::inet_send(d, false),
        "cidr_send" => network::inet_send(d, true),
        "macaddr_send" | "macaddr8_send" => match d {
            Datum::MacAddr(v) => Ok(v.to_vec()),
            Datum::MacAddr8(v) => Ok(v.to_vec()),
            other => Err(type_mismatch("macaddr", other)),
        },
        "anyarray_send" | "anycompatiblearray_send" => array_send(ctx, d),
        "-" => Err(no_binary_function(&type_name(ctx, ty), false)),
        _ if info.typtype == PSEUDO_TYPTYPE => Err(pseudo_error(&type_name(ctx, ty), "display")),
        _ => Err(unsupported_type(ctx, ty)),
    }
}

/// Function registry hook for implemented procs in the fallback catalog category.
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if let Some(found) = crate::jsonpath::funcs::lookup(proc) {
        return Some(found);
    }
    if let Some(found) = crate::xml::funcs::lookup(proc) {
        return Some(found);
    }
    if let Some(found) = geometry::lookup(proc) {
        return Some(found);
    }
    let function: ScalarFn = match proc.prosrc {
        "record_out" => |args, ctx| pg_io::output(&ctx.io_ctx(), TypeId::new(oids::RECORD, -1), &args[0]).map(Datum::Text),
        "biteq" => |args, _| bit_compare(args, |o| o.is_eq()),
        "bitne" => |args, _| bit_compare(args, |o| o.is_ne()),
        "bitlt" => |args, _| bit_compare(args, |o| o.is_lt()),
        "bitle" => |args, _| bit_compare(args, |o| o.is_le()),
        "bitgt" => |args, _| bit_compare(args, |o| o.is_gt()),
        "bitge" => |args, _| bit_compare(args, |o| o.is_ge()),
        "bitcmp" => |args, _| Ok(Datum::Int4(bits(&args[0])?.compare_int(bits(&args[1])?))),
        "bit_and" => |args, _| bit_combine(args, "AND", |a, b| a & b),
        "bit_or" => |args, _| bit_combine(args, "OR", |a, b| a | b),
        "bitxor" => |args, _| bit_combine(args, "XOR", |a, b| a ^ b),
        "bitnot" => |args, _| {
            let input = bits(&args[0])?;
            bit_result(input.len(), |i| !input.get(i))
        },
        "bitshiftleft" => |args, _| bit_shift(args, 1),
        "bitshiftright" => |args, _| bit_shift(args, -1),
        "bitcat" => |args, _| bit_concat(bits(&args[0])?, bits(&args[1])?),
        "bitlength" => bit_length,
        "" if proc.oid == 1812 => bit_length,
        "bitoctetlength" => |args, _| Ok(Datum::Int4(bits(&args[0])?.bytes().len() as i32)),
        "bit_bit_count" => |args, _| {
            Ok(Datum::Int8(bits(&args[0])?.bytes().iter().map(|b| i64::from(b.count_ones())).sum()))
        },
        "bitsubstr" | "bitsubstr_no_len" => |args, _| bit_substring(args),
        "bitposition" => |args, _| bit_position(&args[0], &args[1]),
        "bitgetbit" => |args, _| {
            let input = bits(&args[0])?;
            Ok(Datum::Int4(i32::from(input.get(bit_index(input, &args[1])?))))
        },
        "bitsetbit" => |args, _| {
            let input = bits(&args[0])?;
            let index = bit_index(input, &args[1])?;
            let bit = match args[2] {
                Datum::Int4(0) => false,
                Datum::Int4(1) => true,
                _ => return Err(PgError::new(SqlState(*b"22023"), "new bit must be 0 or 1")),
            };
            let mut result = input.clone();
            result.set(index, bit);
            Ok(Datum::Bits(result))
        },
        "bitoverlay" | "bitoverlay_no_len" => |args, _| bit_overlay(args),
        "bit" => |args, _| bit_scale(args, oids::BIT),
        "varbit" => |args, _| bit_scale(args, oids::VARBIT),
        "bitfromint4" | "bitfromint8" => |args, _| bit_from_int(args),
        "bittoint4" => |args, _| Ok(Datum::Int4(bit_to_int(&args[0], 32, "integer")? as i32)),
        "bittoint8" => |args, _| Ok(Datum::Int8(bit_to_int(&args[0], 64, "bigint")? as i64)),
        _ => return crate::tsearch::funcs::lookup(proc)
            .or_else(|| crate::money::lookup(proc))
            .or_else(|| crate::pg_lsn::lookup(proc))
            .or_else(|| network::lookup(proc))
            .or_else(|| crate::tid::lookup(proc))
            .or_else(|| crate::txid_snapshot::lookup(proc))
            .or_else(|| crate::range::funcs::lookup(proc)),
    };
    Some(FuncImpl::Scalar(function))
}

fn bit_length(args: &[Datum], _: &crate::context::FuncCtx) -> Result<Datum> {
    Ok(Datum::Int4(bits(&args[0])?.len() as i32))
}

fn bits(value: &Datum) -> Result<&BitString> {
    match value {
        Datum::Bits(value) => Ok(value),
        _ => Err(type_mismatch("Bits", value)),
    }
}

fn bit_result(len: u32, mut bit_at: impl FnMut(u32) -> bool) -> Result<Datum> {
    let mut result = BitString::zeroed(len)?;
    for index in 0..len {
        result.set(index, bit_at(index));
    }
    Ok(Datum::Bits(result))
}

fn bit_input(ty: TypeId, input: &str) -> Result<Datum> {
    let (digits, radix, width, kind) = match input.as_bytes().first() {
        Some(b'x' | b'X') => (&input[1..], 16, 4, "hexadecimal"),
        Some(b'b' | b'B') => (&input[1..], 2, 1, "binary"),
        _ => (input, 2, 1, "binary"),
    };
    let len = digits.len().checked_mul(width as usize)
        .and_then(|size| i32::try_from(size).ok())
        .ok_or_else(|| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "bit string is too large"))?;
    let mut result = BitString::zeroed(len as u32)?;
    for (index, c) in digits.chars().enumerate() {
        let digit = c.to_digit(radix).ok_or_else(|| {
            PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("\"{c}\" is not a valid {kind} digit"))
        })?;
        for offset in 0..width {
            result.set(index as u32 * width + offset, digit & (1 << (width - offset - 1)) != 0);
        }
    }
    coerce_bits(ty, Datum::Bits(result), false)
}

fn bit_output(value: &Datum) -> Result<String> {
    let input = bits(value)?;
    Ok((0..input.len()).map(|i| if input.get(i) { '1' } else { '0' }).collect())
}

fn bit_recv(ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let (header, packed) = buf.split_first_chunk::<4>().ok_or_else(|| {
        PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message")
    })?;
    // PG's VARBITMAXLEN is the last multiple of 8 an int32 holds.
    let len = u32::try_from(i32::from_be_bytes(*header))
        .ok()
        .filter(|len| *len <= (i32::MAX as u32) / 8 * 8)
        .ok_or_else(|| {
            let message = "invalid length in external bit string";
            PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, message)
        })?;
    let expected = (len as usize).div_ceil(8);
    if packed.len() < expected {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    if packed.len() > expected {
        return Err(pg_io::invalid_binary(""));
    }
    let mut bytes = packed.to_vec();
    if let Some(last) = bytes.last_mut() {
        *last &= BitString::last_mask(len);
    }
    coerce_bits(ty, Datum::Bits(BitString::from_packed(len, bytes)), false)
}

fn bit_send(value: &Datum) -> Result<Vec<u8>> {
    let input = bits(value)?;
    let mut buf = input.len().to_be_bytes().to_vec();
    buf.extend_from_slice(input.bytes());
    Ok(buf)
}

/// PG `VARBITMAXLEN`.
const VARBIT_MAX_LEN: i32 = i32::MAX - 7;

pub(crate) fn coerce_bits(ty: TypeId, value: Datum, explicit: bool) -> Result<Datum> {
    // Like PostgreSQL, a length outside `1..=VARBITMAXLEN` leaves the value alone.
    if ty.typmod <= 0 || ty.typmod > VARBIT_MAX_LEN || value.is_null() {
        return Ok(value);
    }
    let input = bits(&value)?;
    let width = ty.typmod as u32;
    let fixed = ty.oid == oids::BIT;
    if input.len() == width || (!fixed && input.len() < width) {
        return Ok(value);
    }
    if explicit {
        // Whole bytes, not bit by bit: the width may be billions.
        let mut result = BitString::zeroed(width)?;
        result.fill_bytes(input.bytes(), 0);
        return Ok(Datum::Bits(result));
    }
    if fixed {
        return Err(PgError::new(
            SqlState(*b"22026"),
            format!("bit string length {} does not match type bit({width})", input.len()),
        ));
    }
    Err(PgError::new(
        SqlState::STRING_DATA_RIGHT_TRUNCATION,
        format!("bit string too long for type bit varying({width})"),
    ))
}

fn bit_scale(args: &[Datum], oid: pgarbor_common::Oid) -> Result<Datum> {
    let [value, Datum::Int4(width), Datum::Bool(explicit)] = args else {
        return Err(PgError::internal("invalid bit coercion arguments"));
    };
    // A length that is not positive leaves the value alone; only a direct call can pass one.
    if *width <= 0 {
        return Ok(value.clone());
    }
    coerce_bits(TypeId::new(oid, *width), value.clone(), *explicit)
}

fn bit_compare(args: &[Datum], predicate: impl FnOnce(std::cmp::Ordering) -> bool) -> Result<Datum> {
    Ok(Datum::Bool(predicate(bits(&args[0])?.compare(bits(&args[1])?))))
}

/// Bitwise AND / OR / XOR of two bit strings of equal length (`op` is the word used in the 22026
/// error: `AND`, `OR`, `XOR`). Also the step of the `bit_and(bit)` family of aggregates.
pub(crate) fn bit_combine(args: &[Datum], op: &str, combine: impl Fn(bool, bool) -> bool) -> Result<Datum> {
    let (left, right) = (bits(&args[0])?, bits(&args[1])?);
    if left.len() != right.len() {
        return Err(PgError::new(
            SqlState(*b"22026"),
            format!("cannot {op} bit strings of different sizes"),
        ));
    }
    bit_result(left.len(), |i| combine(left.get(i), right.get(i)))
}

fn bit_shift(args: &[Datum], direction: i64) -> Result<Datum> {
    let [value, Datum::Int4(shift)] = args else {
        return Err(PgError::internal("invalid bit shift arguments"));
    };
    let input = bits(value)?;
    let displacement = i64::from(*shift) * direction;
    bit_result(input.len(), |i| {
        let source = i64::from(i) + displacement;
        (0..i64::from(input.len())).contains(&source) && input.get(source as u32)
    })
}

/// PG `bitposition(str, substr)`: 1-based bit offset of the leftmost occurrence of `substr` in
/// `str`, 0 when absent. An empty `str` yields 0 even for an empty `substr`.
fn bit_position(haystack: &Datum, needle: &Datum) -> Result<Datum> {
    let haystack = bit_output(haystack)?;
    let needle = bit_output(needle)?;
    if haystack.is_empty() {
        return Ok(Datum::Int4(0));
    }
    Ok(Datum::Int4(haystack.find(&needle).map_or(0, |i| i as i32 + 1)))
}

fn bit_concat(left: &BitString, right: &BitString) -> Result<Datum> {
    bit_result(left.len() + right.len(), |i| {
        if i < left.len() { left.get(i) } else { right.get(i - left.len()) }
    })
}

fn bit_index(input: &BitString, index: &Datum) -> Result<u32> {
    let Datum::Int4(index) = index else {
        return Err(type_mismatch("Int4", index));
    };
    if *index < 0 || *index as u32 >= input.len() {
        return Err(PgError::new(
            SqlState(*b"2202E"),
            format!("bit index {index} out of valid range (0..{})", i64::from(input.len()) - 1),
        ));
    }
    Ok(*index as u32)
}

fn bit_substring(args: &[Datum]) -> Result<Datum> {
    let (input, start, count) = match args {
        [input, Datum::Int4(start), Datum::Int4(count)] => (bits(input)?, *start, Some(*count)),
        [input, Datum::Int4(start)] => (bits(input)?, *start, None),
        _ => return Err(PgError::internal("invalid bit substring arguments")),
    };
    if count.is_some_and(|count| count < 0) {
        return Err(PgError::new(SqlState(*b"22011"), "negative substring length not allowed"));
    }
    let len = i64::from(input.len());
    let offset = i64::from(start) - 1;
    let begin = offset.clamp(0, len);
    let end = count.map_or(len, |n| offset + i64::from(n)).clamp(begin, len);
    bit_result((end - begin) as u32, |i| input.get(begin as u32 + i))
}

fn bit_overlay(args: &[Datum]) -> Result<Datum> {
    let (input, replacement, start, count) = match args {
        [input, replacement, Datum::Int4(start), Datum::Int4(count)] => {
            (bits(input)?, bits(replacement)?, *start, *count)
        }
        [input, replacement, Datum::Int4(start)] => {
            let replacement = bits(replacement)?;
            (bits(input)?, replacement, *start, replacement.len() as i32)
        }
        _ => return Err(PgError::internal("invalid bit overlay arguments")),
    };
    if start <= 0 {
        return Err(PgError::new(SqlState(*b"22011"), "negative substring length not allowed"));
    }
    let tail = start.checked_add(count).ok_or_else(|| {
        PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")
    })?;
    let prefix = (start as u32 - 1).min(input.len());
    let tail = (i64::from(tail) - 1).clamp(0, i64::from(input.len())) as u32;
    let middle_end = prefix + replacement.len();
    let len = middle_end.checked_add(input.len() - tail).ok_or_else(|| {
        PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "bit string is too large")
    })?;
    bit_result(len, |i| {
        if i < prefix {
            input.get(i)
        } else if i < middle_end {
            replacement.get(i - prefix)
        } else {
            input.get(tail + (i - middle_end))
        }
    })
}

fn bit_from_int(args: &[Datum]) -> Result<Datum> {
    let [value, Datum::Int4(width)] = args else {
        return Err(PgError::internal("invalid integer-to-bit arguments"));
    };
    let value = match value {
        Datum::Int4(value) => i64::from(*value),
        Datum::Int8(value) => *value,
        _ => return Err(type_mismatch("integer", value)),
    };
    let len = if *width > 0 && *width <= VARBIT_MAX_LEN { *width as u32 } else { 1 };
    let mut result = BitString::zeroed(len)?;
    if value < 0 {
        result.fill_bytes(&[], u8::MAX);
    }
    // Every bit above the low 64 repeats the sign.
    for i in len.saturating_sub(64)..len {
        result.set(i, value >> (len - i - 1).min(63) & 1 != 0);
    }
    Ok(Datum::Bits(result))
}

fn bit_to_int(value: &Datum, width: u32, name: &str) -> Result<u64> {
    let input = bits(value)?;
    if input.len() > width {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("{name} out of range")));
    }
    Ok((0..input.len()).fold(0, |result, i| (result << 1) | u64::from(input.get(i))))
}

/// 0A000 for unsupported procs.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    // What pg_upgrade alone may call: a server is never in that mode (PG `CHECK_IS_BINARY_UPGRADE`).
    if proc.name.starts_with("binary_upgrade_") {
        return PgError::new(
            SqlState::CANT_CHANGE_RUNTIME_PARAM,
            "function can only be called when server is in binary upgrade mode",
        );
    }
    PgError::unimplemented(LEASE, format!("function {}", proc.name))
}

/// 0A000 for unsupported aggregates (xmlagg).
pub(crate) fn unsupported_aggregate(agg: &BuiltinAggregate) -> PgError {
    PgError::unimplemented(LEASE, format!("aggregate {}", agg.name))
}

// ---------------------------------------------------------------------------------------------
// Pseudo types: anyarray / anycompatiblearray
// ---------------------------------------------------------------------------------------------

/// Array type OID of a `Datum::Array`'s element type, as the array I/O needs it.
fn array_type_for(ctx: &IoCtx, d: &Datum) -> Result<TypeId> {
    let a = match d {
        Datum::Array(a) => a,
        _ => return Err(type_mismatch("Array", d)),
    };
    // Array I/O reads the element type from the value. An element that is itself an array (the
    // `anyarray` statistics of an array column) has no array type of its own.
    Ok(TypeId::of(registry::array_type_of(ctx.env, a.elem).unwrap_or(a.elem)))
}

/// `anyarray_out` is PG's `array_out`.
fn array_out(ctx: &IoCtx, d: &Datum) -> Result<String> {
    array::io::output(ctx, array_type_for(ctx, d)?, d)
}

/// `anyarray_send` is PG's `array_send`.
fn array_send(ctx: &IoCtx, d: &Datum) -> Result<Vec<u8>> {
    array::io::send(ctx, array_type_for(ctx, d)?, d)
}

// ---------------------------------------------------------------------------------------------
// money (cash.c, C locale)
// ---------------------------------------------------------------------------------------------

fn money_range(s: &str) -> PgError {
    PgError::new(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("value \"{s}\" is out of range for type money"),
    )
}

/// Port of PG `cash_in` under `lc_monetary = C`. Values are accumulated as negatives so that
/// `-9223372036854775808` cents is representable, then the sign is applied.
fn money_in(s: &str) -> Result<Datum> {
    let b = c_string_bytes(s);
    let mut i = skip_space(b, 0);
    if starts_at(b, i, MONEY_CSYMBOL) {
        i += MONEY_CSYMBOL.len();
    }
    i = skip_space(b, i);

    let mut negative = false;
    if starts_at(b, i, MONEY_NSYMBOL) {
        negative = true;
        i += MONEY_NSYMBOL.len();
    } else if b.get(i) == Some(&b'(') {
        negative = true;
        i += 1;
    } else if starts_at(b, i, MONEY_PSYMBOL) {
        i += MONEY_PSYMBOL.len();
    }
    i = skip_space(b, i);
    if starts_at(b, i, MONEY_CSYMBOL) {
        i += MONEY_CSYMBOL.len();
    }
    i = skip_space(b, i);

    let mut value: i64 = 0;
    let mut dec: usize = 0;
    let mut seen_dot = false;
    while let Some(&c) = b.get(i) {
        if c.is_ascii_digit() && (!seen_dot || dec < MONEY_FRAC_DIGITS) {
            let digit = i64::from(c - b'0');
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_sub(digit))
                .ok_or_else(|| money_range(s))?;
            if seen_dot {
                dec += 1;
            }
            i += 1;
        } else if c == MONEY_DSYMBOL && !seen_dot {
            seen_dot = true;
            i += 1;
        } else if starts_at(b, i, MONEY_SSYMBOL) {
            i += MONEY_SSYMBOL.len();
        } else {
            break;
        }
    }

    // Round off on one more digit (value is built negative, so "round up" means subtract).
    if b.get(i).is_some_and(|c| c.is_ascii_digit() && *c >= b'5') {
        value = value.checked_sub(1).ok_or_else(|| money_range(s))?;
    }

    // Adjust for fewer than the required fractional digits.
    while dec < MONEY_FRAC_DIGITS {
        value = value.checked_mul(10).ok_or_else(|| money_range(s))?;
        dec += 1;
    }

    // Only trailing digits, whitespace, ')', a trailing sign or a trailing currency symbol may follow.
    while b.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    while let Some(&c) = b.get(i) {
        if c_isspace(c) || c == b')' {
            i += 1;
        } else if starts_at(b, i, MONEY_NSYMBOL) {
            negative = true;
            i += MONEY_NSYMBOL.len();
        } else if starts_at(b, i, MONEY_PSYMBOL) {
            i += MONEY_PSYMBOL.len();
        } else if starts_at(b, i, MONEY_CSYMBOL) {
            i += MONEY_CSYMBOL.len();
        } else {
            return Err(pg_io::invalid_input_syntax("money", s));
        }
    }

    let cents = if negative { value } else { value.checked_neg().ok_or_else(|| money_range(s))? };
    Ok(Datum::Int8(cents))
}

/// Port of PG `cash_out` under `lc_monetary = C`: `$1,234.56`, negative `-$1.00`.
fn money_out(d: &Datum) -> Result<String> {
    let cents = match d {
        Datum::Int8(v) => *v,
        _ => return Err(type_mismatch("Int8", d)),
    };
    let negative = cents < 0;
    let mut uvalue = cents.unsigned_abs();

    // Digits are produced right to left, then reversed.
    let mut rev: Vec<u8> = Vec::with_capacity(32);
    let mut digit_pos: i64 = MONEY_FRAC_DIGITS as i64;
    loop {
        if digit_pos == 0 {
            rev.push(MONEY_DSYMBOL);
        } else if digit_pos < 0 && digit_pos % MONEY_GROUP == 0 {
            rev.extend_from_slice(MONEY_SSYMBOL);
        }
        rev.push(b'0' + (uvalue % 10) as u8);
        uvalue /= 10;
        digit_pos -= 1;
        if uvalue == 0 && digit_pos < 0 {
            break;
        }
    }
    rev.reverse();
    let body = String::from_utf8_lossy(&rev).into_owned();

    // Sign precedes the currency symbol; no spaces (sep_by_space is CHAR_MAX in C).
    let mut out = String::with_capacity(body.len() + 2);
    if negative {
        out.push('-');
    }
    out.push('$');
    out.push_str(&body);
    Ok(out)
}

/// `cash_recv`: one big-endian i64, nothing left over.
fn money_recv(buf: &[u8]) -> Result<Datum> {
    if buf.len() < 8 {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    if buf.len() > 8 {
        return Err(pg_io::invalid_binary(""));
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(buf);
    Ok(Datum::Int8(i64::from_be_bytes(raw)))
}

/// `cash_send`: one big-endian i64.
fn money_send(d: &Datum) -> Result<Vec<u8>> {
    match d {
        Datum::Int8(v) => Ok(v.to_be_bytes().to_vec()),
        _ => Err(type_mismatch("Int8", d)),
    }
}

// ---------------------------------------------------------------------------------------------
// aclitem (acl.c)
// ---------------------------------------------------------------------------------------------

/// `is_safe_acl_char`: ASCII alphanumerics and `_`; high-bit bytes only when reading identifiers.
fn is_safe_acl_char(c: u8, is_getid: bool) -> bool {
    if c >= 0x80 {
        return is_getid;
    }
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Port of `getid`: one identifier (bare or double-quoted, `""` escapes a quote), then whitespace.
/// Returns the name bytes and the position after the trailing whitespace. An empty name means none.
fn acl_getid(b: &[u8], mut i: usize) -> Result<(Vec<u8>, usize)> {
    i = skip_space(b, i);
    let mut name: Vec<u8> = Vec::new();
    let mut in_quotes = false;
    while let Some(&c) = b.get(i) {
        if !(in_quotes || c == b'"' || is_safe_acl_char(c, true)) {
            break;
        }
        if c == b'"' {
            if !in_quotes {
                in_quotes = true;
                i += 1;
                continue;
            }
            if b.get(i + 1) != Some(&b'"') {
                in_quotes = false;
                i += 1;
                continue;
            }
            // Escaped double quote: skip the first one and keep the second.
            i += 1;
        }
        if name.len() >= ACL_NAME_MAX {
            return Err(PgError::new(SqlState::NAME_TOO_LONG, "identifier too long")
                .with_detail(format!("Identifier must be less than {} characters.", ACL_NAME_MAX + 1)));
        }
        name.push(b[i]);
        i += 1;
    }
    i = skip_space(b, i);
    Ok((name, i))
}

/// Port of `putid`: quote the role name when it has characters outside the safe set.
fn acl_put_id(out: &mut String, name: &str) {
    let safe = name.bytes().all(|c| is_safe_acl_char(c, false));
    if !safe {
        out.push('"');
    }
    for ch in name.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    if !safe {
        out.push('"');
    }
}

fn bytes_to_name(v: Vec<u8>) -> Result<String> {
    String::from_utf8(v).map_err(|_| PgError::internal("aclitem name is not valid UTF-8"))
}

/// Starts the role OID that an `aclitem` value holds in place of a role name. PostgreSQL's value
/// holds OIDs, so it follows a rename and never denotes a later role that reuses the name. It is
/// NUL, which no SQL text can contain, so a value of unknown type is never mistaken for text.
pub const ACL_ROLE_OID: char = '\0';

/// How [`ACL_ROLE_OID`] is written by output that must be read back (`TypeEnv::reg_as_oid`).
const ACL_ROLE_OID_WRITTEN: char = '\u{1}';

/// The value's form of a role: its OID, or the name itself where no role of that name is known.
fn acl_role_value(ctx: &IoCtx, b: &[u8], i: usize) -> Result<(String, usize)> {
    // An OID form being read back.
    let start = skip_space(b, i);
    if ctx.env.reads_role_oids() && b.get(start) == Some(&(ACL_ROLE_OID_WRITTEN as u8)) {
        let digits = b[start + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        let end = start + 1 + digits;
        let oid = bytes_to_name(b[start + 1..end].to_vec())?.parse::<u32>()
            .map_err(|_| PgError::internal("malformed aclitem role OID"))?;
        return Ok((format!("{ACL_ROLE_OID}{oid}"), skip_space(b, end)));
    }
    let (name, j) = acl_getid(b, i)?;
    let name = bytes_to_name(name)?;
    if name.is_empty() {
        return Ok((name, j));
    }
    let quoted = format!("\"{}\"", name.replace('"', "\"\""));
    Ok(match ctx.env.reg_lookup(RegKind::Role, &quoted)? {
        Some(oid) => (format!("{ACL_ROLE_OID}{oid}"), j),
        None => (name, j),
    })
}

/// Append a role of an `aclitem` value as `aclitemout` prints it (PG `putid`; a dropped role
/// prints as its OID).
fn acl_put_role(ctx: &IoCtx, out: &mut String, role: &str) {
    let Some(oid) = role.strip_prefix(ACL_ROLE_OID).and_then(|d| d.parse::<u32>().ok()) else {
        out.push_str(role);
        return;
    };
    match ctx.env.reg_name(RegKind::Role, oid) {
        // `reg_name` quotes as an identifier; `putid` has its own quoting.
        Some(n) => match n.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
            Some(inner) => acl_put_id(out, &inner.replace("\"\"", "\"")),
            None => acl_put_id(out, &n),
        },
        None => out.push_str(&oid.to_string()),
    }
}

/// Whether a value of unknown type is an `aclitem`: its grantor is a role OID.
pub(crate) fn is_acl_value(value: &str) -> bool {
    acl_value_parts(value).is_some_and(|(_, _, grantor)| grantor.starts_with(ACL_ROLE_OID))
}

/// Split an `aclitem` value into grantee, privileges and grantor.
pub(crate) fn acl_value_parts(value: &str) -> Option<(&str, &str, &str)> {
    // A quoted name may hold either separator.
    let sep = |s: &str, sep: char| {
        let mut quoted = false;
        s.char_indices().find_map(|(i, c)| {
            quoted ^= c == '"';
            (c == sep && !quoted).then_some(i)
        })
    };
    let (grantee, rest) = value.split_at(sep(value, '=')?);
    let (privs, grantor) = rest[1..].split_once('/')?;
    Some((grantee, privs, grantor))
}

/// Port of `aclitemin` (through `aclparse`). The result is held as `Datum::Text`: the canonical
/// text `aclitemout` prints, with each known role as [`ACL_ROLE_OID`] and its OID.
fn aclitem_in(ctx: &IoCtx, s: &str) -> Result<Datum> {
    let b = c_string_bytes(s);
    let (mut grantee, mut i) = acl_role_value(ctx, b, 0)?;
    if b.get(i) != Some(&b'=') {
        let (name, after) = acl_getid(b, 0)?;
        i = after;
        // A keyword ("group" / "user") precedes the name.
        if name.as_slice() != b"group" && name.as_slice() != b"user" {
            return Err(PgError::new(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("unrecognized key word: \"{}\"", String::from_utf8_lossy(&name)),
            )
            .with_hint("ACL key word must be \"group\" or \"user\"."));
        }
        let (next_name, j) = acl_role_value(ctx, b, i)?;
        if next_name.is_empty() {
            return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "missing name")
                .with_hint("A name must follow the \"group\" or \"user\" key word."));
        }
        grantee = next_name;
        i = j;
    }
    if b.get(i) != Some(&b'=') {
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "missing \"=\" sign"));
    }

    // Privilege letters, each optionally followed by '*' (grant option for the preceding letter).
    let mut privs: u32 = 0;
    let mut goption: u32 = 0;
    let mut read: u32 = 0;
    i += 1;
    while let Some(&c) = b.get(i) {
        if !(c.is_ascii_alphabetic() || c == b'*') {
            break;
        }
        if c == b'*' {
            goption |= read;
        } else {
            match ACL_ALL_RIGHTS.iter().position(|&r| r == c) {
                Some(p) => read = 1u32 << p,
                None => {
                    return Err(PgError::new(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!(
                            "invalid mode character: must be one of \"{}\"",
                            String::from_utf8_lossy(ACL_ALL_RIGHTS)
                        ),
                    ));
                }
            }
        }
        privs |= read;
        i += 1;
    }

    acl_require_role(ctx, &grantee)?;

    // Grantor. PG 18.7 (`src/backend/utils/adt/acl.c:404-412`) defaults a missing grantor to
    // `BOOTSTRAP_SUPERUSERID` (10) AND emits `WARNING` `01007` (`ERRCODE_INVALID_GRANTOR`,
    // "defaulting grantor to user ID 10"). `IoCtx` / `pg_io::input` returns `Result<Datum>` with
    // no `SessionContext::notice` warning channel (per `contracts/crates/pgarbor-types.md`), so
    // this stays 0A000 rather than silently dropping PG's warning pending an `IoCtx` contract
    // amendment.
    let after_privs = skip_space(b, i);
    if after_privs >= b.len() {
        return Err(PgError::unimplemented(
            LEASE,
            "aclitem without a grantor (PostgreSQL defaults it to the bootstrap superuser)",
        ));
    }
    if b[after_privs] != b'/' {
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "extra garbage at the end of the ACL specification"));
    }
    let (grantor, j) = acl_role_value(ctx, b, after_privs + 1)?;
    if grantor.is_empty() {
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "a name must follow the \"/\" sign"));
    }
    acl_require_role(ctx, &grantor)?;
    if j < b.len() {
        return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "extra garbage at the end of the ACL specification"));
    }

    // Canonical form, as aclitemout prints it: PUBLIC grantee is empty; each privilege letter is
    // followed by '*' when it has a grant option.
    let mut out = String::with_capacity(grantee.len() + grantor.len() + 20);
    acl_put_value_role(&mut out, &grantee);
    out.push('=');
    for (bit, &letter) in ACL_ALL_RIGHTS.iter().enumerate() {
        let mask = 1u32 << bit;
        if privs & mask != 0 {
            out.push(char::from(letter));
        }
        if goption & mask != 0 {
            out.push('*');
        }
    }
    out.push('/');
    acl_put_value_role(&mut out, &grantor);
    Ok(Datum::Text(out))
}

/// PG `get_role_oid`: a role that [`acl_role_value`] left as a name was not found. PUBLIC is empty.
fn acl_require_role(ctx: &IoCtx, role: &str) -> Result<()> {
    if role.is_empty() || role.starts_with(ACL_ROLE_OID) || !ctx.env.knows_roles() {
        return Ok(());
    }
    Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{role}\" does not exist")))
}

/// Append a role to a value: an OID form as is, a name quoted, PUBLIC (empty) as nothing.
fn acl_put_value_role(out: &mut String, role: &str) {
    if role.starts_with(ACL_ROLE_OID) {
        out.push_str(role);
    } else if !role.is_empty() {
        acl_put_id(out, role);
    }
}

/// `aclitemout`: the value with each role OID written as the role's current name.
fn aclitem_out(ctx: &IoCtx, d: &Datum) -> Result<String> {
    let Datum::Text(value) = d else {
        return Err(type_mismatch("Text", d));
    };
    if ctx.env.reg_as_oid() {
        return Ok(value.replace(ACL_ROLE_OID, &ACL_ROLE_OID_WRITTEN.to_string()));
    }
    let Some((grantee, privs, grantor)) = acl_value_parts(value) else {
        return Err(PgError::internal("malformed aclitem value"));
    };
    let mut out = String::with_capacity(value.len());
    acl_put_role(ctx, &mut out, grantee);
    out.push('=');
    out.push_str(privs);
    out.push('/');
    acl_put_role(ctx, &mut out, grantor);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::IoConfig;

    const MONEY: TypeId = TypeId::of(790);
    const ACLITEM: TypeId = TypeId::of(1033);
    const GTSVECTOR: TypeId = TypeId::of(3642);
    const ANYELEMENT: TypeId = TypeId::of(2283);
    const ANYARRAY: TypeId = TypeId::of(2277);

    fn with_ctx<R>(f: impl FnOnce(&IoCtx) -> R) -> R {
        let cfg = IoConfig::default();
        let ctx = IoCtx::new(registry::builtin_env(), &cfg);
        f(&ctx)
    }

    #[test]
    fn tsvector_recv_refuses_a_negative_lexeme_count_as_an_internal_error() {
        // PG tsvector_recv: `invalid size of tsvector` is an elog, so SQLSTATE XX000.
        let neg = (-1i32).to_be_bytes();
        let e = with_ctx(|ctx| err_of(recv(ctx, TypeId::of(3614), &neg)));
        assert_eq!(e.sqlstate.code(), "XX000");
        assert_eq!(e.message, "invalid size of tsvector");
    }

    fn err_of<T: std::fmt::Debug>(r: Result<T>) -> PgError {
        match r {
            Ok(v) => panic!("expected an error, got {v:?}"),
            Err(e) => e,
        }
    }

    #[test]
    fn bit_io_and_tuple_round_trip() {
        with_ctx(|ctx| {
            for (input, output, packed) in [
                ("b", "", vec![0, 0, 0, 0]),
                ("x0a0", "000010100000", vec![0, 0, 0, 12, 0x0a, 0]),
                ("000000011", "000000011", vec![0, 0, 0, 9, 1, 0x80]),
            ] {
                for oid in [oids::BIT, oids::VARBIT] {
                    let ty = TypeId::of(oid);
                    let datum = pg_io::input(ctx, ty, input).unwrap();
                    assert_eq!(pg_io::output(ctx, ty, &datum).unwrap(), output);
                    assert_eq!(pg_io::send(ctx, ty, &datum).unwrap(), packed);
                    assert_eq!(pg_io::recv(ctx, ty, &packed).unwrap(), datum);

                    let row = vec![Datum::Null, Datum::record(vec![datum])];
                    let tuple = crate::tuple::encode_row(&row).unwrap();
                    assert_eq!(tuple[0], 2);
                    assert_eq!(crate::tuple::decode_row(&tuple).unwrap(), row);
                    assert_eq!(crate::tuple::decode_columns(&tuple, &[0], 2).unwrap(), vec![Datum::Null; 2]);
                }
            }
            assert!(crate::tuple::decode_row(&[2, 1, 0x18, 3, 0x01]).is_err());
            assert!(crate::tuple::decode_columns(&[2, 1, 0x18, 3, 0x01], &[], 1).is_err());
            assert!(crate::tuple::decode_row(&[1, 1, 0x18, 3, 0x00]).is_err());
            assert_eq!(crate::tuple::decode_row(&[1, 1, 0]).unwrap(), vec![Datum::Null]);
        });
    }

    #[test]
    fn bit_keys_match_comparison_across_prefixes_and_byte_boundaries() {
        use crate::keycodec::{KeyColumn, encode_key_vec};

        let ty = TypeId::of(oids::VARBIT);
        let env = registry::builtin_env();
        let values: Vec<_> = ["", "0", "00", "000000001", "00000001", "01", "1", "10"]
            .into_iter()
            .map(|text| bit_input(ty, text).unwrap())
            .collect();
        for desc in [false, true] {
            let column = KeyColumn { ty, desc, nulls_first: false, collation: 0 };
            let keys: Vec<_> = values.iter().map(|value| {
                encode_key_vec(env, std::slice::from_ref(&column), std::slice::from_ref(value)).unwrap()
            }).collect();
            for (items, keys) in values.windows(2).zip(keys.windows(2)) {
                assert!(crate::compare::cmp_datums(env, ty, &items[0], &items[1]).unwrap().is_lt());
                assert_eq!(keys[0] < keys[1], !desc);
            }
        }
    }

    #[test]
    fn bit_width_and_operator_errors() {
        let fixed = TypeId::new(oids::BIT, 3);
        let varying = TypeId::new(oids::VARBIT, 3);
        let short = bit_input(TypeId::of(oids::BIT), "01").unwrap();
        assert_eq!(bit_input(fixed, "01").unwrap_err().sqlstate, SqlState(*b"22026"));
        assert_eq!(bit_input(varying, "x0").unwrap_err().sqlstate, SqlState::STRING_DATA_RIGHT_TRUNCATION);
        for invalid in ["b 0", "b0 ", "b2", "x 0", "x0 ", "xg"] {
            assert_eq!(bit_input(fixed, invalid).unwrap_err().sqlstate, SqlState::INVALID_TEXT_REPRESENTATION);
        }
        let padded = coerce_bits(fixed, short.clone(), true).unwrap();
        assert_eq!(bit_output(&padded).unwrap(), "010");
        let error = bit_combine(&[short, padded.clone()], "AND", |a, b| a & b).unwrap_err();
        assert_eq!(error.sqlstate, SqlState(*b"22026"));
        assert_eq!(error.message, "cannot AND bit strings of different sizes");
        assert_eq!(bit_output(&bit_shift(&[padded.clone(), Datum::Int4(-1)], 1).unwrap()).unwrap(), "001");
        assert_eq!(bit_output(&bit_shift(&[padded, Datum::Int4(i32::MIN)], -1).unwrap()).unwrap(), "000");
        let bits = |text: &str| bit_input(TypeId::of(oids::VARBIT), text).unwrap();
        assert_eq!(bit_position(&bits("00001010"), &bits("1010")).unwrap(), Datum::Int4(5));
        assert_eq!(bit_position(&bits("0000101"), &bits("1010")).unwrap(), Datum::Int4(0));
        assert_eq!(bit_position(&bits("00001010"), &bits("")).unwrap(), Datum::Int4(1));
        assert_eq!(bit_position(&bits(""), &bits("")).unwrap(), Datum::Int4(0));
        assert_eq!(bit_position(&bits(""), &bits("0")).unwrap(), Datum::Int4(0));
    }

    #[test]
    fn money_input_accepts_symbol_grouping_and_plain_forms() {
        with_ctx(|ctx| {
            assert_eq!(pg_io::input(ctx, MONEY, "$1,234.56").unwrap(), Datum::Int8(123_456));
            assert_eq!(pg_io::input(ctx, MONEY, "1234.56").unwrap(), Datum::Int8(123_456));
            assert_eq!(pg_io::input(ctx, MONEY, "  $ 1,234.56  ").unwrap(), Datum::Int8(123_456));
        });
    }

    #[test]
    fn money_negative_forms() {
        with_ctx(|ctx| {
            assert_eq!(pg_io::input(ctx, MONEY, "-$1").unwrap(), Datum::Int8(-100));
            assert_eq!(pg_io::input(ctx, MONEY, "(1.00)").unwrap(), Datum::Int8(-100));
            assert_eq!(pg_io::input(ctx, MONEY, "$-1.00").unwrap(), Datum::Int8(-100));
            assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(-100)).unwrap(), "-$1.00");
        });
    }

    #[test]
    fn money_rounding_and_fraction_padding() {
        with_ctx(|ctx| {
            // One extra digit (>= 5) rounds the value away from zero when built negative.
            assert_eq!(pg_io::input(ctx, MONEY, "1.005").unwrap(), Datum::Int8(101));
            assert_eq!(pg_io::input(ctx, MONEY, "1.004").unwrap(), Datum::Int8(100));
            assert_eq!(pg_io::input(ctx, MONEY, "1.5").unwrap(), Datum::Int8(150));
            assert_eq!(pg_io::input(ctx, MONEY, "7").unwrap(), Datum::Int8(700));
        });
    }

    #[test]
    fn money_output_grouping() {
        with_ctx(|ctx| {
            assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(123_456)).unwrap(), "$1,234.56");
            assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(0)).unwrap(), "$0.00");
            assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(100_000)).unwrap(), "$1,000.00");
            assert_eq!(pg_io::output(ctx, MONEY, &Datum::Int8(5)).unwrap(), "$0.05");
            assert_eq!(
                pg_io::output(ctx, MONEY, &Datum::Int8(i64::MIN)).unwrap(),
                "-$92,233,720,368,547,758.08"
            );
        });
    }

    #[test]
    fn money_roundtrip() {
        with_ctx(|ctx| {
            let d = pg_io::input(ctx, MONEY, "$1,234.56").unwrap();
            let text = pg_io::output(ctx, MONEY, &d).unwrap();
            assert_eq!(text, "$1,234.56");
            assert_eq!(pg_io::input(ctx, MONEY, &text).unwrap(), d);
        });
    }

    #[test]
    fn money_input_errors() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::input(ctx, MONEY, "abc"));
            assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);
            assert_eq!(e.message, "invalid input syntax for type money: \"abc\"");

            let e = err_of(pg_io::input(ctx, MONEY, "92233720368547758.08"));
            assert!(e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
            assert_eq!(e.message, "value \"92233720368547758.08\" is out of range for type money");
        });
    }

    #[test]
    fn money_binary_roundtrip_and_errors() {
        with_ctx(|ctx| {
            let d = Datum::Int8(-123_456);
            let bytes = pg_io::send(ctx, MONEY, &d).unwrap();
            assert_eq!(bytes, (-123_456i64).to_be_bytes().to_vec());
            assert_eq!(pg_io::recv(ctx, MONEY, &bytes).unwrap(), d);

            let e = err_of(pg_io::recv(ctx, MONEY, &bytes[..7]));
            assert!(e.sqlstate == SqlState::PROTOCOL_VIOLATION);
            let mut long = bytes.clone();
            long.push(0);
            let e = err_of(pg_io::recv(ctx, MONEY, &long));
            assert!(e.sqlstate == SqlState::INVALID_BINARY_REPRESENTATION);
        });
    }

    #[test]
    fn aclitem_passes_through_canonical_text() {
        with_ctx(|ctx| {
            assert_eq!(
                pg_io::input(ctx, ACLITEM, "alice=r*w/bob").unwrap(),
                Datum::Text("alice=r*w/bob".to_string())
            );
            assert_eq!(pg_io::output(ctx, ACLITEM, &Datum::Text("alice=r*w/bob".into())).unwrap(), "alice=r*w/bob");
            assert_eq!(pg_io::input(ctx, ACLITEM, "=r/postgres").unwrap(), Datum::Text("=r/postgres".into()));
            assert_eq!(pg_io::input(ctx, ACLITEM, "alice=/bob").unwrap(), Datum::Text("alice=/bob".into()));
        });
    }

    #[test]
    fn aclitem_canonicalizes_privilege_order_and_keyword() {
        with_ctx(|ctx| {
            assert_eq!(pg_io::input(ctx, ACLITEM, "alice=wr/bob").unwrap(), Datum::Text("alice=rw/bob".into()));
            assert_eq!(pg_io::input(ctx, ACLITEM, "group staff=r/bob").unwrap(), Datum::Text("staff=r/bob".into()));
            assert_eq!(pg_io::input(ctx, ACLITEM, "alice=rr/bob").unwrap(), Datum::Text("alice=r/bob".into()));
        });
    }

    #[test]
    fn aclitem_quotes_unsafe_names() {
        with_ctx(|ctx| {
            assert_eq!(pg_io::input(ctx, ACLITEM, "\"a\"\"b\"=r/x").unwrap(), Datum::Text("\"a\"\"b\"=r/x".into()));
            assert_eq!(pg_io::input(ctx, ACLITEM, "\"Bob Smith\"=r/x").unwrap(), Datum::Text("\"Bob Smith\"=r/x".into()));
        });
    }

    #[test]
    fn aclitem_errors() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::input(ctx, ACLITEM, "alice=z/bob"));
            assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);
            assert_eq!(e.message, "invalid mode character: must be one of \"arwdDxtXUCTcsAm\"");

            let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r/bob x"));
            assert!(e.sqlstate == SqlState::INVALID_TEXT_REPRESENTATION);

            let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r/"));
            assert_eq!(e.message, "a name must follow the \"/\" sign");

            let e = err_of(pg_io::input(ctx, ACLITEM, "alice r/bob"));
            assert_eq!(e.message, "unrecognized key word: \"alice\"");

            let e = err_of(pg_io::input(ctx, ACLITEM, "group alice"));
            assert_eq!(e.message, "missing \"=\" sign");

            let e = err_of(pg_io::input(ctx, ACLITEM, "alice=r"));
            assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        });
    }

    #[test]
    fn aclitem_has_no_binary_functions() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::recv(ctx, ACLITEM, &[]));
            assert!(e.sqlstate == SqlState::UNDEFINED_FUNCTION);
            assert_eq!(e.message, "no binary input function available for type aclitem");
            let e = err_of(pg_io::send(ctx, ACLITEM, &Datum::Text("alice=r/bob".into())));
            assert_eq!(e.message, "no binary output function available for type aclitem");
        });
    }

    #[test]
    fn unsupported_types_keep_the_lease_error() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::input(ctx, GTSVECTOR, "x"));
            assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(e.message, "type gtsvector is not supported by PGArbor yet");
            assert_eq!(e.detail.as_deref(), Some("pgarbor-unimplemented: TYP-42"));
        });
    }

    #[test]
    fn pseudo_types_reject_io_with_pg_texts() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::input(ctx, ANYELEMENT, "x"));
            assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(e.message, "cannot accept a value of type anyelement");

            let e = err_of(pg_io::output(ctx, ANYELEMENT, &Datum::Int4(1)));
            assert_eq!(e.message, "cannot display a value of type anyelement");

            let e = err_of(pg_io::recv(ctx, ANYARRAY, &[]));
            assert_eq!(e.message, "cannot accept a value of type anyarray");
        });
    }

    #[test]
    fn pg_mcv_list_literal_input_is_rejected_like_pg() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::input(ctx, TypeId::of(5017), "\\x00"));
            assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(e.message, "cannot accept a value of type pg_mcv_list");
        });
    }

    #[test]
    fn anyarray_output_rejects_non_array_datum() {
        with_ctx(|ctx| {
            let e = err_of(pg_io::output(ctx, ANYARRAY, &Datum::Int4(1)));
            assert!(e.sqlstate == SqlState::INTERNAL_ERROR);
        });
    }
}

#[cfg(test)]
mod huge_width_tests {
    use super::*;

    #[test]
    fn widths_out_of_range_and_negative_integers() {
        let make = |v: i32, w: i32| match bit_from_int(&[Datum::Int4(v), Datum::Int4(w)]) {
            Ok(Datum::Bits(b)) => bit_output(&Datum::Bits(b)).unwrap(),
            other => panic!("{other:?}"),
        };
        // PostgreSQL 18.6: "bit"(1, 2147483647) is B'1'.
        assert_eq!(make(1, i32::MAX), "1");
        assert_eq!(make(-2, 70), format!("{}0", "1".repeat(69)));
        assert_eq!(make(5, 12), "000000000101");
        let one = Datum::Bits(BitString::from_packed(1, vec![0x80]));
        let kept = coerce_bits(TypeId::new(oids::BIT, i32::MAX), one.clone(), true).unwrap();
        assert_eq!(kept, one);
    }
}
