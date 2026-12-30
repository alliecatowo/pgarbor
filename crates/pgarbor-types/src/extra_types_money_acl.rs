//! `money` (cash.c, C locale) and `aclitem` (acl.c) I/O helpers for `extra_types`.
use super::{LEASE, c_isspace, c_string_bytes, skip_space, starts_at};
use crate::context::{IoCtx, RegKind};
use crate::datum::{Datum, type_mismatch};
use crate::io as pg_io;
use pgarbor_common::{PgError, Result, SqlState};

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
pub(super) fn money_in(s: &str) -> Result<Datum> {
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
pub(super) fn money_out(d: &Datum) -> Result<String> {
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
pub(super) fn money_recv(buf: &[u8]) -> Result<Datum> {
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
pub(super) fn money_send(d: &Datum) -> Result<Vec<u8>> {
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
pub(super) fn aclitem_in(ctx: &IoCtx, s: &str) -> Result<Datum> {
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
pub(super) fn aclitem_out(ctx: &IoCtx, d: &Datum) -> Result<String> {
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
