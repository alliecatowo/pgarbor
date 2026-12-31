//! Public and secret keys (`pgp-pubkey.c`, `pgp-mpi.c`, `pgp-mpi-openssl.c`, `pgp-pubenc.c`,
//! `pgp-pubdec.c`, `pgp-info.c`).
//!
//! Modular exponentiation uses a constant-time Montgomery ladder (CIOS multiplication with
//! branchless conditional swap and subtraction over fixed-width limb arrays). RSA and ElGamal
//! decryption use multiplicative blinding, PKCS#1 v1.5 unpadding is branchless over the full
//! modulus-length buffer with a single unified error, and secret buffers are zeroized on drop.

use super::algo::{block_size, Cfb, S2k};
use super::packet::{Length, Reader};
use super::{Error, Fault};
use crate::contrib::random;
use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use std::sync::atomic::{compiler_fence, Ordering};

const RSA: u8 = 1;
const RSA_ENCRYPT: u8 = 2;
const RSA_SIGN: u8 = 3;
const ELGAMAL: u8 = 16;
const DSA: u8 = 17;

/// OpenSSL's limit on the size of a modulus.
const MAX_BITS: u64 = 16384;

/// Overwrite secret bytes using volatile writes so clearing cannot be optimized away.
#[inline(never)]
fn zeroize_u8(buf: &mut [u8]) {
    for b in buf {
        // SAFETY: `b` is a valid, uniquely borrowed writable reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Overwrite secret `u64` limbs using volatile writes so clearing cannot be optimized away.
#[inline(never)]
fn zeroize_u64(buf: &mut [u64]) {
    for w in buf {
        // SAFETY: `w` is a valid, uniquely borrowed writable reference.
        unsafe { std::ptr::write_volatile(w, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// RAII wrapper that wipes a secret byte buffer on drop (including early error returns).
struct SecretBytes(Vec<u8>);

impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize_u8(&mut self.0);
    }
}

/// RAII wrapper that wipes a secret limb buffer on drop (including early error returns).
struct SecretLimbs(Vec<u64>);

impl Drop for SecretLimbs {
    fn drop(&mut self) {
        zeroize_u64(&mut self.0);
    }
}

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

#[path = "key_math.rs"]
mod key_math;
use key_math::{
    elgamal_decrypt_blinded, limbs_to_be_fixed, power, rsa_decrypt_blinded, sample_blind,
    sample_rsa_blind, ElGamalKey,
};
#[cfg(test)]
use key_math::mod_inv;

/// Branchless mask: returns `u32::MAX` if `a == b`, else `0`.
#[inline]
fn ct_eq_u32(a: u32, b: u32) -> u32 {
    let diff = a ^ b;
    let nonzero = ((diff | diff.wrapping_neg()) >> 31) & 1;
    (nonzero ^ 1).wrapping_neg()
}

/// Branchless mask: returns `u32::MAX` if `a >= b`, else `0` (for values `< 2^31`).
#[inline]
fn ct_ge_u32(a: u32, b: u32) -> u32 {
    let lt = (a.wrapping_sub(b) >> 31) & 1;
    (lt ^ 1).wrapping_neg()
}

/// Branchless mask: returns `u32::MAX` if `a <= b`, else `0` (for values `< 2^31`).
#[inline]
fn ct_le_u32(a: u32, b: u32) -> u32 {
    ct_ge_u32(b, a)
}

/// Branchless mask: returns `u32::MAX` if `b != 0`, else `0`.
#[inline]
fn ct_nz_u8_mask(b: u8) -> u32 {
    let nonzero = ((b | b.wrapping_neg()) >> 7) & 1;
    u32::from(nonzero).wrapping_neg()
}

/// Constant-time PKCS#1 v1.5 unpadding and OpenPGP session-key verification over the full
/// modulus-length buffer `em` (`0x00 || 0x02 || PS (>=8 non-zero) || 0x00 || algo || key || cksum`).
/// Returns `None` on any failure without differentiating which check failed (prevents
/// Bleichenbacher padding/checksum/length oracles).
fn ct_unpad_pkcs1_v15(em: &[u8], packet_end_ok: bool) -> Option<(u8, Vec<u8>)> {
    // Public modulus length check only: minimum valid frame is 0x00 0x02 + 8 pad + 0x00 + algo + 2 cksum.
    if em.len() < 14 || em.len() > (MAX_BITS as usize / 8) {
        return None;
    }
    let len = em.len() as u32;
    let head_ok = ct_eq_u32(u32::from(em[0]), 0x00) & ct_eq_u32(u32::from(em[1]), 0x02);

    // Explicitly check the first 8 padding bytes are non-zero and locate the first 0x00 separator
    // across the entire buffer without early exit.
    let mut pad_nz = u32::MAX;
    for &b in &em[2..10] {
        pad_nz &= ct_nz_u8_mask(b);
    }
    let mut found = 0u32;
    let mut sep = 0u32;
    for (i, &b) in em.iter().enumerate().skip(2) {
        let is_zero = ct_eq_u32(u32::from(b), 0);
        let first_zero = is_zero & !found;
        sep = (sep & !first_zero) | ((i as u32) & first_zero);
        found |= is_zero;
    }

    let sep_ok = ct_ge_u32(sep, 10);
    let msg_start = sep.wrapping_add(1);
    let msg_start_ok = ct_le_u32(msg_start, len);
    let msg_len = len.wrapping_sub(msg_start);
    let msg_len_ok = msg_start_ok & ct_ge_u32(msg_len, 3);
    let session_len = msg_len.wrapping_sub(3);
    let sess_len_ok = ct_le_u32(session_len, 32);

    let hi_idx = len.wrapping_sub(2);
    let lo_idx = len.wrapping_sub(1);
    let key_start = msg_start.wrapping_add(1);
    let mut cipher = 0u8;
    let mut cksum_hi = 0u8;
    let mut cksum_lo = 0u8;
    let mut cksum = 0u16;
    let mut out_key = SecretBytes(vec![0u8; 32]);

    for (i, &b) in em.iter().enumerate() {
        let idx = i as u32;
        cipher |= b & (ct_eq_u32(idx, msg_start) as u8);
        cksum_hi |= b & (ct_eq_u32(idx, hi_idx) as u8);
        cksum_lo |= b & (ct_eq_u32(idx, lo_idx) as u8);
        let in_key = ct_ge_u32(idx, key_start) & ct_le_u32(idx, hi_idx.wrapping_sub(1));
        cksum = cksum.wrapping_add((b as u16) & (in_key as u16));
        let k_idx = idx.wrapping_sub(key_start);
        for (j, slot) in out_key.0.iter_mut().enumerate() {
            let hit = in_key & ct_eq_u32(k_idx, j as u32);
            *slot |= b & (hit as u8);
        }
    }

    let expected_cksum = u16::from_be_bytes([cksum_hi, cksum_lo]);
    let cksum_ok = ct_eq_u32(u32::from(cksum), u32::from(expected_cksum));
    let end_ok = ct_eq_u32(u32::from(!packet_end_ok), 0);
    let good = head_ok & found & sep_ok & pad_nz & msg_len_ok & sess_len_ok & cksum_ok & end_ok;

    if good == u32::MAX {
        Some((cipher, out_key.0[..session_len as usize].to_vec()))
    } else {
        zeroize_u8(std::slice::from_mut(&mut cipher));
        None
    }
}

/// A subkey that can encrypt.
pub(super) struct Key {
    algorithm: u8,
    id: [u8; 8],
    public: Vec<Mpi>,
    /// d, p, q and u of an RSA key, x of an ElGamal one.
    secret: Vec<Mpi>,
}

impl Drop for Key {
    fn drop(&mut self) {
        for m in &mut self.secret {
            zeroize_u8(&mut m.data);
        }
    }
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
        let public = std::iter::repeat_with(|| Mpi::read(r)).take(count).collect::<Result<Vec<_>, _>>()?;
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
        let plain = SecretBytes(match hide {
            254 | 255 => {
                let password = password.ok_or(Fault::NeedPassword)?;
                let cipher = r.byte()?;
                let s2k = S2k::read(r)?;
                let mut derived = SecretBytes(s2k.key(cipher, password)?);
                let size = block_size(cipher);
                if size == 0 {
                    return Err(Fault::UnsupportedCipher.into());
                }
                let iv = r.take_exact(size)?;
                let out = Cfb::new(cipher, &derived.0)?.run(r.rest(), iv, true, false, false)?;
                zeroize_u8(&mut derived.0);
                out
            }
            0 => r.rest().to_vec(),
            _ => return Err(Fault::CorruptKeyPacket.into()),
        });
        let mut r = Reader::new(&plain.0);
        let count = match key.algorithm {
            RSA | RSA_ENCRYPT | RSA_SIGN => 4,
            _ => 1,
        };
        key.secret = std::iter::repeat_with(|| Mpi::read(&mut r)).take(count).collect::<Result<Vec<_>, _>>()?;
        let written = SecretBytes(key.secret.iter().flat_map(Mpi::written).collect());
        let good = if hide == 254 {
            r.fixed::<20>()?.as_slice() == Sha1::digest(&written.0).as_slice()
        } else {
            let sum = written.0.iter().fold(0u16, |n, &b| n.wrapping_add(u16::from(b)));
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
        let message = SecretBytes([&[cipher][..], session_key, &sum.to_be_bytes()].concat());
        let (Some(first), Some(second)) = (self.public.first(), self.public.get(1)) else {
            return Err(Fault::Math.into());
        };
        // PKCS #1 v1.5 padding up to a byte less than the modulus.
        let modulus = first;
        let full = modulus.data.len().saturating_sub(1);
        let Some(padding) = full.checked_sub(message.0.len() + 2).filter(|&n| n >= 8) else {
            return Err(pgarbor_common::PgError::new(pgarbor_common::SqlState(*b"39000"), "pgcrypto bug").into());
        };
        let mut padded = SecretBytes(vec![0; full]);
        padded.0[0] = 2;
        random(&mut padded.0[1..=padding])?;
        for b in &mut padded.0[1..=padding] {
            while *b == 0 {
                random(std::slice::from_mut(b))?;
            }
        }
        padded.0[padding + 2..].copy_from_slice(&message.0);
        let m = BigUint::from_bytes_be(&padded.0);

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
            let mut k_buf = SecretBytes(vec![0; size.div_ceil(8)]);
            random(&mut k_buf.0)?;
            let mut k = BigUint::from_bytes_be(&k_buf.0) >> (k_buf.0.len() * 8 - size);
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
        let (mod_bytes, plain_limbs) = match r.byte()? {
            ELGAMAL => {
                if self.algorithm != ELGAMAL {
                    return Err(Fault::WrongKey.into());
                }
                let c1 = Mpi::read(&mut r)?.number();
                let c2 = Mpi::read(&mut r)?.number();
                let p_mpi = self.public.first().ok_or(Fault::Math)?;
                let g_mpi = self.public.get(1).ok_or(Fault::Math)?;
                let y_mpi = self.public.get(2).ok_or(Fault::Math)?;
                let p = p_mpi.number();
                let g = g_mpi.number();
                let y = y_mpi.number();
                let x = self.secret.first().ok_or(Fault::Math)?.number();
                let s = sample_blind(&p)?;
                let b = sample_blind(&p)?;
                let plain = elgamal_decrypt_blinded(
                    &c1,
                    &c2,
                    &ElGamalKey { p: &p, g: &g, y: &y, x: &x },
                    &s,
                    &b,
                )?;
                (p_mpi.data.len(), plain)
            }
            RSA | RSA_ENCRYPT => {
                if !matches!(self.algorithm, RSA | RSA_ENCRYPT) {
                    return Err(Fault::WrongKey.into());
                }
                let c = Mpi::read(&mut r)?.number();
                let n_mpi = self.public.first().ok_or(Fault::Math)?;
                let e_mpi = self.public.get(1).ok_or(Fault::Math)?;
                let n = n_mpi.number();
                let e = e_mpi.number();
                let d = self.secret.first().ok_or(Fault::Math)?.number();
                let (blind_r, blind_r_inv) = sample_rsa_blind(&n)?;
                let plain = rsa_decrypt_blinded(&c, &n, &e, &d, &blind_r, &blind_r_inv)?;
                (n_mpi.data.len(), plain)
            }
            other => {
                say(&format!("unknown public algo: {other}"));
                return Err(Fault::UnknownPublicAlgorithm.into());
            }
        };
        let em = limbs_to_be_fixed(&plain_limbs.0, mod_bytes);
        let packet_end_ok = r.rest().is_empty();
        let Some((cipher, session_key)) = ct_unpad_pkcs1_v15(&em.0, packet_end_ok) else {
            say("pubenc decryption failed");
            return Err(Fault::WrongKey.into());
        };
        Ok((cipher, session_key))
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
            let mut hex = String::with_capacity(id.len() * 2);
            for b in id {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02X}"));
            }
            hex
        }
    } else if symmetric {
        "SYMKEY".to_string()
    } else {
        return Err(Fault::NoUsableKey.into());
    })
}

#[cfg(test)]
#[path = "key_tests.rs"]
mod tests;
