//! `uuid` I/O and functions (TYPE-07). Lease TYP-20.
//!
//! PG18 reference: `utils/adt/uuid.c` (`string_to_uuid`, `uuid_out`, `gen_random_uuid`, `uuidv7`,
//! `uuid_extract_version`, `uuid_extract_timestamp`).
//!
//! Text input (`string_to_uuid`): optional surrounding `{` `}`; 32 hex digits (either case); a `-`
//! may follow ANY group of 4 hex digits (after digit 4, 8, 12, ... — so `a0ee-bc99-9c0b-4ef8-bb6d-6bb9-bd38-0a11`
//! and `a0eebc99-9c0b4ef8-bb6d-6bb9bd380a11` are valid); no other characters, no surrounding whitespace.
//! Error → 22P02 `invalid input syntax for type uuid: "<input>"`.
//! Output: lowercase `8-4-4-4-12`. Binary: 16 raw bytes (recv: exactly 16, else 22P03).
//!
//! Owned procs (ImplModule::Uuid): `uuid_eq uuid_ne uuid_lt uuid_le uuid_gt uuid_ge uuid_cmp`
//! (memcmp order), `uuid_hash(_extended)`, `gen_random_uuid` and `uuidv4` (16 bytes from
//! `ctx.session.fill_random`, then set version nibble 4 (byte 6 = (b & 0x0f) | 0x40) and RFC 4122
//! variant (byte 8 = (b & 0x3f) | 0x80)), `uuidv7` / `uuidv7_interval` (PG18: 48-bit big-endian Unix ms
//! from `ctx.session.clock_timestamp()` (+ interval shift), 12-bit sub-millisecond fraction in
//! `rand_a` per PG's method, version 7, variant, random tail), `uuid_extract_version` (NULL unless RFC
//! variant), `uuid_extract_timestamp` (v1 and v7 only, else NULL; returns timestamptz).
//!
//! Dependencies (frozen signatures of other leases): `uuid_hash(_extended)` call
//! `compare::pg_hash_bytes(_extended)` (TYP-49); `uuidv7_interval` calls
//! the shared timestamptz + interval implementation (TYP-28).
use crate::catalog_data::BuiltinProc;
use crate::compare::{pg_hash_bytes, pg_hash_bytes_extended};
use crate::context::{FuncCtx, IoCtx};
use crate::datum::{Datum, Interval, TypeId, type_mismatch};
use crate::func::FuncImpl;
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;
use std::sync::atomic::{AtomicI64, Ordering as MemOrdering};

/// `POSTGRES_EPOCH_JDATE` (2000-01-01).
const POSTGRES_EPOCH_JDATE: i64 = 2451545;
/// `UNIX_EPOCH_JDATE` (1970-01-01).
const UNIX_EPOCH_JDATE: i64 = 2440588;
/// `GREGORIAN_EPOCH_JDATE` (1582-10-15), the origin of UUID version 1 timestamps.
const GREGORIAN_EPOCH_JDATE: i64 = 2299161;
const NS_PER_MS: i64 = 1_000_000;
const NS_PER_US: i64 = 1_000;
const US_PER_MS: i64 = 1_000;
const TIMESTAMPTZ_PL_INTERVAL_OID: u32 = 1189;
/// `PG_UNIX_EPOCH_OFFSET_US`: microseconds from 1970-01-01 to 2000-01-01.
const PG_UNIX_EPOCH_OFFSET_US: i64 = (POSTGRES_EPOCH_JDATE - UNIX_EPOCH_JDATE) * 86_400 * 1_000_000;
/// Microseconds from 1582-10-15 to 2000-01-01 (UUID v1 origin, `uuid_extract_timestamp`).
const GREGORIAN_TO_PG_EPOCH_US: i64 = (POSTGRES_EPOCH_JDATE - GREGORIAN_EPOCH_JDATE) * 86_400 * 1_000_000;
/// `UUIDV7_MIN_TIMESTAMP` / `UUIDV7_MAX_TIMESTAMP` in PostgreSQL-epoch microseconds.
const UUIDV7_MIN_TIMESTAMP: i64 = -PG_UNIX_EPOCH_OFFSET_US;
const UUIDV7_MAX_TIMESTAMP: i64 = ((1i64 << 48) - 1) * US_PER_MS - PG_UNIX_EPOCH_OFFSET_US;
/// Sub-millisecond precision bits kept in `rand_a` (PG `SUBMS_BITS`).
const SUBMS_BITS: u32 = 12;
/// `SUBMS_MINIMAL_STEP_NS` for `SUBMS_MINIMAL_STEP_BITS == 12` (the non-Darwin build).
const SUBMS_MINIMAL_STEP_NS: i64 = NS_PER_MS / (1 << 12) + 1;

