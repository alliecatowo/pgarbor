//! PostgreSQL's session random number generator (xoroshiro128**, as in `pg_prng`), so that
//! `setseed` reproduces PostgreSQL's sequences. The 128-bit state holds `s0` in its low half.

use std::cell::Cell;

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut v = *state;
    v = (v ^ (v >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v = (v ^ (v >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    v ^ (v >> 31)
}

/// The generator state for a 64-bit seed.
pub fn seeded(seed: u64) -> u128 {
    let mut s = seed;
    let low = splitmix64(&mut s);
    let high = splitmix64(&mut s);
    u128::from(low) | (u128::from(high) << 64)
}

/// The state after `setseed(seed)`; `seed` is already validated to [-1, 1].
pub fn seeded_from_f64(seed: f64) -> u128 {
    seeded((((1u64 << 52) - 1) as f64 * seed) as i64 as u64)
}

pub fn next_u64(state: &Cell<u128>) -> u64 {
    let mut bits = state.get();
    if bits == 0 {
        // The all-zero state never leaves itself.
        bits = u128::from(0x5851_F42D_4C95_7F2Du64) | (u128::from(0x1405_7B7E_F767_814Fu64) << 64);
    }
    let s0 = bits as u64;
    let sx = (bits >> 64) as u64 ^ s0;
    let value = s0.wrapping_mul(5).rotate_left(7).wrapping_mul(9);
    let low = s0.rotate_left(24) ^ sx ^ (sx << 16);
    state.set(u128::from(low) | (u128::from(sx.rotate_left(37)) << 64));
    value
}

/// Uniform in [0, 1) with 52 random bits.
pub fn next_f64(state: &Cell<u128>) -> f64 {
    (next_u64(state) >> 12) as f64 / (1u64 << 52) as f64
}

/// Uniform in [0, max], by masked rejection sampling.
pub fn next_through(state: &Cell<u128>, max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let shift = max.leading_zeros();
    loop {
        let value = next_u64(state) >> shift;
        if value <= max {
            return value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setseed_sequence_matches_postgresql() {
        let state = Cell::new(seeded_from_f64(0.5));
        let smallest = (0..10).map(|_| next_f64(&state)).fold(1.0, f64::min);
        assert_eq!(smallest, 0.129_746_100_124_504_16);
    }
}
