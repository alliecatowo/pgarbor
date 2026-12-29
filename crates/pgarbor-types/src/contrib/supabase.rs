//! Built-in helpers for core Supabase extensions:
//! - `pgjwt` (v0.2.0): base64url + HMAC-SHA256/384/512 JWT sign & constant-time verify.
//! - `supabase_vault` (v0.3.1): AES-256-CTR + HMAC-SHA256 authenticated encryption (EtM) with
//!   domain-separated SHA-256 key derivation from a per-DB CSPRNG seed or `vault.encryption_key` GUC.
//! - `pg_cron` (v1.6): 5-field cron schedule validation & matching.
//! - `pg_net` (v0.14.0): HTTP URL scheme validation, query parameter serialization, and timeout validation.
//!
//! Zero external dependencies beyond existing `aes`, `getrandom`, `serde_json`, and `crate::crypto`.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes256;
use pgarbor_common::{PgError, Result, SqlState};

use super::{arg, int4, random, scalar, text, Output, Session};
use crate::crypto;
use crate::datum::Datum;

const VAULT_BLOB_VERSION: u8 = 0x01;
const VAULT_NONCE_LEN: usize = 16;
const VAULT_TAG_LEN: usize = 32;
const VAULT_MIN_BLOB_LEN: usize = 1 + VAULT_NONCE_LEN + VAULT_TAG_LEN;

fn invalid_param(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

fn invalid_text(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, msg)
}

/// Constant-time byte slice equality check (avoids timing side channels on MAC/JWT verification).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// RFC 4648 base64url (unpadded)
// ---------------------------------------------------------------------------

