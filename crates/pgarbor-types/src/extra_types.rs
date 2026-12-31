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
use crate::context::IoCtx;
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
        result.set(i, (value >> (len - i - 1).min(63)) & 1 != 0);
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


#[path = "extra_types_money_acl.rs"]
mod money_acl;
pub use self::money_acl::ACL_ROLE_OID;
pub(crate) use self::money_acl::{ACL_ALL_RIGHTS, acl_value_parts, is_acl_value};
use self::money_acl::{aclitem_in, aclitem_out, money_in, money_out, money_recv, money_send};

#[cfg(test)]
#[path = "extra_types_tests.rs"]
mod tests;
