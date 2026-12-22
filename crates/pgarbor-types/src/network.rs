//! `inet`, `cidr`, `macaddr` and `macaddr8`: text and binary I/O, ordering keys, operators,
//! functions and casts (PostgreSQL `network.c`, `inet_net_pton.c`, `inet_cidr_ntop.c`, `mac.c`,
//! `mac8.c`). Whether an [`Inet`] prints as `inet` or `cidr` is decided by its SQL type.
use crate::catalog_data::BuiltinProc;
use crate::compare::{pg_hash_bytes, pg_hash_bytes_extended};
use crate::datum::{Datum, Inet, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use crate::io::invalid_binary;
use pgarbor_common::{PgError, Result, SqlState};
use std::fmt::Write;
use std::net::Ipv6Addr;

const AF_INET: u8 = 2;
const AF_INET6: u8 = 3;

impl Inet {
    fn new(v6: bool, bits: u8, addr: [u8; 16]) -> Inet {
        Inet { v6, bits, addr }
    }
    pub(crate) fn max_bits(&self) -> u8 {
        if self.v6 { 128 } else { 32 }
    }
    /// The significant address bytes (4 or 16).
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.addr[..if self.v6 { 16 } else { 4 }]
    }
    pub(crate) fn family_byte(&self) -> u8 {
        if self.v6 { AF_INET6 } else { AF_INET }
    }
    /// Rebuild from the stored form; `None` if the parts are not a valid address.
    pub(crate) fn from_parts(family: u8, bits: u8, address: &[u8]) -> Option<Inet> {
        let (v6, len) = match family {
            AF_INET => (false, 4),
            AF_INET6 => (true, 16),
            _ => return None,
        };
        if address.len() != len || usize::from(bits) > len * 8 {
            return None;
        }
        let mut addr = [0u8; 16];
        addr[..len].copy_from_slice(address);
        Some(Inet::new(v6, bits, addr))
    }
    fn value(&self) -> u128 {
        let mut wide = [0u8; 16];
        let bytes = self.bytes();
        wide[16 - bytes.len()..].copy_from_slice(bytes);
        u128::from_be_bytes(wide)
    }
    fn with_value(&self, value: u128, bits: u8) -> Inet {
        let len = self.bytes().len();
        let mut addr = [0u8; 16];
        addr[..len].copy_from_slice(&value.to_be_bytes()[16 - len..]);
        Inet::new(self.v6, bits, addr)
    }
    /// Host-part mask for a prefix of `bits`.
    fn host_mask(&self, bits: u8) -> u128 {
        let width = u32::from(self.max_bits() - bits.min(self.max_bits()));
        if width >= 128 { u128::MAX } else { (1u128 << width) - 1 }
    }
    fn all_ones(&self) -> u128 {
        self.host_mask(0)
    }
    fn network(&self, bits: u8) -> Inet {
        self.with_value(self.value() & !self.host_mask(bits), bits)
    }
    fn has_host_bits(&self) -> bool {
        self.value() & self.host_mask(self.bits) != 0
    }
    /// The first `bits` bits of both addresses are equal.
    fn same_prefix(&self, other: &Inet, bits: u8) -> bool {
        (self.value() ^ other.value()) & !self.host_mask(bits) == 0
    }

    /// PostgreSQL `network_cmp`.
    pub(crate) fn pg_cmp(&self, other: &Inet) -> std::cmp::Ordering {
        self.v6.cmp(&other.v6).then_with(|| {
            let common = self.bits.min(other.bits);
            let mask = !self.host_mask(common);
            (self.value() & mask)
                .cmp(&(other.value() & mask))
                .then(self.bits.cmp(&other.bits))
                .then(self.value().cmp(&other.value()))
        })
    }

    /// Memcomparable form of [`Inet::pg_cmp`]: the masked prefix one symbol per bit, a terminator
    /// (so a shorter mask sorts first), then the whole address.
    pub(crate) fn sort_key(&self, out: &mut Vec<u8>) {
        out.push(self.family_byte());
        let bytes = self.bytes();
        for i in 0..usize::from(self.bits) {
            out.push(1 + ((bytes[i / 8] >> (7 - i % 8)) & 1));
        }
        out.push(0);
        out.extend_from_slice(bytes);
    }

    /// Full address text without any mask.
    fn host_text(&self) -> String {
        let a = &self.addr;
        if !self.v6 {
            return format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
        }
        let words: [u16; 8] = std::array::from_fn(|i| u16::from_be_bytes([a[2 * i], a[2 * i + 1]]));
        let (base, len) = longest_zero_run(&words);
        let mut out = String::new();
        let mut i = 0;
        while i < 8 {
            if len >= 2 && i >= base && i < base + len {
                if i == base {
                    out.push(':');
                }
                i += 1;
                continue;
            }
            if i != 0 {
                out.push(':');
            }
            if i == 6 && base == 0 && (len == 6 || (len == 5 && words[5] == 0xffff)) {
                let _ = write!(out, "{}.{}.{}.{}", a[12], a[13], a[14], a[15]);
                break;
            }
            let _ = write!(out, "{:x}", words[i]);
            i += 1;
        }
        if len >= 2 && base + len == 8 {
            out.push(':');
        }
        out
    }

    /// `cidr` abbreviated form: only the octets (or 16-bit words) the mask covers.
    fn cidr_abbrev(&self) -> String {
        let net = self.network(self.bits);
        let bits = usize::from(self.bits);
        let s = net.addr;
        let mut out = String::new();
        if !self.v6 {
            let shown = bits.div_ceil(8).max(1);
            for (i, octet) in s[..shown].iter().enumerate() {
                if i > 0 {
                    out.push('.');
                }
                let _ = write!(out, "{octet}");
            }
        } else if bits == 0 {
            out.push_str("::");
        } else {
            let count = bits.div_ceil(16).max(2);
            let words: Vec<u16> =
                (0..count).map(|i| u16::from_be_bytes([s[2 * i], s[2 * i + 1]])).collect();
            let (base, len) = longest_zero_run(&words);
            let v4_tail = len != count
                && base == 0
                && (len == 6
                    || (len == 5 && s[10] == 0xff && s[11] == 0xff)
                    || (len == 7 && s[14] != 0 && s[15] != 1));
            for p in 0..count {
                if len != 0 && p >= base && p < base + len {
                    if p == base {
                        out.push(':');
                    }
                    if p == count - 1 {
                        out.push(':');
                    }
                } else if v4_tail && p > 5 {
                    out.push(if p == 6 { ':' } else { '.' });
                    let _ = write!(out, "{}", s[2 * p]);
                    if p != 7 || bits > 120 {
                        let _ = write!(out, ".{}", s[2 * p + 1]);
                    }
                } else {
                    if !out.is_empty() {
                        out.push(':');
                    }
                    let _ = write!(out, "{:x}", words[p]);
                }
            }
        }
        let _ = write!(out, "/{}", self.bits);
        out
    }

    pub(crate) fn text(&self, cidr: bool) -> String {
        let mut out = self.host_text();
        if cidr || self.bits != self.max_bits() {
            let _ = write!(out, "/{}", self.bits);
        }
        out
    }
}

