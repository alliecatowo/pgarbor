//! `encrypt`, `decrypt` and their `_iv` forms (`px.c` and the ciphers of `openssl.c`).

use super::des::Des;
use super::{failed, invalid, Session};
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use pgarbor_common::Result;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ecb,
    Cbc,
    Cfb,
}

pub(super) enum Cipher {
    Aes128(Aes128),
    Aes192(Aes192),
    Aes256(Aes256),
    TripleDes(Box<[Des; 3]>),
}

impl Cipher {
    /// AES with a key cut or filled with zeros to the next of its three sizes.
    pub(super) fn aes(key: &[u8]) -> Cipher {
        match key.len() {
            0..=16 => Cipher::Aes128(Aes128::new(&fitted::<16>(key).into())),
            17..=24 => Cipher::Aes192(Aes192::new(&fitted::<24>(key).into())),
            _ => Cipher::Aes256(Aes256::new(&fitted::<32>(key).into())),
        }
    }

    fn size(&self) -> usize {
        match self {
            Cipher::TripleDes(_) => 8,
            _ => 16,
        }
    }

    /// Encrypt or decrypt one block in place.
    pub(super) fn block(&self, block: &mut [u8], decrypt: bool) {
        macro_rules! aes {
            ($c:expr) => {{
                let block = GenericArray::from_mut_slice(block);
                if decrypt {
                    $c.decrypt_block(block)
                } else {
                    $c.encrypt_block(block)
                }
            }};
        }
        match self {
            Cipher::Aes128(c) => aes!(c),
            Cipher::Aes192(c) => aes!(c),
            Cipher::Aes256(c) => aes!(c),
            Cipher::TripleDes(keys) => {
                let mut word = [0; 8];
                word.copy_from_slice(block);
                let mut word = u64::from_be_bytes(word);
                // Encrypt, decrypt, encrypt; the other way round to undo it.
                let order = if decrypt { [2, 1, 0] } else { [0, 1, 2] };
                for (step, key) in order.into_iter().enumerate() {
                    word = keys[key].run(word, decrypt != (step == 1), 1, 0);
                }
                block.copy_from_slice(&word.to_be_bytes());
            }
        }
    }
}

/// Ciphers of OpenSSL's legacy provider, which a server without it cannot initialize.
enum Kind {
    Aes,
    TripleDes,
    Legacy { blowfish: bool },
}

/// PG `px_find_combo`: `cipher[-mode][/pad:padding]`.
fn parse(name: &str) -> Result<(Kind, Mode, bool)> {
    let problem = |what: &str| invalid(format!("Cannot use \"{name}\": {what}"));
    let mut parts = name.split('/');
    let cipher = parts.next().unwrap_or_default();
    let mut padding = None;
    for option in parts.filter(|p| !p.is_empty()) {
        match option.split_once(':') {
            Some(("pad", value)) => padding = Some(value),
            Some(_) => return Err(problem("Unknown option")),
            None => return Err(problem("Badly formatted type")),
        }
    }
    let (kind, mode) = match cipher {
        "aes" | "aes-cbc" | "rijndael" | "rijndael-cbc" => (Kind::Aes, Mode::Cbc),
        "aes-ecb" | "rijndael-ecb" => (Kind::Aes, Mode::Ecb),
        "aes-cfb" | "rijndael-cfb" => (Kind::Aes, Mode::Cfb),
        "3des" | "3des-cbc" | "des3-cbc" => (Kind::TripleDes, Mode::Cbc),
        "3des-ecb" | "des3-ecb" => (Kind::TripleDes, Mode::Ecb),
        "bf" | "blowfish" | "bf-cbc" | "blowfish-cbc" | "bf-ecb" | "blowfish-ecb" | "bf-cfb" | "blowfish-cfb" => {
            (Kind::Legacy { blowfish: true }, Mode::Cbc)
        }
        "des" | "des-cbc" | "des-ecb" | "cast5" | "cast5-cbc" | "cast5-ecb" => {
            (Kind::Legacy { blowfish: false }, Mode::Cbc)
        }
        _ => return Err(problem("No such cipher algorithm")),
    };
    let padding = match padding {
        None | Some("pkcs") => true,
        Some("none") => false,
        Some(_) => return Err(problem("No such cipher algorithm")),
    };
    Ok((kind, mode, padding))
}

