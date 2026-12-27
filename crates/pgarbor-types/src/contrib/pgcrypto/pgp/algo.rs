//! The algorithms OpenPGP numbers: ciphers, digests, string-to-key and CFB (`pgp.c`, `pgp-s2k.c`,
//! `pgp-cfb.c`).

use super::packet::Reader;
use super::{Error, Fault};
use crate::contrib::pgcrypto::cipher::Cipher;
use crate::contrib::pgcrypto::des::Des;
use crate::contrib::random;
use sha1::Digest;

pub(super) const SHA1: u8 = 2;

pub(super) fn cipher_code(name: &str) -> Result<u8, Error> {
    Ok(match name {
        "3des" => 2,
        "cast5" => 3,
        "bf" | "blowfish" => 4,
        "aes" | "aes128" => 7,
        "aes192" => 8,
        "aes256" => 9,
        "twofish" => 10,
        _ => return Err(Fault::UnsupportedCipher.into()),
    })
}

pub(super) fn digest_code(name: &str) -> Result<u8, Error> {
    Ok(match name {
        "md5" => 1,
        "sha1" | "sha-1" => SHA1,
        "ripemd160" => 3,
        "sha256" => 8,
        "sha384" => 9,
        "sha512" => 10,
        _ => return Err(Fault::UnsupportedHash.into()),
    })
}

pub(super) fn key_size(cipher: u8) -> usize {
    match cipher {
        2 | 8 => 24,
        3 | 4 | 7 => 16,
        9 | 10 => 32,
        _ => 0,
    }
}

pub(super) fn block_size(cipher: u8) -> usize {
    match cipher {
        2..=4 => 8,
        7..=10 => 16,
        _ => 0,
    }
}

/// A CFB stream. `cipher` is `None` for one that OpenSSL refuses to initialize.
pub(super) struct Cfb {
    cipher: Option<Cipher>,
    size: usize,
}

impl Cfb {
    pub(super) fn new(algo: u8, key: &[u8]) -> Result<Cfb, Error> {
        let size = block_size(algo);
        if size == 0 {
            return Err(Fault::CorruptData.into());
        }
        if algo == 10 {
            return Err(Fault::UnsupportedCipher.into());
        }
        let mut full = [0u8; 32];
        for (to, from) in full.iter_mut().zip(key) {
            *to = *from;
        }
        let cipher = match algo {
            2 => {
                let part = |i: usize| {
                    let mut k = [0; 8];
                    k.copy_from_slice(&full[8 * i..8 * i + 8]);
                    Des::new(k)
                };
                Some(Cipher::TripleDes(Box::new([part(0), part(1), part(2)])))
            }
            7..=9 => Some(Cipher::aes(&full[..key_size(algo)])),
            _ => None,
        };
        Ok(Cfb { cipher, size })
    }

    /// Run `data` through the stream. `resync` is the variant of packets without a modification
    /// code (RFC 4880 section 13.9). `ignore` goes on with a zero key stream where the cipher cannot
    /// be initialized, to read what was stored under such a cipher by mistake.
    pub(super) fn run(
        &self,
        data: &[u8],
        iv: &[u8],
        decrypt: bool,
        resync: bool,
        ignore: bool,
    ) -> Result<Vec<u8>, Error> {
        if self.cipher.is_none() && !ignore && !data.is_empty() {
            return Err(Fault::CipherInit.into());
        }
        let size = self.size;
        let mut register = [0u8; 16];
        for (to, from) in register[..size].iter_mut().zip(iv) {
            *to = *from;
        }
        let mut out = Vec::with_capacity(data.len());
        let mut at = 0;
        let mut block = 0;
        while at < data.len() {
            let mut stream = [0u8; 16];
            if let Some(cipher) = &self.cipher {
                stream = register;
                cipher.block(&mut stream[..size], false);
            }
            // The second block of the old variant is only two bytes, after which the register is
            // the last block of cipher text.
            let n = if resync && block == 1 { 2 } else { size };
            let n = n.min(data.len() - at);
            for (i, &b) in data[at..at + n].iter().enumerate() {
                out.push(b ^ stream[i]);
            }
            let cipher_text = if decrypt { &data[..at + n] } else { &out[..] };
            if n == size || (resync && block == 1 && n == 2) {
                register[..size].copy_from_slice(&cipher_text[at + n - size..]);
            }
            at += n;
            block += 1;
        }
        Ok(out)
    }
}

