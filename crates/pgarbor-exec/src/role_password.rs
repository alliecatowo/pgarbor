//! Role password hashing for CREATE/ALTER ROLE (PG `encrypt_password`): plaintext becomes a
//! `SCRAM-SHA-256$<iter>:<salt>$<StoredKey>:<ServerKey>` secret (or an MD5 hash, by
//! `password_encryption`), and complete secrets are stored as given. A password that the empty string
//! would match comes back empty; the catalog clears it with a notice.
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use pgarbor_common::Result;
use pgarbor_types::crypto::{parse_scram_secret, password_type, PasswordType};
use sha2::{Digest, Sha256};

const DEFAULT_ITERATIONS: i64 = 4096;
const SALT_LEN: usize = 16;

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    match Hmac::<Sha256>::new_from_slice(key) {
        Ok(mut mac) => {
            for part in parts {
                mac.update(part);
            }
            mac.finalize().into_bytes().into()
        }
        Err(_) => [0; 32],
    }
}

/// PG `scram_SaltedPassword`: PBKDF2 with one output block. The caller chooses the iteration count, so
/// the loop can be cancelled.
fn salted_password(password: &str, salt: &[u8], iterations: i64, check: &dyn Fn() -> Result<()>) -> Result<[u8; 32]> {
    let mut block = hmac_sha256(password.as_bytes(), &[salt, &1u32.to_be_bytes()]);
    let mut out = block;
    for i in 1..iterations {
        if i % 1024 == 0 {
            check()?;
        }
        block = hmac_sha256(password.as_bytes(), &[&block]);
        for (o, b) in out.iter_mut().zip(block) {
            *o ^= b;
        }
    }
    Ok(out)
}

/// Build a SCRAM-SHA-256 secret for `password` with the given salt.
fn scram_secret(password: &str, salt: &[u8], iterations: i64, check: &dyn Fn() -> Result<()>) -> Result<String> {
    let salted = salted_password(password, salt, iterations, check)?;
    let client_key = hmac_sha256(&salted, &[b"Client Key"]);
    let stored_key: [u8; 32] = Sha256::digest(client_key).into();
    let server_key = hmac_sha256(&salted, &[b"Server Key"]);
    Ok(format!("SCRAM-SHA-256${}:{}${}:{}", iterations, STANDARD.encode(salt), STANDARD.encode(stored_key), STANDARD.encode(server_key)))
}

/// `md5` + hex md5(password || role).
fn md5_secret(password: &str, role: &str) -> Result<String> {
    let mut data = password.as_bytes().to_vec();
    data.extend_from_slice(role.as_bytes());
    let digest = pgarbor_types::crypto::md5(&data)?;
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("md5{hex}"))
}

/// Whether a stored secret is one of the empty password (PG `plain_crypt_verify` with "").
fn matches_empty(secret: &str, role: &str, check: &dyn Fn() -> Result<()>) -> Result<bool> {
    match password_type(secret) {
        PasswordType::Plaintext => Ok(secret.is_empty()),
        PasswordType::Md5 => Ok(md5_secret("", role)? == secret),
        PasswordType::ScramSha256 => {
            let Some(parts) = parse_scram_secret(secret) else { return Ok(false) };
            let salted = salted_password("", &parts.salt, parts.iterations, check)?;
            Ok(hmac_sha256(&salted, &[b"Server Key"]) == parts.server_key)
        }
    }
}

fn encrypt(password: &str, role: &str, md5: bool, iterations: i64, check: &dyn Fn() -> Result<()>) -> Result<String> {
    if matches_empty(password, role, check)? {
        return Ok(String::new());
    }
    if password_type(password) != PasswordType::Plaintext {
        return Ok(password.to_string());
    }
    if md5 {
        return md5_secret(password, role);
    }
    let mut salt = [0u8; SALT_LEN];
    rand::fill(&mut salt);
    scram_secret(password, &salt, iterations, check)
}

/// Hash a plaintext password for `role` honoring `password_encryption` and `scram_iterations`. The
/// catalog reports what the stored form calls for (empty, too long, MD5).
pub fn encrypt_password_for(cx: &crate::context::ExecContext, password: &str, role: &str) -> Result<String> {
    let md5 = cx.se.guc.get("password_encryption").is_some_and(|v| v.eq_ignore_ascii_case("md5"));
    let iterations = cx.se.guc.get("scram_iterations").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_ITERATIONS);
    encrypt(password, role, md5, iterations, &|| cx.check_interrupts())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(password: &str, md5: bool, iterations: i64) -> String {
        encrypt(password, "regress_passwd_empty", md5, iterations, &|| Ok(())).unwrap()
    }

    #[test]
    fn plaintext_is_hashed_and_complete_secrets_are_kept() {
        let h = enc("hu8jmn3", false, 4096);
        assert!(h.starts_with("SCRAM-SHA-256$4096:"));
        assert_eq!(enc(&h, false, 4096), h);
        assert!(enc("alterediterationcount", false, 1024).starts_with("SCRAM-SHA-256$1024:"));
        let md5 = format!("md5{}", "a".repeat(32));
        assert_eq!(enc(&md5, false, 4096), md5);
        // Only a complete secret is one: PostgreSQL hashes anything else.
        assert!(enc("SCRAM-SHA-256$1234", false, 4096).starts_with("SCRAM-SHA-256$4096:"));
        assert_eq!(enc("foo", true, 4096).len(), 35);
    }

    #[test]
    fn a_secret_of_the_empty_password_is_empty() {
        assert_eq!(enc("", false, 4096), "");
        assert_eq!(enc("md585939a5ce845f1a1b620742e3c659e0a", false, 4096), "");
        let scram = "SCRAM-SHA-256$4096:hpFyHTUsSWcR7O9P$LgZFIt6Oqdo27ZFKbZ2nV+vtnYM995pDh9ca6WSi120=:qVV5NeluNfUPkwm7Vqat25RjSPLkGeoZBQs6wVv+um4=";
        assert_eq!(enc(scram, false, 4096), "");
        assert_eq!(enc(&scram.replacen("4096", "00004096", 1), false, 4096), "");
    }

    #[test]
    fn a_secret_with_a_long_key_is_plaintext() {
        let key = |n: usize| STANDARD.encode(vec![7u8; n]);
        let secret = |stored: usize, server: usize| format!("SCRAM-SHA-256$4096:{}${}:{}", key(16), key(stored), key(server));
        assert_eq!(password_type(&secret(32, 32)), PasswordType::ScramSha256);
        assert_eq!(password_type(&secret(78, 32)), PasswordType::Plaintext);
        assert_eq!(password_type(&secret(32, 78)), PasswordType::Plaintext);
        assert_eq!(password_type("SCRAM-SHA-256$4096:abc$def:ghi"), PasswordType::Plaintext);
        assert_eq!(password_type(&format!("md5{}", "A".repeat(32))), PasswordType::Plaintext);
    }
}
