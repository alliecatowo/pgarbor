//! The password hash `$2a$` / `$2x$` of `crypt-blowfish.c` (Blowfish with OpenBSD's key setup).

use super::tables::{BF_P, BF_S};

#[derive(Clone)]
pub(super) struct Blowfish {
    p: [u32; 18],
    s: [u32; 1024],
}

impl Blowfish {
    pub(super) fn encrypt(&self, mut l: u32, mut r: u32) -> (u32, u32) {
        let f = |x: u32| {
            let [a, b, c, d] = x.to_be_bytes().map(usize::from);
            (self.s[a].wrapping_add(self.s[256 + b]) ^ self.s[512 + c]).wrapping_add(self.s[768 + d])
        };
        for &p in &self.p[..16] {
            l ^= p;
            r ^= f(l);
            (l, r) = (r, l);
        }
        (r ^ self.p[17], l ^ self.p[16])
    }

    /// Replace the subkeys and boxes by successive encryptions of a zero block, mixing in `salt`.
    fn fill(&mut self, salt: &[u32; 4]) {
        let (mut l, mut r, mut word) = (0, 0, 0);
        for i in (0..18 + 1024).step_by(2) {
            l ^= salt[word];
            r ^= salt[word + 1];
            word ^= 2;
            (l, r) = self.encrypt(l, r);
            let pair = if i < 18 { &mut self.p[i..i + 2] } else { &mut self.s[i - 18..i - 16] };
            pair.copy_from_slice(&[l, r]);
        }
    }

    /// The 23 bytes of the hash of `key` with `salt` after `rounds` rounds of key setup. `check`
    /// runs once a round, to stop a canceled statement.
    pub(super) fn crypt(
        key: &[u8],
        salt: [u32; 4],
        sign_extension_bug: bool,
        rounds: u64,
        check: &dyn Fn() -> pgarbor_common::Result<()>,
    ) -> pgarbor_common::Result<[u8; 24]> {
        // The key is read over and over with its terminating zero.
        let mut cycle = key.iter().copied().chain(std::iter::once(0)).cycle();
        let mut expanded = [0u32; 18];
        for word in &mut expanded {
            for _ in 0..4 {
                let b = cycle.next().unwrap_or(0);
                let wide = if sign_extension_bug { b as i8 as u32 } else { u32::from(b) };
                *word = (*word << 8) | wide;
            }
        }
        let mut state = Blowfish { p: BF_P, s: BF_S };
        for (p, k) in state.p.iter_mut().zip(expanded) {
            *p ^= k;
        }
        state.fill(&salt);
        for _ in 0..rounds {
            check()?;
            for (p, k) in state.p.iter_mut().zip(expanded) {
                *p ^= k;
            }
            state.fill(&[0; 4]);
            for (i, p) in state.p.iter_mut().enumerate() {
                *p ^= salt[i % 4];
            }
            state.fill(&[0; 4]);
        }
        let mut out = [0; 24];
        for (chunk, magic) in out.chunks_exact_mut(8).zip([*b"OrpheanB", *b"eholderS", *b"cryDoubt"]) {
            let block = u64::from_be_bytes(magic);
            let (mut l, mut r) = ((block >> 32) as u32, block as u32);
            for _ in 0..64 {
                (l, r) = state.encrypt(l, r);
            }
            chunk.copy_from_slice(&((u64::from(l) << 32) | u64::from(r)).to_be_bytes());
        }
        Ok(out)
    }
}
