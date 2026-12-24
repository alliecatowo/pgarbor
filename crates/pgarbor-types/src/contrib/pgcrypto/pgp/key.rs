//! Public and secret keys (`pgp-pubkey.c`, `pgp-mpi.c`, `pgp-mpi-openssl.c`, `pgp-pubenc.c`,
//! `pgp-pubdec.c`, `pgp-info.c`).
//!
//! The arithmetic is not constant in time.

use super::algo::{block_size, Cfb, S2k};
use super::packet::{Length, Reader};
use super::{Error, Fault};
use crate::contrib::random;
use num_bigint::BigUint;
use sha1::{Digest, Sha1};

const RSA: u8 = 1;
const RSA_ENCRYPT: u8 = 2;
const RSA_SIGN: u8 = 3;
const ELGAMAL: u8 = 16;
const DSA: u8 = 17;

/// OpenSSL's limit on the size of a modulus.
const MAX_BITS: u64 = 16384;

/// A multiprecision number as written: its length in bits and its bytes.
struct Mpi {
    bits: u16,
    data: Vec<u8>,
}

impl Mpi {
    fn read(r: &mut Reader) -> Result<Mpi, Error> {
        let bits = u16::from_be_bytes(r.fixed()?);
        let data = r.take_exact(usize::from(bits).div_ceil(8))?.to_vec();
        Ok(Mpi { bits, data })
    }

    fn number(&self) -> BigUint {
        BigUint::from_bytes_be(&self.data)
    }

    fn written(&self) -> Vec<u8> {
        [&self.bits.to_be_bytes()[..], &self.data].concat()
    }

    fn of(n: &BigUint) -> Result<Mpi, Error> {
        let bits = u16::try_from(n.bits()).map_err(|_| Fault::Math)?;
        let data = if bits == 0 { Vec::new() } else { n.to_bytes_be() };
        Ok(Mpi { bits, data })
    }
}

