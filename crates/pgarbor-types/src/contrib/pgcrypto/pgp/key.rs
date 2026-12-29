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

/// Precomputed Montgomery arithmetic context for an odd modulus `m >= 3`.
struct MontCtx {
    m: Vec<u64>,
    r2: Vec<u64>,
    one: Vec<u64>,
    m0_inv: u64,
}

impl MontCtx {
    fn new(modulus: &BigUint) -> Result<MontCtx, Error> {
        if modulus.bits() < 2 || modulus.bits() > MAX_BITS {
            return Err(Fault::Math.into());
        }
        let m = modulus.to_u64_digits();
        if m.is_empty() || (m[0] & 1) == 0 {
            return Err(Fault::Math.into());
        }
        let k = m.len();
        let m0_inv = mont_inv_u64(m[0]);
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
        Ok(MontCtx { m, r2, one, m0_inv })
    }

    fn k(&self) -> usize {
        self.m.len()
    }

    /// Reduce `x` (public ciphertext/generator or caller-provided mask) modulo `modulus` into `k` limbs
    /// and convert to Montgomery domain. Does not inspect secret exponent bits.
    fn to_mont(&self, x: &BigUint, modulus: &BigUint, out: &mut [u64], scratch: &mut [u64]) {
        let mut limbs = SecretLimbs(if x >= modulus {
            (x % modulus).to_u64_digits()
        } else {
            x.to_u64_digits()
        });
        limbs.0.resize(self.k(), 0);
        mont_mul(&limbs.0, &self.r2, &self.m, self.m0_inv, out, scratch);
    }

    fn mul(&self, a: &[u64], b: &[u64], out: &mut [u64], scratch: &mut [u64]) {
        mont_mul(a, b, &self.m, self.m0_inv, out, scratch);
    }

    fn from_mont(&self, a: &[u64], out: &mut [u64], scratch: &mut [u64]) {
        mont_mul(a, &self.one, &self.m, self.m0_inv, out, scratch);
    }

    /// Constant-time Montgomery ladder exponentiation in Montgomery domain.
    /// `exponent` limbs are padded to at least the modulus limb count `k`, so secret exponents
    /// `< modulus` always execute a fixed `64 * k` iterations regardless of leading zero bits.
    fn pow_mont(&self, base_mont: &[u64], exponent: &BigUint, out: &mut [u64]) -> Result<(), Error> {
        if exponent.bits() > MAX_BITS {
            return Err(Fault::Math.into());
        }
        let k = self.k();
        let mut exp = SecretLimbs(exponent.to_u64_digits());
        let exp_limbs = k.max(exp.0.len());
        exp.0.resize(exp_limbs, 0);

        let mut scratch = SecretLimbs(vec![0u64; k + 2]);
        let mut tmp = SecretLimbs(vec![0u64; k]);
        let mut r0 = SecretLimbs(vec![0u64; k]);
        let mut r1 = SecretLimbs(vec![0u64; k]);

        // r0 = Mont(1), r1 = base_mont
        mont_mul(&self.one, &self.r2, &self.m, self.m0_inv, &mut r0.0, &mut scratch.0);
        r1.0.copy_from_slice(base_mont);

        let mut prev = 0u64;
        for bit_idx in (0..(exp_limbs * 64)).rev() {
            let b = (exp.0[bit_idx / 64] >> (bit_idx % 64)) & 1;
            let swap = b ^ prev;
            prev = b;
            ct_cswap(swap, &mut r0.0, &mut r1.0);
            mont_mul(&r0.0, &r1.0, &self.m, self.m0_inv, &mut tmp.0, &mut scratch.0);
            r1.0.copy_from_slice(&tmp.0);
            mont_mul(&r0.0, &r0.0, &self.m, self.m0_inv, &mut tmp.0, &mut scratch.0);
            r0.0.copy_from_slice(&tmp.0);
        }
        ct_cswap(prev, &mut r0.0, &mut r1.0);
        out.copy_from_slice(&r0.0);
        Ok(())
    }
}