/// (start, length) of the first longest run of zero words.
fn longest_zero_run(words: &[u16]) -> (usize, usize) {
    let mut best = (0, 0);
    let mut run = (0, 0);
    for (i, &w) in words.iter().enumerate() {
        if w == 0 {
            if run.1 == 0 {
                run.0 = i;
            }
            run.1 += 1;
            if run.1 > best.1 {
                best = run;
            }
        } else {
            run.1 = 0;
        }
    }
    best
}

fn parse_bits(s: &str, max: u8) -> Option<u8> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.bytes().try_fold(0u8, |n, c| {
        n.checked_mul(10)?.checked_add(c - b'0').filter(|&v| v <= max)
    })
}

/// Dotted decimal octets (1 to 4 of them).
fn parse_octets(s: &str) -> Option<([u8; 16], usize)> {
    let mut addr = [0u8; 16];
    let mut n = 0;
    for part in s.split('.') {
        if n == 4 {
            return None;
        }
        addr[n] = parse_bits(part, 255)?;
        n += 1;
    }
    Some((addr, n))
}

fn parse_v4(s: &str, cidr: bool) -> Option<Inet> {
    let (text, mask) = match s.split_once('/') {
        Some((t, m)) => (t, Some(parse_bits(m, 32)?)),
        None => (s, None),
    };
    // The cidr form also takes a hexadecimal string of nibbles.
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).filter(|_| cidr);
    let (addr, octets) = match hex {
        Some(digits) => {
            if digits.is_empty() || digits.len() > 8 {
                return None;
            }
            let mut addr = [0u8; 16];
            for (i, c) in digits.chars().enumerate() {
                let nibble = c.to_digit(16)? as u8;
                addr[i / 2] |= if i % 2 == 0 { nibble << 4 } else { nibble };
            }
            (addr, digits.len().div_ceil(2))
        }
        None => parse_octets(text)?,
    };
    let bits = match mask {
        Some(bits) => bits,
        None if !cidr => {
            if octets != 4 {
                return None;
            }
            32
        }
        None => {
            // Classful default, widened to cover the octets written.
            let classful = match addr[0] {
                240.. => 32,
                224.. => 8,
                192.. => 24,
                128.. => 16,
                _ => 8,
            };
            let bits = classful.max(8 * octets as u8);
            if bits == 8 && addr[0] == 224 { 4 } else { bits }
        }
    };
    // The host form may omit octets only where the mask does not reach them (`inet_net_pton_ipv4`).
    if !cidr && usize::from(bits) / 8 > octets {
        return None;
    }
    Some(Inet::new(false, bits, addr))
}

