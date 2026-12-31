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
use pgarbor_common::crypto::{hmac_sha256, hmac_sha256_parts};
pub use pgarbor_common::crypto::ct_eq;
use pgarbor_common::{PgError, Result, SqlState};

use super::{arg, int4, random, scalar, text, Output, Session};
use crate::crypto;
use crate::datum::Datum;

#[path = "supabase_cron_net.rs"]
mod cron_net;
pub use cron_net::{parse_cron_schedule, pg_net_build_url, pg_net_validate_timeout, CronSchedule};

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
    if pad_len > 2 || (pad_len > 0 && !input.len().is_multiple_of(4)) {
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
        if self == Self::Hs256 {
            return Ok(hmac_sha256(key, msg).to_vec());
        }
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
    let tag = hmac_sha256_parts(&mac_key, &[&[VAULT_BLOB_VERSION], &nonce, key_id, &ciphertext]);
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
    let expected_tag = hmac_sha256_parts(&mac_key, &[&[VAULT_BLOB_VERSION], &nonce, key_id, ciphertext]);
    if !ct_eq(stored_tag, &expected_tag) {
        return Err(invalid_param("vault secret authentication failed"));
    }
    let mut plaintext = ciphertext.to_vec();
    aes256_ctr_apply(&enc_key, &nonce, &mut plaintext);
    Ok(plaintext)
}

// ---------------------------------------------------------------------------
// Datum extraction & dispatch
// ---------------------------------------------------------------------------

fn bytea_arg(args: &[Datum], i: usize) -> Result<&[u8]> {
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

#[cfg(test)]
#[path = "supabase_tests.rs"]
mod tests;