/// `key` cut or filled with zeros to `N` bytes.
fn fitted<const N: usize>(key: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    for (to, from) in out.iter_mut().zip(key) {
        *to = *from;
    }
    out
}

pub(super) fn run(
    session: &Session,
    name: &str,
    encrypting: bool,
    with_iv: bool,
    data: &[u8],
    key: &[u8],
    iv: &[u8],
) -> Result<Vec<u8>> {
    let (kind, mode, padding) = parse(name)?;
    let function = match (encrypting, with_iv) {
        (true, false) => "encrypt",
        (false, false) => "decrypt",
        (true, true) => "encrypt_iv",
        (false, true) => "decrypt_iv",
    };
    let error = |what: &str| failed(format!("{function} error: {what}"));
    let cipher = match kind {
        Kind::Aes => Cipher::aes(key),
        Kind::TripleDes => {
            let key = fitted::<24>(key);
            let part = |i: usize| Des::new(fitted(&key[8 * i..]));
            Cipher::TripleDes(Box::new([part(0), part(1), part(2)]))
        }
        // Without the legacy provider PostgreSQL also finds that Blowfish keys are short.
        Kind::Legacy { blowfish: true } if key.len() > 16 => return Err(error("Key was too big")),
        Kind::Legacy { .. } => return Err(error("Cipher cannot be initialized")),
    };
    let size = cipher.size();
    let broken = if encrypting { "Encryption failed" } else { "Decryption failed" };
    let mut out = data.to_vec();
    if mode != Mode::Cfb {
        if encrypting && padding {
            let n = size - data.len() % size;
            out.resize(data.len() + n, n as u8);
        }
        if !out.len().is_multiple_of(size) || (!encrypting && padding && out.is_empty()) {
            return Err(error(broken));
        }
    }
    let mut feedback = [0u8; 16];
    for (to, from) in feedback[..size].iter_mut().zip(iv) {
        *to = *from;
    }
    for (i, block) in out.chunks_mut(size).enumerate() {
        if i % 1024 == 0 {
            (session.check_interrupts)()?;
        }
        match mode {
            Mode::Ecb => cipher.block(block, !encrypting),
            Mode::Cbc if encrypting => {
                xor(block, &feedback);
                cipher.block(block, false);
                feedback[..size].copy_from_slice(block);
            }
            Mode::Cbc => {
                let mut read = [0; 16];
                read[..size].copy_from_slice(block);
                cipher.block(block, true);
                xor(block, &feedback);
                feedback = read;
            }
            Mode::Cfb => {
                cipher.block(&mut feedback[..size], false);
                let mut read = [0; 16];
                read[..block.len()].copy_from_slice(block);
                xor(block, &feedback);
                if encrypting {
                    feedback[..block.len()].copy_from_slice(block);
                } else {
                    feedback = read;
                }
            }
        }
    }
    if !encrypting && padding && mode != Mode::Cfb {
        // Look at the whole last block whatever the padding says.
        let n = out.last().copied().unwrap_or(0) as usize;
        let mut wrong = u8::from(n == 0 || n > size);
        for (i, &b) in out.iter().rev().take(size).enumerate() {
            wrong |= u8::from(i < n) * (b ^ n as u8);
        }
        if wrong != 0 {
            return Err(error(broken));
        }
        out.truncate(out.len() - n);
    }
    Ok(out)
}

fn xor(block: &mut [u8], with: &[u8]) {
    for (b, w) in block.iter_mut().zip(with) {
        *b ^= w;
    }
}