fn parse_v6(s: &str) -> Option<Inet> {
    let (text, bits) = match s.split_once('/') {
        // PostgreSQL's `getbits` refuses a leading zero in an IPv6 mask; IPv4 masks allow it.
        Some((t, m)) if m.len() == 1 || !m.starts_with('0') => (t, parse_bits(m, 128)?),
        Some(_) => return None,
        None => (s, 128),
    };
    // A dotted IPv4 tail may stop after two or three octets; the rest are zero.
    let mut text = text.to_owned();
    // `inet_net_pton_ipv6` accepts one colon after the last group when a mask follows it.
    if s.contains('/')
        && let Some(head) = text.strip_suffix(':')
        && head.ends_with(|c: char| c.is_ascii_hexdigit())
        && !head.rsplit(':').next().is_some_and(|tail| tail.contains('.'))
    {
        text.pop();
    }
    if let Some(dots) = text.rsplit(':').next().map(|tail| tail.matches('.').count()) {
        if (1..3).contains(&dots) {
            text.push_str(&".0".repeat(3 - dots));
        }
    }
    Some(Inet::new(true, bits, text.parse::<Ipv6Addr>().ok()?.octets()))
}

pub(crate) fn parse_inet(s: &str, cidr: bool) -> Result<Inet> {
    let type_name = if cidr { "cidr" } else { "inet" };
    let parsed = if s.contains(':') { parse_v6(s) } else { parse_v4(s, cidr) };
    let value = parsed.ok_or_else(|| {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type {type_name}: \"{s}\""),
        )
    })?;
    if cidr && value.has_host_bits() {
        return Err(PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("invalid cidr value: \"{s}\""),
        )
        .with_detail("Value has bits set to right of mask."));
    }
    Ok(value)
}

pub(crate) fn inet_recv(buf: &[u8], cidr: bool) -> Result<Datum> {
    let type_name = if cidr { "cidr" } else { "inet" };
    let bad = |what: &str| {
        PgError::new(
            SqlState::INVALID_BINARY_REPRESENTATION,
            format!("invalid {what} in external \"{type_name}\" value"),
        )
    };
    // Each header byte is checked as it is read, before looking for the next one.
    let byte = |at: usize| {
        let missing = || PgError::new(SqlState::PROTOCOL_VIOLATION, "no data left in message");
        buf.get(at).copied().ok_or_else(missing)
    };
    let family = byte(0)?;
    if family != AF_INET && family != AF_INET6 {
        return Err(bad("address family"));
    }
    let bits = byte(1)?;
    if bits > if family == AF_INET { 32 } else { 128 } {
        return Err(bad("bits"));
    }
    byte(2)?;
    let len = usize::from(byte(3)?);
    if len != if family == AF_INET { 4 } else { 16 } {
        return Err(bad("length"));
    }
    let Some((address, rest)) = buf.get(4..).and_then(|b| b.split_at_checked(len)) else {
        return Err(PgError::new(SqlState::PROTOCOL_VIOLATION, "no data left in message"));
    };
    let value = Inet::from_parts(family, bits, address).ok_or_else(|| bad("length"))?;
    if cidr && value.has_host_bits() {
        return Err(PgError::new(
            SqlState::INVALID_BINARY_REPRESENTATION,
            "invalid external \"cidr\" value",
        )
        .with_detail("Value has bits set to right of mask."));
    }
    if !rest.is_empty() {
        return Err(invalid_binary(""));
    }
    Ok(Datum::Inet(value))
}

pub(crate) fn inet_send(value: &Datum, cidr: bool) -> Result<Vec<u8>> {
    let v = inet(value)?;
    let mut out = vec![v.family_byte(), v.bits, u8::from(cidr), v.bytes().len() as u8];
    out.extend_from_slice(v.bytes());
    Ok(out)
}