/// Last nanosecond timestamp handed out by `uuidv7`. PG keeps the same static in
/// `get_real_time_ns_ascending` so that successive UUIDs never move backwards.
static UUIDV7_PREV_NS: AtomicI64 = AtomicI64::new(0);

/// Parse uuid text per module rules.
// CONTRACT
pub fn parse_uuid(s: &str) -> Result<[u8; 16]> {
    parse_uuid_bytes(s).ok_or_else(|| invalid_uuid_text(s))
}

/// Canonical lowercase hyphenated form.
pub fn format_uuid(u: &[u8; 16]) -> String {
    let mut h = String::with_capacity(32);
    for b in u {
        let _ = std::fmt::Write::write_fmt(&mut h, format_args!("{b:02x}"));
    }
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// `uuid_in`.
pub fn input(_ctx: &IoCtx, _ty: TypeId, s: &str) -> Result<Datum> {
    Ok(Datum::Uuid(parse_uuid(s)?))
}

/// `uuid_out`.
pub fn output(_ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<String> {
    match d {
        Datum::Uuid(u) => Ok(format_uuid(u)),
        other => Err(type_mismatch("uuid", other)),
    }
}

/// `uuid_recv`.
pub fn recv(_ctx: &IoCtx, _ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let u: [u8; 16] = crate::io::fixed(buf)?;
    Ok(Datum::Uuid(u))
}

/// `uuid_send`.
pub fn send(_ctx: &IoCtx, _ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    match d {
        Datum::Uuid(u) => Ok(u.to_vec()),
        other => Err(type_mismatch("uuid", other)),
    }
}

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    // None of the Uuid-module procs is SQL-language (empty prosrc), so the C symbol name is the key.
    // `uuidv4` and `gen_random_uuid` share prosrc; `uuidv7` (0 args) and `uuidv7_interval` differ by prosrc.
    let imp = match proc.prosrc {
        "uuid_eq" => FuncImpl::Scalar(uuid_eq),
        "uuid_ne" => FuncImpl::Scalar(uuid_ne),
        "uuid_lt" => FuncImpl::Scalar(uuid_lt),
        "uuid_le" => FuncImpl::Scalar(uuid_le),
        "uuid_gt" => FuncImpl::Scalar(uuid_gt),
        "uuid_ge" => FuncImpl::Scalar(uuid_ge),
        "uuid_cmp" => FuncImpl::Scalar(uuid_cmp),
        "uuid_hash" => FuncImpl::Scalar(uuid_hash),
        "uuid_hash_extended" => FuncImpl::Scalar(uuid_hash_extended),
        "gen_random_uuid" => FuncImpl::Scalar(gen_random_uuid),
        "uuidv7" => FuncImpl::Scalar(uuidv7),
        "uuidv7_interval" => FuncImpl::Scalar(uuidv7_interval),
        "uuid_extract_version" => FuncImpl::Scalar(uuid_extract_version),
        "uuid_extract_timestamp" => FuncImpl::Scalar(uuid_extract_timestamp),
        _ => return None,
    };
    Some(imp)
}

/// 0A000 for a Uuid-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-20", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Text input
// ---------------------------------------------------------------------------------------------

fn invalid_uuid_text(s: &str) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type uuid: \"{s}\""))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Port of `string_to_uuid`: returns None on any syntax error.
fn parse_uuid_bytes(s: &str) -> Option<[u8; 16]> {
    let b = s.as_bytes();
    let braces = b.first() == Some(&b'{');
    let mut p = usize::from(braces);
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_val(*b.get(p)?)?;
        let lo = hex_val(*b.get(p + 1)?)?;
        *slot = (hi << 4) | lo;
        p += 2;
        // A hyphen may follow every group of four hex digits, except after the last byte.
        if b.get(p) == Some(&b'-') && i % 2 == 1 && i < 15 {
            p += 1;
        }
    }
    if braces {
        if b.get(p) != Some(&b'}') {
            return None;
        }
        p += 1;
    }
    if p != b.len() {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// Argument helpers (arguments of strict procs are non-NULL; a mismatch is an internal error)
// ---------------------------------------------------------------------------------------------

fn uuid_arg(args: &[Datum], i: usize) -> Result<&[u8; 16]> {
    match args.get(i) {
        Some(Datum::Uuid(u)) => Ok(u),
        Some(other) => Err(type_mismatch("uuid", other)),
        None => Err(PgError::internal("uuid function called without its argument")),
    }
}

fn int8_arg(args: &[Datum], i: usize) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v),
        Some(other) => Err(type_mismatch("int8", other)),
        None => Err(PgError::internal("uuid function called without its argument")),
    }
}