const B64URL_ALPHA: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Encode bytes using RFC 4648 base64url without `=` padding.
pub fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHA[(n & 0x3f) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let n = u32::from(rem[0]) << 16;
            out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
        }
        2 => {
            let n = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            out.push(B64URL_ALPHA[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHA[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

fn b64url_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Decode RFC 4648 base64url (with or without `=` padding).
/// Rejects standard base64 `+`/`/`, malformed padding, and non-zero trailing padding bits.
pub fn base64url_decode(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let pad_len = input.len() - trimmed.len();
    if pad_len > 2 || (pad_len > 0 && input.len() % 4 != 0) {
        return Err(invalid_text("invalid base64url padding"));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(invalid_text("invalid base64url encoding length"));
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        let a = b64url_val(chunk[0]).ok_or_else(|| invalid_text("invalid base64url character"))?;
        let b = b64url_val(chunk[1]).ok_or_else(|| invalid_text("invalid base64url character"))?;
        let c = b64url_val(chunk[2]).ok_or_else(|| invalid_text("invalid base64url character"))?;
        let d = b64url_val(chunk[3]).ok_or_else(|| invalid_text("invalid base64url character"))?;
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
    }
    let rem = chunks.remainder();
    match rem.len() {
        2 => {
            let a = b64url_val(rem[0]).ok_or_else(|| invalid_text("invalid base64url character"))?;
            let b = b64url_val(rem[1]).ok_or_else(|| invalid_text("invalid base64url character"))?;
            if (b & 0x0f) != 0 {
                return Err(invalid_text("invalid base64url trailing padding bits"));
            }
            let n = (u32::from(a) << 18) | (u32::from(b) << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        3 => {
            let a = b64url_val(rem[0]).ok_or_else(|| invalid_text("invalid base64url character"))?;
            let b = b64url_val(rem[1]).ok_or_else(|| invalid_text("invalid base64url character"))?;
            let c = b64url_val(rem[2]).ok_or_else(|| invalid_text("invalid base64url character"))?;
            if (c & 0x03) != 0 {
                return Err(invalid_text("invalid base64url trailing padding bits"));
            }
            let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        _ => {}
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// RFC 2104 HMAC over SHA-256 / SHA-384 / SHA-512
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HmacAlg {
    Hs256,
    Hs384,
    Hs512,
}

impl HmacAlg {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "HS256" => Ok(Self::Hs256),
            "HS384" => Ok(Self::Hs384),
            "HS512" => Ok(Self::Hs512),
            _ => Err(invalid_param(format!(
                "unsupported JWT algorithm \"{name}\"; supported algorithms are HS256, HS384, HS512"
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Hs256 => "HS256",
            Self::Hs384 => "HS384",
            Self::Hs512 => "HS512",
        }
    }

    fn block_size(self) -> usize {
        match self {
            Self::Hs256 => 64,
            Self::Hs384 | Self::Hs512 => 128,
        }
    }

    fn digest(self, data: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Hs256 => Ok(crypto::sha256(data)?.to_vec()),
            Self::Hs384 => Ok(crypto::sha384(data)?.to_vec()),
            Self::Hs512 => Ok(crypto::sha512(data)?.to_vec()),
        }
    }

    fn hmac(self, key: &[u8], msg: &[u8]) -> Result<Vec<u8>> {
        let block = self.block_size();
        let mut k = if key.len() > block { self.digest(key)? } else { key.to_vec() };
        k.resize(block, 0);
        let mut inner = Vec::with_capacity(block + msg.len());
        let mut outer = Vec::with_capacity(block + 64);
        for &b in &k {
            inner.push(b ^ 0x36);
            outer.push(b ^ 0x5c);
        }
        inner.extend_from_slice(msg);
        let ih = self.digest(&inner)?;
        outer.extend_from_slice(&ih);
        self.digest(&outer)
    }
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 32]> {
    let mut msg = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        msg.extend_from_slice(p);
    }
    let out = HmacAlg::Hs256.hmac(key, &msg)?;
    let mut arr = [0u8; 32];
    if out.len() != 32 {
        return Err(PgError::internal("HMAC-SHA256 returned unexpected length"));
    }
    arr.copy_from_slice(&out);
    Ok(arr)
}

// ---------------------------------------------------------------------------
// pgjwt helpers
// ---------------------------------------------------------------------------

fn pgjwt_algorithm_sign(signables: &str, secret: &str, algorithm: &str) -> Result<String> {
    let alg = HmacAlg::parse(algorithm)?;
    let sig = alg.hmac(secret.as_bytes(), signables.as_bytes())?;
    Ok(base64url_encode(&sig))
}

fn pgjwt_sign(payload_json: &str, secret: &str, algorithm: &str) -> Result<String> {
    let alg = HmacAlg::parse(algorithm)?;
    // Validate payload is valid JSON.
    let _: serde_json::Value = serde_json::from_str(payload_json)
        .map_err(|e| invalid_text(format!("invalid input syntax for type json: {e}")))?;
    let header_json = format!(r#"{{"alg":"{}","typ":"JWT"}}"#, alg.as_str());
    let header_b64 = base64url_encode(header_json.as_bytes());
    let payload_b64 = base64url_encode(payload_json.as_bytes());
    let signables = format!("{header_b64}.{payload_b64}");
    let sig = pgjwt_algorithm_sign(&signables, secret, alg.as_str())?;
    Ok(format!("{signables}.{sig}"))
}

fn pgjwt_verify(token: &str, secret: &str, algorithm: &str) -> Result<(String, String, bool)> {
    let alg = HmacAlg::parse(algorithm)?;
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid_param("invalid JWT token format: expected 3 dot-separated segments"));
    };

    let header_bytes = base64url_decode(header_b64)?;
    let payload_bytes = base64url_decode(payload_b64)?;
    let header_str = std::str::from_utf8(&header_bytes)
        .map_err(|_| invalid_text("JWT header is not valid UTF-8"))?
        .to_owned();
    let payload_str = std::str::from_utf8(&payload_bytes)
        .map_err(|_| invalid_text("JWT payload is not valid UTF-8"))?
        .to_owned();

    let header_val: serde_json::Value = serde_json::from_str(&header_str)
        .map_err(|e| invalid_text(format!("JWT header is not valid JSON: {e}")))?;
    let _: serde_json::Value = serde_json::from_str(&payload_str)
        .map_err(|e| invalid_text(format!("JWT payload is not valid JSON: {e}")))?;

    let signables = format!("{header_b64}.{payload_b64}");
    let expected = pgjwt_algorithm_sign(&signables, secret, alg.as_str())?;
    let sig_matches = ct_eq(sig_b64.as_bytes(), expected.as_bytes());
    let alg_matches = header_val.get("alg").and_then(|v| v.as_str()) == Some(alg.as_str());
    Ok((header_str, payload_str, sig_matches && alg_matches))
}

// ---------------------------------------------------------------------------
// supabase_vault AES-256-CTR + HMAC-SHA256 (Encrypt-then-MAC)
// ---------------------------------------------------------------------------

fn derive_vault_subkeys(master_key: &[u8], key_id: &[u8; 16]) -> Result<([u8; 32], [u8; 32])> {
    if master_key.len() < 16 {
        return Err(invalid_param("vault master key must be at least 16 bytes"));
    }
    let mut enc_in = Vec::with_capacity(24 + master_key.len() + 16);
    enc_in.extend_from_slice(b"pgarbor-vault-enc-v1\0");
    enc_in.extend_from_slice(master_key);
    enc_in.push(0);
    enc_in.extend_from_slice(key_id);
    let enc_key = crypto::sha256(&enc_in)?;

    let mut mac_in = Vec::with_capacity(24 + master_key.len() + 16);
    mac_in.extend_from_slice(b"pgarbor-vault-mac-v1\0");
    mac_in.extend_from_slice(master_key);
    mac_in.push(0);
    mac_in.extend_from_slice(key_id);
    let mac_key = crypto::sha256(&mac_in)?;

    Ok((enc_key, mac_key))
}

fn aes256_ctr_apply(key: &[u8; 32], nonce: &[u8; 16], data: &mut [u8]) {
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let start_counter = u128::from_be_bytes(*nonce);
    let mut block_idx = 0u128;
    for chunk in data.chunks_mut(16) {
        let mut ctr_block = start_counter.wrapping_add(block_idx).to_be_bytes();
        let ga = GenericArray::from_mut_slice(&mut ctr_block);
        cipher.encrypt_block(ga);
        for (dst, &ks) in chunk.iter_mut().zip(ctr_block.iter()) {
            *dst ^= ks;
        }
        block_idx = block_idx.wrapping_add(1);
    }
}

/// Resolve the effective 256-bit vault master key:
/// - If session GUC `vault.encryption_key` is set and non-empty, derive from it with domain separation.
/// - Otherwise derive from the per-database CSPRNG seed stored in `vault._config`.
fn resolve_vault_master_key(session: &Session, db_seed: &[u8]) -> Result<[u8; 32]> {
    if let Some(guc_key) = (session.setting)("vault.encryption_key")
        && !guc_key.is_empty()
    {
        let mut input = Vec::with_capacity(24 + guc_key.len());
        input.extend_from_slice(b"pgarbor-vault-guc-v1\0");
        input.extend_from_slice(guc_key.as_bytes());
        return crypto::sha256(&input);
    }
    if db_seed.len() < 16 {
        return Err(invalid_param(
            "vault database key seed is missing or too short (set vault.encryption_key or reinstall supabase_vault)",
        ));
    }
    let mut input = Vec::with_capacity(24 + db_seed.len());
    input.extend_from_slice(b"pgarbor-vault-db-v1\0");
    input.extend_from_slice(db_seed);
    crypto::sha256(&input)
}

/// Encrypt plaintext with AES-256-CTR + HMAC-SHA256 (EtM).
/// Blob format: `[version=1][nonce: 16][ciphertext: N][tag: 32]`.
pub fn vault_encrypt(plaintext: &[u8], key_id: &[u8; 16], master_key: &[u8]) -> Result<Vec<u8>> {
    let (enc_key, mac_key) = derive_vault_subkeys(master_key, key_id)?;
    let mut nonce = [0u8; VAULT_NONCE_LEN];
    random(&mut nonce)?;
    let mut ciphertext = plaintext.to_vec();
    aes256_ctr_apply(&enc_key, &nonce, &mut ciphertext);
    let tag = hmac_sha256(&mac_key, &[&[VAULT_BLOB_VERSION], &nonce, key_id, &ciphertext])?;
    let mut out = Vec::with_capacity(VAULT_MIN_BLOB_LEN + ciphertext.len());
    out.push(VAULT_BLOB_VERSION);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Authenticate and decrypt a blob produced by [`vault_encrypt`].
pub fn vault_decrypt(blob: &[u8], key_id: &[u8; 16], master_key: &[u8]) -> Result<Vec<u8>> {
    if blob.len() < VAULT_MIN_BLOB_LEN {
        return Err(invalid_param("vault secret payload is truncated or corrupted"));
    }
    if blob[0] != VAULT_BLOB_VERSION {
        return Err(invalid_param(format!("unsupported vault secret format version: {}", blob[0])));
    }
    let (enc_key, mac_key) = derive_vault_subkeys(master_key, key_id)?;
    let nonce_end = 1 + VAULT_NONCE_LEN;
    let tag_start = blob.len() - VAULT_TAG_LEN;
    let mut nonce = [0u8; VAULT_NONCE_LEN];
    nonce.copy_from_slice(&blob[1..nonce_end]);
    let ciphertext = &blob[nonce_end..tag_start];
    let stored_tag = &blob[tag_start..];
    let expected_tag = hmac_sha256(&mac_key, &[&[VAULT_BLOB_VERSION], &nonce, key_id, ciphertext])?;
    if !ct_eq(stored_tag, &expected_tag) {
        return Err(invalid_param("vault secret authentication failed"));
    }
    let mut plaintext = ciphertext.to_vec();
    aes256_ctr_apply(&enc_key, &nonce, &mut plaintext);
    Ok(plaintext)
}

// ---------------------------------------------------------------------------
// pg_cron 5-field schedule parser & validator
// ---------------------------------------------------------------------------

/// Parsed 5-field cron schedule (minute, hour, day-of-month, month, day-of-week)
/// or sub-minute interval (`1..=59 seconds`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronSchedule {
    Seconds(u8),
    Fields {
        minutes: Vec<bool>, // len 60
        hours: Vec<bool>,   // len 24
        dom: Vec<bool>,     // len 32 (1..=31)
        months: Vec<bool>,  // len 13 (1..=12)
        dow: Vec<bool>,     // len 7 (0..=6, Sun=0)
    },
}

fn parse_named_value(tok: &str, min: u32, max: u32, names: &[(&str, u32)]) -> Result<u32> {
    if let Ok(n) = tok.parse::<u32>() {
        if n < min || n > max {
            return Err(invalid_param(format!("invalid cron schedule value \"{tok}\" (expected {min}..={max})")));
        }
        return Ok(n);
    }
    let upper = tok.to_ascii_uppercase();
    for &(name, val) in names {
        if upper == name {
            return Ok(val);
        }
    }
    Err(invalid_param(format!("invalid cron schedule token \"{tok}\"")))
}

fn parse_cron_field(field: &str, min: u32, max: u32, len: usize, names: &[(&str, u32)], fold_dow: bool) -> Result<Vec<bool>> {
    if field.is_empty() {
        return Err(invalid_param("invalid cron schedule: empty field"));
    }
    let mut bits = vec![false; len];
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let st = s
                    .parse::<u32>()
                    .map_err(|_| invalid_param(format!("invalid cron step \"{s}\"")))?;
                if st == 0 || st > max.saturating_add(1) {
                    return Err(invalid_param(format!("invalid cron step \"{s}\"")));
                }
                (r, st)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((lo, hi)) = range_part.split_once('-') {
            let s = parse_named_value(lo, min, max, names)?;
            let e = parse_named_value(hi, min, max, names)?;
            if s > e {
                return Err(invalid_param(format!("invalid cron range \"{range_part}\"")));
            }
            (s, e)
        } else {
            let s = parse_named_value(range_part, min, max, names)?;
            let e = if part.contains('/') { max } else { s };
            (s, e)
        };
        let mut cur = start;
        while cur <= end {
            let idx = if fold_dow && cur == 7 { 0 } else { cur as usize };
            if let Some(slot) = bits.get_mut(idx) {
                *slot = true;
            }
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    Ok(bits)
}

const MONTH_NAMES: &[(&str, u32)] = &[
    ("JAN", 1), ("FEB", 2), ("MAR", 3), ("APR", 4), ("MAY", 5), ("JUN", 6),
    ("JUL", 7), ("AUG", 8), ("SEP", 9), ("OCT", 10), ("NOV", 11), ("DEC", 12),
];

const DOW_NAMES: &[(&str, u32)] = &[
    ("SUN", 0), ("MON", 1), ("TUE", 2), ("WED", 3), ("THU", 4), ("FRI", 5), ("SAT", 6),
];

/// Validate and parse a `pg_cron` schedule string.
pub fn parse_cron_schedule(raw: &str) -> Result<CronSchedule> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_param("invalid schedule: schedule must not be empty"));
    }
    // Named shortcuts.
    let expanded = match trimmed.to_ascii_lowercase().as_str() {
        "@yearly" | "@annually" => "0 0 1 1 *",
        "@monthly" => "0 0 1 * *",
        "@weekly" => "0 0 * * 0",
        "@daily" | "@midnight" => "0 0 * * *",
        "@hourly" => "0 * * * *",
        other => {
            if let Some(num) = other
                .strip_suffix("seconds")
                .or_else(|| other.strip_suffix("second"))
            {
                let secs = num
                    .trim()
                    .parse::<u8>()
                    .map_err(|_| invalid_param(format!("invalid schedule \"{raw}\"")))?;
                if !(1..=59).contains(&secs) {
                    return Err(invalid_param(format!(
                        "invalid schedule \"{raw}\": interval must be between 1 and 59 seconds"
                    )));
                }
                return Ok(CronSchedule::Seconds(secs));
            }
            trimmed
        }
    };

    let fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(invalid_param(format!(
            "invalid schedule \"{raw}\": expected 5 fields (minute hour day-of-month month day-of-week)"
        )));
    }
    let minutes = parse_cron_field(fields[0], 0, 59, 60, &[], false)?;
    let hours = parse_cron_field(fields[1], 0, 23, 24, &[], false)?;
    let dom = parse_cron_field(fields[2], 1, 31, 32, &[], false)?;
    let months = parse_cron_field(fields[3], 1, 12, 13, MONTH_NAMES, false)?;
    let dow = parse_cron_field(fields[4], 0, 7, 7, DOW_NAMES, true)?;
    Ok(CronSchedule::Fields { minutes, hours, dom, months, dow })
}

impl CronSchedule {
    /// True when the given Unix timestamp (UTC seconds) matches this schedule.
    pub fn matches_unix(&self, unix_secs: i64) -> bool {
        match self {
            CronSchedule::Seconds(n) => unix_secs.rem_euclid(i64::from(*n)) == 0,
            CronSchedule::Fields { minutes, hours, dom, months, dow } => {
                let days = unix_secs.div_euclid(86_400);
                let secs_of_day = unix_secs.rem_euclid(86_400);
                let hour = (secs_of_day / 3_600) as usize;
                let minute = ((secs_of_day % 3_600) / 60) as usize;
                let weekday = (days + 4).rem_euclid(7) as usize; // 1970-01-01 was Thursday (4)
                let (_, month, day) = civil_from_days(days);
                minutes.get(minute).copied().unwrap_or(false)
                    && hours.get(hour).copied().unwrap_or(false)
                    && dom.get(day as usize).copied().unwrap_or(false)
                    && months.get(month as usize).copied().unwrap_or(false)
                    && dow.get(weekday).copied().unwrap_or(false)
            }
        }
    }
}

/// Howard Hinnant's civil-from-days algorithm: returns `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(days_since_unix: i64) -> (i64, u32, u32) {
    let z = days_since_unix + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

// ---------------------------------------------------------------------------
// Datum extraction & dispatch
// ---------------------------------------------------------------------------

fn bytea_arg<'a>(args: &'a [Datum], i: usize) -> Result<&'a [u8]> {
    match arg(args, i)? {
        Datum::Bytea(b) => Ok(b.as_slice()),
        _ => Err(PgError::internal("extension function argument is not bytea")),
    }
}

fn uuid_arg(args: &[Datum], i: usize) -> Result<[u8; 16]> {
    match arg(args, i)? {
        Datum::Uuid(u) => Ok(*u),
        _ => Err(PgError::internal("extension function argument is not uuid")),
    }
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // pgjwt
        "pgjwt_url_encode" => scalar(Datum::Text(base64url_encode(bytea_arg(args, 0)?))),
        "pgjwt_url_decode" => scalar(Datum::Bytea(base64url_decode(text(args, 0)?)?)),
        "pgjwt_algorithm_sign" => {
            scalar(Datum::Text(pgjwt_algorithm_sign(text(args, 0)?, text(args, 1)?, text(args, 2)?)?))
        }
        "pgjwt_sign" => {
            let alg = if args.len() > 2 { text(args, 2)? } else { "HS256" };
            scalar(Datum::Text(pgjwt_sign(text(args, 0)?, text(args, 1)?, alg)?))
        }
        "pgjwt_verify" => {
            let alg = if args.len() > 2 { text(args, 2)? } else { "HS256" };
            let (header, payload, valid) = pgjwt_verify(text(args, 0)?, text(args, 1)?, alg)?;
            Ok(Some(Output::Set(vec![Datum::record(vec![
                Datum::Json(header),
                Datum::Json(payload),
                Datum::Bool(valid),
            ])])))
        }
        // supabase_vault
        "pg_vault_generate_key" => {
            let mut key = [0u8; 32];
            random(&mut key)?;
            scalar(Datum::Bytea(key.to_vec()))
        }
        "pg_vault_master_key" => {
            let seed = bytea_arg(args, 0)?;
            let master = resolve_vault_master_key(session, seed)?;
            scalar(Datum::Bytea(master.to_vec()))
        }
        "pg_vault_encrypt_b64" => {
            let plaintext = text(args, 0)?;
            let key_id = uuid_arg(args, 1)?;
            let master = bytea_arg(args, 2)?;
            let blob = vault_encrypt(plaintext.as_bytes(), &key_id, master)?;
            scalar(Datum::Text(base64url_encode(&blob)))
        }
        "pg_vault_decrypt_b64" => {
            let encoded = text(args, 0)?;
            let key_id = uuid_arg(args, 1)?;
            let master = bytea_arg(args, 2)?;
            let blob = base64url_decode(encoded)?;
            let plain = vault_decrypt(&blob, &key_id, master)?;
            let s = String::from_utf8(plain)
                .map_err(|_| invalid_param("decrypted vault secret is not valid UTF-8"))?;
            scalar(Datum::Text(s))
        }
        // pg_cron
        "pg_cron_validate_schedule" => {
            let sched = text(args, 0)?;
            let _ = parse_cron_schedule(sched)?;
            scalar(Datum::Text(sched.trim().to_owned()))
        }
        // pg_net
        "pg_net_build_url" => {
            let url = text(args, 0)?;
            let params_json = text(args, 1)?;
            scalar(Datum::Text(pg_net_build_url(url, params_json)?))
        }
        "pg_net_validate_timeout" => {
            let ms = int4(args, 0)?;
            scalar(Datum::Int4(pg_net_validate_timeout(ms)?))
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// pg_net URL & query parameter helpers
// ---------------------------------------------------------------------------

fn pct_encode_component(input: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
}

/// Validate an `http://` or `https://` URL and append URL-encoded `params` JSON object pairs.
pub fn pg_net_build_url(url: &str, params_json: &str) -> Result<String> {
    if url.is_empty() {
        return Err(invalid_param("pg_net URL must not be empty"));
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(invalid_param(format!(
            "pg_net URL \"{url}\" contains whitespace or control characters"
        )));
    }
    let rest = if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        &url[7..]
    } else if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
        &url[8..]
    } else {
        return Err(invalid_param(format!(
            "unsupported pg_net URL scheme in \"{url}\": only http:// and https:// are allowed"
        )));
    };
    let host_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    if host_end == 0 {
        return Err(invalid_param(format!(
            "pg_net URL \"{url}\" is missing a host"
        )));
    }

    let params_val: serde_json::Value = serde_json::from_str(params_json)
        .map_err(|e| invalid_text(format!("invalid input syntax for type jsonb: {e}")))?;

    let mut query_parts = String::new();
    match params_val {
        serde_json::Value::Null => {}
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let v_str = match v {
                    serde_json::Value::Null => continue,
                    serde_json::Value::String(s) => s,
                    serde_json::Value::Bool(b) => if b { "true".to_owned() } else { "false".to_owned() },
                    serde_json::Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                if !query_parts.is_empty() {
                    query_parts.push('&');
                }
                pct_encode_component(&k, &mut query_parts);
                query_parts.push('=');
                pct_encode_component(&v_str, &mut query_parts);
            }
        }
        _ => {
            return Err(invalid_param(
                "pg_net params argument must be a JSON object",
            ));
        }
    }

    if query_parts.is_empty() {
        return Ok(url.to_owned());
    }

    let (base, fragment) = match url.find('#') {
        Some(idx) => (&url[..idx], Some(&url[idx..])),
        None => (url, None),
    };
    let mut out = String::with_capacity(url.len() + query_parts.len() + 1);
    out.push_str(base);
    if base.contains('?') {
        if !base.ends_with('?') && !base.ends_with('&') {
            out.push('&');
        }
    } else {
        out.push('?');
    }
    out.push_str(&query_parts);
    if let Some(frag) = fragment {
        out.push_str(frag);
    }
    Ok(out)
}

/// Validate that `timeout_milliseconds` is strictly positive.
pub fn pg_net_validate_timeout(timeout_ms: i32) -> Result<i32> {
    if timeout_ms <= 0 {
        return Err(invalid_param(format!(
            "pg_net timeout_milliseconds must be positive, got {timeout_ms}"
        )));
    }
    Ok(timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgjwt_roundtrip_and_tamper_reject() {
        for alg in ["HS256", "HS384", "HS512"] {
            let tok = pgjwt_sign(r#"{"sub":"u1","role":"authenticated"}"#, "super-secret-key", alg)
                .expect("sign");
            let (hdr, pay, valid) = pgjwt_verify(&tok, "super-secret-key", alg).expect("verify");
            assert!(valid);
            assert!(hdr.contains(alg));
            assert!(pay.contains("authenticated"));

            let (_, _, bad_key) = pgjwt_verify(&tok, "wrong-key", alg).expect("verify bad key");
            assert!(!bad_key);

            let parts: Vec<&str> = tok.split('.').collect();
            let forged_payload = base64url_encode(br#"{"sub":"u1","role":"service_role"}"#);
            let tampered = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);
            let (_, _, bad_sig) = pgjwt_verify(&tampered, "super-secret-key", alg).expect("verify tamper");
            assert!(!bad_sig);
        }
    }

    #[test]
    fn vault_encrypt_decrypt_and_auth_reject() {
        let master = [42u8; 32];
        let key_id = [7u8; 16];
        let pt = b"sk_live_very_secret_token";
        let blob1 = vault_encrypt(pt, &key_id, &master).expect("enc1");
        let blob2 = vault_encrypt(pt, &key_id, &master).expect("enc2");
        assert_ne!(blob1, blob2, "fresh random nonce per encryption");
        assert!(!blob1.windows(pt.len()).any(|w| w == pt), "must not contain plaintext");
        assert_eq!(vault_decrypt(&blob1, &key_id, &master).expect("dec1"), pt);
        assert_eq!(vault_decrypt(&blob2, &key_id, &master).expect("dec2"), pt);

        let mut tampered = blob1.clone();
        tampered[20] ^= 0x01;
        assert!(vault_decrypt(&tampered, &key_id, &master).is_err());
        assert!(vault_decrypt(&blob1, &[8u8; 16], &master).is_err());
    }

    #[test]
    fn pgjwt_requires_alg_claim() {
        let secret = "super-secret-key";
        let payload_b64 = base64url_encode(br#"{"sub":"u1"}"#);
        for hdr in [r#"{}"#, r#"{"alg":null}"#, r#"{"alg":123}"#, r#"{"alg":"HS512"}"#, r#"{"alg":"none"}"#] {
            let hdr_b64 = base64url_encode(hdr.as_bytes());
            let signables = format!("{hdr_b64}.{payload_b64}");
            let sig = pgjwt_algorithm_sign(&signables, secret, "HS256").expect("sign");
            let tok = format!("{signables}.{sig}");
            let (_, _, valid) = pgjwt_verify(&tok, secret, "HS256").expect("verify");
            assert!(!valid, "header {hdr} must be rejected");
        }
    }

    #[test]
    fn base64url_decode_strict() {
        assert_eq!(base64url_decode("AQ").expect("valid 2-char"), vec![1]);
        assert_eq!(base64url_decode("AQ==").expect("valid padded"), vec![1]);
        assert_eq!(base64url_decode("AQI").expect("valid 3-char"), vec![1, 2]);
        assert_eq!(base64url_decode("AQI=").expect("valid 3-char padded"), vec![1, 2]);
        // Non-zero trailing padding bits must be rejected.
        assert!(base64url_decode("AR").is_err());
        assert!(base64url_decode("AQJ").is_err());
        // Standard base64 '+' and '/' must be rejected (no mixing).
        assert!(base64url_decode("ab+c").is_err());
        assert!(base64url_decode("ab/c").is_err());
        // Malformed padding must be rejected.
        assert!(base64url_decode("AQ=").is_err());
        assert!(base64url_decode("AQ===").is_err());
    }

    #[test]
    fn aes256_ctr_carries_across_full_128_bit_nonce() {
        let key = [0x11u8; 32];
        // Low 64 bits all 1s: block 1 must carry into byte 7 (not wrap within bytes 8..16).
        let nonce_hi0 = [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        let nonce_hi1 = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut buf0 = [0u8; 32];
        aes256_ctr_apply(&key, &nonce_hi0, &mut buf0);
        let mut buf1 = [0u8; 16];
        aes256_ctr_apply(&key, &nonce_hi1, &mut buf1);
        assert_eq!(&buf0[16..32], &buf1[..], "second block keystream must match incremented 128-bit nonce");
        // And must differ from wrapping only the low 64 bits to 0.
        let nonce_wrap = [0u8; 16];
        let mut buf_wrap = [0u8; 16];
        aes256_ctr_apply(&key, &nonce_wrap, &mut buf_wrap);
        assert_ne!(&buf0[16..32], &buf_wrap[..]);
    }

    #[test]
    fn cron_schedule_validation_and_matching() {
        let s = parse_cron_schedule("*/5 * * * *").expect("every 5 min");
        assert!(s.matches_unix(0));
        assert!(s.matches_unix(300));
        assert!(!s.matches_unix(60));
        assert!(parse_cron_schedule("0 9 * * MON-FRI").is_ok());
        assert!(parse_cron_schedule("@daily").is_ok());
        assert!(parse_cron_schedule("15 seconds").is_ok());
        assert!(parse_cron_schedule("60 * * * *").is_err());
        assert!(parse_cron_schedule("0 0 * *").is_err());
        assert!(parse_cron_schedule("0 */0 * * *").is_err());
        assert!(parse_cron_schedule("90 seconds").is_err());
    }

    #[test]
    fn pg_net_url_validation_and_query_encoding() {
        assert_eq!(
            pg_net_build_url("https://example.com/api", "{}").expect("no params"),
            "https://example.com/api"
        );
        assert_eq!(
            pg_net_build_url("http://example.com/search", r#"{"q":"hello world","page":2,"ok":true,"skip":null}"#)
                .expect("with params"),
            "http://example.com/search?q=hello%20world&page=2&ok=true"
        );
        assert_eq!(
            pg_net_build_url("https://example.com/items?a=1#top", r#"{"b":"x&y"}"#)
                .expect("existing query and fragment"),
            "https://example.com/items?a=1&b=x%26y#top"
        );
        assert_eq!(
            pg_net_build_url("HTTPS://Example.COM/hook", "{}").expect("case-insensitive scheme"),
            "HTTPS://Example.COM/hook"
        );
        assert!(pg_net_build_url("", "{}").is_err());
        assert!(pg_net_build_url("ftp://example.com/file", "{}").is_err());
        assert!(pg_net_build_url("file:///etc/passwd", "{}").is_err());
        assert!(pg_net_build_url("https://", "{}").is_err());
        assert!(pg_net_build_url("https:///path", "{}").is_err());
        assert!(pg_net_build_url("https://example.com/a b", "{}").is_err());
        assert!(pg_net_build_url("https://example.com", "[1,2,3]").is_err());
        assert_eq!(pg_net_validate_timeout(5000).expect("valid timeout"), 5000);
        assert!(pg_net_validate_timeout(0).is_err());
        assert!(pg_net_validate_timeout(-10).is_err());
    }
}