pub(crate) fn inet_out(value: &Datum, cidr: bool) -> Result<String> {
    Ok(inet(value)?.text(cidr))
}

// ---------------------------------------------------------------------------------------------
// macaddr / macaddr8
// ---------------------------------------------------------------------------------------------

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// One `sscanf` `%x` / `%2x` conversion: leading blanks, then at most `width` characters of an
/// optional sign, an optional `0x` prefix and hex digits. The result is truncated to 32 bits.
fn scan_hex(b: &[u8], mut i: usize, width: usize) -> Option<(u64, usize)> {
    while b.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    let end = b.len().min(i.saturating_add(width));
    let field = b.get(..end)?;
    let negative = field.get(i) == Some(&b'-');
    if matches!(field.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    // A bare `0x` converts to zero, as glibc does.
    let mut matched = false;
    if field.get(i) == Some(&b'0') && matches!(field.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        matched = true;
    }
    let mut value = 0u64;
    while let Some(digit) = field.get(i).and_then(|&c| (c as char).to_digit(16)) {
        value = value.saturating_mul(16).saturating_add(u64::from(digit));
        i += 1;
        matched = true;
    }
    if negative && value != u64::MAX {
        value = value.wrapping_neg();
    }
    matched.then_some((value & u64::from(u32::MAX), i))
}

/// The input layouts `macaddr_in` tries: field width and the separator before fields 2..6.
const MAC_LAYOUTS: [(usize, [&str; 5]); 7] = [
    (usize::MAX, [":", ":", ":", ":", ":"]),
    (usize::MAX, ["-", "-", "-", "-", "-"]),
    (2, ["", "", ":", "", ""]),
    (2, ["", "", "-", "", ""]),
    (2, ["", ".", "", ".", ""]),
    (2, ["", "-", "", "-", ""]),
    (2, ["", "", "", "", ""]),
];

fn scan_layout(b: &[u8], width: usize, separators: &[&str; 5]) -> Option<[u64; 6]> {
    let mut fields = [0u64; 6];
    let mut i = 0;
    for (n, field) in fields.iter_mut().enumerate() {
        if n > 0 {
            let sep = separators[n - 1].as_bytes();
            if !b[i..].starts_with(sep) {
                return None;
            }
            i += sep.len();
        }
        (*field, i) = scan_hex(b, i, width)?;
    }
    b[i..].iter().all(|&c| is_space(c)).then_some(fields)
}

pub(crate) fn parse_macaddr(s: &str) -> Result<[u8; 6]> {
    let fields = MAC_LAYOUTS
        .iter()
        .find_map(|(width, seps)| scan_layout(s.as_bytes(), *width, seps))
        .ok_or_else(|| mac_syntax("macaddr", s))?;
    let mut out = [0u8; 6];
    for (slot, field) in out.iter_mut().zip(fields) {
        *slot = u8::try_from(field).map_err(|_| {
            PgError::new(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("invalid octet value in \"macaddr\" value: \"{s}\""),
            )
        })?;
    }
    Ok(out)
}

fn mac_syntax(type_name: &str, s: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TEXT_REPRESENTATION,
        format!("invalid input syntax for type {type_name}: \"{s}\""),
    )
}

fn scan_macaddr8(b: &[u8]) -> Option<[u8; 8]> {
    let mut i = 0;
    while b.get(i).is_some_and(|&c| is_space(c)) {
        i += 1;
    }
    let mut bytes = [0u8; 8];
    let mut count = 0;
    let mut spacer = None;
    while i + 1 < b.len() {
        if count == 8 {
            return None;
        }
        let high = (b[i] as char).to_digit(16)?;
        let low = (b[i + 1] as char).to_digit(16)?;
        bytes[count] = (high * 16 + low) as u8;
        count += 1;
        i += 2;
        if let Some(&c) = b.get(i).filter(|c| matches!(c, b':' | b'-' | b'.')) {
            if *spacer.get_or_insert(c) != c {
                return None;
            }
            i += 1;
        }
        if (count == 6 || count == 8) && b.get(i).is_some_and(|&c| is_space(c)) {
            while b.get(i).is_some_and(|&c| is_space(c)) {
                i += 1;
            }
            if i < b.len() {
                return None;
            }
        }
    }
    // PostgreSQL reads two characters at a time, so a single leftover character is ignored.
    match count {
        8 => Some(bytes),
        6 => Some([bytes[0], bytes[1], bytes[2], 0xff, 0xfe, bytes[3], bytes[4], bytes[5]]),
        _ => None,
    }
}

