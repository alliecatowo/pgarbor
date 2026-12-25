//! The functions of `pgcrypto` (`contrib/pgcrypto`). PostgreSQL does the hashing and the block
//! ciphers with OpenSSL; what a PostgreSQL 18.7 build answers without OpenSSL's legacy provider is
//! what is answered here: `bf`, `des`, `cast5`, `md4` and `whirlpool` cannot be initialized.
//! `crypt` has its own DES, Blowfish and MD5 code there and here.
//!
//! The DES and Blowfish code reads tables at secret positions, as pgcrypto's own C code does.

mod armor;
mod blowfish;
mod cipher;
mod crypt;
mod des;
mod digest;
mod extra_hash;
mod pgp;
mod tables;

use super::{arg, array, int4, random, scalar, text, Output, Session};
use crate::datum::Datum;
use digest::Hash;
use pgarbor_common::{PgError, Result, SqlState};
use std::borrow::Cow;

/// SQLSTATE `external_routine_invocation_exception`, the one of most errors of the module.
fn failed(message: impl Into<String>) -> PgError {
    PgError::new(SqlState(*b"39000"), message.into())
}

fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

/// The bytes of a `bytea` argument, or those the server stores for a `text` one.
fn bytes<'a>(session: &Session, args: &'a [Datum], i: usize) -> Result<Cow<'a, [u8]>> {
    match arg(args, i)? {
        Datum::Bytea(b) => Ok(Cow::Borrowed(b.as_slice())),
        _ => Ok(crate::text::encoding::server_bytes(session.env.database_text().encoding, text(args, i)?)),
    }
}

/// An algorithm name as PostgreSQL looks it up: `downcase_truncate_identifier`.
fn algorithm(args: &[Datum], i: usize) -> Result<String> {
    let mut name = text(args, i)?.to_ascii_lowercase();
    let mut end = name.len().min(63);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    Ok(name)
}

fn bytea(value: Vec<u8>) -> Result<Option<Output>> {
    scalar(Datum::Bytea(value))
}

fn string(session: &Session, value: Vec<u8>) -> Result<Option<Output>> {
    // PostgreSQL 18.7 checks that what becomes text is text.
    let encoding = session.env.database_text().encoding;
    scalar(Datum::Text(crate::text::encoding::server_text(encoding, &value)?.into_owned()))
}

/// PG `find_provider` for `digest` and `hmac`.
fn hash(args: &[Datum], i: usize) -> Result<Hash> {
    let name = algorithm(args, i)?;
    Hash::find(&name)
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        "pg_digest" => {
            let hash = hash(args, 1)?;
            bytea(hash.digest(&[&bytes(session, args, 0)?])?)
        }
        "pg_hmac" => {
            let hash = hash(args, 2)?;
            bytea(hash.hmac(&bytes(session, args, 1)?, &bytes(session, args, 0)?)?)
        }
        "pg_crypt" => {
            builtin_crypto(session)?;
            string(session, crypt::crypt(session, &bytes(session, args, 0)?, &bytes(session, args, 1)?)?)
        }
        "pg_gen_salt" | "pg_gen_salt_rounds" => {
            builtin_crypto(session)?;
            let rounds = if symbol == "pg_gen_salt" { 0 } else { int4(args, 1)? };
            string(session, crypt::gen_salt(text(args, 0)?, rounds)?)
        }
        "pg_encrypt" | "pg_decrypt" | "pg_encrypt_iv" | "pg_decrypt_iv" => {
            let encrypting = symbol.starts_with("pg_encrypt");
            let with_iv = symbol.ends_with("_iv");
            let name = algorithm(args, if with_iv { 3 } else { 2 })?;
            let data = bytes(session, args, 0)?;
            let key = bytes(session, args, 1)?;
            let iv = if with_iv { bytes(session, args, 2)? } else { Cow::Borrowed(&[][..]) };
            bytea(cipher::run(session, &name, encrypting, with_iv, &data, &key, &iv)?)
        }
        "pg_random_bytes" => {
            let n = int4(args, 0)?;
            if !(1..=1024).contains(&n) {
                return Err(failed("Length not in range"));
            }
            let mut out = vec![0; n as usize];
            random(&mut out)?;
            bytea(out)
        }
        "pg_random_uuid" => {
            let mut u = [0; 16];
            random(&mut u)?;
            u[6] = (u[6] & 0x0f) | 0x40;
            u[8] = (u[8] & 0x3f) | 0x80;
            scalar(Datum::Uuid(u))
        }
        "pg_check_fipsmode" => scalar(Datum::Bool(false)),
        "pg_armor" => {
            let headers = match args.len() {
                3 => armor::headers(array(args, 1)?, array(args, 2)?)?,
                _ => Vec::new(),
            };
            string(session, armor::encode(&bytes(session, args, 0)?, &headers))
        }
        "pg_dearmor" => bytea(armor::decode(&bytes(session, args, 0)?)?),
        "pgp_armor_headers" => armor::header_rows(&bytes(session, args, 0)?).map(Some),
        _ if symbol.starts_with("pgp_") => pgp::call(session, symbol, args),
        _ => Ok(None),
    }
}

/// PG `CheckBuiltinCryptoMode`: OpenSSL is never in FIPS mode here, so only `off` refuses.
fn builtin_crypto(session: &Session) -> Result<()> {
    match (session.setting)("pgcrypto.builtin_crypto_enabled") {
        Some(v) if v.eq_ignore_ascii_case("off") => {
            Err(PgError::new(SqlState::INTERNAL_ERROR, "use of built-in crypto functions is disabled"))
        }
        _ => Ok(()),
    }
}