fn interval_arg(args: &[Datum], i: usize) -> Result<Interval> {
    match args.get(i) {
        Some(Datum::Interval(iv)) => Ok(*iv),
        Some(other) => Err(type_mismatch("interval", other)),
        None => Err(PgError::internal("uuid function called without its argument")),
    }
}

/// `memcmp` result of two 16-byte values: the difference of the first differing bytes, else 0
/// (glibc's `memcmp` returns the byte difference).
fn uuid_order(args: &[Datum]) -> Result<Ordering> {
    let a = uuid_arg(args, 0)?;
    let b = uuid_arg(args, 1)?;
    Ok(a.cmp(b))
}

// ---------------------------------------------------------------------------------------------
// Comparison and hashing
// ---------------------------------------------------------------------------------------------

fn uuid_eq(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_eq()))
}

fn uuid_ne(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_ne()))
}

fn uuid_lt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_lt()))
}

fn uuid_le(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_le()))
}

fn uuid_gt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_gt()))
}

fn uuid_ge(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(uuid_order(args)?.is_ge()))
}

fn uuid_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = uuid_arg(args, 0)?;
    let b = uuid_arg(args, 1)?;
    Ok(Datum::Int4(crate::compare::pg_memcmp(a, b)))
}

fn uuid_hash(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let u = uuid_arg(args, 0)?;
    // hash_any(data, 16) returns uint32; the int4 result carries its bits.
    Ok(Datum::Int4(pg_hash_bytes(u)? as i32))
}

fn uuid_hash_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let u = uuid_arg(args, 0)?;
    let seed = int8_arg(args, 1)?;
    Ok(Datum::Int8(pg_hash_bytes_extended(u, seed as u64)? as i64))
}

// ---------------------------------------------------------------------------------------------
// Generation
// ---------------------------------------------------------------------------------------------

/// RFC 9562 version and variant bits, as `uuid_set_version`.
fn set_uuid_version(u: &mut [u8; 16], version: u8) {
    u[6] = (u[6] & 0x0f) | (version << 4);
    u[8] = (u[8] & 0x3f) | 0x80;
}

fn gen_random_uuid(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mut u = [0u8; 16];
    ctx.session.fill_random(&mut u);
    set_uuid_version(&mut u, 4);
    Ok(Datum::Uuid(u))
}

/// `get_real_time_ns_ascending`: wall clock in nanoseconds since the Unix epoch, forced to advance
/// by at least `SUBMS_MINIMAL_STEP_NS` per call. The clock is the session clock (microsecond
/// resolution), so the nanosecond part is only the monotonic step.
fn real_time_ns_ascending(ctx: &FuncCtx) -> i64 {
    let unix_us = ctx.session.clock_timestamp().saturating_add(PG_UNIX_EPOCH_OFFSET_US);
    let now_ns = unix_us.saturating_mul(NS_PER_US);
    let mut prev = UUIDV7_PREV_NS.load(MemOrdering::Relaxed);
    loop {
        let next = if prev.saturating_add(SUBMS_MINIMAL_STEP_NS) >= now_ns {
            prev.saturating_add(SUBMS_MINIMAL_STEP_NS)
        } else {
            now_ns
        };
        match UUIDV7_PREV_NS.compare_exchange_weak(prev, next, MemOrdering::Relaxed, MemOrdering::Relaxed) {
            Ok(_) => return next,
            Err(current) => prev = current,
        }
    }
}

