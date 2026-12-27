//! The `bloom` index access method (`contrib/bloom/{bloom.h,blutils.c,blvalidate.c}`).
//!
//! PGArbor currently supports index AM routines through static executor dispatch; this module
//! provides the complete Bloom options validation, Park-Miller PRNG, signature encoding, and
//! matching primitives faithfully ported from PostgreSQL 18.7. The `blhandler` symbol returns
//! an explicit `0A000` until the `IndexAmRoutine` hook is wired in catalog/executor.

use pgarbor_common::{PgError, Result, SqlState};

use super::{Output, LEASE};
use crate::datum::Datum;

/// PG `BLOOM_HASH_PROC` (`bloom.h`).
pub const BLOOM_HASH_PROC: i16 = 1;
/// PG `BLOOM_OPTIONS_PROC` (`bloom.h`).
pub const BLOOM_OPTIONS_PROC: i16 = 2;
/// PG `BLOOM_NPROC` (`bloom.h`).
pub const BLOOM_NPROC: i16 = 2;

/// PG `BLOOM_EQUAL_STRATEGY` (`bloom.h`).
pub const BLOOM_EQUAL_STRATEGY: i16 = 1;
/// PG `BLOOM_NSTRATEGIES` (`bloom.h`).
pub const BLOOM_NSTRATEGIES: i16 = 1;

/// PG `BLOOM_META` / `BLOOM_DELETED` page flags (`bloom.h`).
pub const BLOOM_META: u16 = 1 << 0;
pub const BLOOM_DELETED: u16 = 1 << 1;

/// PG `BLOOM_PAGE_ID` (`bloom.h`).
pub const BLOOM_PAGE_ID: u16 = 0xFF83;
/// PG `BLOOM_MAGICK_NUMBER` (`bloom.h`).
pub const BLOOM_MAGICK_NUMBER: u32 = 0xDBAC_0DED;

/// PG `SIGNWORDBITS` (`bloom.h`: `BITS_PER_BYTE * sizeof(uint16)`).
pub const SIGN_WORD_BITS: usize = 16;

/// PG `DEFAULT_BLOOM_LENGTH` / `MAX_BLOOM_LENGTH` in bits (`bloom.h`).
pub const DEFAULT_BLOOM_LENGTH: i32 = 5 * SIGN_WORD_BITS as i32;
pub const MAX_BLOOM_LENGTH: i32 = 256 * SIGN_WORD_BITS as i32;

/// PG `DEFAULT_BLOOM_BITS` / `MAX_BLOOM_BITS` per index column (`bloom.h`).
pub const DEFAULT_BLOOM_BITS: i32 = 2;
pub const MAX_BLOOM_BITS: i32 = MAX_BLOOM_LENGTH - 1;

/// PG `INDEX_MAX_KEYS`.
pub const INDEX_MAX_KEYS: usize = 32;

/// PG `BloomOptions` (`bloom.h`).
/// `bloom_length` is stored in 16-bit signature words (not bits), matching `blutils.c`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomOptions {
    pub bloom_length: usize,
    pub bit_size: [i32; INDEX_MAX_KEYS],
}

impl Default for BloomOptions {
    fn default() -> Self {
        Self::make_default()
    }
}

impl BloomOptions {
    /// PG `makeDefaultBloomOptions` (`blutils.c`).
    pub fn make_default() -> Self {
        let bloom_length = (DEFAULT_BLOOM_LENGTH as usize + SIGN_WORD_BITS - 1) / SIGN_WORD_BITS;
        Self { bloom_length, bit_size: [DEFAULT_BLOOM_BITS; INDEX_MAX_KEYS] }
    }

    /// Signature length in bits (`bloom_length * SIGNWORDBITS`).
    pub fn bit_length(&self) -> usize {
        self.bloom_length * SIGN_WORD_BITS
    }

