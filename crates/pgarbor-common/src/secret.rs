//! Volatile secret-scrubbing helpers shared across workspace crates.

use std::sync::atomic::{Ordering, compiler_fence};

/// Overwrite every element of `buf` with `zero` using volatile writes followed by a `SeqCst`
/// compiler fence so dead-store elimination cannot elide scrubbing.
#[inline(never)]
pub fn zeroize_slice<T: Copy>(buf: &mut [T], zero: T) {
    for slot in buf {
        // SAFETY: `slot` is a valid, aligned, uniquely borrowed writable reference.
        unsafe { std::ptr::write_volatile(slot, zero) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Overwrite every byte of `bytes` with `0` using volatile writes and a `SeqCst` compiler fence.
#[inline(never)]
pub fn zeroize_bytes(bytes: &mut [u8]) {
    zeroize_slice(bytes, 0u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeroize_bytes_clears_non_empty_and_empty() {
        let mut empty: [u8; 0] = [];
        zeroize_bytes(&mut empty);
        assert!(empty.is_empty());

        let mut buf = [0xaa_u8, 0x55, 0xff, 0x01, 0x7f];
        zeroize_bytes(&mut buf);
        assert_eq!(buf, [0u8; 5]);
    }

    #[test]
    fn zeroize_slice_clears_u64_limbs_and_empty() {
        let mut empty: [u64; 0] = [];
        zeroize_slice(&mut empty, 0u64);
        assert!(empty.is_empty());

        let mut limbs = [0xdead_beef_cafe_babe_u64, u64::MAX, 42];
        zeroize_slice(&mut limbs, 0u64);
        assert_eq!(limbs, [0u64; 3]);
    }
}
