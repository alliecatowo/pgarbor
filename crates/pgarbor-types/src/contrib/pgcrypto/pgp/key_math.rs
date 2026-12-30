//! Constant-time Montgomery arithmetic and blinded RSA/ElGamal math for OpenPGP keys.

use super::{Error, Fault, SecretBytes, SecretLimbs, MAX_BITS};
use crate::contrib::random;
use num_bigint::BigUint;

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

    fn unmont(&self, a: &[u64], out: &mut [u64], scratch: &mut [u64]) {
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
pub(super) fn power(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> Result<BigUint, Error> {
    let ctx = MontCtx::new(modulus)?;
    let k = ctx.k();
    let mut scratch = SecretLimbs(vec![0u64; k + 2]);
    let mut base_mont = SecretLimbs(vec![0u64; k]);
    let mut res_mont = SecretLimbs(vec![0u64; k]);
    let mut tmp = SecretLimbs(vec![0u64; k]);
    ctx.to_mont(base, modulus, &mut base_mont.0, &mut scratch.0);
    ctx.pow_mont(&base_mont.0, exponent, &mut res_mont.0)?;
    ctx.unmont(&res_mont.0, &mut tmp.0, &mut scratch.0);
    Ok(BigUint::new(
        tmp.0
            .iter()
            .flat_map(|&w| [w as u32, (w >> 32) as u32])
            .collect(),
    ))
}

/// Convert fixed-width little-endian limbs to big-endian bytes of exact length `len`
/// (preserving leading zero bytes, wrapped in `SecretBytes` for drop zeroization).
pub(super) fn limbs_to_be_fixed(limbs: &[u64], len: usize) -> SecretBytes {
    let mut out = vec![0u8; len];
    for (i, dst) in out.iter_mut().rev().enumerate() {
        let word = i / 8;
        let shift = (i % 8) * 8;
        *dst = limbs.get(word).map_or(0, |&w| (w >> shift) as u8);
    }
    SecretBytes(out)
}

/// Multiplicative inverse of `a` modulo `m` via unsigned extended GCD (`None` if `gcd != 1`).
pub(super) fn mod_inv(a: &BigUint, m: &BigUint) -> Option<BigUint> {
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
pub(super) fn sample_blind(modulus: &BigUint) -> Result<BigUint, Error> {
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
pub(super) fn sample_rsa_blind(n: &BigUint) -> Result<(BigUint, BigUint), Error> {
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
pub(super) fn rsa_decrypt_blinded(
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
    ctx.unmont(&m_mont.0, &mut out.0, &mut scratch.0);
    Ok(out)
}

/// ElGamal key parameters (`p`, `g`, `y`, secret `x`) for blinded decryption.
pub(super) struct ElGamalKey<'a> {
    pub(super) p: &'a BigUint,
    pub(super) g: &'a BigUint,
    pub(super) y: &'a BigUint,
    pub(super) x: &'a BigUint,
}

/// Blinded ElGamal decryption and modular inversion in Montgomery space:
/// blinds `c1` with `g^s`, computes `shared_b = (c1 * g^s)^x = shared * y^s`, blinds the
/// Fermat inversion by an independent `b`, and unblinds via `b * y^s` in Montgomery space.
pub(super) fn elgamal_decrypt_blinded(
    c1: &BigUint,
    c2: &BigUint,
    key: &ElGamalKey<'_>,
    s: &BigUint,
    b: &BigUint,
) -> Result<SecretLimbs, Error> {
    let ElGamalKey { p, g, y, x } = *key;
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
    ctx.unmont(&m_mont.0, &mut out.0, &mut scratch.0);
    Ok(out)
}