fn power(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> Result<BigUint, Error> {
    if modulus.bits() < 2 || modulus.bits() > MAX_BITS || exponent.bits() > MAX_BITS {
        return Err(Fault::Math.into());
    }
    Ok(base.modpow(exponent, modulus))
}

/// A subkey that can encrypt.
pub(super) struct Key {
    algorithm: u8,
    id: [u8; 8],
    public: Vec<Mpi>,
    /// d, p, q and u of an RSA key, x of an ElGamal one.
    secret: Vec<Mpi>,
}

impl Key {
    fn read_public(r: &mut Reader) -> Result<Key, Error> {
        let version = r.byte()?;
        if version != 4 {
            return Err(Fault::NotVersion4.into());
        }
        let time: [u8; 4] = r.fixed()?;
        let algorithm = r.byte()?;
        let count = match algorithm {
            DSA => 4,
            RSA | RSA_ENCRYPT | RSA_SIGN => 2,
            ELGAMAL => 3,
            _ => return Err(Fault::UnknownPublicAlgorithm.into()),
        };
        let public = (0..count).map(|_| Mpi::read(r)).collect::<Result<Vec<_>, _>>()?;
        let mut hashed = vec![version];
        hashed.extend_from_slice(&time);
        hashed.push(algorithm);
        for m in &public {
            hashed.extend(m.written());
        }
        let mut id = [0; 8];
        let length = (hashed.len() as u16).to_be_bytes();
        let sum = Sha1::new().chain_update([0x99]).chain_update(length).chain_update(&hashed).finalize();
        id.copy_from_slice(&sum[12..]);
        Ok(Key { algorithm, id, public, secret: Vec::new() })
    }

    fn read_secret(r: &mut Reader, password: Option<&[u8]>) -> Result<Key, Error> {
        let mut key = Key::read_public(r)?;
        let hide = r.byte()?;
        let plain = match hide {
            254 | 255 => {
                let password = password.ok_or(Fault::NeedPassword)?;
                let cipher = r.byte()?;
                let s2k = S2k::read(r)?;
                let derived = s2k.key(cipher, password)?;
                let size = block_size(cipher);
                if size == 0 {
                    return Err(Fault::UnsupportedCipher.into());
                }
                let iv = r.take_exact(size)?;
                Cfb::new(cipher, &derived)?.run(r.rest(), iv, true, false, false)?
            }
            0 => r.rest().to_vec(),
            _ => return Err(Fault::CorruptKeyPacket.into()),
        };
        let mut r = Reader::new(&plain);
        let count = match key.algorithm {
            RSA | RSA_ENCRYPT | RSA_SIGN => 4,
            _ => 1,
        };
        key.secret = (0..count).map(|_| Mpi::read(&mut r)).collect::<Result<Vec<_>, _>>()?;
        let written: Vec<u8> = key.secret.iter().flat_map(Mpi::written).collect();
        let good = if hide == 254 {
            r.fixed::<20>()?.as_slice() == Sha1::digest(&written).as_slice()
        } else {
            let sum = written.iter().fold(0u16, |n, &b| n.wrapping_add(u16::from(b)));
            u16::from_be_bytes(r.fixed()?) == sum
        };
        if !good {
            return Err(Fault::CorruptKeyPacket.into());
        }
        if !r.rest().is_empty() {
            return Err(Fault::CorruptData.into());
        }
        Ok(key)
    }

    fn encrypts(&self) -> bool {
        matches!(self.algorithm, RSA | RSA_ENCRYPT | ELGAMAL)
    }

    /// The body of the session key packet for this key.
    pub(super) fn wrap(&self, cipher: u8, session_key: &[u8]) -> Result<Vec<u8>, Error> {
        let sum = session_key.iter().fold(0u16, |n, &b| n.wrapping_add(u16::from(b)));
        let message = [&[cipher][..], session_key, &sum.to_be_bytes()].concat();
        let (Some(first), Some(second)) = (self.public.first(), self.public.get(1)) else {
            return Err(Fault::Math.into());
        };
        // PKCS #1 v1.5 padding up to a byte less than the modulus.
        let modulus = first;
        let full = modulus.data.len().saturating_sub(1);
        let Some(padding) = full.checked_sub(message.len() + 2).filter(|&n| n >= 8) else {
            return Err(pgarbor_common::PgError::new(pgarbor_common::SqlState(*b"39000"), "pgcrypto bug").into());
        };
        let mut padded = vec![0; full];
        padded[0] = 2;
        random(&mut padded[1..=padding])?;
        for b in &mut padded[1..=padding] {
            while *b == 0 {
                random(std::slice::from_mut(b))?;
            }
        }
        padded[padding + 2..].copy_from_slice(&message);
        let m = BigUint::from_bytes_be(&padded);

        let mut body = vec![3];
        body.extend_from_slice(&self.id);
        body.push(self.algorithm);
        if self.algorithm == ELGAMAL {
            let (p, g) = (modulus.number(), second.number());
            let y = self.public.get(2).ok_or(Fault::Math)?.number();
            let bits = p.bits();
            if bits < 1024 {
                return Err(Fault::ShortElgamalKey.into());
            }
            let size = if bits <= 5120 { bits / 10 + 160 } else { (bits / 8 + 200) * 3 / 2 } as usize;
            let mut k = vec![0; size.div_ceil(8)];
            random(&mut k)?;
            let mut k = BigUint::from_bytes_be(&k) >> (k.len() * 8 - size);
            k.set_bit(size as u64 - 1, true);
            body.extend(Mpi::of(&power(&g, &k, &p)?)?.written());
            body.extend(Mpi::of(&(m * power(&y, &k, &p)? % p))?.written());
        } else {
            body.extend(Mpi::of(&power(&m, &second.number(), &modulus.number())?)?.written());
        }
        Ok(body)
    }

    /// The cipher and session key in the body of a session key packet.
    pub(super) fn unwrap(&self, body: &[u8], say: &mut dyn FnMut(&str)) -> Result<(u8, Vec<u8>), Error> {
        let mut r = Reader::new(body);
        let version = r.byte()?;
        if version != 3 {
            say(&format!("unknown pubenc_sesskey pkt ver={version}"));
            return Err(Fault::CorruptData.into());
        }
        let id: [u8; 8] = r.fixed()?;
        if id != [0; 8] && id != self.id {
            say("key_id's does not match");
            return Err(Fault::WrongKey.into());
        }
        let m = match r.byte()? {
            ELGAMAL => {
                if self.algorithm != ELGAMAL {
                    return Err(Fault::WrongKey.into());
                }
                let c1 = Mpi::read(&mut r)?.number();
                let c2 = Mpi::read(&mut r)?.number();
                let p = self.public.first().ok_or(Fault::Math)?.number();
                let x = self.secret.first().ok_or(Fault::Math)?.number();
                // By Fermat the inverse of the shared secret is its power p - 2.
                let shared = power(&c1, &x, &p)?;
                let two = BigUint::from(2u8);
                if p < two {
                    return Err(Fault::Math.into());
                }
                let inverse = power(&shared, &(&p - two), &p)?;
                c2 * inverse % p
            }
            RSA | RSA_ENCRYPT => {
                if !matches!(self.algorithm, RSA | RSA_ENCRYPT) {
                    return Err(Fault::WrongKey.into());
                }
                let c = Mpi::read(&mut r)?.number();
                let n = self.public.first().ok_or(Fault::Math)?.number();
                let d = self.secret.first().ok_or(Fault::Math)?.number();
                power(&c, &d, &n)?
            }
            other => {
                say(&format!("unknown public algo: {other}"));
                return Err(Fault::UnknownPublicAlgorithm.into());
            }
        };
        let m = m.to_bytes_be();
        let message = match m.as_slice() {
            [2, rest @ ..] if m.len() >= 10 => {
                rest.iter().position(|&b| b == 0).filter(|&n| n >= 8).map(|n| &rest[n + 1..])
            }
            _ => None,
        };
        let Some(message) = message else {
            say("check_eme_pkcs1_v15 failed");
            return Err(Fault::WrongKey.into());
        };
        let [cipher, session_key @ .., high, low] = message else { return Err(Fault::WrongKey.into()) };
        let sum = session_key.iter().fold(0u16, |n, &b| n.wrapping_add(u16::from(b)));
        if sum != u16::from_be_bytes([*high, *low]) {
            say("pubenc cksum failed");
            return Err(Fault::WrongKey.into());
        }
        if session_key.len() > 32 {
            say(&format!("incorrect session key length={}", session_key.len()));
            return Err(Fault::KeyTooBig.into());
        }
        if !r.rest().is_empty() {
            say("pgp_expect_packet_end: got data");
            return Err(Fault::CorruptData.into());
        }
        Ok((*cipher, session_key.to_vec()))
    }
}

/// The next packet of a key block.
fn next(r: &mut Reader) -> Result<Option<(u8, Vec<u8>)>, Error> {
    let Some((tag, length)) = r.header(false, &mut |_| {})? else { return Ok(None) };
    let body = match length {
        Length::Open => return Err(Fault::CorruptData.into()),
        length => r.body(length, &mut |_| {})?,
    };
    Ok(Some((tag, body)))
}

/// PG `pgp_set_pubkey`: the one encryption subkey of a key block.
pub(super) fn read(data: &[u8], password: Option<&[u8]>, secret: bool) -> Result<Key, Error> {
    let mut r = Reader::new(data);
    let (mut main, mut found) = (false, None);
    while let Some((tag, body)) = next(&mut r)? {
        let mut body = Reader::new(&body);
        let key = match tag {
            5 | 6 if main => return Err(Fault::MultipleKeys.into()),
            5 | 6 => {
                main = true;
                None
            }
            14 if secret => return Err(Fault::ExpectSecretKey.into()),
            14 => Some(Key::read_public(&mut body)?),
            7 if !secret => return Err(Fault::ExpectPublicKey.into()),
            7 => Some(Key::read_secret(&mut body, password)?),
            2 | 10 | 12 | 13 | 17 | 61 => None,
            _ => return Err(Fault::UnexpectedPacket.into()),
        };
        if let Some(key) = key.filter(Key::encrypts) {
            if found.is_some() {
                return Err(Fault::MultipleSubkeys.into());
            }
            found = Some(key);
        }
    }
    found.ok_or_else(|| Fault::NoUsableKey.into())
}

/// PG `pgp_get_keyid`: which key a message or key block is about.
pub(super) fn key_id(data: &[u8]) -> Result<String, Error> {
    let mut r = Reader::new(data);
    let (mut main, mut keys, mut sessions, mut symmetric, mut data_found) = (false, 0, 0, false, false);
    let mut id = [0u8; 8];
    let mut walk = || -> Result<(), Error> {
        while !data_found {
            let Some((tag, body)) = next(&mut r)? else { break };
            let mut body = Reader::new(&body);
            match tag {
                5 | 6 if main => return Err(Fault::MultipleKeys.into()),
                5 | 6 => main = true,
                7 | 14 => {
                    let key = Key::read_public(&mut body)?;
                    if key.encrypts() {
                        id = key.id;
                        keys += 1;
                    }
                }
                1 => {
                    sessions += 1;
                    if body.byte()? != 3 {
                        return Err(Fault::CorruptData.into());
                    }
                    id = body.fixed()?;
                }
                9 | 18 => data_found = true,
                3 => symmetric = true,
                2 | 10 | 12 | 13 | 17 | 61 => {}
                _ => return Err(Fault::CorruptData.into()),
            }
        }
        Ok(())
    };
    let walked = walk();
    if keys > 1 || sessions > 1 {
        return Err(Fault::MultipleKeys.into());
    }
    if keys > 0 && sessions > 0 {
        return Err(Fault::CorruptData.into());
    }
    walked?;
    Ok(if keys + sessions > 0 {
        if id == [0; 8] {
            "ANYKEY".to_string()
        } else {
            id.iter().map(|b| format!("{b:02X}")).collect()
        }
    } else if symmetric {
        "SYMKEY".to_string()
    } else {
        return Err(Fault::NoUsableKey.into());
    })
}