/// Constant-time Montgomery ladder modular exponentiation for odd `modulus >= 3`.
fn power(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> Result<BigUint, Error> {
    let ctx = MontCtx::new(modulus)?;
    let k = ctx.k();
    let mut scratch = SecretLimbs(vec![0u64; k + 2]);
    let mut base_mont = SecretLimbs(vec![0u64; k]);
    let mut res_mont = SecretLimbs(vec![0u64; k]);
    let mut tmp = SecretLimbs(vec![0u64; k]);
    ctx.to_mont(base, modulus, &mut base_mont.0, &mut scratch.0);
    ctx.pow_mont(&base_mont.0, exponent, &mut res_mont.0)?;
    ctx.from_mont(&res_mont.0, &mut tmp.0, &mut scratch.0);
    Ok(BigUint::new(
        tmp.0
            .iter()
            .flat_map(|&w| [w as u32, (w >> 32) as u32])
            .collect(),
    ))
}

/// Convert fixed-width little-endian limbs to big-endian bytes of exact length `len`
/// (preserving leading zero bytes, wrapped in `SecretBytes` for drop zeroization).
fn limbs_to_be_fixed(limbs: &[u64], len: usize) -> SecretBytes {
    let mut out = vec![0u8; len];
    for (i, dst) in out.iter_mut().rev().enumerate() {
        let word = i / 8;
        let shift = (i % 8) * 8;
        *dst = limbs.get(word).map_or(0, |&w| (w >> shift) as u8);
    }
    SecretBytes(out)
}

/// Multiplicative inverse of `a` modulo `m` via unsigned extended GCD (`None` if `gcd != 1`).
fn mod_inv(a: &BigUint, m: &BigUint) -> Option<BigUint> {
    let zero = BigUint::from(0u8);
    let one = BigUint::from(1u8);
    if *m <= one {
        return None;
    }
    let (mut old_r, mut r) = (a % m, m.clone());
    let (mut old_t, mut old_neg) = (one.clone(), false);
    let (mut t, mut neg) = (zero.clone(), false);
    while r != zero {
        let q = &old_r / &r;
        let next_r = &old_r - &q * &r;
        let qt = &q * &t;
        let (next_t, next_neg) = match (old_neg, neg) {
            (false, true) => (&old_t + &qt, false),
            (true, false) => (&old_t + &qt, true),
            (false, false) => {
                if old_t >= qt { (&old_t - &qt, false) } else { (&qt - &old_t, true) }
            }
            (true, true) => {
                if old_t >= qt { (&old_t - &qt, true) } else { (&qt - &old_t, false) }
            }
        };
        old_r = r;
        r = next_r;
        old_t = t;
        old_neg = neg;
        t = next_t;
        neg = next_neg;
    }
    if old_r != one {
        return None;
    }
    let reduced = old_t % m;
    if old_neg && reduced != zero {
        Some(m - reduced)
    } else {
        Some(reduced)
    }
}

/// Sample a fresh random integer uniformly reduced into `[2, modulus - 1]`.
fn sample_blind(modulus: &BigUint) -> Result<BigUint, Error> {
    let nbytes = usize::try_from(modulus.bits()).map_err(|_| Fault::Math)?.div_ceil(8);
    let two = BigUint::from(2u8);
    let mut buf = SecretBytes(vec![0u8; nbytes]);
    for _ in 0..32 {
        random(&mut buf.0)?;
        let r = BigUint::from_bytes_be(&buf.0) % modulus;
        if r >= two {
            return Ok(r);
        }
    }
    Err(Fault::Math.into())
}

/// Sample a fresh random invertible RSA blinding pair `(r, r^{-1} mod n)`.
fn sample_rsa_blind(n: &BigUint) -> Result<(BigUint, BigUint), Error> {
    for _ in 0..16 {
        let r = sample_blind(n)?;
        if let Some(r_inv) = mod_inv(&r, n) {
            return Ok((r, r_inv));
        }
    }
    Err(Fault::Math.into())
}

/// Multiplicatively blinded RSA decryption in Montgomery space:
/// `((c * r^e) mod n)^d * r^{-1} mod n`.
/// `c` is public ciphertext; `d` is padded to `n`'s limb count and all secret buffers are zeroized.
fn rsa_decrypt_blinded(
    c: &BigUint,
    n: &BigUint,
    e: &BigUint,
    d: &BigUint,
    r: &BigUint,
    r_inv: &BigUint,
) -> Result<SecretLimbs, Error> {
    let ctx = MontCtx::new(n)?;
    let k = ctx.k();
    let mut scratch = SecretLimbs(vec![0u64; k + 2]);
    let mut c_mont = SecretLimbs(vec![0u64; k]);
    let mut r_mont = SecretLimbs(vec![0u64; k]);
    let mut r_inv_mont = SecretLimbs(vec![0u64; k]);
    let mut r_e_mont = SecretLimbs(vec![0u64; k]);
    let mut c_blind_mont = SecretLimbs(vec![0u64; k]);
    let mut m_blind_mont = SecretLimbs(vec![0u64; k]);
    let mut m_mont = SecretLimbs(vec![0u64; k]);
    let mut out = SecretLimbs(vec![0u64; k]);

    ctx.to_mont(c, n, &mut c_mont.0, &mut scratch.0);
    ctx.to_mont(r, n, &mut r_mont.0, &mut scratch.0);
    ctx.to_mont(r_inv, n, &mut r_inv_mont.0, &mut scratch.0);
    ctx.pow_mont(&r_mont.0, e, &mut r_e_mont.0)?;
    ctx.mul(&c_mont.0, &r_e_mont.0, &mut c_blind_mont.0, &mut scratch.0);
    ctx.pow_mont(&c_blind_mont.0, d, &mut m_blind_mont.0)?;
    ctx.mul(&m_blind_mont.0, &r_inv_mont.0, &mut m_mont.0, &mut scratch.0);
    ctx.from_mont(&m_mont.0, &mut out.0, &mut scratch.0);
    Ok(out)
}

/// Blinded ElGamal decryption and modular inversion in Montgomery space:
/// blinds `c1` with `g^s`, computes `shared_b = (c1 * g^s)^x = shared * y^s`, blinds the
/// Fermat inversion by an independent `b`, and unblinds via `b * y^s` in Montgomery space.
#[allow(clippy::too_many_arguments)]
fn elgamal_decrypt_blinded(
    c1: &BigUint,
    c2: &BigUint,
    p: &BigUint,
    g: &BigUint,
    y: &BigUint,
    x: &BigUint,
    s: &BigUint,
    b: &BigUint,
) -> Result<SecretLimbs, Error> {
    let two = BigUint::from(2u8);
    if *p < two {
        return Err(Fault::Math.into());
    }
    let ctx = MontCtx::new(p)?;
    let k = ctx.k();
    let mut scratch = SecretLimbs(vec![0u64; k + 2]);
    let mut c1_mont = SecretLimbs(vec![0u64; k]);
    let mut c2_mont = SecretLimbs(vec![0u64; k]);
    let mut g_mont = SecretLimbs(vec![0u64; k]);
    let mut y_mont = SecretLimbs(vec![0u64; k]);
    let mut b_mont = SecretLimbs(vec![0u64; k]);
    let mut g_s_mont = SecretLimbs(vec![0u64; k]);
    let mut y_s_mont = SecretLimbs(vec![0u64; k]);
    let mut c1_blind_mont = SecretLimbs(vec![0u64; k]);
    let mut shared_blind_mont = SecretLimbs(vec![0u64; k]);
    let mut shared_bb_mont = SecretLimbs(vec![0u64; k]);
    let mut inv_bb_mont = SecretLimbs(vec![0u64; k]);
    let mut inv_b_mont = SecretLimbs(vec![0u64; k]);
    let mut inv_mont = SecretLimbs(vec![0u64; k]);
    let mut m_mont = SecretLimbs(vec![0u64; k]);
    let mut out = SecretLimbs(vec![0u64; k]);

    ctx.to_mont(c1, p, &mut c1_mont.0, &mut scratch.0);
    ctx.to_mont(c2, p, &mut c2_mont.0, &mut scratch.0);
    ctx.to_mont(g, p, &mut g_mont.0, &mut scratch.0);
    ctx.to_mont(y, p, &mut y_mont.0, &mut scratch.0);
    ctx.to_mont(b, p, &mut b_mont.0, &mut scratch.0);
    ctx.pow_mont(&g_mont.0, s, &mut g_s_mont.0)?;
    ctx.pow_mont(&y_mont.0, s, &mut y_s_mont.0)?;
    if g_s_mont.0.iter().all(|&w| w == 0) || y_s_mont.0.iter().all(|&w| w == 0) {
        return Err(Fault::Math.into());
    }
    ctx.mul(&c1_mont.0, &g_s_mont.0, &mut c1_blind_mont.0, &mut scratch.0);
    ctx.pow_mont(&c1_blind_mont.0, x, &mut shared_blind_mont.0)?;
    ctx.mul(&shared_blind_mont.0, &b_mont.0, &mut shared_bb_mont.0, &mut scratch.0);
    let p_minus_2 = p - &two;
    ctx.pow_mont(&shared_bb_mont.0, &p_minus_2, &mut inv_bb_mont.0)?;
    ctx.mul(&inv_bb_mont.0, &b_mont.0, &mut inv_b_mont.0, &mut scratch.0);
    ctx.mul(&inv_b_mont.0, &y_s_mont.0, &mut inv_mont.0, &mut scratch.0);
    ctx.mul(&c2_mont.0, &inv_mont.0, &mut m_mont.0, &mut scratch.0);
    ctx.from_mont(&m_mont.0, &mut out.0, &mut scratch.0);
    Ok(out)
}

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
        key.secret = (0..count).map(|_| Mpi::read(&mut r)).collect::<Result<Vec<_>, _>>()?;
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
                let plain = elgamal_decrypt_blinded(&c1, &c2, &p, &g, &y, &x, &s, &b)?;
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

    fn hex_big(s: &str) -> BigUint {
        BigUint::parse_bytes(s.as_bytes(), 16).unwrap_or_else(|| panic!("bad hex test vector"))
    }

    /// Build a deterministic 384-bit RSA keypair from two fixed verified primes for unit tests.
    fn test_rsa_key() -> Key {
        let p = hex_big("ffffffffffffffffffffffffffffff61");
        let q = hex_big("fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f");
        let n = &p * &q;
        let e = BigUint::from(65537u32);
        let one = BigUint::from(1u8);
        let phi = (&p - &one) * (&q - &one);
        let d = mod_inv(&e, &phi).unwrap_or_else(|| panic!("test e invertible"));
        Key {
            algorithm: RSA,
            id: [1, 2, 3, 4, 5, 6, 7, 8],
            public: vec![Mpi::of(&n).ok().unwrap(), Mpi::of(&e).ok().unwrap()],
            secret: vec![Mpi::of(&d).ok().unwrap(), Mpi::of(&p).ok().unwrap(), Mpi::of(&q).ok().unwrap(), Mpi::of(&one).ok().unwrap()],
        }
    }

    /// RFC 2409 Oakley Group 2 (1024-bit safe prime), generator `g = 2`.
    fn test_elgamal_key() -> Key {
        let p = hex_big(
            "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
             29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
             EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
             E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED\
             EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381\
             FFFFFFFFFFFFFFFF",
        );
        let g = BigUint::from(2u8);
        let x = hex_big("00123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde");
        let y = g.modpow(&x, &p);
        Key {
            algorithm: ELGAMAL,
            id: [9, 8, 7, 6, 5, 4, 3, 2],
            public: vec![Mpi::of(&p).ok().unwrap(), Mpi::of(&g).ok().unwrap(), Mpi::of(&y).ok().unwrap()],
            secret: vec![Mpi::of(&x).ok().unwrap()],
        }
    }

    #[test]
    fn ct_power_matches_biguint_modpow() {
        let cases: &[(&str, &str, &str)] = &[
            ("123456789", "0", "1000000007"),
            ("123456789", "1", "1000000007"),
            ("123456789", "2", "1000000007"),
            ("123456789", "65537", "1000000007"),
            ("2", "1000000005", "1000000007"),
            ("987654321098765432109876543210987654321", "1234567890123456789012345678901", "170141183460469231731687303715884105727"),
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
        assert!(power(&BigUint::from(3u32), &BigUint::from(5u32), &BigUint::from(10u32)).is_err());
    }

    #[test]
    fn rsa_and_elgamal_roundtrip_and_deterministic_blinding() {
        let rsa = test_rsa_key();
        let sk = b"0123456789abcdef";
        let body = rsa.wrap(7, sk).ok().unwrap();
        let mut logs = Vec::new();
        let (cipher, got_sk) = rsa.unwrap(&body, &mut |m| logs.push(m.to_string())).ok().unwrap();
        assert_eq!(cipher, 7);
        assert_eq!(got_sk, sk);
        assert!(logs.is_empty());

        // Deterministic blinding helper check with explicit invertible r.
        let n = rsa.public[0].number();
        let e = rsa.public[1].number();
        let d = rsa.secret[0].number();
        let r = BigUint::from(123456789u64);
        let r_inv = mod_inv(&r, &n).unwrap();
        let msg = BigUint::from(0x0002_dead_beef_cafe_babe_u128);
        let c = msg.modpow(&e, &n);
        let blinded = rsa_decrypt_blinded(&c, &n, &e, &d, &r, &r_inv).ok().unwrap();
        let recovered = BigUint::new(blinded.0.iter().flat_map(|&w| [w as u32, (w >> 32) as u32]).collect());
        assert_eq!(recovered, msg);

        // Full ElGamal wrap/unwrap roundtrip (1024-bit safe prime, blinded decryption + inversion).
        let eg = test_elgamal_key();
        let eg_sk = b"fedcba98765432100123456789abcdef";
        let eg_body = eg.wrap(9, eg_sk).ok().unwrap();
        let (eg_cipher, got_eg_sk) = eg.unwrap(&eg_body, &mut |m| logs.push(m.to_string())).ok().unwrap();
        assert_eq!(eg_cipher, 9);
        assert_eq!(got_eg_sk, eg_sk);
        assert!(logs.is_empty());

        // Deterministic ElGamal blinding helper check (with short secret exponent padded to p limbs).
        let p = eg.public[0].number();
        let g = eg.public[1].number();
        let y = eg.public[2].number();
        let x = eg.secret[0].number();
        let k = BigUint::from(4242424242u64);
        let c1 = g.modpow(&k, &p);
        let c2 = (&msg * y.modpow(&k, &p)) % &p;
        let s = BigUint::from(7777777u64);
        let b = BigUint::from(9999991u64);
        let eg_blinded = elgamal_decrypt_blinded(&c1, &c2, &p, &g, &y, &x, &s, &b).ok().unwrap();
        let eg_recovered = BigUint::new(eg_blinded.0.iter().flat_map(|&w| [w as u32, (w >> 32) as u32]).collect());
        assert_eq!(eg_recovered, msg);
    }

    #[test]
    fn pkcs1_v15_tampering_returns_unified_error() {
        let rsa = test_rsa_key();
        let n = rsa.public[0].number();
        let e = rsa.public[1].number();
        let mod_bytes = rsa.public[0].data.len();

        let make_body = |em: &[u8]| -> Vec<u8> {
            let m = BigUint::from_bytes_be(em);
            let c = m.modpow(&e, &n);
            let mut body = vec![3];
            body.extend_from_slice(&rsa.id);
            body.push(RSA);
            body.extend(Mpi::of(&c).ok().unwrap().written());
            body
        };

        // Valid baseline frame of exact modulus length.
        let sk = [0x42u8; 16];
        let sum = sk.iter().fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
        let pad_len = mod_bytes - 2 - 1 - 1 - sk.len() - 2;
        let mut valid_em = vec![0u8; mod_bytes];
        valid_em[0] = 0x00;
        valid_em[1] = 0x02;
        for b in &mut valid_em[2..2 + pad_len] {
            *b = 0x55;
        }
        valid_em[2 + pad_len] = 0x00;
        valid_em[3 + pad_len] = 7;
        valid_em[4 + pad_len..4 + pad_len + sk.len()].copy_from_slice(&sk);
        valid_em[mod_bytes - 2..].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(rsa.unwrap(&make_body(&valid_em), &mut |_| {}).ok().unwrap(), (7, sk.to_vec()));

        // Craft distinct failure modes: bad leading byte, bad block type, zero in first 8 pad bytes,
        // short padding (< 8), missing separator, oversize session key (> 32), bad checksum,
        // and trailing packet byte. All must produce the exact same error and debug log.
        let mut bad_first = valid_em.clone();
        bad_first[0] = 0x01;
        let mut bad_bt = valid_em.clone();
        bad_bt[1] = 0x01;
        let mut zero_in_pad = valid_em.clone();
        zero_in_pad[5] = 0x00;
        let mut no_sep = valid_em.clone();
        no_sep[2 + pad_len] = 0x77;
        let mut bad_cksum = valid_em.clone();
        bad_cksum[mod_bytes - 1] ^= 0x01;
        let mut bad_cipher_len = vec![0x55u8; mod_bytes];
        bad_cipher_len[0] = 0x00;
        bad_cipher_len[1] = 0x02;
        bad_cipher_len[10] = 0x00; // session key len = mod_bytes - 14 > 32
        let mut short_pad = vec![0x55u8; mod_bytes];
        short_pad[0] = 0x00;
        short_pad[1] = 0x02;
        short_pad[9] = 0x00; // only 7 pad bytes
        let mut trailing_pkt = make_body(&valid_em);
        trailing_pkt.push(0xAA);

        let cases = vec![
            make_body(&bad_first),
            make_body(&bad_bt),
            make_body(&zero_in_pad),
            make_body(&no_sep),
            make_body(&bad_cksum),
            make_body(&bad_cipher_len),
            make_body(&short_pad),
            trailing_pkt,
        ];
        let expected_msg = Error::from(Fault::WrongKey).0.message.clone();
        for (idx, body) in cases.iter().enumerate() {
            let mut logs = Vec::new();
            let err = match rsa.unwrap(body, &mut |m| logs.push(m.to_string())) {
                Ok(_) => panic!("tampered case {idx} unexpectedly succeeded"),
                Err(e) => e,
            };
            assert_eq!(err.0.message, expected_msg, "case {idx} leaked distinct error message");
            assert_eq!(logs, vec!["pubenc decryption failed".to_string()], "case {idx} leaked debug message");
        }
    }

    #[test]
    fn zeroize_helpers_clear_secret_buffers() {
        let mut bytes = [0xAAu8; 32];
        zeroize_u8(&mut bytes);
        for b in &bytes {
            assert_eq!(unsafe { std::ptr::read_volatile(b) }, 0);
        }
        let mut limbs = [0xDEAD_BEEF_CAFE_BABEu64; 8];
        zeroize_u64(&mut limbs);
        for w in &limbs {
            assert_eq!(unsafe { std::ptr::read_volatile(w) }, 0);
        }
    }
}
