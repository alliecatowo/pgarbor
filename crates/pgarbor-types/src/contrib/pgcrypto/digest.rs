//! The message digests of `digest` and `hmac`, found by the names OpenSSL gives them.

use super::extra_hash;
use super::invalid;
use crate::crypto;
use pgarbor_common::{PgError, Result};
use sha1::{Digest, Sha1};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hash {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512_224,
    Sha512_256,
    Sha3_224,
    Sha3_256,
    Sha3_384,
    Sha3_512,
    Blake2b512,
    Blake2s256,
    Ripemd160,
    Sm3,
    Md5Sha1,
    /// An extendable-output function, which has no digest size.
    Shake,
}

impl Hash {
    pub(super) fn find(name: &str) -> Result<Hash> {
        // `rsa-sha256`, `sha256withrsaencryption`, and `id-rsassa-pkcs1-v1_5-with-sha3-256`
        // name the digest of a signature algorithm.
        let plain = name
            .strip_suffix("withrsaencryption")
            .or_else(|| name.strip_prefix("rsa-"))
            .or_else(|| name.strip_prefix("id-rsassa-pkcs1-v1_5-with-"))
            .unwrap_or(name);
        Ok(match plain {
            "md5" | "ssl3-md5" | "1.2.840.113549.2.5" => Hash::Md5,
            "sha1" | "sha-1" | "sha1-2" | "ssl3-sha1" | "1.3.14.3.2.26" => Hash::Sha1,
            "sha224" | "sha-224" | "sha2-224" | "2.16.840.1.101.3.4.2.4" => Hash::Sha224,
            "sha256" | "sha-256" | "sha2-256" | "2.16.840.1.101.3.4.2.1" => Hash::Sha256,
            "sha384" | "sha-384" | "sha2-384" | "2.16.840.1.101.3.4.2.2" => Hash::Sha384,
            "sha512" | "sha-512" | "sha2-512" | "2.16.840.1.101.3.4.2.3" => Hash::Sha512,
            "sha512-224" | "sha-512/224" | "sha2-512/224" | "sha512/224" => Hash::Sha512_224,
            "sha512-256" | "sha-512/256" | "sha2-512/256" | "sha512/256" => Hash::Sha512_256,
            "sha3-224" | "2.16.840.1.101.3.4.2.7" => Hash::Sha3_224,
            "sha3-256" | "2.16.840.1.101.3.4.2.8" => Hash::Sha3_256,
            "sha3-384" | "2.16.840.1.101.3.4.2.9" => Hash::Sha3_384,
            "sha3-512" | "2.16.840.1.101.3.4.2.10" => Hash::Sha3_512,
            "blake2b512" | "1.3.6.1.4.1.1722.12.2.1.16" => Hash::Blake2b512,
            "blake2s256" | "1.3.6.1.4.1.1722.12.2.2.8" => Hash::Blake2s256,
            "ripemd" | "ripemd160" | "ripemd-160" | "rmd160" | "1.3.36.3.2.1" => Hash::Ripemd160,
            "sm3" | "1.2.156.10197.1.401" => Hash::Sm3,
            "md5-sha1" => Hash::Md5Sha1,
            "shake128" | "shake256" | "shake-128" | "shake-256" => Hash::Shake,
            "md4" | "whirlpool" | "md4withrsaencryption" => {
                return Err(invalid(format!("Cannot use \"{name}\": Cipher cannot be initialized")));
            }
            _ => return Err(invalid(format!("Cannot use \"{name}\": No such hash algorithm"))),
        })
    }

    /// The bytes one block of the compression function takes.
    fn block(self) -> usize {
        match self {
            Hash::Sha384 | Hash::Sha512 | Hash::Sha512_224 | Hash::Sha512_256 | Hash::Blake2b512 => 128,
            Hash::Sha3_224 => 144,
            Hash::Sha3_256 => 136,
            Hash::Sha3_384 => 104,
            Hash::Sha3_512 => 72,
            _ => 64,
        }
    }

    /// The digest of the parts written one after the other.
    pub(super) fn digest(self, parts: &[&[u8]]) -> Result<Vec<u8>> {
        let data = parts.concat();
        Ok(match self {
            Hash::Md5 => crypto::md5(&data)?.to_vec(),
            Hash::Sha1 => Sha1::digest(&data).to_vec(),
            Hash::Sha224 => crypto::sha224(&data)?.to_vec(),
            Hash::Sha256 => crypto::sha256(&data)?.to_vec(),
            Hash::Sha384 => crypto::sha384(&data)?.to_vec(),
            Hash::Sha512 => crypto::sha512(&data)?.to_vec(),
            Hash::Sha512_224 => sha2::Sha512_224::digest(&data).to_vec(),
            Hash::Sha512_256 => sha2::Sha512_256::digest(&data).to_vec(),
            Hash::Sha3_224 => extra_hash::sha3(&data, 28),
            Hash::Sha3_256 => extra_hash::sha3(&data, 32),
            Hash::Sha3_384 => extra_hash::sha3(&data, 48),
            Hash::Sha3_512 => extra_hash::sha3(&data, 64),
            Hash::Blake2b512 => extra_hash::blake2b512(&data),
            Hash::Blake2s256 => extra_hash::blake2s256(&data),
            Hash::Ripemd160 => extra_hash::ripemd160(&data),
            Hash::Sm3 => extra_hash::sm3(&data),
            Hash::Md5Sha1 => [crypto::md5(&data)?.as_slice(), Sha1::digest(&data).as_slice()].concat(),
            Hash::Shake => return Err(PgError::internal("EVP_MD_CTX_size() failed")),
        })
    }

    /// The digest of `data` written `times` times, without building that text. Only the two
    /// algorithms of `crypt` need it.
    pub(super) fn repeated(self, data: &[u8], times: usize, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
        fn feed<D: sha2::Digest>(data: &[u8], times: usize, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
            let mut hasher = D::new();
            for _ in 0..times {
                check()?;
                hasher.update(data);
            }
            Ok(hasher.finalize().to_vec())
        }
        match self {
            Hash::Sha256 => feed::<sha2::Sha256>(data, times, check),
            Hash::Sha512 => feed::<sha2::Sha512>(data, times, check),
            _ => Err(PgError::internal("no repeated input for this digest")),
        }
    }

    pub(super) fn hmac(self, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
        let block = self.block();
        let mut pad = if key.len() > block { self.digest(&[key])? } else { key.to_vec() };
        pad.resize(block, 0);
        let inner: Vec<u8> = pad.iter().map(|b| b ^ 0x36).collect();
        let outer: Vec<u8> = pad.iter().map(|b| b ^ 0x5c).collect();
        let hashed = self.digest(&[&inner, data])?;
        self.digest(&[&outer, &hashed])
    }
}