pub(crate) fn parse_macaddr8(s: &str) -> Result<[u8; 8]> {
    scan_macaddr8(s.as_bytes()).ok_or_else(|| mac_syntax("macaddr8", s))
}

pub(crate) fn mac_text(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

// ---------------------------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------------------------

fn inet(d: &Datum) -> Result<&Inet> {
    match d {
        Datum::Inet(v) => Ok(v),
        other => Err(type_mismatch("inet", other)),
    }
}

fn mac(d: &Datum) -> Result<&[u8; 6]> {
    match d {
        Datum::MacAddr(v) => Ok(v),
        other => Err(type_mismatch("macaddr", other)),
    }
}

fn mac8(d: &Datum) -> Result<&[u8; 8]> {
    match d {
        Datum::MacAddr8(v) => Ok(v),
        other => Err(type_mismatch("macaddr8", other)),
    }
}

fn int8(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("bigint", other)),
    }
}

fn boolean(v: bool) -> Result<Datum> {
    Ok(Datum::Bool(v))
}

fn pair(args: &[Datum]) -> Result<(&Inet, &Inet)> {
    Ok((inet(&args[0])?, inet(&args[1])?))
}

/// `a` lies inside the network `b`.
fn contained(a: &Inet, b: &Inet, proper: bool) -> bool {
    a.v6 == b.v6 && (if proper { a.bits > b.bits } else { a.bits >= b.bits }) && a.same_prefix(b, b.bits)
}

fn set_masklen(args: &[Datum], cidr: bool) -> Result<Datum> {
    let v = inet(&args[0])?;
    let Datum::Int4(requested) = args[1] else {
        return Err(type_mismatch("integer", &args[1]));
    };
    let bits = if requested == -1 { i32::from(v.max_bits()) } else { requested };
    let bits = u8::try_from(bits).ok().filter(|&b| b <= v.max_bits()).ok_or_else(|| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid mask length: {requested}"))
    })?;
    Ok(Datum::Inet(if cidr { v.network(bits) } else { Inet { bits, ..*v } }))
}

fn inet_merge(args: &[Datum]) -> Result<Datum> {
    let (a, b) = pair(args)?;
    if a.v6 != b.v6 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot merge addresses from different families",
        ));
    }
    let diff = a.value() ^ b.value();
    let common = a.max_bits() - (128 - diff.leading_zeros()) as u8;
    Ok(Datum::Inet(a.network(common.min(a.bits).min(b.bits))))
}

fn bit_op(args: &[Datum], name: &str, op: impl Fn(u128, u128) -> u128) -> Result<Datum> {
    let (a, b) = pair(args)?;
    if a.v6 != b.v6 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("cannot {name} inet values of different sizes"),
        ));
    }
    Ok(Datum::Inet(a.with_value(op(a.value(), b.value()), a.bits.max(b.bits))))
}

fn out_of_range() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "result is out of range")
}

fn add(value: &Inet, addend: i128) -> Result<Datum> {
    let base = value.value();
    let result = if addend >= 0 {
        base.checked_add(addend.unsigned_abs())
    } else {
        base.checked_sub(addend.unsigned_abs())
    };
    let result = result.filter(|&r| r <= value.all_ones()).ok_or_else(out_of_range)?;
    Ok(Datum::Inet(value.with_value(result, value.bits)))
}

fn subtract(args: &[Datum]) -> Result<Datum> {
    let (a, b) = pair(args)?;
    if a.v6 != b.v6 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot subtract inet values of different sizes",
        ));
    }
    // `network_mi` subtracts modulo 2^128 and only asks that the result then fits a bigint, so a
    // difference near 2^128 wraps to a small number instead of being out of range.
    let result = i64::try_from(a.value().wrapping_sub(b.value()) as i128);
    result.map(Datum::Int8).map_err(|_| out_of_range())
}

fn zip<const N: usize>(a: &[u8; N], b: &[u8; N], op: impl Fn(u8, u8) -> u8) -> [u8; N] {
    std::array::from_fn(|i| op(a[i], b[i]))
}

fn truncate<const N: usize>(a: &[u8; N]) -> [u8; N] {
    std::array::from_fn(|i| if i < 3 { a[i] } else { 0 })
}

fn hash(bytes: &[u8]) -> Result<Datum> {
    Ok(Datum::Int4(pg_hash_bytes(bytes)? as i32))
}

fn hash_extended(bytes: &[u8], seed: &Datum) -> Result<Datum> {
    Ok(Datum::Int8(pg_hash_bytes_extended(bytes, int8(seed)? as u64)? as i64))
}