    /// Parse and validate Bloom reloptions (`length`, `col1`..`col32`) matching
    /// PG `_PG_init` / `bloptions` (`blutils.c`).
    pub fn parse(options: &[(&str, &str)]) -> Result<Self> {
        let mut opts = Self::make_default();
        let mut length_bits = DEFAULT_BLOOM_LENGTH;
        for &(name, raw) in options {
            let key = name.to_ascii_lowercase();
            if key == "length" {
                let val = parse_int_reloption("length", raw, 1, MAX_BLOOM_LENGTH)?;
                length_bits = val;
            } else if let Some(rest) = key.strip_prefix("col") {
                let col_idx = rest
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=INDEX_MAX_KEYS).contains(n))
                    .ok_or_else(|| {
                        PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("unrecognized parameter \"{name}\""),
                        )
                    })?;
                let val = parse_int_reloption(name, raw, 1, MAX_BLOOM_BITS)?;
                opts.bit_size[col_idx - 1] = val;
            } else {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized parameter \"{name}\""),
                ));
            }
        }
        // Convert signature length from # of bits to # of words, rounding up (`bloptions`).
        opts.bloom_length = (length_bits as usize + SIGN_WORD_BITS - 1) / SIGN_WORD_BITS;
        Ok(opts)
    }

    /// Encode options as little-endian bytes (`bloom_length` u32 followed by `bit_size` i32s).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 4 * INDEX_MAX_KEYS);
        out.extend_from_slice(&(self.bloom_length as u32).to_le_bytes());
        for bits in &self.bit_size {
            out.extend_from_slice(&bits.to_le_bytes());
        }
        out
    }

    /// Decode options produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 4 + 4 * INDEX_MAX_KEYS {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "invalid bloom options payload",
            ));
        }
        let len_bytes: [u8; 4] = bytes[0..4]
            .try_into()
            .map_err(|_| PgError::internal("bloom options header slice"))?;
        let bloom_length = u32::from_le_bytes(len_bytes) as usize;
        if bloom_length == 0 || bloom_length * SIGN_WORD_BITS > MAX_BLOOM_LENGTH as usize {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("value {bloom_length} out of bounds for option \"length\""),
            ));
        }
        let mut bit_size = [DEFAULT_BLOOM_BITS; INDEX_MAX_KEYS];
        for (i, slot) in bit_size.iter_mut().enumerate() {
            let start = 4 + i * 4;
            let chunk: [u8; 4] = bytes[start..start + 4]
                .try_into()
                .map_err(|_| PgError::internal("bloom options bit_size slice"))?;
            let val = i32::from_le_bytes(chunk);
            if !(1..=MAX_BLOOM_BITS).contains(&val) {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("value {val} out of bounds for option \"col{}\"", i + 1),
                ));
            }
            *slot = val;
        }
        Ok(Self { bloom_length, bit_size })
    }
}

fn parse_int_reloption(name: &str, raw: &str, min: i32, max: i32) -> Result<i32> {
    let val = raw.trim().parse::<i32>().map_err(|_| {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for integer option \"{name}\": {raw}"),
        )
    })?;
    if val < min || val > max {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("value {val} out of bounds for option \"{name}\""),
        )
        .with_detail(format!("Valid values are between \"{min}\" and \"{max}\".")));
    }
    Ok(val)
}

/// FreeBSD Park-Miller PRNG used by PG `blutils.c` (`myRand` / `mySrand`).
struct MyRand {
    next: i32,
}

impl MyRand {
    /// PG `mySrand` (`blutils.c`).
    fn new(seed: u32) -> Self {
        Self { next: (seed % 0x7fff_fffe) as i32 + 1 }
    }

    /// PG `myRand` (`blutils.c`).
    fn next_i32(&mut self) -> i32 {
        let hi = self.next / 127_773;
        let lo = self.next % 127_773;
        let mut x = 16_807 * lo - 2_836 * hi;
        if x < 0 {
            x += 0x7fff_ffff;
        }
        self.next = x;
        x - 1
    }
}

/// PG `SETBIT` macro (`blutils.c`).
#[inline]
pub fn set_bit(sign: &mut [u16], bit: usize) {
    if let Some(word) = sign.get_mut(bit / SIGN_WORD_BITS) {
        *word |= 1u16 << (bit % SIGN_WORD_BITS);
    }
}

/// PG `GETBIT` macro (`blutils.c`).
#[inline]
pub fn get_bit(sign: &[u16], bit: usize) -> bool {
    sign.get(bit / SIGN_WORD_BITS)
        .is_some_and(|w| ((w >> (bit % SIGN_WORD_BITS)) & 1) != 0)
}