/// `generate_uuidv7`: 48-bit big-endian Unix milliseconds, a 12-bit sub-millisecond fraction in
/// `rand_a`, version 7, RFC variant and a random tail.
fn generate_uuidv7(ctx: &FuncCtx, unix_ts_ms: u64, sub_ms_ns: u32) -> [u8; 16] {
    let mut u = [0u8; 16];
    u[0] = (unix_ts_ms >> 40) as u8;
    u[1] = (unix_ts_ms >> 32) as u8;
    u[2] = (unix_ts_ms >> 24) as u8;
    u[3] = (unix_ts_ms >> 16) as u8;
    u[4] = (unix_ts_ms >> 8) as u8;
    u[5] = unix_ts_ms as u8;
    let increased = (u64::from(sub_ms_ns) << SUBMS_BITS) / (NS_PER_MS as u64);
    u[6] = (increased >> 8) as u8;
    u[7] = increased as u8;
    ctx.session.fill_random(&mut u[8..]);
    set_uuid_version(&mut u, 7);
    u
}

fn uuidv7(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ns = real_time_ns_ascending(ctx);
    Ok(Datum::Uuid(generate_uuidv7(ctx, (ns / NS_PER_MS) as u64, (ns % NS_PER_MS) as u32)))
}

fn uuidv7_interval(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let shift = interval_arg(args, 0)?;
    if shift.is_infinite() {
        return Err(PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            "interval out of range for UUID version 7",
        )
        .with_detail("UUID version 7 does not support infinite intervals."));
    }
    shift_uuidv7(ctx, real_time_ns_ascending(ctx), shift)
}

fn shift_uuidv7(ctx: &FuncCtx, ns: i64, shift: Interval) -> Result<Datum> {
    // Current time as a TimestampTz (PostgreSQL epoch, microseconds), then shifted.
    let ts = ns / NS_PER_US - PG_UNIX_EPOCH_OFFSET_US;
    let args = [Datum::TimestampTz(ts), Datum::Interval(shift)];
    let interval_ctx = ctx.with_types(&[TypeId::TIMESTAMPTZ, TypeId::INTERVAL], TypeId::TIMESTAMPTZ);
    let shifted = crate::func::call(TIMESTAMPTZ_PL_INTERVAL_OID, &args, &interval_ctx)?;
    let Datum::TimestampTz(ts) = shifted else {
        return Err(type_mismatch("timestamptz", &shifted));
    };
    if !(UUIDV7_MIN_TIMESTAMP..=UUIDV7_MAX_TIMESTAMP).contains(&ts) {
        return Err(PgError::new(
            SqlState::DATETIME_VALUE_OUT_OF_RANGE,
            "timestamp out of range for UUID version 7",
        )
        .with_detail("UUID version 7 supports timestamps from 1970-01-01 to approximately year 10889."));
    }
    let us = ts + PG_UNIX_EPOCH_OFFSET_US;
    let sub_ms = ((us % US_PER_MS) * NS_PER_US + ns % NS_PER_US) as u32;
    Ok(Datum::Uuid(generate_uuidv7(ctx, (us / US_PER_MS) as u64, sub_ms)))
}

// ---------------------------------------------------------------------------------------------
// Inspection
// ---------------------------------------------------------------------------------------------

fn uuid_extract_version(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let u = uuid_arg(args, 0)?;
    if (u[8] & 0xc0) != 0x80 {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int2(i16::from(u[6] >> 4)))
}

fn uuid_extract_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let u = uuid_arg(args, 0)?;
    if (u[8] & 0xc0) != 0x80 {
        return Ok(Datum::Null);
    }
    match u[6] >> 4 {
        1 => {
            // 60-bit count of 100 ns intervals since 1582-10-15, split as in RFC 9562.
            let tms: u64 = (u64::from(u[0]) << 24)
                + (u64::from(u[1]) << 16)
                + (u64::from(u[2]) << 8)
                + u64::from(u[3])
                + (u64::from(u[4]) << 40)
                + (u64::from(u[5]) << 32)
                + ((u64::from(u[6]) & 0xf) << 56)
                + (u64::from(u[7]) << 48);
            let ts = (tms / 10) as i64 - GREGORIAN_TO_PG_EPOCH_US;
            Ok(Datum::TimestampTz(ts))
        }
        7 => {
            // 48-bit big-endian Unix milliseconds.
            let tms: u64 = u64::from(u[5])
                + (u64::from(u[4]) << 8)
                + (u64::from(u[3]) << 16)
                + (u64::from(u[2]) << 24)
                + (u64::from(u[1]) << 32)
                + (u64::from(u[0]) << 40);
            let ts = (tms as i64) * US_PER_MS - PG_UNIX_EPOCH_OFFSET_US;
            Ok(Datum::TimestampTz(ts))
        }
        _ => Ok(Datum::Null),
    }
}

#[cfg(test)]
#[path = "uuid_tests.rs"]
mod tests;