fn hash_with<D: Digest>(key: &[u8], salt: &[u8], count: usize, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size + 64);
    // The salt and key over and over, `count` bytes of it and at least once.
    let mut unit = [salt, key].concat();
    let once = unit.len();
    let total = count.max(once);
    while unit.len() < 4096 && unit.len() < total {
        unit.extend_from_within(..once);
    }
    let mut preload = 0;
    while out.len() < size {
        let mut hasher = D::new();
        hasher.update(vec![0u8; preload]);
        preload += 1;
        let mut left = total;
        while left > 0 {
            let n = left.min(unit.len());
            hasher.update(&unit[..n]);
            left -= n;
        }
        out.extend_from_slice(&hasher.finalize());
    }
    out.truncate(size);
    out
}

/// A string-to-key specifier.
#[derive(Default)]
pub(super) struct S2k {
    pub mode: u8,
    pub digest: u8,
    pub salt: [u8; 8],
    pub count_byte: u8,
}

/// The bytes the count byte of an iterated specifier stands for.
pub(super) fn count_of(byte: u8) -> u32 {
    (16 + u32::from(byte & 15)) << (u32::from(byte >> 4) + 6)
}

impl S2k {
    pub(super) fn fill(mode: i32, digest: u8, count: i32) -> Result<S2k, Error> {
        let mut s2k = S2k { mode: mode as u8, digest, ..Default::default() };
        if mode != 0 {
            random(&mut s2k.salt)?;
        }
        if mode == 3 {
            let mut r = [0];
            random(&mut r)?;
            s2k.count_byte = match count {
                -1 => 96 + (r[0] & 0x1f),
                _ => (0..=255u8).find(|&b| count_of(b) >= count as u32).unwrap_or(255),
            };
        }
        Ok(s2k)
    }

    pub(super) fn read(r: &mut Reader) -> Result<S2k, Error> {
        let mut s2k = S2k { mode: r.byte()?, digest: r.byte()?, ..Default::default() };
        match s2k.mode {
            0 => {}
            1 => s2k.salt = r.fixed()?,
            3 => {
                s2k.salt = r.fixed()?;
                s2k.count_byte = r.byte()?;
            }
            _ => return Err(Fault::BadS2kMode.into()),
        }
        Ok(s2k)
    }

    pub(super) fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[self.mode, self.digest]);
        if self.mode != 0 {
            out.extend_from_slice(&self.salt);
        }
        if self.mode == 3 {
            out.push(self.count_byte);
        }
    }

    /// The key for `cipher` that the password gives.
    pub(super) fn key(&self, cipher: u8, password: &[u8]) -> Result<Vec<u8>, Error> {
        let size = key_size(cipher);
        if size == 0 {
            return Err(Fault::UnsupportedCipher.into());
        }
        let salt: &[u8] = if self.mode == 0 { &[] } else { &self.salt };
        let count = if self.mode == 3 { count_of(self.count_byte) as usize } else { 0 };
        Ok(match self.digest {
            1 => hash_with::<md5::Md5>(password, salt, count, size),
            SHA1 => hash_with::<sha1::Sha1>(password, salt, count, size),
            3 => return Err(pgarbor_common::PgError::unimplemented("CAT-EXT-05", "digest algorithm \"ripemd160\"").into()),
            8 => hash_with::<sha2::Sha256>(password, salt, count, size),
            9 => hash_with::<sha2::Sha384>(password, salt, count, size),
            10 => hash_with::<sha2::Sha512>(password, salt, count, size),
            _ => return Err(Fault::CorruptData.into()),
        })
    }
}