/// PG `signValue` (`blutils.c`): set the bloom signature bits for `hash_val` in column `attno`.
pub fn sign_value(opts: &BloomOptions, sign: &mut [u16], hash_val: u32, attno: usize) {
    let total_bits = opts.bloom_length * SIGN_WORD_BITS;
    if total_bits == 0 || attno >= INDEX_MAX_KEYS {
        return;
    }
    // PG `mySrand(attno); mySrand(hashVal ^ myRand());`
    let mut rng = MyRand::new(attno as u32);
    let mixed = hash_val ^ (rng.next_i32() as u32);
    rng = MyRand::new(mixed);
    for _ in 0..opts.bit_size[attno] {
        let n_bit = (rng.next_i32() as usize) % total_bits;
        set_bit(sign, n_bit);
    }
}

/// Return true if every bit set in `query_sign` is also set in `tuple_sign`.
pub fn signature_matches(tuple_sign: &[u16], query_sign: &[u16]) -> bool {
    query_sign.iter().enumerate().all(|(i, &q)| {
        let t = tuple_sign.get(i).copied().unwrap_or(0);
        (t & q) == q
    })
}

/// PG `blhandler` / `bloptions` / `blvalidate` C symbol dispatch.
pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // Requires IndexAmRoutine hook in pgarbor-catalog/pgarbor-exec.
        "blhandler" => Err(PgError::unimplemented(
            LEASE,
            "bloom index access method handler (blhandler): requires IndexAmRoutine hook",
        )),
        "blvalidate" => Err(PgError::unimplemented(
            LEASE,
            "bloom operator class validator (blvalidate): requires IndexAmRoutine hook",
        )),
        "bloptions" => {
            let mut parsed = Vec::new();
            if let Some(arr) = args.first().and_then(Datum::as_array) {
                for item in &arr.items {
                    if let Some(s) = item.as_str() {
                        parsed.push(s.split_once('=').unwrap_or((s, "")));
                    }
                }
            }
            let opts = BloomOptions::parse(&parsed)?;
            Ok(Some(Output::Scalar(Datum::Bytea(opts.to_bytes()))))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_match_pg187() {
        let opts = BloomOptions::make_default();
        assert_eq!(opts.bloom_length, 5);
        assert_eq!(opts.bit_length(), 80);
        assert!(opts.bit_size.iter().all(|&b| b == 2));
        let roundtrip = BloomOptions::from_bytes(&opts.to_bytes()).expect("decode");
        assert_eq!(roundtrip, opts);
    }

    #[test]
    fn parse_validates_length_and_column_bounds() {
        let opts = BloomOptions::parse(&[("length", "33"), ("col1", "4"), ("col3", "1")])
            .expect("parse");
        // 33 bits rounds up to 3 uint16 words (48 bits).
        assert_eq!(opts.bloom_length, 3);
        assert_eq!(opts.bit_size[0], 4);
        assert_eq!(opts.bit_size[1], 2);
        assert_eq!(opts.bit_size[2], 1);

        assert!(BloomOptions::parse(&[("length", "0")]).is_err());
        assert!(BloomOptions::parse(&[("length", "4097")]).is_err());
        assert!(BloomOptions::parse(&[("col33", "2")]).is_err());
        assert!(BloomOptions::parse(&[("col1", "4096")]).is_err());
        assert!(BloomOptions::parse(&[("bogus", "1")]).is_err());
    }

    #[test]
    fn sign_and_match_are_deterministic_and_column_separated() {
        let opts = BloomOptions::make_default();
        let mut s_col0 = vec![0u16; opts.bloom_length];
        let mut s_col1 = vec![0u16; opts.bloom_length];
        sign_value(&opts, &mut s_col0, 12_345, 0);
        sign_value(&opts, &mut s_col1, 12_345, 1);

        assert!(signature_matches(&s_col0, &s_col0));
        let set_bits_0: usize = s_col0.iter().map(|w| w.count_ones() as usize).sum();
        assert!((1..=opts.bit_size[0] as usize).contains(&set_bits_0));
        assert_ne!(s_col0, s_col1);

        let mut combined = s_col0.clone();
        sign_value(&opts, &mut combined, 99_999, 2);
        assert!(signature_matches(&combined, &s_col0));

        let err = call("blhandler", &[]).err().expect("blhandler returns 0A000");
        assert_eq!(err.sqlstate.code(), "0A000");
    }
}
