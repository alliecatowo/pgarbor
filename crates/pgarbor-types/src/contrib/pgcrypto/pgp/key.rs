//! Public and secret keys (`pgp-pubkey.c`, `pgp-mpi.c`, `pgp-mpi-openssl.c`, `pgp-pubenc.c`,
//! `pgp-pubdec.c`, `pgp-info.c`).
//!
//! Modular exponentiation uses a constant-time Montgomery ladder (CIOS multiplication with
//! branchless conditional swap and subtraction over fixed-width limb arrays).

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

/// `-m0^{-1} mod 2^64` for odd `m0`, via Hensel lifting (Newton's method).
fn mont_inv_u64(m0: u64) -> u64 {
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// Branchless conditional swap: swaps `a` and `b` iff `cond == 1` (`cond` must be `0` or `1`).
#[inline]
fn ct_cswap(cond: u64, a: &mut [u64], b: &mut [u64]) {
    let mask = 0u64.wrapping_sub(cond);
    for (x, y) in a.iter_mut().zip(b.iter_mut()) {
        let diff = (*x ^ *y) & mask;
        *x ^= diff;
        *y ^= diff;
    }
}

/// Branchless conditional subtraction: if `(carry, a) >= m`, replace `a` with `(carry, a) - m`.
#[inline]
fn ct_sub_if_ge(a: &mut [u64], carry: u64, m: &[u64], tmp: &mut [u64]) {
    let mut borrow = 0u64;
    for ((dst, &ai), &mi) in tmp.iter_mut().zip(a.iter()).zip(m.iter()) {
        let d = (ai as u128).wrapping_sub(mi as u128).wrapping_sub(borrow as u128);
        *dst = d as u64;
        borrow = (d >> 127) as u64;
    }
    // Keep original `a` when `carry < borrow`, i.e., `carry == 0 && borrow == 1`.
    let keep = borrow & (carry ^ 1);
    let mask = 0u64.wrapping_sub(keep);
    for (ai, &ti) in a.iter_mut().zip(tmp.iter()) {
        *ai = (*ai & mask) | (ti & !mask);
    }
}

/// Multiply-add with carry: returns `(lo, hi)` such that `lo + hi * 2^64 = acc + a * b + carry`.
#[inline]
fn mac(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    let wide = (acc as u128) + (a as u128) * (b as u128) + (carry as u128);
    (wide as u64, (wide >> 64) as u64)
}

/// Constant-time CIOS Montgomery multiplication: `out = a * b * R^{-1} mod m`
/// where `R = 2^{64 * m.len()}` and `0 <= a, b < m`.
fn mont_mul(a: &[u64], b: &[u64], m: &[u64], m0_inv: u64, out: &mut [u64], t: &mut [u64]) {
    let k = m.len();
    t[..k + 2].fill(0);
    for &bi in b.iter().take(k) {
        let mut carry = 0u64;
        for j in 0..k {
            let (lo, hi) = mac(t[j], a[j], bi, carry);
            t[j] = lo;
            carry = hi;
        }
        let (s, c) = t[k].overflowing_add(carry);
        t[k] = s;
        t[k + 1] = t[k + 1].wrapping_add(c as u64);

        let u = t[0].wrapping_mul(m0_inv);
        let (_, mut carry) = mac(t[0], u, m[0], 0);
        for j in 1..k {
            let (lo, hi) = mac(t[j], u, m[j], carry);
            t[j - 1] = lo;
            carry = hi;
        }
        let (s, c) = t[k].overflowing_add(carry);
        t[k - 1] = s;
        t[k] = t[k + 1].wrapping_add(c as u64);
        t[k + 1] = 0;
    }
    let carry = t[k];
    out.copy_from_slice(&t[..k]);
    ct_sub_if_ge(out, carry, m, &mut t[..k]);
}

/// Constant-time Montgomery ladder modular exponentiation for odd `modulus >= 3`.
fn power(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> Result<BigUint, Error> {
    if modulus.bits() < 2 || modulus.bits() > MAX_BITS || exponent.bits() > MAX_BITS {
        return Err(Fault::Math.into());
    }
    let mut m = modulus.to_u64_digits();
    if m.is_empty() || (m[0] & 1) == 0 {
        return Err(Fault::Math.into());
    }
    let k = m.len();
    let m0_inv = mont_inv_u64(m[0]);

    // Fixed-width little-endian limb arrays.
    let mut base_mod = (base % modulus).to_u64_digits();
    base_mod.resize(k, 0);
    let mut exp = exponent.to_u64_digits();
    let exp_limbs = k.max(exp.len());
    exp.resize(exp_limbs, 0);
    m.resize(k, 0);

    // Compute R^2 mod m via 2 * 64 * k branchless doublings (depends only on public modulus size).
    let mut r2 = vec![0u64; k];
    r2[0] = 1;
    let mut sub_tmp = vec![0u64; k];
    for _ in 0..(2 * k * 64) {
        let mut carry = 0u64;
        for w in &mut r2 {
            let next = *w >> 63;
            *w = (*w << 1) | carry;
            carry = next;
        }
        ct_sub_if_ge(&mut r2, carry, &m, &mut sub_tmp);
    }

    let mut one = vec![0u64; k];
    one[0] = 1;
    let mut scratch = vec![0u64; k + 2];
    let mut tmp = vec![0u64; k];

    // r0 = Mont(1), r1 = Mont(base mod m)
    let mut r0 = vec![0u64; k];
    let mut r1 = vec![0u64; k];
    mont_mul(&one, &r2, &m, m0_inv, &mut r0, &mut scratch);
    mont_mul(&base_mod, &r2, &m, m0_inv, &mut r1, &mut scratch);

    let mut prev = 0u64;
    for bit_idx in (0..(exp_limbs * 64)).rev() {
        let b = (exp[bit_idx / 64] >> (bit_idx % 64)) & 1;
        let swap = b ^ prev;
        prev = b;
        ct_cswap(swap, &mut r0, &mut r1);
        mont_mul(&r0, &r1, &m, m0_inv, &mut tmp, &mut scratch);
        r1.copy_from_slice(&tmp);
        mont_mul(&r0, &r0, &m, m0_inv, &mut tmp, &mut scratch);
        r0.copy_from_slice(&tmp);
    }
    ct_cswap(prev, &mut r0, &mut r1);

    // Convert back from Montgomery domain.
    mont_mul(&r0, &one, &m, m0_inv, &mut tmp, &mut scratch);
    Ok(BigUint::new(
        tmp.iter()
            .flat_map(|&w| [w as u32, (w >> 32) as u32])
            .collect(),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_power_matches_biguint_modpow() {
        let cases: &[(&str, &str, &str)] = &[
            ("123456789", "0", "1000000007"),
            ("123456789", "1", "1000000007"),
            ("123456789", "2", "1000000007"),
            ("123456789", "65537", "1000000007"),
            ("2", "1000000005", "1000000007"),
            ("987654321098765432109876543210987654321", "1234567890123456789012345678901", "170141183460469231731687303715884105727"),
            // Large multi-limb odd modulus (512-bit-ish)
            ("0xabcdef0123456789fedcba98765432100123456789abcdef", "0x10001", "0xffffffffffffffffffffffffffffff61"),
            ("0x123456789abcdef0123456789abcdef0", "0x5555555555555555aaaaaaaa55555555", "0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f"),
        ];
        for &(b, e, m) in cases {
            let parse = |s: &str| {
                if let Some(h) = s.strip_prefix("0x") {
                    BigUint::parse_bytes(h.as_bytes(), 16).unwrap()
                } else {
                    BigUint::parse_bytes(s.as_bytes(), 10).unwrap()
                }
            };
            let (base, exp, modulus) = (parse(b), parse(e), parse(m));
            let got = match power(&base, &exp, &modulus) {
                Ok(v) => v,
                Err(_) => panic!("power failed for base={b} exp={e} mod={m}"),
            };
            let want = base.modpow(&exp, &modulus);
            assert_eq!(got, want, "base={b} exp={e} mod={m}");
        }
        // Even modulus rejected.
        assert!(power(&BigUint::from(3u32), &BigUint::from(5u32), &BigUint::from(10u32)).is_err());
    }
}
