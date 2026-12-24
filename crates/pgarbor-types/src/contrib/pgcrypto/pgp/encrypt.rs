//! Writing a message (`pgp-encrypt.c`).

use super::algo::{key_size, Cfb, S2k};
use super::{key, packet, Error, Fault, Options, Secret};
use crate::contrib::random;
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
use sha1::{Digest, Sha1};

fn literal(options: &Options, data: &[u8]) -> Vec<u8> {
    let kind = match (options.text, options.unicode) {
        (false, _) => b'b',
        (true, false) => b't',
        (true, true) => b'u',
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as u32;
    let mut body = vec![kind, 0];
    body.extend_from_slice(&now.to_be_bytes());
    if options.text && options.crlf {
        for &b in data {
            if b == b'\n' {
                body.push(b'\r');
            }
            body.push(b);
        }
    } else {
        body.extend_from_slice(data);
    }
    let mut out = Vec::new();
    packet::stream(&mut out, 11, &body);
    out
}

fn compress(options: &Options, data: Vec<u8>) -> Result<Vec<u8>, Error> {
    if options.compress <= 0 || options.compress_level <= 0 {
        return Ok(data);
    }
    let level = options.compress_level as u8;
    let compressed = match options.compress {
        1 => miniz_oxide::deflate::compress_to_vec(&data, level),
        2 => miniz_oxide::deflate::compress_to_vec_zlib(&data, level),
        _ => return Err(Fault::UnsupportedCompression.into()),
    };
    let body = [&[options.compress as u8], compressed.as_slice()].concat();
    let mut out = Vec::new();
    packet::stream(&mut out, 8, &body);
    Ok(out)
}

pub(super) fn encrypt(options: &Options, secret: &Secret, data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let session_key = match secret {
        Secret::Symmetric(password) => {
            if password.is_empty() {
                return Err(Fault::Argument.into());
            }
            let s2k_cipher = options.s2k_cipher.unwrap_or(options.cipher);
            let s2k = S2k::fill(options.s2k_mode, options.s2k_digest, options.s2k_count)?;
            let derived = s2k.key(s2k_cipher, password)?;
            let mut body = vec![4, s2k_cipher];
            s2k.write(&mut body);
            let session_key = if options.session_key {
                let mut fresh = vec![0; key_size(options.cipher)];
                random(&mut fresh)?;
                let plain = [&[options.cipher], fresh.as_slice()].concat();
                body.extend(Cfb::new(s2k_cipher, &derived)?.run(&plain, &[], false, false, false)?);
                fresh
            } else {
                derived
            };
            packet::packet(&mut out, 3, &body);
            session_key
        }
        Secret::Public { key, .. } => {
            let public = key::read(key, None, false)?;
            let mut fresh = vec![0; key_size(options.cipher)];
            random(&mut fresh)?;
            packet::packet(&mut out, 1, &public.wrap(options.cipher, &fresh)?);
            fresh
        }
    };
    let cfb = Cfb::new(options.cipher, &session_key)?;
    // Random bytes of one block, its last two again, then the packets.
    let size = super::algo::block_size(options.cipher);
    let mut plain = vec![0; size];
    random(&mut plain)?;
    plain.extend_from_within(size - 2..);
    plain.extend(compress(options, literal(options, data))?);
    let body = if options.disable_mdc {
        cfb.run(&plain, &[], false, true, false)?
    } else {
        plain.extend_from_slice(&[0xd3, 0x14]);
        let code = Sha1::digest(&plain);
        plain.extend_from_slice(&code);
        let mut body = vec![1];
        body.extend(cfb.run(&plain, &[], false, false, false)?);
        body
    };
    packet::stream(&mut out, if options.disable_mdc { 9 } else { 18 }, &body);
    Ok(out)
}
