//! DES (FIPS 46-3), with the salt that `crypt` adds to the expansion step (`crypt-des.c`).

use super::tables::{IP, PBOX, PC1, PC2, SBOX, SHIFTS};
use std::sync::OnceLock;

struct Lookup {
    /// The S-boxes followed by the permutation P.
    sp: [[u32; 64]; 8],
    /// The initial and final permutations of each byte of a block.
    initial: [[u64; 256]; 8],
    last: [[u64; 256]; 8],
}

/// `value`'s bits, `width` of them counted from 1 at the top, in the order `table` names them.
fn permute(value: u64, width: u32, table: &[u8]) -> u64 {
    table.iter().fold(0, |out, &from| (out << 1) | ((value >> (width - u32::from(from))) & 1))
}

fn lookup() -> &'static Lookup {
    static LOOKUP: OnceLock<Box<Lookup>> = OnceLock::new();
    LOOKUP.get_or_init(|| {
        let mut t = Box::new(Lookup { sp: [[0; 64]; 8], initial: [[0; 256]; 8], last: [[0; 256]; 8] });
        for (i, boxed) in t.sp.iter_mut().enumerate() {
            for (six, out) in boxed.iter_mut().enumerate() {
                let row = ((six >> 4) & 2) | (six & 1);
                let nibble = u64::from(SBOX[i * 64 + row * 16 + ((six >> 1) & 15)]);
                *out = permute(nibble << (28 - 4 * i), 32, &PBOX) as u32;
            }
        }
        let mut inverse = [0u8; 64];
        for (i, &from) in IP.iter().enumerate() {
            inverse[usize::from(from) - 1] = i as u8 + 1;
        }
        for byte in 0..8 {
            for value in 0..256u64 {
                let block = value << (56 - 8 * byte);
                t.initial[byte][value as usize] = permute(block, 64, &IP);
                t.last[byte][value as usize] = permute(block, 64, &inverse);
            }
        }
        t
    })
}

fn through(table: &[[u64; 256]; 8], block: u64) -> u64 {
    block.to_be_bytes().iter().zip(table).fold(0, |out, (&b, t)| out | t[usize::from(b)])
}

/// The sixteen round keys.
pub(super) struct Des([u64; 16]);

impl Des {
    pub(super) fn new(key: [u8; 8]) -> Des {
        let chosen = permute(u64::from_be_bytes(key), 64, &PC1);
        let mut c = (chosen >> 28) as u32;
        let mut d = chosen as u32 & 0x0fff_ffff;
        let turn = |half: u32, by: u8| ((half << by) | (half >> (28 - by))) & 0x0fff_ffff;
        let mut keys = [0; 16];
        for (round, &by) in keys.iter_mut().zip(&SHIFTS) {
            c = turn(c, by);
            d = turn(d, by);
            *round = permute((u64::from(c) << 28) | u64::from(d), 56, &PC2);
        }
        Des(keys)
    }

    /// Encrypt or decrypt `block` `count` times over. `salt` swaps bits of the two halves of the
    /// expanded block: 0 is plain DES.
    pub(super) fn run(&self, block: u64, decrypt: bool, count: u32, salt: u32) -> u64 {
        let t = lookup();
        let swapped = (0..24).filter(|i| salt & (1 << i) != 0).fold(0u64, |mask, i| mask | (0x80_0000 >> i));
        let block = through(&t.initial, block);
        let (mut l, mut r) = ((block >> 32) as u32, block as u32);
        for _ in 0..count {
            for i in 0..16 {
                let key = self.0[if decrypt { 15 - i } else { i }];
                let turned = r.rotate_right(1);
                let mut e = (0..8).fold(0u64, |e, g| (e << 6) | u64::from(turned.rotate_left(4 * g) >> 26));
                let differ = ((e >> 24) ^ e) & swapped;
                e ^= (differ << 24) | differ;
                e ^= key;
                let f = (0..8).fold(0, |f, g| f | t.sp[g][((e >> (42 - 6 * g)) & 63) as usize]);
                (l, r) = (r, l ^ f);
            }
            (l, r) = (r, l);
        }
        through(&t.last, (u64::from(l) << 32) | u64::from(r))
    }
}