/// The bytes `hashinet` hashes: family, mask length, address.
pub(crate) fn inet_hash_bytes(v: &Inet) -> Vec<u8> {
    let mut out = vec![v.family_byte(), v.bits];
    out.extend_from_slice(v.bytes());
    out
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "network_eq" => |a, _| boolean(inet(&a[0])? == inet(&a[1])?),
        "network_ne" => |a, _| boolean(inet(&a[0])? != inet(&a[1])?),
        "network_lt" => |a, _| boolean(inet(&a[0])?.pg_cmp(inet(&a[1])?).is_lt()),
        "network_le" => |a, _| boolean(inet(&a[0])?.pg_cmp(inet(&a[1])?).is_le()),
        "network_gt" => |a, _| boolean(inet(&a[0])?.pg_cmp(inet(&a[1])?).is_gt()),
        "network_ge" => |a, _| boolean(inet(&a[0])?.pg_cmp(inet(&a[1])?).is_ge()),
        "network_cmp" => |a, _| Ok(Datum::Int4(inet(&a[0])?.pg_cmp(inet(&a[1])?) as i32)),
        "network_larger" => |a, _| {
            let (x, y) = pair(a)?;
            Ok(Datum::Inet(if x.pg_cmp(y).is_gt() { *x } else { *y }))
        },
        "network_smaller" => |a, _| {
            let (x, y) = pair(a)?;
            Ok(Datum::Inet(if x.pg_cmp(y).is_lt() { *x } else { *y }))
        },
        "network_sub" => |a, _| boolean(contained(inet(&a[0])?, inet(&a[1])?, true)),
        "network_subeq" => |a, _| boolean(contained(inet(&a[0])?, inet(&a[1])?, false)),
        "network_sup" => |a, _| boolean(contained(inet(&a[1])?, inet(&a[0])?, true)),
        "network_supeq" => |a, _| boolean(contained(inet(&a[1])?, inet(&a[0])?, false)),
        "network_overlap" => |a, _| {
            let (x, y) = pair(a)?;
            boolean(x.v6 == y.v6 && x.same_prefix(y, x.bits.min(y.bits)))
        },
        "inet_abbrev" => |a, _| Ok(Datum::Text(inet(&a[0])?.text(false))),
        "cidr_abbrev" => |a, _| Ok(Datum::Text(inet(&a[0])?.cidr_abbrev())),
        "network_show" => |a, _| Ok(Datum::Text(inet(&a[0])?.text(true))),
        "network_host" => |a, _| Ok(Datum::Text(inet(&a[0])?.host_text())),
        "network_family" => |a, _| Ok(Datum::Int4(if inet(&a[0])?.v6 { 6 } else { 4 })),
        "network_masklen" => |a, _| Ok(Datum::Int4(i32::from(inet(&a[0])?.bits))),
        "network_network" | "inet_to_cidr" => |a, _| {
            let v = inet(&a[0])?;
            Ok(Datum::Inet(v.network(v.bits)))
        },
        "network_netmask" => |a, _| {
            let v = inet(&a[0])?;
            Ok(Datum::Inet(v.with_value(v.all_ones() & !v.host_mask(v.bits), v.max_bits())))
        },
        "network_hostmask" => |a, _| {
            let v = inet(&a[0])?;
            Ok(Datum::Inet(v.with_value(v.host_mask(v.bits), v.max_bits())))
        },
        "network_broadcast" => |a, _| {
            let v = inet(&a[0])?;
            Ok(Datum::Inet(v.with_value(v.value() | v.host_mask(v.bits), v.bits)))
        },
        "inet_set_masklen" => |a, _| set_masklen(a, false),
        "cidr_set_masklen" => |a, _| set_masklen(a, true),
        "inet_same_family" => |a, _| boolean(inet(&a[0])?.v6 == inet(&a[1])?.v6),
        "inet_merge" => |a, _| inet_merge(a),
        "inetnot" => |a, _| {
            let v = inet(&a[0])?;
            Ok(Datum::Inet(v.with_value(!v.value() & v.all_ones(), v.bits)))
        },
        "inetand" => |a, _| bit_op(a, "AND", |x, y| x & y),
        "inetor" => |a, _| bit_op(a, "OR", |x, y| x | y),
        "inetpl" => |a, _| add(inet(&a[0])?, i128::from(int8(&a[1])?)),
        "inetmi_int8" => |a, _| add(inet(&a[0])?, -i128::from(int8(&a[1])?)),
        // bigint + inet is a SQL-language wrapper (empty prosrc).
        "" if proc.oid == 2631 => |a, _| add(inet(&a[1])?, i128::from(int8(&a[0])?)),
        "inetmi" => |a, _| subtract(a),
        "hashinet" => |a, _| hash(&inet_hash_bytes(inet(&a[0])?)),
        "hashinetextended" => |a, _| hash_extended(&inet_hash_bytes(inet(&a[0])?), &a[1]),

        "macaddr_eq" => |a, _| boolean(mac(&a[0])? == mac(&a[1])?),
        "macaddr_ne" => |a, _| boolean(mac(&a[0])? != mac(&a[1])?),
        "macaddr_lt" => |a, _| boolean(mac(&a[0])? < mac(&a[1])?),
        "macaddr_le" => |a, _| boolean(mac(&a[0])? <= mac(&a[1])?),
        "macaddr_gt" => |a, _| boolean(mac(&a[0])? > mac(&a[1])?),
        "macaddr_ge" => |a, _| boolean(mac(&a[0])? >= mac(&a[1])?),
        "macaddr_cmp" => |a, _| Ok(Datum::Int4(mac(&a[0])?.cmp(mac(&a[1])?) as i32)),
        "macaddr_not" => |a, _| Ok(Datum::MacAddr(mac(&a[0])?.map(|b| !b))),
        "macaddr_and" => |a, _| Ok(Datum::MacAddr(zip(mac(&a[0])?, mac(&a[1])?, |x, y| x & y))),
        "macaddr_or" => |a, _| Ok(Datum::MacAddr(zip(mac(&a[0])?, mac(&a[1])?, |x, y| x | y))),
        "macaddr_trunc" => |a, _| Ok(Datum::MacAddr(truncate(mac(&a[0])?))),
        "hashmacaddr" => |a, _| hash(mac(&a[0])?),
        "hashmacaddrextended" => |a, _| hash_extended(mac(&a[0])?, &a[1]),

        "macaddr8_eq" => |a, _| boolean(mac8(&a[0])? == mac8(&a[1])?),
        "macaddr8_ne" => |a, _| boolean(mac8(&a[0])? != mac8(&a[1])?),
        "macaddr8_lt" => |a, _| boolean(mac8(&a[0])? < mac8(&a[1])?),
        "macaddr8_le" => |a, _| boolean(mac8(&a[0])? <= mac8(&a[1])?),
        "macaddr8_gt" => |a, _| boolean(mac8(&a[0])? > mac8(&a[1])?),
        "macaddr8_ge" => |a, _| boolean(mac8(&a[0])? >= mac8(&a[1])?),
        "macaddr8_cmp" => |a, _| Ok(Datum::Int4(mac8(&a[0])?.cmp(mac8(&a[1])?) as i32)),
        "macaddr8_not" => |a, _| Ok(Datum::MacAddr8(mac8(&a[0])?.map(|b| !b))),
        "macaddr8_and" => |a, _| Ok(Datum::MacAddr8(zip(mac8(&a[0])?, mac8(&a[1])?, |x, y| x & y))),
        "macaddr8_or" => |a, _| Ok(Datum::MacAddr8(zip(mac8(&a[0])?, mac8(&a[1])?, |x, y| x | y))),
        "macaddr8_trunc" => |a, _| Ok(Datum::MacAddr8(truncate(mac8(&a[0])?))),
        "macaddr8_set7bit" => |a, _| {
            let mut v = *mac8(&a[0])?;
            v[0] |= 0x02;
            Ok(Datum::MacAddr8(v))
        },
        "macaddrtomacaddr8" => |a, _| {
            let m = mac(&a[0])?;
            Ok(Datum::MacAddr8([m[0], m[1], m[2], 0xff, 0xfe, m[3], m[4], m[5]]))
        },
        "macaddr8tomacaddr" => |a, _| {
            let m = mac8(&a[0])?;
            if m[3] != 0xff || m[4] != 0xfe {
                return Err(PgError::new(
                    SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                    "macaddr8 data out of range to convert to macaddr",
                )
                .with_hint(
                    "Only addresses that have FF and FE as values in the 4th and 5th bytes from the \
                     left, for example xx:xx:xx:ff:fe:xx:xx:xx, are eligible to be converted from \
                     macaddr8 to macaddr.",
                ));
            }
            Ok(Datum::MacAddr([m[0], m[1], m[2], m[5], m[6], m[7]]))
        },
        "hashmacaddr8" => |a, _| hash(mac8(&a[0])?),
        "hashmacaddr8extended" => |a, _| hash_extended(mac8(&a[0])?, &a[1]),
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

#[cfg(test)]
mod tests {
    #[test]
    fn input_leniency_matches_postgresql() {
        assert!(super::parse_inet("2001:db8::1:/64", false).is_ok());
        assert!(super::parse_inet("2001:db8::1:", false).is_err());
        assert!(super::parse_macaddr8("08:00:2b:01:02:03:04:05x").is_ok());
        assert!(super::parse_macaddr8("08:00:2b:01:02:03 x").is_err());
    }

    use super::*;

    fn inet_text(s: &str) -> String {
        parse_inet(s, false).unwrap().text(false)
    }

    #[test]
    fn masks_beyond_the_written_octets_and_padded_v6_masks_are_refused() {
        for bad in ["1.2/24", "1.2.3/32", "::1/064", "::/00"] {
            assert!(parse_inet(bad, false).is_err(), "{bad}");
        }
        for good in ["1.2/23", "1.2.3/24", "1.2.3/31", "1.2.3.4/08", "::1/0"] {
            assert!(parse_inet(good, false).is_ok(), "{good}");
        }
    }

    #[test]
    fn ipv6_compression_matches_postgres() {
        assert_eq!(inet_text("::ffff:5"), "::255.255.0.5");
        assert_eq!(inet_text("::ffff:1.2.3/120"), "::ffff:1.2.3.0/120");
        assert_eq!(inet_text("::5"), "::5");
        assert_eq!(inet_text("1:0:0:2:0:0:0:3"), "1:0:0:2::3");
        assert_eq!(inet_text("1:2:3:4:5:6:7::"), "1:2:3:4:5:6:7:0");
    }

    #[test]
    fn cidr_classful_defaults_and_abbreviations() {
        let cidr = |s: &str| parse_inet(s, true).unwrap().text(true);
        assert_eq!(cidr("224"), "224.0.0.0/4");
        assert_eq!(cidr("128.1"), "128.1.0.0/16");
        assert_eq!(cidr("0xc0a8/16"), "192.168.0.0/16");
        let abbrev = |s: &str| parse_inet(s, true).unwrap().cidr_abbrev();
        assert_eq!(abbrev("0.0.0.0/0"), "0/0");
        assert_eq!(abbrev("10.0.0.0/17"), "10.0.0/17");
        assert_eq!(abbrev("2001:db8::/32"), "2001:db8/32");
        assert_eq!(abbrev("::ffff:1.2.3.0/120"), "::ffff:1.2.3/120");
    }

    #[test]
    fn sort_keys_follow_network_order() {
        let values: Vec<Inet> = [
            "0.0.0.0/0", "10.0.0.0/8", "10.0.0.1/8", "10.0.0.0/16", "10.0.0.0", "128.0.0.0/1",
            "::/0", "::1",
        ]
        .iter()
        .map(|s| parse_inet(s, false).unwrap())
        .collect();
        for a in &values {
            for b in &values {
                let (mut x, mut y) = (Vec::new(), Vec::new());
                a.sort_key(&mut x);
                b.sort_key(&mut y);
                assert_eq!(x.cmp(&y), a.pg_cmp(b), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn mac_layouts() {
        assert_eq!(parse_macaddr(" 8:0:2b:1:2:3 ").unwrap(), [8, 0, 0x2b, 1, 2, 3]);
        assert_eq!(parse_macaddr("0800-2b01-0203").unwrap(), [8, 0, 0x2b, 1, 2, 3]);
        assert!(parse_macaddr("08:00-2b:01:02:03").is_err());
        assert_eq!(parse_macaddr8("08002b:010203").unwrap(), [8, 0, 0x2b, 0xff, 0xfe, 1, 2, 3]);
        assert!(parse_macaddr8("08:00:2b:01:02:03:04").is_err());
    }
}

#[cfg(test)]
mod macaddr_hex_prefix_tests {
    use super::parse_macaddr;

    #[test]
    fn octets_take_sign_and_hex_prefix_as_sscanf_does() {
        let mac = [8, 0, 0x2b, 1, 2, 3];
        assert_eq!(parse_macaddr("0x08:00:2b:01:02:03").ok(), Some(mac));
        assert_eq!(parse_macaddr("+8:-0:+2b:0x1:0X2:3").ok(), Some(mac));
        assert_eq!(parse_macaddr("0x:00:2b:01:02:03").ok(), Some([0, 0, 0x2b, 1, 2, 3]));
        assert!(parse_macaddr("0x08002b010203").is_err());
        assert!(parse_macaddr("-1:0:0:0:0:0").is_err());
    }
}
